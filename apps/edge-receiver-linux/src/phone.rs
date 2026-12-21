//! Phone sessions.
//!
//! A peer advertising `hypr-phone-v1` never reaches the PC pairing flow or the
//! KVM session. It gets a small session of its own, running alongside any PC
//! session, with:
//!
//! - **Phone pins only.** The phone must be pinned in the pin store's phone
//!   table; a key pinned for a PC is refused.
//! - **A frame allowlist.** Input, control, screen, role and pairing frames
//!   close the session.
//! - **Laptop-driven liveness.** A sleeping phone's timers stop but incoming
//!   packets wake it, so the receiver pings every 30 s and drops the phone
//!   after 95 s of silence (measured in HyprMobile Phase 2).
//!
//! Heartbeats go both ways on one frame type: sequences with the top bit set
//! are receiver pings, the rest are phone pings, and each side echoes the
//! other's pings unchanged.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use edge_clipboard::ClipboardPeerFeatures;
use edge_common::{AppConfig, Role};
use edge_crypto::{
    GRANT_FILES, GRANT_MEDIA, NoiseSession, PEER_GRANTS, PHONE_GRANTS, PhoneFeature, PinStatus,
    PinStore, PinnedPhone,
};
use edge_protocol::{
    AudioDirection, CLIPBOARD_IMAGE_EXTENSION, ClipboardCancelReason, ClipboardEvent,
    FILE_DUPLICATES_EXTENSION, FILE_TRANSFER_EXTENSION, FileDecisionOutcome, FileRejection, Frame,
    HYPR_PHONE_EXTENSION, Heartbeat, Hello, MEDIA_REMOTE_EXTENSION, MEDIA_REMOTE_REVERSE_EXTENSION,
    MediaCommandKind, MediaSubscription, NOTIFICATIONS_EXTENSION, PHONE_AUDIO_INVITE_EXTENSION,
    PHONE_GRANTS_EXTENSION, PHONE_WINDOW_FOCUS_EXTENSION, PHONE_WINDOW_GESTURES_EXTENSION,
    PHONE_WINDOW_NAVIGATION_EXTENSION, PHONE_WINDOW_TYPING_EXTENSION, PHONE_WINDOW_VIDEO_EXTENSION,
    PHONE_WINDOW_VIDEO_MODES_EXTENSION, PHONE_WINDOW_VIDEO_UDP_EXTENSION,
    PHONE_WINDOW_VIEW_CHUNKS_EXTENSION, PHONE_WINDOW_VIEW_EXTENSION, PROTOCOL_VERSION, PhoneEvent,
    RemoteAction, RemoteError, WindowFocusState,
};
use edge_protocol::{outbox::Outbox, scheduler::BulkClass};
use edge_runtime::{SecureFrameReader, SecureFrameSession};
use tokio::{
    io::ReadHalf,
    net::TcpStream,
    sync::{mpsc, oneshot, watch},
    task::AbortHandle,
    time::{self, Instant},
};

use crate::{
    AbortOnDropTask, ClipboardWatchEvent, ReceiverClipboardState, append_portable_log,
    clipboard_hub::ClipboardChanges,
    files_hub::{FilesHub, TransferView},
    media_hub::MediaHub,
    notifications::{FreedesktopNotifications, NotificationMirror},
    phone_audio::{self, PhoneAudio},
    phone_files::{FilesAction, PhoneFiles},
    phone_media::{self, PhoneMedia},
    phone_pairing::{PAIRING_WINDOW, PairingRefusal, PairingWindow, lan_addresses, pairing_uri},
    phone_players::{self, PhonePlayers, Publishing},
    recv_clipboard_change, reject_pairing,
    tray::ReceiverTrayHandle,
};

/// Unacknowledged data may wait this long before the kernel drops a phone's
/// connection. PC sessions use 5 s; a phone needs a moment to wake and ACK.
#[cfg(target_os = "linux")]
const PHONE_SOCKET_TIMEOUT: Duration = Duration::from_secs(30);

/// Set on the sequence of every heartbeat the receiver originates.
const RECEIVER_PING_BIT: u64 = 1 << 63;
/// The first ping after connecting, before the regular interval takes over.
const FIRST_PING_AFTER: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy)]
pub(crate) struct PhoneTimings {
    pub ping_interval: Duration,
    pub dead_after: Duration,
}

impl PhoneTimings {
    pub const DEFAULT: Self = Self {
        ping_interval: Duration::from_secs(30),
        dead_after: Duration::from_secs(95),
    };

    /// The defaults, unless `EDGE_KVM_PHONE_PING_MS` asks for frequent pings
    /// (each round trip is then logged), for measuring how long control
    /// traffic waits behind bulk data.
    pub fn from_env() -> Self {
        match measured_ping_interval() {
            Some(ping_interval) => Self {
                ping_interval,
                ..Self::DEFAULT
            },
            None => Self::DEFAULT,
        }
    }
}

fn measured_ping_interval() -> Option<Duration> {
    std::env::var("EDGE_KVM_PHONE_PING_MS")
        .ok()?
        .parse::<u64>()
        .ok()
        .filter(|ms| *ms >= 50)
        .map(Duration::from_millis)
}

pub(crate) fn is_phone_hello(hello: &Hello) -> bool {
    hello
        .extensions
        .iter()
        .any(|extension| extension == HYPR_PHONE_EXTENSION)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PhoneAdmission {
    Accept(PinnedPhone),
    /// Not pinned (or re-pairing under a pinned name) while pairing is open:
    /// the phone may present the token from the QR code.
    Pair,
    Reject {
        code: &'static str,
        message: &'static str,
    },
}

/// Decides what an authenticated phone may do.
pub(crate) fn admit_phone(
    pins: &PinStore,
    name: &str,
    fingerprint: &str,
    pairing_open: bool,
) -> PhoneAdmission {
    if pins.is_pc_key(fingerprint) {
        return PhoneAdmission::Reject {
            code: "key_is_pc",
            message: "this key is paired as a computer, not a phone",
        };
    }
    match pins.phone_status(name, fingerprint) {
        PinStatus::Trusted => PhoneAdmission::Accept(
            pins.phone(name)
                .cloned()
                .expect("trusted phones are pinned"),
        ),
        PinStatus::Unknown | PinStatus::Changed { .. } if pairing_open => PhoneAdmission::Pair,
        PinStatus::Unknown => PhoneAdmission::Reject {
            code: "phone_not_paired",
            message: "this phone isn't paired; run `edge-receiver-linux pair-phone` on the computer and scan the code",
        },
        PinStatus::Changed { .. } => PhoneAdmission::Reject {
            code: "phone_key_changed",
            message: "a different phone is paired under this name; pair again with `edge-receiver-linux pair-phone`",
        },
    }
}

/// What a phone may send. Anything else closes its session.
#[derive(Debug, PartialEq, Eq)]
enum PhoneFrame {
    Heartbeat(u64),
    Error,
    Clipboard,
    Notification,
    AudioRequest(Option<AudioDirection>, u16),
    AudioStopped,
    WindowFocusSubscribe(bool),
    RemoteRequest(u64, bool, bool),
    RemoteAck(u64, u64),
    RemoteInput(u64, u64, RemoteAction),
    RemoteSize(u16, u16),
    RemoteKeyframe(u64),
    RemoteMode(u64, bool),
    RemoteUdpOffer(u64, u16),
    PairRequest(String),
    Unpair,
    MediaSubscribe(MediaSubscription),
    MediaArtworkRequest([u8; 32]),
    MediaCommand(u64, u64, MediaCommandKind),
    /// The phone's own players (`media-remote-reverse-v1`).
    PhoneMedia(Box<PhoneEvent>),
    /// File transfer, either direction.
    File(Box<PhoneEvent>),
    NotAllowed(&'static str),
}

fn classify_phone_frame(frame: &Frame) -> PhoneFrame {
    match frame {
        Frame::Heartbeat(Heartbeat { sequence }) => PhoneFrame::Heartbeat(*sequence),
        Frame::Error(_) => PhoneFrame::Error,
        Frame::Clipboard(_) => PhoneFrame::Clipboard,
        Frame::Notification(_) => PhoneFrame::Notification,
        Frame::NotificationSync(_) => PhoneFrame::NotAllowed("NotificationSync"),
        Frame::Phone(PhoneEvent::PairRequest { token }) => PhoneFrame::PairRequest(token.clone()),
        Frame::Phone(PhoneEvent::Unpair) => PhoneFrame::Unpair,
        Frame::Phone(PhoneEvent::PairAccepted) => PhoneFrame::NotAllowed("PairAccepted"),
        Frame::Phone(PhoneEvent::AudioRequest {
            direction,
            udp_port,
        }) => PhoneFrame::AudioRequest(*direction, *udp_port),
        Frame::Phone(PhoneEvent::AudioStopped { .. }) => PhoneFrame::AudioStopped,
        Frame::Phone(PhoneEvent::AudioStart { .. }) => PhoneFrame::NotAllowed("AudioStart"),
        Frame::Phone(PhoneEvent::AudioInvite { .. }) => PhoneFrame::NotAllowed("AudioInvite"),
        Frame::Phone(PhoneEvent::WindowFocusSubscribe { enabled }) => {
            PhoneFrame::WindowFocusSubscribe(*enabled)
        }
        Frame::Phone(PhoneEvent::WindowFocusUpdate { .. }) => {
            PhoneFrame::NotAllowed("WindowFocusUpdate")
        }
        Frame::Phone(PhoneEvent::RemoteViewRequest {
            view_id,
            enabled,
            control,
        }) => PhoneFrame::RemoteRequest(*view_id, *enabled, *control),
        Frame::Phone(PhoneEvent::RemoteViewAck { view_id, frame_id }) => {
            PhoneFrame::RemoteAck(*view_id, *frame_id)
        }
        Frame::Phone(PhoneEvent::RemoteViewInput {
            view_id,
            frame_id,
            action,
        }) => PhoneFrame::RemoteInput(*view_id, *frame_id, action.clone()),
        Frame::Phone(PhoneEvent::RemoteViewSize { width, height }) => {
            PhoneFrame::RemoteSize(*width, *height)
        }
        Frame::Phone(PhoneEvent::RemoteVideoKeyframe { view_id }) => {
            PhoneFrame::RemoteKeyframe(*view_id)
        }
        Frame::Phone(PhoneEvent::RemoteVideoMode { view_id, media }) => {
            PhoneFrame::RemoteMode(*view_id, *media)
        }
        Frame::Phone(PhoneEvent::RemoteVideoUdpOffer { view_id, udp_port }) => {
            PhoneFrame::RemoteUdpOffer(*view_id, *udp_port)
        }
        Frame::Phone(PhoneEvent::RemoteVideoUdpStart { .. }) => {
            PhoneFrame::NotAllowed("RemoteVideoUdpStart")
        }
        Frame::Phone(PhoneEvent::GrantsChanged { .. }) => PhoneFrame::NotAllowed("GrantsChanged"),
        Frame::Phone(PhoneEvent::MediaSubscribe { mode }) => PhoneFrame::MediaSubscribe(*mode),
        Frame::Phone(PhoneEvent::MediaArtworkRequest { hash }) => {
            PhoneFrame::MediaArtworkRequest(*hash)
        }
        Frame::Phone(PhoneEvent::MediaCommand {
            request_id,
            player_id,
            command,
        }) => PhoneFrame::MediaCommand(*request_id, *player_id, *command),
        Frame::Phone(
            PhoneEvent::FilesInfo { .. }
            | PhoneEvent::FileOfferStart { .. }
            | PhoneEvent::FileOfferPage { .. }
            | PhoneEvent::FileOfferEnd { .. }
            | PhoneEvent::FileDecision { .. }
            | PhoneEvent::FileReplayPage { .. }
            | PhoneEvent::FileReplayEnd { .. }
            | PhoneEvent::FileCredit { .. }
            | PhoneEvent::FileChunk { .. }
            | PhoneEvent::FileDone { .. }
            | PhoneEvent::FileResult { .. }
            | PhoneEvent::FileCancel { .. }
            | PhoneEvent::FileProbe { .. }
            | PhoneEvent::FileProbeAck { .. },
        ) => PhoneFrame::File(Box::new(match frame {
            Frame::Phone(event) => event.clone(),
            _ => unreachable!("matched a phone frame"),
        })),
        Frame::Phone(
            event @ (PhoneEvent::MediaSnapshot { .. }
            | PhoneEvent::MediaState { .. }
            | PhoneEvent::MediaArtwork { .. }
            | PhoneEvent::MediaCommandResult { .. }),
        ) => PhoneFrame::PhoneMedia(Box::new(event.clone())),
        Frame::Phone(
            PhoneEvent::RemoteViewFrame(_)
            | PhoneEvent::RemoteViewFrameChunk { .. }
            | PhoneEvent::RemoteVideoFrame { .. }
            | PhoneEvent::RemoteViewStatus { .. }
            | PhoneEvent::RemoteViewInputResult { .. },
        ) => PhoneFrame::NotAllowed("RemoteViewOutput"),
        Frame::Hello(_) => PhoneFrame::NotAllowed("Hello"),
        Frame::ScreenInfo(_) => PhoneFrame::NotAllowed("ScreenInfo"),
        Frame::Input(_) => PhoneFrame::NotAllowed("Input"),
        Frame::Control(_) => PhoneFrame::NotAllowed("Control"),
        Frame::Audio(_) => PhoneFrame::NotAllowed("Audio"),
        Frame::Pairing(_) => PhoneFrame::NotAllowed("Pairing"),
        Frame::Role(_) => PhoneFrame::NotAllowed("Role"),
    }
}

/// The receiver's half of the phone handshake.
pub(crate) struct LocalHello {
    pub device_name: String,
    pub role: Role,
    pub fingerprint: String,
}

impl LocalHello {
    /// Advertises showing phone notifications and taking clipboard images
    /// when this receiver does.
    #[cfg(test)]
    fn frame(&self, notifications: bool, images: bool, media: bool) -> Frame {
        self.frame_with(notifications, images, media, false, false)
    }

    fn frame_with(
        &self,
        notifications: bool,
        images: bool,
        media: bool,
        media_reverse: bool,
        files: bool,
    ) -> Frame {
        let mut extensions = vec![
            HYPR_PHONE_EXTENSION.to_string(),
            PHONE_WINDOW_FOCUS_EXTENSION.to_string(),
            PHONE_WINDOW_VIEW_EXTENSION.to_string(),
            PHONE_WINDOW_NAVIGATION_EXTENSION.to_string(),
            PHONE_WINDOW_VIEW_CHUNKS_EXTENSION.to_string(),
            PHONE_WINDOW_GESTURES_EXTENSION.to_string(),
            PHONE_WINDOW_TYPING_EXTENSION.to_string(),
            PHONE_GRANTS_EXTENSION.to_string(),
        ];
        if crate::phone_remote_video::available() {
            extensions.push(PHONE_WINDOW_VIDEO_EXTENSION.to_string());
            extensions.push(PHONE_WINDOW_VIDEO_MODES_EXTENSION.to_string());
            if crate::phone_remote_udp::enabled() {
                extensions.push(PHONE_WINDOW_VIDEO_UDP_EXTENSION.to_string());
            }
        }
        if notifications {
            extensions.push(NOTIFICATIONS_EXTENSION.to_string());
        }
        if images {
            extensions.push(CLIPBOARD_IMAGE_EXTENSION.to_string());
        }
        if media {
            extensions.push(MEDIA_REMOTE_EXTENSION.to_string());
        }
        if media_reverse {
            extensions.push(MEDIA_REMOTE_REVERSE_EXTENSION.to_string());
        }
        if files {
            extensions.push(FILE_TRANSFER_EXTENSION.to_string());
            extensions.push(FILE_DUPLICATES_EXTENSION.to_string());
        }
        Frame::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            device_name: self.device_name.clone(),
            role: self.role,
            public_key_fingerprint: self.fingerprint.clone(),
            capabilities: Vec::new(),
            extensions,
            node_capabilities: Vec::new(),
        })
    }
}

/// One phone's notifications on the desktop. The mirror outlives the phone's
/// connections so a reconnect can reconcile instead of re-showing everything.
#[derive(Clone)]
struct SessionNotifications {
    desktop: Arc<FreedesktopNotifications>,
    mirror: Arc<tokio::sync::Mutex<NotificationMirror>>,
    hub: Option<crate::notification_hub::NotificationHub>,
}

/// Work for the receiver loop, which owns the pin store, so pin changes
/// happen one at a time.
pub(crate) enum PhoneRequest {
    /// A pairing session presented a token.
    Pair {
        name: String,
        fingerprint: String,
        ip: IpAddr,
        token: String,
        reply: oneshot::Sender<Result<PinnedPhone, PairingRefusal>>,
    },
    /// A paired phone asked to be forgotten.
    Forget { name: String, fingerprint: String },
    /// `pair-phone`: open a pairing window. `paired` receives the phone's
    /// name once one pairs.
    OpenPairing {
        reply: oneshot::Sender<PairingOffer>,
        paired: oneshot::Sender<String>,
    },
    /// The client that opened pairing went away or cancelled it. Closes the
    /// window only if nobody is still waiting on it, so a newer pairing from
    /// another window survives.
    ClosePairing,
    /// `unpair-phone`: replies whether the phone was paired.
    Unpair {
        name: String,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    /// `list-phones`: paired phones and whether each is connected.
    List {
        reply: oneshot::Sender<Vec<(String, bool)>>,
    },
    /// From the tray: start a stream this way with a connected phone, or
    /// stop its stream with `None`.
    Audio {
        fingerprint: String,
        direction: Option<AudioDirection>,
    },
    /// `phone-grants`: one phone's grants, by name or key fingerprint.
    Grants {
        target: String,
        reply: oneshot::Sender<Option<PhoneGrants>>,
    },
    /// `peer-grants`: one computer's grants, by name or key fingerprint.
    PeerGrants {
        target: String,
        reply: oneshot::Sender<Option<PhoneGrants>>,
    },
    /// `phone-grant`: turn one of a phone's grants on or off. `expected` is
    /// the key the caller resolved the phone to; a different pin is refused.
    SetGrant {
        target: String,
        expected: Option<String>,
        grant: String,
        enabled: bool,
        reply: oneshot::Sender<GrantOutcome>,
    },
    /// `peer-grant`: the same for a paired computer. Computers have no live
    /// grant-gated features yet, so this only changes the pin.
    SetPeerGrant {
        target: String,
        expected: Option<String>,
        grant: String,
        enabled: bool,
        reply: oneshot::Sender<GrantOutcome>,
    },
    /// `send-files`: queue files for a phone.
    SendFiles {
        device: String,
        paths: Vec<PathBuf>,
        reply: oneshot::Sender<Result<String, String>>,
    },
    /// `transfers`: recent transfers, newest first.
    Transfers {
        reply: oneshot::Sender<Vec<TransferView>>,
    },
    /// Accept files from phones without asking, from now on (the caller
    /// saves the setting).
    SetFilesAutoAccept { enabled: bool },
    /// `transfer-accept`, `-decline`, `-cancel`, by id prefix.
    TransferAction {
        id: String,
        action: FilesAction,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Internal: a revocation's sessions have finished their cleanup (or were
    /// stopped), so the change can be saved and reported.
    RevocationSettled {
        name: String,
        grant: String,
        cleanup: Result<(), String>,
        reply: oneshot::Sender<GrantOutcome>,
    },
    /// Send this computer's clipboard to a connected phone now. Replies with
    /// what happened, to show the person who asked.
    SendClipboard {
        fingerprint: String,
        reply: oneshot::Sender<Result<String, String>>,
    },
    /// End a phone's Remote View of this computer.
    StopView { fingerprint: String },
    /// Control one of a connected phone's own media players.
    PlayerCommand {
        fingerprint: String,
        player_id: u64,
        command: MediaCommandKind,
    },
}

/// A device's grants, for `phone-grants` and `peer-grants`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PhoneGrants {
    pub name: String,
    pub fingerprint: String,
    pub connected: bool,
    /// Every grant a phone can hold, and whether this one holds it.
    pub grants: Vec<(String, bool)>,
}

/// The result of changing a grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrantOutcome {
    /// Done and saved. A warning means the save's durability is unconfirmed.
    Ok {
        warning: Option<String>,
    },
    /// Revoked for this run, but the saved setting couldn't be updated.
    RevokedNotSaved(String),
    NotFound,
    /// The device was paired again with another key since it was looked up.
    PinChanged,
    Error(String),
}

/// How long a session has to stop a revoked feature, and then to exit once
/// it's cancelled for missing that deadline.
const REVOKE_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const REVOKE_EXIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Work for one phone's session.
#[derive(Debug)]
enum PhoneCommand {
    Audio(Option<AudioDirection>),
    /// The phone's grants changed. `done` is answered once anything revoked
    /// has stopped and its queued work is gone.
    Grants {
        phone: PinnedPhone,
        generation: u64,
        done: Option<oneshot::Sender<()>>,
    },
    /// Accept, decline or cancel a transfer, or pick up a queued send.
    Files([u8; 16], FilesAction),
    SendClipboard(oneshot::Sender<Result<String, String>>),
    StopView,
    Player(u64, MediaCommandKind),
}

pub(crate) struct PairingOffer {
    pub uri: String,
    pub expires_in: Duration,
}

enum Entry {
    Pinned(PinnedPhone),
    Pairing,
}

/// Everything a session task needs to know about its phone.
struct SessionContext {
    name: String,
    fingerprint: String,
    ip: IpAddr,
    requests: mpsc::UnboundedSender<PhoneRequest>,
    clipboard: Option<ClipboardSource>,
    /// Both sides take clipboard images.
    clipboard_images: bool,
    notifications: Option<SessionNotifications>,
    /// Where audio routing journals live.
    state_dir: PathBuf,
    /// The phone takes `AudioInvite`, so the tray can start streams.
    accepts_audio_invite: bool,
    accepts_window_focus: bool,
    accepts_remote_view: bool,
    /// The phone reassembles chunked frames and reports its frame size.
    accepts_remote_chunks: bool,
    /// Both sides do HEVC video (and chunks); views stream video, not JPEG.
    accepts_remote_video: bool,
    /// The phone can switch video views between Text and Media mode.
    accepts_video_modes: bool,
    /// Video views may move to their own UDP stream.
    accepts_video_udp: bool,
    /// The phone takes `GrantsChanged` rather than reconnecting.
    accepts_grants: bool,
    /// The receiver's grant generation when this session was admitted.
    grant_generation: u64,
    /// Both sides do the media remote.
    media: Option<MediaHub>,
    /// Both sides do the reverse media remote: where to publish the phone's
    /// players.
    media_reverse: Option<Publishing>,
    /// Both sides do file transfer.
    files: Option<FilesHub>,
    /// The phone understands "already there" results.
    files_duplicates: bool,
    remote_owner: Arc<tokio::sync::Mutex<()>>,
    tray: Option<ReceiverTrayHandle>,
}

/// What a phone session needs to sync the clipboard: the receiver's
/// clipboard settings and a subscription to the shared clipboard hub.
pub(crate) struct ClipboardSource {
    pub config: Arc<AppConfig>,
    pub changes: ClipboardChanges,
}

impl ClipboardSource {
    fn resubscribe(&self) -> Self {
        Self {
            config: Arc::clone(&self.config),
            changes: self.changes.resubscribe(),
        }
    }
}

/// A phone session's clipboard sync, when the phone is allowed it.
struct PhoneClipboard {
    config: Arc<AppConfig>,
    state: ReceiverClipboardState,
    changes: Option<ClipboardChanges>,
}

impl PhoneClipboard {
    async fn start(source: ClipboardSource, images: bool) -> Result<Self> {
        // Phones don't take chunked text, and their hello doesn't offer it.
        let peer = ClipboardPeerFeatures {
            images,
            text_chunks: false,
        };
        let state = ReceiverClipboardState::new(&source.config, peer)
            .await?
            .for_phone(source.changes.phone_origin());
        Ok(Self {
            config: source.config,
            state,
            changes: Some(source.changes),
        })
    }
}

async fn clipboard_changed(clipboard: &mut Option<PhoneClipboard>) -> ClipboardWatchEvent {
    match clipboard {
        Some(clipboard) => recv_clipboard_change(&mut clipboard.changes).await,
        None => std::future::pending().await,
    }
}

struct RunningPhone {
    name: String,
    pairing: bool,
    commands: mpsc::UnboundedSender<PhoneCommand>,
    /// Closed once the session's task has stopped, however it stopped.
    exited: watch::Receiver<()>,
    abort: AbortHandle,
    task: AbortOnDropTask,
}

/// Live phone sessions, keyed by key fingerprint. Dropping it ends them all.
pub(crate) struct PhoneSessions {
    remote_owner: Arc<tokio::sync::Mutex<()>>,
    local: LocalHello,
    listen: SocketAddr,
    log_path: PathBuf,
    clipboard: Option<ClipboardSource>,
    desktop: Option<Arc<FreedesktopNotifications>>,
    notification_hub: Option<crate::notification_hub::NotificationHub>,
    /// Per phone key, kept across reconnects.
    mirrors: HashMap<String, Arc<tokio::sync::Mutex<NotificationMirror>>>,
    timings: PhoneTimings,
    sessions: HashMap<String, RunningPhone>,
    pairing: Option<PairingWindow>,
    paired_watcher: Option<oneshot::Sender<String>>,
    requests_tx: mpsc::UnboundedSender<PhoneRequest>,
    requests_rx: mpsc::UnboundedReceiver<PhoneRequest>,
    tray: Option<ReceiverTrayHandle>,
    /// Bumped on every grant change; sessions report it to the phone.
    grant_generation: u64,
    media_hub: Option<MediaHub>,
    files_hub: Option<FilesHub>,
    /// Makes grant saves fail here, for tests.
    #[cfg(test)]
    save_fault: Option<edge_crypto::SaveFault>,
}

impl PhoneSessions {
    pub fn new(
        local: LocalHello,
        listen: SocketAddr,
        log_path: PathBuf,
        clipboard: Option<ClipboardSource>,
    ) -> Self {
        let (requests_tx, requests_rx) = mpsc::unbounded_channel();
        Self {
            remote_owner: Arc::default(),
            local,
            listen,
            log_path,
            clipboard,
            desktop: None,
            notification_hub: None,
            mirrors: HashMap::new(),
            timings: PhoneTimings::from_env(),
            sessions: HashMap::new(),
            pairing: None,
            paired_watcher: None,
            requests_tx,
            requests_rx,
            tray: None,
            grant_generation: 0,
            media_hub: None,
            files_hub: None,
            #[cfg(test)]
            save_fault: None,
        }
    }

    /// Saves the pins after a grant change.
    async fn save_grants(&self, pins: &PinStore, pins_path: &Path) -> edge_crypto::Result<()> {
        #[cfg(test)]
        if let Some(fault) = self.save_fault {
            return pins.save_with_fault(pins_path, fault).await;
        }
        pins.save(pins_path).await
    }

    /// Shows connected phones in the tray and takes audio requests from it.
    pub async fn set_tray(&mut self, tray: ReceiverTrayHandle) {
        tray.set_phone_requests(self.requests()).await;
        if let Some(hub) = &self.files_hub {
            tray.set_received_dir(hub.settings().download_dir.clone())
                .await;
        }
        self.tray = Some(tray);
    }

    /// Enables showing phone notifications on the desktop.
    pub fn set_desktop_notifications(&mut self, desktop: FreedesktopNotifications) {
        self.desktop = Some(Arc::new(desktop));
    }

    /// Offers the media remote to phones.
    pub fn set_media_hub(&mut self, hub: MediaHub) {
        self.media_hub = Some(hub);
    }

    /// Offers file transfer to phones.
    pub fn set_files_hub(&mut self, hub: FilesHub) {
        self.files_hub = Some(hub);
    }

    pub fn set_notification_hub(&mut self, hub: Option<crate::notification_hub::NotificationHub>) {
        self.notification_hub = hub;
    }

    /// For the control socket, which sends requests from its own tasks.
    pub fn requests(&self) -> mpsc::UnboundedSender<PhoneRequest> {
        self.requests_tx.clone()
    }

    pub async fn next_request(&mut self) -> PhoneRequest {
        // `self` holds a sender, so the channel never closes.
        self.requests_rx
            .recv()
            .await
            .expect("phone request channel stays open")
    }

    fn pairing_open(&self) -> bool {
        self.pairing
            .as_ref()
            .is_some_and(|window| window.is_open(Instant::now().into_std()))
    }

    /// Admits an authenticated phone and starts its session. A newer
    /// connection from a connected phone replaces the old session, whose
    /// socket may linger for a while after the phone drops it.
    pub fn start(
        &mut self,
        session: NoiseSession<TcpStream>,
        addr: SocketAddr,
        name: String,
        fingerprint: String,
        extensions: &[String],
        pins: &PinStore,
    ) {
        let advertises = |name: &str| extensions.iter().any(|extension| extension == name);
        let phone_takes_images = advertises(CLIPBOARD_IMAGE_EXTENSION);
        self.sessions
            .retain(|_, running| !running.task.0.is_finished());
        let entry = match admit_phone(pins, &name, &fingerprint, self.pairing_open()) {
            PhoneAdmission::Accept(phone) => Entry::Pinned(phone),
            PhoneAdmission::Pair
                if self
                    .sessions
                    .values()
                    .filter(|running| running.pairing)
                    .count()
                    >= MAX_PAIRING_SESSIONS =>
            {
                self.reject(
                    session,
                    addr,
                    &name,
                    "pairing_busy",
                    "too many phones are pairing at once",
                );
                return;
            }
            PhoneAdmission::Pair => Entry::Pairing,
            PhoneAdmission::Reject { code, message } => {
                self.reject(session, addr, &name, code, message);
                return;
            }
        };
        let pairing = matches!(entry, Entry::Pairing);
        if self.sessions.remove(&fingerprint).is_some() {
            append_portable_log(
                &self.log_path,
                format!("newer connection from phone {name} ({addr}); replacing its session"),
            );
        }
        tracing::info!(%addr, phone = %name, pairing, "phone connected");
        append_portable_log(
            &self.log_path,
            if pairing {
                format!("unpaired phone {name} connected from {addr} while pairing is open")
            } else {
                format!("phone {name} connected from {addr}")
            },
        );

        let images = self
            .clipboard
            .as_ref()
            .is_some_and(|source| source.config.clipboard.images_enabled);
        let hello = self.local.frame_with(
            self.desktop.is_some(),
            images,
            self.media_hub.is_some(),
            self.media_hub
                .as_ref()
                .is_some_and(|hub| hub.publishing().is_some()),
            self.files_hub.is_some(),
        );
        let notifications = self.desktop.clone().map(|desktop| SessionNotifications {
            desktop,
            mirror: Arc::clone(self.mirrors.entry(fingerprint.clone()).or_default()),
            hub: self.notification_hub.clone(),
        });
        let log_path = self.log_path.clone();
        let timings = self.timings;
        let context = SessionContext {
            name: name.clone(),
            fingerprint: fingerprint.clone(),
            ip: addr.ip(),
            requests: self.requests_tx.clone(),
            clipboard: self.clipboard.as_ref().map(ClipboardSource::resubscribe),
            clipboard_images: images && phone_takes_images,
            notifications,
            state_dir: edge_common::default_state_dir(),
            accepts_audio_invite: advertises(PHONE_AUDIO_INVITE_EXTENSION),
            accepts_window_focus: advertises(PHONE_WINDOW_FOCUS_EXTENSION),
            accepts_remote_view: advertises(PHONE_WINDOW_VIEW_EXTENSION),
            accepts_remote_chunks: advertises(PHONE_WINDOW_VIEW_EXTENSION)
                && advertises(PHONE_WINDOW_VIEW_CHUNKS_EXTENSION),
            accepts_remote_video: advertises(PHONE_WINDOW_VIEW_EXTENSION)
                && advertises(PHONE_WINDOW_VIEW_CHUNKS_EXTENSION)
                && advertises(PHONE_WINDOW_VIDEO_EXTENSION)
                && crate::phone_remote_video::available(),
            accepts_video_modes: advertises(PHONE_WINDOW_VIDEO_MODES_EXTENSION)
                && crate::phone_remote_video::available(),
            accepts_video_udp: advertises(PHONE_WINDOW_VIDEO_UDP_EXTENSION)
                && crate::phone_remote_video::available()
                && crate::phone_remote_udp::enabled(),
            accepts_grants: advertises(PHONE_GRANTS_EXTENSION),
            grant_generation: self.grant_generation,
            media: self
                .media_hub
                .clone()
                .filter(|_| advertises(MEDIA_REMOTE_EXTENSION)),
            media_reverse: self
                .media_hub
                .as_ref()
                .and_then(MediaHub::publishing)
                .filter(|_| advertises(MEDIA_REMOTE_REVERSE_EXTENSION)),
            files: self
                .files_hub
                .clone()
                .filter(|_| advertises(FILE_TRANSFER_EXTENSION)),
            files_duplicates: advertises(FILE_DUPLICATES_EXTENSION),
            remote_owner: self.remote_owner.clone(),
            tray: self.tray.clone(),
        };
        let (commands, commands_rx) = mpsc::unbounded_channel();
        let (exited_tx, exited) = watch::channel(());
        let task = tokio::spawn(async move {
            // Dropped when the task ends or is aborted, closing `exited`.
            let _exited = exited_tx;
            let name = context.name.clone();
            let tray = context.tray.clone();
            let fingerprint = context.fingerprint.clone();
            let result =
                run_phone_session(session, hello, entry, context, timings, commands_rx).await;
            if let Some(tray) = tray {
                tray.phone_disconnected(fingerprint).await;
            }
            let message = match result {
                Ok(()) => format!("phone {name} disconnected"),
                Err(error) => format!("phone {name} session ended: {error:#}"),
            };
            tracing::info!(phone = %name, "{message}");
            append_portable_log(&log_path, message);
        });
        self.sessions.insert(
            fingerprint,
            RunningPhone {
                name,
                pairing,
                commands,
                exited,
                abort: task.abort_handle(),
                task: AbortOnDropTask(task),
            },
        );
    }

    fn reject(
        &self,
        mut session: NoiseSession<TcpStream>,
        addr: SocketAddr,
        name: &str,
        code: &'static str,
        message: &'static str,
    ) {
        tracing::warn!(%addr, phone = %name, code, "rejected phone");
        append_portable_log(
            &self.log_path,
            format!("rejected phone {name} ({addr}): {message}"),
        );
        tokio::spawn(async move {
            reject_pairing(&mut session, code, message).await;
        });
    }

    /// Handles one request. Pin changes are saved before they're reported.
    pub async fn handle_request(
        &mut self,
        request: PhoneRequest,
        pins: &mut PinStore,
        pins_path: &Path,
    ) {
        match request {
            PhoneRequest::Pair {
                name,
                fingerprint,
                ip,
                token,
                reply,
            } => {
                let result = self
                    .pair(&name, &fingerprint, ip, &token, pins, pins_path)
                    .await;
                if let Err(refusal) = &result {
                    append_portable_log(
                        &self.log_path,
                        format!("refused pairing phone {name} ({ip}): {}", refusal.message()),
                    );
                }
                reply.send(result).ok();
            }
            PhoneRequest::Forget { name, fingerprint } => {
                if pins.phone_status(&name, &fingerprint).is_trusted() {
                    match self.unpair(&name, pins, pins_path).await {
                        Ok(_) => append_portable_log(
                            &self.log_path,
                            format!("phone {name} asked to be forgotten; unpaired"),
                        ),
                        Err(error) => append_portable_log(
                            &self.log_path,
                            format!("failed to forget phone {name}: {error:#}"),
                        ),
                    }
                }
            }
            PhoneRequest::OpenPairing { reply, paired } => {
                let window = PairingWindow::open(Instant::now().into_std());
                let offer = PairingOffer {
                    uri: pairing_uri(
                        &lan_addresses(self.listen),
                        self.listen.port(),
                        &self.local.fingerprint,
                        window.token(),
                    ),
                    expires_in: PAIRING_WINDOW,
                };
                // A new window replaces any earlier one and its token.
                self.pairing = Some(window);
                self.paired_watcher = Some(paired);
                append_portable_log(&self.log_path, "phone pairing opened for 5 minutes");
                reply.send(offer).ok();
            }
            PhoneRequest::ClosePairing => {
                if self
                    .paired_watcher
                    .as_ref()
                    .is_some_and(oneshot::Sender::is_closed)
                {
                    self.pairing = None;
                    self.paired_watcher = None;
                    append_portable_log(&self.log_path, "phone pairing cancelled");
                }
            }
            PhoneRequest::Unpair { name, reply } => {
                let result = self
                    .unpair(&name, pins, pins_path)
                    .await
                    .map_err(|error| format!("{error:#}"));
                if let Ok(true) = result {
                    append_portable_log(&self.log_path, format!("unpaired phone {name}"));
                }
                reply.send(result).ok();
            }
            PhoneRequest::List { reply } => {
                let connected: Vec<&str> = self.connected().collect();
                let phones = pins
                    .phones
                    .keys()
                    .map(|name| (name.clone(), connected.contains(&name.as_str())))
                    .collect();
                reply.send(phones).ok();
            }
            PhoneRequest::Audio {
                fingerprint,
                direction,
            } => {
                if let Some(running) = self.sessions.get(&fingerprint) {
                    running.commands.send(PhoneCommand::Audio(direction)).ok();
                }
            }
            PhoneRequest::Grants { target, reply } => {
                let grants = resolve_phone(pins, &target).map(|(name, pinned)| PhoneGrants {
                    connected: self.connected().any(|connected| connected == name),
                    fingerprint: pinned.fingerprint.clone(),
                    grants: all_grant_names()
                        .map(|grant| {
                            let held = pinned.grant_names().contains(&grant);
                            (grant, held)
                        })
                        .collect(),
                    name,
                });
                reply.send(grants).ok();
            }
            PhoneRequest::SendFiles {
                device,
                paths,
                reply,
            } => {
                let result = self.send_files(&device, &paths, pins);
                reply.send(result).ok();
            }
            PhoneRequest::SetFilesAutoAccept { enabled } => {
                if let Some(hub) = &self.files_hub {
                    hub.set_auto_accept(enabled);
                }
            }
            PhoneRequest::Transfers { reply } => {
                let list = self
                    .files_hub
                    .as_ref()
                    .map(FilesHub::list)
                    .unwrap_or_default();
                reply.send(list).ok();
            }
            PhoneRequest::TransferAction { id, action, reply } => {
                let result = match self.files_hub.as_ref().and_then(|hub| hub.find(&id)) {
                    None => Err(format!("no single transfer matches {id}")),
                    Some(view) => match self.sessions.get(&view.phone) {
                        Some(running) if !running.task.0.is_finished() => {
                            running
                                .commands
                                .send(PhoneCommand::Files(view.id, action))
                                .ok();
                            Ok(())
                        }
                        _ if action == FilesAction::Cancel => {
                            let hub = self.files_hub.as_ref().expect("found in it");
                            if hub.cancel_queued(view.id) {
                                hub.modify(view.id, |view| view.state = "cancelled".into());
                                Ok(())
                            } else {
                                Err(format!("{} isn't connected", view.phone_name))
                            }
                        }
                        _ => Err(format!("{} isn't connected", view.phone_name)),
                    },
                };
                reply.send(result).ok();
            }
            PhoneRequest::PeerGrants { target, reply } => {
                let peer = pins
                    .peers
                    .get_key_value(&target)
                    .map(|(name, peer)| (name.as_str(), peer))
                    .or_else(|| pins.peer_by_fingerprint(&target));
                let grants = peer.map(|(name, peer)| PhoneGrants {
                    name: name.to_string(),
                    fingerprint: peer.fingerprint.clone(),
                    connected: false,
                    grants: PEER_GRANTS
                        .iter()
                        .map(|grant| (grant.to_string(), peer.allows(grant)))
                        .collect(),
                });
                reply.send(grants).ok();
            }
            PhoneRequest::SetGrant {
                target,
                expected,
                grant,
                enabled,
                reply,
            } => {
                self.set_phone_grant(
                    &target,
                    expected.as_deref(),
                    &grant,
                    enabled,
                    reply,
                    pins,
                    pins_path,
                )
                .await;
            }
            PhoneRequest::SetPeerGrant {
                target,
                expected,
                grant,
                enabled,
                reply,
            } => {
                let outcome = self
                    .set_peer_grant(
                        &target,
                        expected.as_deref(),
                        &grant,
                        enabled,
                        pins,
                        pins_path,
                    )
                    .await;
                reply.send(outcome).ok();
            }
            PhoneRequest::RevocationSettled {
                name,
                grant,
                cleanup,
                reply,
            } => {
                self.reap_stopped_sessions().await;
                let saved = self.save_grants(pins, pins_path).await;
                let outcome = match (cleanup, saved) {
                    (Err(error), _) => GrantOutcome::Error(error),
                    (Ok(()), Ok(())) => GrantOutcome::Ok { warning: None },
                    (Ok(()), Err(error)) if error.file_replaced() => GrantOutcome::Ok {
                        warning: Some(error.to_string()),
                    },
                    (Ok(()), Err(error)) => GrantOutcome::RevokedNotSaved(error.to_string()),
                };
                append_portable_log(
                    &self.log_path,
                    format!("revoked {grant} for phone {name}: {outcome:?}"),
                );
                reply.send(outcome).ok();
            }
            PhoneRequest::SendClipboard { fingerprint, reply } => {
                match self.sessions.get(&fingerprint) {
                    Some(running) => {
                        // A session that ends first drops the reply, which
                        // the asker reports.
                        running
                            .commands
                            .send(PhoneCommand::SendClipboard(reply))
                            .ok();
                    }
                    None => {
                        reply.send(Err("That phone isn't connected".into())).ok();
                    }
                }
            }
            PhoneRequest::StopView { fingerprint } => {
                if let Some(running) = self.sessions.get(&fingerprint) {
                    running.commands.send(PhoneCommand::StopView).ok();
                }
            }
            PhoneRequest::PlayerCommand {
                fingerprint,
                player_id,
                command,
            } => {
                if let Some(running) = self.sessions.get(&fingerprint) {
                    running
                        .commands
                        .send(PhoneCommand::Player(player_id, command))
                        .ok();
                }
            }
        }
    }

    /// Turns a phone's grant on or off. A grant is saved, then applied; a
    /// revocation is applied first and saved once the phone's session has
    /// stopped the feature, so a failed save can't leave it running.
    #[allow(clippy::too_many_arguments)]
    async fn set_phone_grant(
        &mut self,
        target: &str,
        expected: Option<&str>,
        grant: &str,
        enabled: bool,
        reply: oneshot::Sender<GrantOutcome>,
        pins: &mut PinStore,
        pins_path: &Path,
    ) {
        if !PHONE_GRANTS.contains(&grant) {
            let known = PHONE_GRANTS.join(", ");
            reply
                .send(GrantOutcome::Error(format!(
                    "phones can't be granted {grant}; use one of: {known}"
                )))
                .ok();
            return;
        }
        let Some((name, pinned)) = resolve_phone(pins, target) else {
            reply.send(GrantOutcome::NotFound).ok();
            return;
        };
        if expected.is_some_and(|expected| expected != pinned.fingerprint) {
            reply.send(GrantOutcome::PinChanged).ok();
            return;
        }
        if pinned.allows(grant) == enabled {
            reply.send(GrantOutcome::Ok { warning: None }).ok();
            return;
        }
        let previous = pinned.clone();
        let fingerprint = previous.fingerprint.clone();
        let phone = pins.phones.get_mut(&name).expect("resolved above");
        if enabled {
            phone.extra_features.insert(grant.to_string());
        } else {
            phone.extra_features.remove(grant);
        }
        let updated = phone.clone();
        self.grant_generation += 1;
        let generation = self.grant_generation;

        if enabled {
            let warning = match self.save_grants(pins, pins_path).await {
                Ok(()) => None,
                Err(error) if error.file_replaced() => Some(error.to_string()),
                Err(error) => {
                    pins.phones.insert(name, previous);
                    reply
                        .send(GrantOutcome::Error(format!(
                            "couldn't save the grant: {error}"
                        )))
                        .ok();
                    return;
                }
            };
            self.send_grants(&fingerprint, updated, generation, None);
            append_portable_log(&self.log_path, format!("granted {grant} to phone {name}"));
            reply.send(GrantOutcome::Ok { warning }).ok();
            return;
        }

        // Revoking: already off in the pins (and so for any new session);
        // now the running session stops it, then the change is saved.
        let (done, acknowledged) = oneshot::channel();
        let stopping = self.send_grants(&fingerprint, updated, generation, Some(done));
        let requests = self.requests_tx.clone();
        let grant = grant.to_string();
        tokio::spawn(async move {
            let cleanup = match stopping {
                Some((abort, exited)) => settle_revocation(acknowledged, abort, exited).await,
                None => Ok(()),
            };
            requests
                .send(PhoneRequest::RevocationSettled {
                    name,
                    grant,
                    cleanup,
                    reply,
                })
                .ok();
        });
    }

    /// Queues files for a phone that holds the files grant.
    fn send_files(
        &mut self,
        device: &str,
        paths: &[PathBuf],
        pins: &PinStore,
    ) -> Result<String, String> {
        let hub = self
            .files_hub
            .as_ref()
            .ok_or("file transfer is turned off in this receiver's settings")?;
        let (name, pinned) =
            resolve_phone(pins, device).ok_or(format!("no phone called {device} is paired"))?;
        if !pinned.allows(GRANT_FILES) {
            return Err(format!(
                "file transfer isn't allowed for {name}; run `edge-receiver-linux phone-grant \"{name}\" files on`"
            ));
        }
        let id = hub
            .queue_send(&pinned.fingerprint, &name, paths)
            .map_err(|error| format!("{error:#}"))?;
        if let Some(running) = self.sessions.get(&pinned.fingerprint) {
            running
                .commands
                .send(PhoneCommand::Files(id, FilesAction::Wake))
                .ok();
        }
        Ok(hex::encode(&id[..4]))
    }

    /// Tells a phone's running session about its new grants. Returns how to
    /// stop it and see it exit, if one is running.
    fn send_grants(
        &self,
        fingerprint: &str,
        phone: PinnedPhone,
        generation: u64,
        done: Option<oneshot::Sender<()>>,
    ) -> Option<(AbortHandle, watch::Receiver<()>)> {
        let running = self
            .sessions
            .get(fingerprint)
            .filter(|running| !running.task.0.is_finished())?;
        // A closed channel means the session is ending; the caller waits
        // for that instead of an acknowledgement.
        let _ = running.commands.send(PhoneCommand::Grants {
            phone,
            generation,
            done,
        });
        Some((running.abort.clone(), running.exited.clone()))
    }

    /// Forgets sessions whose task has stopped, including ones cancelled for
    /// missing a revocation deadline, which never reported leaving.
    async fn reap_stopped_sessions(&mut self) {
        let stopped: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, running)| running.task.0.is_finished())
            .map(|(fingerprint, _)| fingerprint.clone())
            .collect();
        for fingerprint in stopped {
            self.sessions.remove(&fingerprint);
            if let Some(tray) = &self.tray {
                tray.phone_disconnected(fingerprint).await;
            }
        }
    }

    /// Turns a computer's grant on or off. Nothing running uses computer
    /// grants yet, so this only changes the pin; a revocation that can't be
    /// saved still holds for this run.
    async fn set_peer_grant(
        &mut self,
        target: &str,
        expected: Option<&str>,
        grant: &str,
        enabled: bool,
        pins: &mut PinStore,
        pins_path: &Path,
    ) -> GrantOutcome {
        if !PEER_GRANTS.contains(&grant) {
            let known = PEER_GRANTS.join(", ");
            return GrantOutcome::Error(format!(
                "computers can't be granted {grant}; use one of: {known}"
            ));
        }
        let name = if pins.peers.contains_key(target) {
            target.to_string()
        } else if let Some((name, _)) = pins.peer_by_fingerprint(target) {
            name.to_string()
        } else {
            return GrantOutcome::NotFound;
        };
        let peer = pins.peers.get_mut(&name).expect("resolved above");
        if expected.is_some_and(|expected| expected != peer.fingerprint) {
            return GrantOutcome::PinChanged;
        }
        if peer.allows(grant) == enabled {
            return GrantOutcome::Ok { warning: None };
        }
        let previous = peer.clone();
        if enabled {
            peer.features.insert(grant.to_string());
        } else {
            peer.features.remove(grant);
        }
        let outcome = match self.save_grants(pins, pins_path).await {
            Ok(()) => GrantOutcome::Ok { warning: None },
            Err(error) if error.file_replaced() => GrantOutcome::Ok {
                warning: Some(error.to_string()),
            },
            Err(error) if enabled => {
                pins.peers.insert(name.clone(), previous);
                GrantOutcome::Error(format!("couldn't save the grant: {error}"))
            }
            Err(error) => GrantOutcome::RevokedNotSaved(error.to_string()),
        };
        let action = if enabled { "granted" } else { "revoked" };
        append_portable_log(
            &self.log_path,
            format!("{action} {grant} for computer {name}: {outcome:?}"),
        );
        outcome
    }

    async fn pair(
        &mut self,
        name: &str,
        fingerprint: &str,
        ip: IpAddr,
        token: &str,
        pins: &mut PinStore,
        pins_path: &Path,
    ) -> Result<PinnedPhone, PairingRefusal> {
        let window = self.pairing.as_mut().ok_or(PairingRefusal::Closed)?;
        window.check(token, ip, Instant::now().into_std())?;
        if pins.is_pc_key(fingerprint) {
            return Err(PairingRefusal::Failed);
        }
        let previous = pins.phones.clone();
        // One pin per phone key: drop any older entry under another name.
        pins.phones
            .retain(|_, pinned| pinned.fingerprint != fingerprint);
        pins.pin_phone(name, PinnedPhone::new_pairing(fingerprint));
        if let Err(error) = pins.save(pins_path).await {
            pins.phones = previous;
            append_portable_log(
                &self.log_path,
                format!("failed to save phone pairing: {error:#}"),
            );
            return Err(PairingRefusal::Failed);
        }
        // Saved: only now is the token used up.
        self.pairing = None;
        if let Some(watcher) = self.paired_watcher.take() {
            watcher.send(name.to_string()).ok();
        }
        tracing::info!(phone = %name, %fingerprint, "paired phone");
        append_portable_log(
            &self.log_path,
            format!("paired phone {name} ({fingerprint})"),
        );
        Ok(pins.phone(name).cloned().expect("just pinned"))
    }

    /// Removes the pin, saves, then closes the phone's session. Returns
    /// whether the phone was paired.
    async fn unpair(&mut self, name: &str, pins: &mut PinStore, pins_path: &Path) -> Result<bool> {
        let Some(removed) = pins.remove_phone(name) else {
            return Ok(false);
        };
        if let Err(error) = pins.save(pins_path).await {
            pins.phones.insert(name.to_string(), removed);
            return Err(error).context("failed to save pins");
        }
        // Dropping the session aborts it and closes its socket.
        self.sessions.remove(&removed.fingerprint);
        let shared_removal = match &self.notification_hub {
            Some(hub) => hub.remove_phone(&removed.fingerprint).await,
            None => Ok(()),
        };
        if let Some(tray) = &self.tray {
            tray.phone_disconnected(removed.fingerprint.clone()).await;
        }
        let cache = edge_common::default_state_dir()
            .join("phone-notifications")
            .join(format!("{}.json", removed.fingerprint.replace(':', "")));
        if let Some(desktop) = &self.desktop {
            let mirror = self
                .mirrors
                .remove(&removed.fingerprint)
                .unwrap_or_default();
            let mut mirror = mirror.lock().await;
            if let Err(error) = mirror.restore(desktop.as_ref(), &cache).await {
                tracing::warn!(%error, "couldn't restore phone notification identities for removal");
            }
            mirror.close_all(desktop.as_ref()).await;
        }
        match tokio::fs::remove_file(cache).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, "couldn't remove unpaired phone notification cache")
            }
        }
        shared_removal.context("phone unpaired, but shared notification removal failed")?;
        Ok(true)
    }

    /// Names of the phones with a live session.
    pub fn connected(&self) -> impl Iterator<Item = &str> {
        self.sessions
            .values()
            .filter(|running| !running.pairing && !running.task.0.is_finished())
            .map(|running| running.name.as_str())
    }
}

/// The phone pinned under this name, or else with this key fingerprint.
fn resolve_phone<'a>(pins: &'a PinStore, target: &str) -> Option<(String, &'a PinnedPhone)> {
    pins.phone(target)
        .map(|pinned| (target.to_string(), pinned))
        .or_else(|| {
            pins.phone_by_fingerprint(target)
                .map(|(name, pinned)| (name.to_string(), pinned))
        })
}

/// Every grant a phone can hold, by name.
fn all_grant_names() -> impl Iterator<Item = String> {
    PhoneFeature::all()
        .into_iter()
        .map(|feature| feature.name().to_string())
        .chain(PHONE_GRANTS.iter().map(|grant| grant.to_string()))
}

/// Waits for a session to finish a revocation. A session that doesn't
/// acknowledge in time is cancelled, and this waits for it to stop, so
/// nothing for the revoked feature can still be running when it returns.
async fn settle_revocation(
    acknowledged: oneshot::Receiver<()>,
    abort: AbortHandle,
    mut exited: watch::Receiver<()>,
) -> Result<(), String> {
    match time::timeout(REVOKE_ACK_TIMEOUT, acknowledged).await {
        Ok(Ok(())) => return Ok(()),
        // The session ended without acknowledging; make sure it has stopped.
        Ok(Err(_)) => abort.abort(),
        Err(_) => {
            tracing::warn!("phone session didn't stop a revoked feature in time; cancelling it");
            abort.abort();
        }
    }
    let stopped = async { while exited.changed().await.is_ok() {} };
    time::timeout(REVOKE_EXIT_TIMEOUT, stopped)
        .await
        .map_err(|_| {
            tracing::error!("cancelled phone session did not stop; this is a bug");
            "the phone's session did not stop".to_string()
        })
}

/// Unpinned phones allowed to be mid-pairing at once.
const MAX_PAIRING_SESSIONS: usize = 4;
/// An unpinned phone must present its token this quickly.
const PAIR_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

type PhoneReader = SecureFrameReader<ReadHalf<TcpStream>>;
/// The session's outgoing frames, written by their own task.
type PhoneWriter = Outbox;

/// Reads frames until the connection fails. Owned by the session, so
/// dropping the session also closes the socket.
fn spawn_phone_reader(mut reader: PhoneReader) -> (mpsc::Receiver<Result<Frame>>, AbortOnDropTask) {
    let (sender, receiver) = mpsc::channel(16);
    let task = tokio::spawn(async move {
        loop {
            let frame = reader.read().await.context("failed to read phone frame");
            let failed = frame.is_err();
            if sender.send(frame).await.is_err() || failed {
                break;
            }
        }
    });
    (receiver, AbortOnDropTask(task))
}

/// Waits for an unpinned phone's token and asks the receiver loop to pin it.
async fn pair_phone(
    frames: &mut mpsc::Receiver<Result<Frame>>,
    writer: &mut PhoneWriter,
    context: &SessionContext,
) -> Result<PinnedPhone> {
    let frame = match time::timeout(PAIR_REQUEST_TIMEOUT, frames.recv()).await {
        Ok(Some(frame)) => frame?,
        Ok(None) => anyhow::bail!("phone reader stopped"),
        Err(_) => anyhow::bail!("unpaired phone sent no pairing request"),
    };
    let PhoneFrame::PairRequest(token) = classify_phone_frame(&frame) else {
        anyhow::bail!("unpaired phone sent {frame:?} instead of a pairing request");
    };
    let (reply, outcome) = oneshot::channel();
    context
        .requests
        .send(PhoneRequest::Pair {
            name: context.name.clone(),
            fingerprint: context.fingerprint.clone(),
            ip: context.ip,
            token,
            reply,
        })
        .context("receiver loop stopped")?;
    match outcome.await.context("receiver loop stopped")? {
        Ok(phone) => {
            send(writer, &Frame::Phone(PhoneEvent::PairAccepted)).await?;
            Ok(phone)
        }
        Err(refusal) => {
            send(
                writer,
                &Frame::Error(RemoteError {
                    code: refusal.code().to_string(),
                    message: refusal.message().to_string(),
                }),
            )
            .await
            .ok();
            // Make sure the phone hears why before the connection closes.
            let _ = time::timeout(Duration::from_secs(2), writer.flush()).await;
            anyhow::bail!("pairing refused: {}", refusal.message());
        }
    }
}

async fn run_phone_session(
    session: NoiseSession<TcpStream>,
    hello: Frame,
    entry: Entry,
    context: SessionContext,
    timings: PhoneTimings,
    mut commands: mpsc::UnboundedReceiver<PhoneCommand>,
) -> Result<()> {
    #[cfg(target_os = "linux")]
    socket2::SockRef::from(session.get_ref())
        .set_tcp_user_timeout(Some(PHONE_SOCKET_TIMEOUT))
        .context("failed to set the phone socket timeout")?;

    let (reader, mut writer) = SecureFrameSession::new(session).split();
    writer.write(&hello).await.context("failed to send Hello")?;
    let (mut frames, _reader_task) = spawn_phone_reader(reader);
    // From here on, frames are queued and one task writes them in order of
    // priority, so a long write never holds up this loop.
    let (mut writer, _writer_task) = Outbox::start(writer);
    let mut written = writer.progress();
    let mut phone = match entry {
        Entry::Pinned(phone) => phone,
        Entry::Pairing => pair_phone(&mut frames, &mut writer, &context).await?,
    };
    if let Some(tray) = &context.tray {
        tray.phone_connected(
            context.fingerprint.clone(),
            context.name.clone(),
            context.accepts_audio_invite,
            phone.grant_names(),
        )
        .await;
    }
    if context.accepts_grants {
        send(
            &mut writer,
            &Frame::Phone(PhoneEvent::GrantsChanged {
                features: phone.grant_names(),
                generation: context.grant_generation,
            }),
        )
        .await?;
    }
    let focus_allowed = phone.allowed_features.contains(&PhoneFeature::WindowFocus);
    let mut focus = None;
    let mut focus_sequence = 0_u64;
    let mut remote: Option<crate::phone_remote_view::RemoteView> = None;
    let mut remote_id = 0_u64;
    let mut remote_size: Option<(u16, u16)> = None;
    let remote_clipboard = context
        .clipboard
        .as_ref()
        .filter(|_| phone.allowed_features.contains(&PhoneFeature::Clipboard))
        .map(|s| s.config.clipboard.clone());
    let clipboard_allowed = phone.allowed_features.contains(&PhoneFeature::Clipboard);
    let mut image_pace = time::interval(Duration::from_millis(2));
    image_pace.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut image_expiry = time::interval(Duration::from_secs(1));
    let audio_allowed = phone.allowed_features.contains(&PhoneFeature::Audio);
    let (audio_stopped_tx, mut audio_stopped) = mpsc::unbounded_channel::<(u64, String)>();
    let mut audio: Option<PhoneAudio> = None;
    let mut audio_generation = 0_u64;
    let notifications = context.notifications.clone().filter(|_| {
        phone
            .allowed_features
            .contains(&PhoneFeature::Notifications)
    });
    if let Some(notifications) = &notifications {
        let path = context
            .state_dir
            .join("phone-notifications")
            .join(format!("{}.json", context.fingerprint.replace(':', "")));
        if let Err(error) = notifications
            .mirror
            .lock()
            .await
            .restore(notifications.desktop.as_ref(), &path)
            .await
        {
            tracing::warn!(%error, phone = %context.name, "couldn't restore phone notification identities");
        }
    }
    let mut shared_phone = notifications
        .as_ref()
        .and_then(|n| n.hub.as_ref())
        .map(|hub| hub.phone_source(&context.fingerprint, &context.name));
    let mut clipboard = match context.clipboard {
        Some(source) if clipboard_allowed => {
            match PhoneClipboard::start(source, context.clipboard_images).await {
                Ok(clipboard) => Some(clipboard),
                Err(error) => {
                    tracing::warn!(%error, phone = %context.name, "phone clipboard sync unavailable");
                    None
                }
            }
        }
        _ => None,
    };

    // The first ping goes out soon, so the tray shows a round trip early.
    let mut ping = time::interval_at(
        Instant::now() + timings.ping_interval.min(FIRST_PING_AFTER),
        timings.ping_interval,
    );
    ping.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let mut ping_sequence = 0_u64;
    let mut ping_sent: Option<(u64, Instant)> = None;
    let mut reported_audio: Option<AudioDirection> = None;
    // What the phone asked for, kept while media isn't granted so a grant
    // can start it.
    let mut media_wanted = MediaSubscription::Off;
    let mut media: Option<PhoneMedia> = None;
    // The phone's own players, published here while media is granted.
    let mut phone_players: Option<PhonePlayers> = None;
    if let Some(publishing) = &context.media_reverse
        && phone.allows(GRANT_MEDIA)
    {
        phone_players = Some(PhonePlayers::new(&context.name, publishing.clone()));
        writer
            .control_tagged(phone_players::subscribe_frame(true), Some("media"))
            .map_err(anyhow::Error::msg)?;
    }
    let mut media_pace = time::interval(Duration::from_millis(2));
    media_pace.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    // File transfer, while negotiated and granted. An unfinished send goes
    // back to the hub when the session ends, however it ends.
    let mut files = FilesSlot(None);
    let mut files_tick = time::interval(Duration::from_secs(1));
    files_tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    if let Some(hub) = &context.files
        && phone.allows(GRANT_FILES)
    {
        match PhoneFiles::start(
            hub.clone(),
            &context.fingerprint,
            &context.name,
            context.files_duplicates,
        ) {
            Ok((started, out)) => {
                files.0 = Some(started);
                send_files(&writer, out.control)?;
            }
            Err(error) => {
                tracing::warn!(%error, phone = %context.name, "file transfer unavailable")
            }
        }
    }
    let mut reported_view: Option<bool> = None;
    let mut reported_playing: Option<edge_control::protocol::PhoneNowPlaying> = None;
    let dead = time::sleep(timings.dead_after);
    tokio::pin!(dead);

    loop {
        let audio_now = audio.as_ref().map(|running| running.direction);
        if audio_now != reported_audio {
            reported_audio = audio_now;
            if let Some(tray) = &context.tray {
                tray.phone_audio(context.fingerprint.clone(), audio_now)
                    .await;
            }
        }
        let view_now = remote.as_ref().map(|view| view.control);
        if view_now != reported_view {
            reported_view = view_now;
            if let Some(tray) = &context.tray {
                tray.phone_view(context.fingerprint.clone(), view_now).await;
            }
        }
        let playing_now = phone_players.as_ref().and_then(PhonePlayers::now_playing);
        if playing_now != reported_playing {
            reported_playing = playing_now.clone();
            if let Some(tray) = &context.tray {
                tray.phone_now_playing(context.fingerprint.clone(), playing_now)
                    .await;
            }
        }
        tokio::select! {
            _ = ping.tick() => {
                ping_sequence = ping_sequence.wrapping_add(1) & !RECEIVER_PING_BIT;
                let sequence = RECEIVER_PING_BIT | ping_sequence;
                send(&mut writer, &Frame::Heartbeat(Heartbeat { sequence })).await?;
                ping_sent = Some((sequence, Instant::now()));
            }
            Some(command) = commands.recv() => match command {
                PhoneCommand::Audio(Some(direction)) if context.accepts_audio_invite => {
                    send(&mut writer, &Frame::Phone(PhoneEvent::AudioInvite { direction })).await?;
                }
                PhoneCommand::Files(id, action) => {
                    if let Some(running) = files.0.as_mut() {
                        let out = running.act(id, action).await;
                        send_files(&writer, out.control)?;
                    }
                }
                PhoneCommand::Audio(Some(_)) => {
                    tracing::debug!(phone = %context.name, "phone can't be asked to start audio");
                }
                PhoneCommand::Audio(None) => {
                    if audio.take().is_some() {
                        send(&mut writer, &Frame::Phone(PhoneEvent::AudioStopped {
                            reason: "stopped on the computer".into(),
                        }))
                        .await?;
                    }
                }
                PhoneCommand::Grants { phone: updated, generation, done } => {
                    // Features from the closed enum are cached for the whole
                    // session; a change to those needs a fresh one.
                    let reconnect = updated.allowed_features != phone.allowed_features
                        || !context.accepts_grants;
                    let media_revoked = phone.allows(GRANT_MEDIA) && !updated.allows(GRANT_MEDIA);
                    let media_granted = !phone.allows(GRANT_MEDIA) && updated.allows(GRANT_MEDIA);
                    let files_revoked = phone.allows(GRANT_FILES) && !updated.allows(GRANT_FILES);
                    let files_granted = !phone.allows(GRANT_FILES) && updated.allows(GRANT_FILES);
                    phone = updated;
                    // Stop before acknowledging: nothing for it is sent after,
                    // queued or not.
                    if media_revoked {
                        if let Some(running) = media.take() {
                            running.stop().await;
                        }
                        if let Some(running) = phone_players.take() {
                            running.stop().await;
                        }
                        writer.purge("media").await;
                    }
                    if files_revoked {
                        if let Some(running) = files.0.take() {
                            running.revoke();
                        }
                        writer.purge("files").await;
                    }
                    if let Some(tray) = &context.tray {
                        tray.phone_grants(context.fingerprint.clone(), phone.grant_names()).await;
                    }
                    if !reconnect {
                        send(&mut writer, &Frame::Phone(PhoneEvent::GrantsChanged {
                            features: phone.grant_names(),
                            generation,
                        }))
                        .await?;
                    }
                    if let Some(done) = done {
                        done.send(()).ok();
                    }
                    if files_granted
                        && !reconnect
                        && let Some(hub) = &context.files
                    {
                        match PhoneFiles::start(hub.clone(), &context.fingerprint, &context.name, context.files_duplicates) {
                            Ok((started, out)) => {
                                files.0 = Some(started);
                                send_files(&writer, out.control)?;
                            }
                            Err(error) => tracing::warn!(%error, "file transfer unavailable"),
                        }
                    }
                    if media_granted
                        && !reconnect
                        && let Some(publishing) = &context.media_reverse
                    {
                        phone_players = Some(PhonePlayers::new(&context.name, publishing.clone()));
                        writer
                            .control_tagged(phone_players::subscribe_frame(true), Some("media"))
                            .map_err(anyhow::Error::msg)?;
                    }
                    if media_granted
                        && !reconnect
                        && media_wanted != MediaSubscription::Off
                        && let Some(hub) = &context.media
                    {
                        let (started, frames) = PhoneMedia::start(hub.clone(), media_wanted).await;
                        media = Some(started);
                        for frame in frames {
                            send_media(&writer, frame)?;
                        }
                    }
                    if reconnect {
                        tracing::info!(phone = %context.name, "grants changed; closing so the phone reconnects");
                        return Ok(());
                    }
                }
                PhoneCommand::SendClipboard(reply) => {
                    let result = match clipboard.as_mut() {
                        None => Err("Clipboard sharing is off, or this phone isn't allowed the clipboard".to_string()),
                        // Forced: the phone gets the clipboard even if it was
                        // offered before, since it may have copied since.
                        Some(sync) => match sync.state.send_local_offer(&sync.config, &mut writer).await {
                            Ok(true) => {
                                tracing::info!(phone = %context.name, "sent clipboard to phone on request");
                                Ok(format!("Sent the clipboard to {}", context.name))
                            }
                            Ok(false) => Ok("Nothing to send: the clipboard is empty, too large, or came from this phone".to_string()),
                            Err(error) => Err(format!("Couldn't send the clipboard: {error:#}")),
                        },
                    };
                    reply.send(result).ok();
                }
                PhoneCommand::Player(player_id, command) => {
                    if let Some(players) = &phone_players {
                        players.command(player_id, command);
                    }
                }
                PhoneCommand::StopView => {
                    if let Some(view) = remote.take() {
                        let view_id = view.view_id;
                        view.stop().await;
                        tracing::info!(phone = %context.name, "remote view stopped on the computer");
                        send(&mut writer, &Frame::Phone(PhoneEvent::RemoteViewStatus {
                            view_id,
                            active: false,
                            control: false,
                            error: Some("Stopped on the computer".into()),
                        }))
                        .await?;
                    }
                }
            },
            // Frames take video's bulk turns; the source waits for its slot.
            Some(event) = crate::phone_remote_view::changed(&mut remote), if writer.bulk_free(BulkClass::Video) => {
                let stopped = matches!(&event, PhoneEvent::RemoteViewStatus { active: false, .. });
                let bulk = matches!(
                    &event,
                    PhoneEvent::RemoteViewFrame(_)
                        | PhoneEvent::RemoteViewFrameChunk { .. }
                        | PhoneEvent::RemoteVideoFrame { .. }
                );
                if bulk {
                    writer
                        .bulk(BulkClass::Video, Frame::Phone(event), Some("remote"))
                        .map_err(anyhow::Error::msg)?;
                } else {
                    send(&mut writer, &Frame::Phone(event)).await?;
                }
                if stopped { remote = None; }
            }
            Some(sample) = crate::phone_window_focus::changed(&mut focus) => {
                focus_sequence += 1;
                // Only the newest focus matters if several are queued.
                writer.latest(("window-focus", 0), Frame::Phone(PhoneEvent::WindowFocusUpdate {
                    sequence: focus_sequence,
                    sampled_at_ms: sample.sampled_at_ms,
                    state: sample.state,
                }), None).map_err(anyhow::Error::msg)?;
            }
            Some((generation, reason)) = audio_stopped.recv() => {
                if audio.as_ref().is_some_and(|running| running.generation == generation) {
                    audio = None;
                    tracing::info!(phone = %context.name, %reason, "phone audio ended");
                    send(&mut writer, &Frame::Phone(PhoneEvent::AudioStopped { reason })).await?;
                }
            }
            () = &mut dead => {
                anyhow::bail!("phone silent for {:?}", timings.dead_after);
            }
            frame = phone_player_command(&mut phone_players) => {
                writer.control_tagged(frame, Some("media")).map_err(anyhow::Error::msg)?;
            }
            frames = media_next(&mut media) => {
                for frame in frames {
                    send_media(&writer, frame)?;
                }
            }
            // Artwork chunks take artwork's bulk turns, one at a time.
            _ = media_pace.tick(), if media.as_ref().is_some_and(PhoneMedia::has_art_to_send)
                && writer.bulk_free(BulkClass::Artwork) => {
                if let Some(frame) = media.as_mut().and_then(PhoneMedia::next_art_chunk) {
                    send_media(&writer, frame)?;
                }
            }
            _ = files_tick.tick(), if files.0.is_some() => {
                if let Some(running) = files.0.as_mut() {
                    let out = running.tick().await;
                    send_files(&writer, out.control)?;
                }
            }
            // File data takes the files bulk turn, when credit and pacing allow.
            () = sleep_until_or_never(files.0.as_ref().and_then(PhoneFiles::next_data_at)),
                if writer.bulk_free(BulkClass::Files) => {
                if let Some(running) = files.0.as_mut()
                    && let Some(frame) = running.next_data().await
                {
                    writer.bulk(BulkClass::Files, frame, Some("files")).map_err(anyhow::Error::msg)?;
                }
            }
            reason = writer.closed() => {
                anyhow::bail!("couldn't write to the phone: {reason}");
            }
            // A frame went out: a bulk slot may be free again.
            _ = written.changed() => {}
            // Image chunks go out between other frames.
            _ = image_pace.tick(), if clipboard.as_ref().is_some_and(|sync| sync.state.outgoing.is_some())
                && writer.bulk_free(BulkClass::Clipboard) => {
                let Some(sync) = clipboard.as_mut() else { continue };
                if let Err(error) = sync.state.send_next_image_frame(&mut writer).await {
                    tracing::warn!(%error, phone = %context.name, "couldn't send clipboard image to phone");
                    sync.state.outgoing = None;
                }
            }
            _ = image_expiry.tick(), if clipboard.is_some() => {
                let Some(sync) = clipboard.as_mut() else { continue };
                if let Some(transfer_id) = sync.state.incoming.expire_transfer_id() {
                    send(&mut writer, &Frame::Clipboard(ClipboardEvent::ImageCancel {
                        transfer_id,
                        reason: ClipboardCancelReason::TimedOut,
                    }))
                    .await?;
                }
            }
            event = clipboard_changed(&mut clipboard) => {
                let Some(sync) = clipboard.as_mut() else { continue };
                match event {
                    // Unless every copy is to go to phones, this machine's
                    // clipboard reaches the phone only when sent on purpose.
                    ClipboardWatchEvent::Changed if !sync.config.phone.send_clipboard_to_phones => {}
                    ClipboardWatchEvent::Changed => {
                        match sync.state.send_changed_offer(&sync.config, &mut writer).await {
                            Ok(true) => tracing::info!(phone = %context.name, "sent clipboard to phone"),
                            Ok(false) => {}
                            // Too large for one frame, for example; the session carries on.
                            Err(error) => tracing::warn!(%error, phone = %context.name, "couldn't send clipboard to phone"),
                        }
                    }
                    ClipboardWatchEvent::Closed => sync.changes = None,
                }
            }
            frame = frames.recv() => {
                let Some(frame) = frame else {
                    anyhow::bail!("phone reader stopped");
                };
                let frame = match frame {
                    Ok(frame) => frame,
                    // A clean close after the phone said goodbye isn't an error.
                    Err(error) if is_closed(&error) => return Ok(()),
                    Err(error) => return Err(error),
                };
                dead.as_mut().reset(Instant::now() + timings.dead_after);
                writer.record_received(&frame);
                match classify_phone_frame(&frame) {
                    PhoneFrame::Heartbeat(sequence) if sequence & RECEIVER_PING_BIT == 0 => {
                        send(&mut writer, &frame).await?;
                    }
                    PhoneFrame::Heartbeat(sequence) => {
                        if let Some((sent_sequence, sent)) = ping_sent
                            && sent_sequence == sequence
                        {
                            ping_sent = None;
                            if measured_ping_interval().is_some() {
                                tracing::info!(
                                    phone = %context.name,
                                    rtt_ms = format!("{:.1}", sent.elapsed().as_secs_f64() * 1000.0),
                                    "phone round trip"
                                );
                            }
                            if let Some(tray) = &context.tray {
                                tray.phone_round_trip(context.fingerprint.clone(), sent.elapsed())
                                    .await;
                            }
                        }
                    }
                    PhoneFrame::Error => tracing::warn!(?frame, "phone reported an error"),
                    PhoneFrame::Notification => {
                        let (Some(notifications), Frame::Notification(event)) = (&notifications, frame) else {
                            tracing::debug!(phone = %context.name, "ignored notification from a phone without notification access");
                            continue;
                        };
                        if let Some(source) = &mut shared_phone {
                            let snapshot_end = matches!(event, edge_protocol::NotificationEvent::SnapshotEnd);
                            // History failure must not tear down phone clipboard/audio.
                            let imported = match source.apply_and_deliver(event, notifications.desktop.as_ref()).await {
                                Ok(()) => true,
                                Err(error) => {
                                    tracing::warn!(%error, phone = %context.name, "phone notification history needs attention");
                                    false
                                }
                            };
                            if snapshot_end && imported {
                                // Retire legacy local copies only after successful import.
                                notifications.mirror.lock().await.close_all(notifications.desktop.as_ref()).await;
                            }
                        } else {
                            let mut mirror = notifications.mirror.lock().await;
                            if let Err(error) = mirror.apply(event, notifications.desktop.as_ref(), &context.name).await {
                                tracing::warn!(%error, phone = %context.name, "couldn't show phone notification");
                            }
                        }
                    }
                    PhoneFrame::Clipboard => {
                        let (Some(sync), Frame::Clipboard(event)) = (clipboard.as_mut(), frame) else {
                            tracing::debug!(phone = %context.name, "ignored clipboard from a phone without clipboard access");
                            continue;
                        };
                        match sync.state.handle_event(&sync.config, &mut writer, event).await {
                            Ok(true) => tracing::info!(phone = %context.name, "updated clipboard from phone"),
                            Ok(false) => {}
                            Err(error) => tracing::warn!(%error, phone = %context.name, "couldn't apply clipboard from phone"),
                        }
                    }
                    // Already pinned: the phone missed our earlier reply.
                    PhoneFrame::PairRequest(_) => {
                        send(&mut writer, &Frame::Phone(PhoneEvent::PairAccepted)).await?;
                    }
                    PhoneFrame::AudioRequest(direction, udp_port) => {
                        // One direction at a time: whatever ran stops first.
                        audio = None;
                        let Some(direction) = direction else { continue };
                        if !audio_allowed {
                            send(&mut writer, &Frame::Phone(PhoneEvent::AudioStopped {
                                reason: "audio isn't allowed for this phone".into(),
                            }))
                            .await?;
                            continue;
                        }
                        audio_generation += 1;
                        let (start, running) = phone_audio::start(
                            direction,
                            SocketAddr::new(context.ip, udp_port),
                            context.state_dir.clone(),
                            audio_generation,
                            audio_stopped_tx.clone(),
                        );
                        send(&mut writer, &start).await?;
                        tracing::info!(phone = %context.name, ?direction, "phone audio starting");
                        audio = Some(running);
                    }
                    PhoneFrame::RemoteRequest(view_id, enabled, control) => {
                        anyhow::ensure!(context.accepts_remote_view, "remote view was not negotiated");
                        if view_id <= remote_id { continue; }
                        remote_id = view_id;
                        if let Some(old) = remote.take() { old.stop().await; }
                        let mut error = None;
                        let mut owner = None;
                        if enabled {
                            if !phone.allowed_features.contains(&PhoneFeature::RemoteView) {
                                error = Some("Live view permission is not granted to this phone".to_string());
                            } else if control {
                                if !phone.allowed_features.contains(&PhoneFeature::RemoteInput) {
                                    error = Some("Touch control permission is not granted to this phone".to_string());
                                } else if context.tray.as_ref().is_none_or(|t| t.status().borrow().remote_input_busy) {
                                    error = Some("The computer is under KVM control or its control state is unavailable".into());
                                } else {
                                    match context.remote_owner.clone().try_lock_owned() {
                                        Ok(guard) => owner = Some(guard),
                                        Err(_) => error = Some("Another phone is controlling the computer".into()),
                                    }
                                }
                            }
                        }
                        let active = enabled && error.is_none();
                        send(&mut writer, &Frame::Phone(PhoneEvent::RemoteViewStatus { view_id, active, control: active && control, error })).await?;
                        if active { remote = Some(crate::phone_remote_view::RemoteView::start(view_id, control, remote_clipboard.clone(), owner, context.tray.as_ref().map(|t| t.status()), context.accepts_remote_chunks, remote_size, context.accepts_remote_video)); }
                    }
                    PhoneFrame::RemoteSize(width, height) => {
                        anyhow::ensure!(context.accepts_remote_chunks, "remote view chunks were not negotiated");
                        remote_size = Some((width, height));
                        if let Some(view) = &remote { view.resize(width, height); }
                    }
                    PhoneFrame::RemoteKeyframe(view_id) => {
                        anyhow::ensure!(context.accepts_remote_video, "remote video was not negotiated");
                        if let Some(view) = &remote && view.view_id == view_id { view.keyframe(); }
                    }
                    PhoneFrame::RemoteMode(view_id, media) => {
                        anyhow::ensure!(context.accepts_video_modes, "video modes were not negotiated");
                        if let Some(view) = &remote && view.view_id == view_id { view.set_mode(media); }
                    }
                    PhoneFrame::RemoteUdpOffer(view_id, udp_port) => {
                        anyhow::ensure!(context.accepts_video_udp, "remote video over UDP was not negotiated");
                        // Only for the current video view; a stale offer is dropped.
                        if let Some(view) = &remote && view.view_id == view_id && view.video {
                            let keys = edge_video::Keys::generate();
                            send(&mut writer, &Frame::Phone(PhoneEvent::RemoteVideoUdpStart {
                                view_id,
                                session_id: keys.session_id,
                                session_salt: keys.salt,
                                session_key: keys.key,
                            })).await?;
                            view.udp(SocketAddr::new(context.ip, udp_port), keys);
                        }
                    }
                    PhoneFrame::RemoteAck(view_id, frame_id) => {
                        anyhow::ensure!(context.accepts_remote_view, "remote view was not negotiated");
                        if let Some(view) = &remote && view.view_id == view_id { view.ack(frame_id); }
                    }
                    PhoneFrame::RemoteInput(view_id, frame_id, action) => {
                        anyhow::ensure!(context.accepts_remote_view, "remote view was not negotiated");
                        let result = if context.tray.as_ref().is_none_or(|t| t.status().borrow().remote_input_busy) {
                            Err(anyhow::anyhow!("Computer control is currently unavailable"))
                        } else {
                            remote.as_ref().filter(|v| v.view_id == view_id)
                                .ok_or_else(|| anyhow::anyhow!("Open a live view first"))
                                .and_then(|view| view.input(frame_id, action))
                        };
                        if let Err(error) = result { send(&mut writer, &Frame::Phone(PhoneEvent::RemoteViewInputResult { view_id, error: Some(error.to_string()) })).await?; }
                    }
                    PhoneFrame::WindowFocusSubscribe(enabled) => {
                        // Never send an unfamiliar variant to an old phone.
                        anyhow::ensure!(context.accepts_window_focus, "window focus was not negotiated");
                        if !enabled {
                            focus = None;
                            focus_sequence = 0;
                        } else if !focus_allowed {
                            send(&mut writer, &Frame::Phone(PhoneEvent::WindowFocusUpdate {
                                sequence: 1,
                                sampled_at_ms: 0,
                                state: WindowFocusState::Unavailable {
                                    reason: "Window focus is not allowed for this phone; pair again to grant it".into(),
                                },
                            })).await?;
                        } else if focus.is_none() {
                            focus_sequence = 0;
                            focus = Some(crate::phone_window_focus::Tracker::start());
                        }
                    }
                    PhoneFrame::AudioStopped => audio = None,
                    PhoneFrame::File(event) => {
                        let event = *event;
                        anyhow::ensure!(context.files.is_some(), "file transfer was not negotiated");
                        match files.0.as_mut() {
                            Some(running) => {
                                let out = running.handle(event).await;
                                send_files(&writer, out.control)?;
                            }
                            // Not granted: refuse offers, ignore the rest.
                            None => {
                                if let PhoneEvent::FileOfferEnd { transfer_id } = event {
                                    send(&mut writer, &Frame::Phone(PhoneEvent::FileDecision {
                                        transfer_id,
                                        outcome: FileDecisionOutcome::Rejected(FileRejection::NotPermitted),
                                    })).await?;
                                }
                            }
                        }
                    }
                    PhoneFrame::MediaSubscribe(mode) => {
                        let Some(hub) = &context.media else {
                            anyhow::bail!("media remote was not negotiated");
                        };
                        media_wanted = mode;
                        if mode == MediaSubscription::Off || !phone.allows(GRANT_MEDIA) {
                            if let Some(running) = media.take() {
                                running.stop().await;
                            }
                            continue;
                        }
                        let frames = match &mut media {
                            Some(running) => running.subscribe(mode),
                            None => {
                                let (started, frames) = PhoneMedia::start(hub.clone(), mode).await;
                                media = Some(started);
                                frames
                            }
                        };
                        for frame in frames {
                            send_media(&writer, frame)?;
                        }
                    }
                    PhoneFrame::MediaArtworkRequest(hash) => {
                        anyhow::ensure!(context.media.is_some(), "media remote was not negotiated");
                        if let Some(running) = &mut media {
                            running.resend_art(&hash);
                        }
                    }
                    PhoneFrame::MediaCommand(request_id, player_id, command) => {
                        anyhow::ensure!(context.media.is_some(), "media remote was not negotiated");
                        let refused = if !phone.allows(GRANT_MEDIA) {
                            Some(phone_media::result_frame(
                                request_id,
                                Err(edge_media::CommandError::PermissionDenied),
                            ))
                        } else if let Some(running) = &mut media {
                            running.command(request_id, player_id, command, std::time::Instant::now())
                        } else {
                            Some(phone_media::result_frame(
                                request_id,
                                Err(edge_media::CommandError::UnknownPlayer),
                            ))
                        };
                        if let Some(frame) = refused {
                            send(&mut writer, &frame).await?;
                        }
                    }
                    PhoneFrame::PhoneMedia(event) => {
                        anyhow::ensure!(
                            context.media_reverse.is_some(),
                            "phone media was not negotiated"
                        );
                        // Frames already on their way when media was revoked
                        // are dropped.
                        if let Some(players) = &mut phone_players {
                            players.apply(*event).await;
                        }
                    }
                    PhoneFrame::Unpair => {
                        context
                            .requests
                            .send(PhoneRequest::Forget {
                                name: context.name.clone(),
                                fingerprint: context.fingerprint.clone(),
                            })
                            .ok();
                        return Ok(());
                    }
                    PhoneFrame::NotAllowed(kind) => {
                        anyhow::bail!("phone sent a {kind} frame, which phones may not send");
                    }
                }
            }
        }
    }
}

/// Holds the session's file transfers; hands an unfinished send back to the
/// hub when the session ends.
struct FilesSlot(Option<PhoneFiles>);

impl Drop for FilesSlot {
    fn drop(&mut self) {
        if let Some(files) = self.0.take() {
            files.stop();
        }
    }
}

/// File control frames, tagged so a revocation drops them.
fn send_files(writer: &PhoneWriter, frames: Vec<Frame>) -> Result<()> {
    for frame in frames {
        writer
            .control_tagged(frame, Some("files"))
            .map_err(anyhow::Error::msg)
            .context("failed to write to phone")?;
    }
    Ok(())
}

async fn sleep_until_or_never(at: Option<std::time::Instant>) {
    match at {
        Some(at) => time::sleep_until(Instant::from_std(at)).await,
        None => std::future::pending().await,
    }
}

/// The next control for the phone's players; never, without them.
async fn phone_player_command(players: &mut Option<PhonePlayers>) -> Frame {
    match players {
        Some(players) => players.next_command().await,
        None => std::future::pending().await,
    }
}

async fn media_next(media: &mut Option<PhoneMedia>) -> Vec<Frame> {
    match media {
        Some(media) => media.next().await,
        None => std::future::pending().await,
    }
}

async fn send(writer: &mut PhoneWriter, frame: &Frame) -> Result<()> {
    writer
        .control(frame.clone())
        .map_err(anyhow::Error::msg)
        .context("failed to write to phone")
}

/// Media frames: state as latest-value per player, artwork in its bulk
/// turn, the rest as control; all tagged so a revocation can drop them.
fn send_media(writer: &PhoneWriter, frame: Frame) -> Result<()> {
    let queued = match &frame {
        Frame::Phone(PhoneEvent::MediaState { state, .. }) => {
            writer.latest(("media-state", state.player_id), frame, Some("media"))
        }
        Frame::Phone(PhoneEvent::MediaArtwork { .. }) => writer
            .bulk(BulkClass::Artwork, frame, Some("media"))
            .map(drop),
        _ => writer.control_tagged(frame, Some("media")),
    };
    queued
        .map_err(anyhow::Error::msg)
        .context("failed to write to phone")
}

fn is_closed(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(io_error)
        .any(|io| io.kind() == std::io::ErrorKind::UnexpectedEof)
}

/// The io error behind `cause`. The crates' io variants are transparent, so
/// it's the variant's payload rather than a separate cause in the chain.
fn io_error<'a>(cause: &'a (dyn std::error::Error + 'static)) -> Option<&'a std::io::Error> {
    use edge_crypto::CryptoError;
    use edge_protocol::ProtocolError;
    use edge_runtime::RuntimeError;
    match (
        cause.downcast_ref::<std::io::Error>(),
        cause.downcast_ref::<RuntimeError>(),
        cause.downcast_ref::<CryptoError>(),
        cause.downcast_ref::<ProtocolError>(),
    ) {
        (Some(io), ..)
        | (_, Some(RuntimeError::Crypto(CryptoError::Io(io))), ..)
        | (_, Some(RuntimeError::Protocol(ProtocolError::Io(io))), ..)
        | (_, _, Some(CryptoError::Io(io)), _)
        | (_, _, _, Some(ProtocolError::Io(io))) => Some(io),
        _ => None,
    }
}

/// Exercises the actual encrypted phone loop on the private notification test bus.
#[cfg(test)]
pub(crate) async fn assert_history_failure_keeps_phone_connected(
    hub: crate::notification_hub::NotificationHub,
    desktop: Arc<FreedesktopNotifications>,
    state_dir: PathBuf,
) {
    use edge_crypto::{IdentityKey, accept_noise_session, initiate_noise_session};
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let identity = IdentityKey::generate().unwrap();
    let phone_identity = IdentityKey::generate().unwrap();
    let (requests, _requests_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (session, _) = accept_noise_session(stream, &identity).await.unwrap();
        let fingerprint = edge_crypto::fingerprint(&[8; 32]);
        let hello = LocalHello {
            device_name: "Test gateway".into(),
            role: Role::Receiver,
            fingerprint: identity.fingerprint(),
        }
        .frame(false, true, false);
        let context = SessionContext {
            name: "Overflow phone".into(),
            fingerprint: fingerprint.clone(),
            ip: "127.0.0.1".parse().unwrap(),
            requests,
            clipboard: None,
            clipboard_images: false,
            notifications: Some(SessionNotifications {
                desktop,
                mirror: Arc::default(),
                hub: Some(hub),
            }),
            state_dir,
            accepts_audio_invite: false,
            accepts_window_focus: false,
            accepts_remote_view: false,
            accepts_remote_chunks: false,
            accepts_remote_video: false,
            accepts_video_modes: false,
            accepts_video_udp: false,
            accepts_grants: false,
            grant_generation: 0,
            media: None,
            media_reverse: None,
            files: None,
            files_duplicates: false,
            remote_owner: Arc::default(),
            tray: None,
        };
        let (_commands, commands) = mpsc::unbounded_channel();
        let _ = run_phone_session(
            session,
            hello,
            Entry::Pinned(PinnedPhone {
                fingerprint,
                allowed_features: PhoneFeature::all(),
                extra_features: std::collections::BTreeSet::new(),
            }),
            context,
            PhoneTimings::DEFAULT,
            commands,
        )
        .await;
    });
    let _task = AbortOnDropTask(task);
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut phone, _) = initiate_noise_session(stream, &phone_identity, None)
        .await
        .unwrap();
    let _hello = phone.read_packet().await.unwrap();
    phone
        .write_packet(
            &edge_protocol::encode_frame(&Frame::Notification(
                edge_protocol::NotificationEvent::Posted(edge_protocol::PhoneNotification {
                    id: 91,
                    app_name: "Chat".into(),
                    title: "Session survives full history".into(),
                    body: "test".into(),
                    icon_png: None,
                    posted_ms: 91,
                }),
            ))
            .unwrap(),
        )
        .await
        .unwrap();
    phone
        .write_packet(
            &edge_protocol::encode_frame(&Frame::Heartbeat(Heartbeat { sequence: 246 })).unwrap(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = edge_protocol::decode_frame(&phone.read_packet().await.unwrap()).unwrap();
            if frame == Frame::Heartbeat(Heartbeat { sequence: 246 }) {
                break;
            }
            if let Frame::Heartbeat(beat) = frame {
                phone
                    .write_packet(&edge_protocol::encode_frame(&Frame::Heartbeat(beat)).unwrap())
                    .await
                    .unwrap();
            }
        }
    })
    .await
    .expect("notification overflow must not disconnect the phone session");
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use edge_crypto::{IdentityKey, PhoneFeature, accept_noise_session, initiate_noise_session};
    use edge_protocol::{ControlEvent, Edge, InputEvent, RemoteError};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{read_secure_frame, write_secure_frame};

    fn pins_with_phone(name: &str, fingerprint: &str) -> PinStore {
        let mut pins = PinStore::default();
        pins.pin_phone(
            name,
            PinnedPhone::new(fingerprint, PhoneFeature::all(), BTreeSet::new()),
        );
        pins
    }

    #[test]
    fn phone_hello_is_recognised_by_its_extension() {
        let mut hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            device_name: "Pixel".to_string(),
            role: Role::Controller,
            public_key_fingerprint: "fp".to_string(),
            capabilities: Vec::new(),
            extensions: vec!["clipboard-image-v1".to_string()],
            node_capabilities: Vec::new(),
        };
        assert!(!is_phone_hello(&hello));
        hello.extensions.push(HYPR_PHONE_EXTENSION.to_string());
        assert!(is_phone_hello(&hello));
    }

    #[test]
    fn only_pinned_phones_are_admitted() {
        let mut pins = pins_with_phone("Pixel", "phone-key");
        pins.pin("Main PC", "pc-key");

        let code = |admission| match admission {
            PhoneAdmission::Reject { code, .. } => code,
            PhoneAdmission::Accept(_) => "accepted",
            PhoneAdmission::Pair => "pair",
        };
        for pairing_open in [false, true] {
            assert_eq!(
                code(admit_phone(&pins, "Pixel", "phone-key", pairing_open)),
                "accepted"
            );
            // A PC's key can't come back as a phone, whatever name it uses.
            assert_eq!(
                code(admit_phone(&pins, "Pixel", "pc-key", pairing_open)),
                "key_is_pc"
            );
            assert_eq!(
                code(admit_phone(&pins, "Main PC", "pc-key", pairing_open)),
                "key_is_pc"
            );
        }
        assert_eq!(
            code(admit_phone(&pins, "Tablet", "other-key", false)),
            "phone_not_paired"
        );
        assert_eq!(
            code(admit_phone(&pins, "Pixel", "other-key", false)),
            "phone_key_changed"
        );
        // While pairing is open, the token decides.
        assert_eq!(
            code(admit_phone(&pins, "Tablet", "other-key", true)),
            "pair"
        );
        assert_eq!(code(admit_phone(&pins, "Pixel", "other-key", true)), "pair");
    }

    #[test]
    fn phones_may_not_send_kvm_frames() {
        let not_allowed = [
            Frame::input(
                1,
                InputEvent::Key {
                    evdev_code: 30,
                    down: true,
                },
            ),
            Frame::control(
                1,
                ControlEvent::EnterRemote {
                    edge: Edge::Left,
                    normalized_position: 0.5,
                },
            ),
            Frame::ScreenInfo(edge_protocol::ScreenInfo {
                outputs: Vec::new(),
                primary_output: String::new(),
            }),
            Frame::Role(edge_protocol::RoleEvent::SetPaused { paused: true }),
            Frame::Pairing(edge_protocol::PairingEvent::Decision { accepted: true }),
        ];
        for frame in not_allowed {
            assert!(
                matches!(classify_phone_frame(&frame), PhoneFrame::NotAllowed(_)),
                "{frame:?}"
            );
        }
        assert_eq!(
            classify_phone_frame(&Frame::Heartbeat(Heartbeat { sequence: 4 })),
            PhoneFrame::Heartbeat(4)
        );
    }

    /// A connected phone session on localhost, driven from the phone's side.
    struct Harness {
        phone: NoiseSession<TcpStream>,
        requests: mpsc::UnboundedReceiver<PhoneRequest>,
        _session: tokio::task::JoinHandle<Result<()>>,
        ended: tokio::sync::oneshot::Receiver<Result<()>>,
    }

    fn pinned() -> Entry {
        Entry::Pinned(PinnedPhone {
            fingerprint: "phone".to_string(),
            allowed_features: BTreeSet::new(),
            extra_features: BTreeSet::new(),
        })
    }

    async fn start_session(timings: PhoneTimings) -> Harness {
        start_session_as(timings, pinned()).await
    }

    async fn start_session_as(timings: PhoneTimings, entry: Entry) -> Harness {
        start_session_with_focus(timings, entry, false).await
    }

    async fn start_session_with_focus(
        timings: PhoneTimings,
        entry: Entry,
        accepts_window_focus: bool,
    ) -> Harness {
        start_session_with_features(timings, entry, accepts_window_focus, false).await
    }

    async fn start_session_with_features(
        timings: PhoneTimings,
        entry: Entry,
        accepts_window_focus: bool,
        accepts_remote_view: bool,
    ) -> Harness {
        let (requests_tx, requests) = mpsc::unbounded_channel();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let receiver_identity = IdentityKey::generate().unwrap();
        let phone_identity = IdentityKey::generate().unwrap();
        let (ended_tx, ended) = tokio::sync::oneshot::channel();
        let session = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (session, _) = accept_noise_session(stream, &receiver_identity)
                .await
                .unwrap();
            let hello = LocalHello {
                device_name: "laptop".to_string(),
                role: Role::Receiver,
                fingerprint: receiver_identity.fingerprint(),
            }
            .frame(false, false, false);
            let context = SessionContext {
                name: "Pixel".to_string(),
                fingerprint: "phone".to_string(),
                ip: "127.0.0.1".parse().unwrap(),
                requests: requests_tx,
                clipboard: None,
                clipboard_images: false,
                notifications: None,
                state_dir: std::env::temp_dir(),
                accepts_audio_invite: false,
                accepts_window_focus,
                accepts_remote_view,
                accepts_remote_chunks: false,
                accepts_remote_video: false,
                accepts_video_modes: false,
                accepts_video_udp: false,
                accepts_grants: false,
                grant_generation: 0,
                media: None,
                media_reverse: None,
                files: None,
                files_duplicates: false,
                remote_owner: Arc::default(),
                tray: None,
            };
            let (_commands, commands) = mpsc::unbounded_channel();
            let result = run_phone_session(session, hello, entry, context, timings, commands).await;
            let summary = match &result {
                Ok(()) => Ok(()),
                Err(error) => Err(anyhow::anyhow!("{error:#}")),
            };
            ended_tx.send(summary).ok();
            result
        });
        let stream = TcpStream::connect(addr).await.unwrap();
        let (mut phone, _) = initiate_noise_session(stream, &phone_identity, None)
            .await
            .unwrap();
        match read_secure_frame(&mut phone).await.unwrap() {
            Frame::Hello(hello) => assert!(is_phone_hello(&hello)),
            other => panic!("expected Hello, got {other:?}"),
        }
        Harness {
            phone,
            requests,
            _session: session,
            ended,
        }
    }

    const FAST: PhoneTimings = PhoneTimings {
        ping_interval: Duration::from_millis(50),
        dead_after: Duration::from_millis(400),
    };

    async fn ended(harness: Harness) -> Result<()> {
        time::timeout(Duration::from_secs(5), harness.ended)
            .await
            .expect("session should end")
            .unwrap()
    }

    #[tokio::test]
    async fn receiver_pings_and_answers_phone_pings() {
        let mut harness = start_session(FAST).await;

        match read_secure_frame(&mut harness.phone).await.unwrap() {
            Frame::Heartbeat(Heartbeat { sequence }) => {
                assert_ne!(sequence & RECEIVER_PING_BIT, 0, "receiver ping");
            }
            other => panic!("expected a ping, got {other:?}"),
        }
        write_secure_frame(
            &mut harness.phone,
            &Frame::Heartbeat(Heartbeat { sequence: 7 }),
        )
        .await
        .unwrap();
        loop {
            match read_secure_frame(&mut harness.phone).await.unwrap() {
                Frame::Heartbeat(Heartbeat { sequence: 7 }) => break,
                Frame::Heartbeat(Heartbeat { sequence }) if sequence & RECEIVER_PING_BIT != 0 => {}
                other => panic!("expected the echo of 7, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn answering_pings_keeps_a_quiet_phone_connected() {
        let mut harness = start_session(FAST).await;
        let started = Instant::now();
        // Twice the dead time, answering only the receiver's pings.
        while started.elapsed() < FAST.dead_after * 2 {
            let frame = read_secure_frame(&mut harness.phone).await.unwrap();
            write_secure_frame(&mut harness.phone, &frame)
                .await
                .unwrap();
        }
        assert!(
            harness.ended.try_recv().is_err(),
            "session should still be live"
        );
    }

    #[tokio::test]
    async fn silent_phone_is_dropped() {
        let harness = start_session(FAST).await;
        let error = ended(harness).await.unwrap_err();
        assert!(error.to_string().contains("silent"), "{error}");
    }

    #[tokio::test]
    async fn input_frame_closes_the_session() {
        let mut harness = start_session(FAST).await;
        write_secure_frame(
            &mut harness.phone,
            &Frame::input(
                1,
                InputEvent::Key {
                    evdev_code: 30,
                    down: true,
                },
            ),
        )
        .await
        .unwrap();
        let error = ended(harness).await.unwrap_err();
        assert!(error.to_string().contains("Input"), "{error}");
    }

    #[tokio::test]
    async fn phone_errors_are_logged_not_fatal() {
        let mut harness = start_session(FAST).await;
        write_secure_frame(
            &mut harness.phone,
            &Frame::Error(RemoteError {
                code: "test".to_string(),
                message: "phone-side problem".to_string(),
            }),
        )
        .await
        .unwrap();
        write_secure_frame(
            &mut harness.phone,
            &Frame::Heartbeat(Heartbeat { sequence: 1 }),
        )
        .await
        .unwrap();
        loop {
            if let Frame::Heartbeat(Heartbeat { sequence: 1 }) =
                read_secure_frame(&mut harness.phone).await.unwrap()
            {
                break;
            }
        }
    }

    #[tokio::test]
    async fn phone_closing_its_connection_ends_the_session_cleanly() {
        let harness = start_session(FAST).await;
        let Harness { phone, ended, .. } = harness;
        drop(phone);
        let result = time::timeout(Duration::from_secs(5), ended)
            .await
            .expect("session should end")
            .unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    async fn next_frame(phone: &mut NoiseSession<TcpStream>) -> Frame {
        loop {
            match time::timeout(Duration::from_secs(5), read_secure_frame(phone))
                .await
                .expect("frame should arrive")
                .unwrap()
            {
                // Skip the receiver's pings.
                Frame::Heartbeat(Heartbeat { sequence }) if sequence & RECEIVER_PING_BIT != 0 => {}
                frame => return frame,
            }
        }
    }

    async fn send_pair_request(phone: &mut NoiseSession<TcpStream>, token: &str) {
        write_secure_frame(
            phone,
            &Frame::Phone(PhoneEvent::PairRequest {
                token: token.to_string(),
            }),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pairing_session_pins_then_carries_on_as_a_normal_session() {
        let mut harness = start_session_as(FAST, Entry::Pairing).await;
        send_pair_request(&mut harness.phone, "token").await;

        let Some(PhoneRequest::Pair {
            name, token, reply, ..
        }) = harness.requests.recv().await
        else {
            panic!("expected a pair request");
        };
        assert_eq!((name.as_str(), token.as_str()), ("Pixel", "token"));
        reply
            .send(Ok(PinnedPhone {
                fingerprint: "phone".to_string(),
                allowed_features: PhoneFeature::all(),
                extra_features: BTreeSet::new(),
            }))
            .ok();
        assert_eq!(
            next_frame(&mut harness.phone).await,
            Frame::Phone(PhoneEvent::PairAccepted)
        );

        write_secure_frame(
            &mut harness.phone,
            &Frame::Heartbeat(Heartbeat { sequence: 3 }),
        )
        .await
        .unwrap();
        assert_eq!(
            next_frame(&mut harness.phone).await,
            Frame::Heartbeat(Heartbeat { sequence: 3 })
        );
    }

    #[tokio::test]
    async fn refused_pairing_reports_why_and_closes() {
        let mut harness = start_session_as(FAST, Entry::Pairing).await;
        send_pair_request(&mut harness.phone, "wrong").await;
        let Some(PhoneRequest::Pair { reply, .. }) = harness.requests.recv().await else {
            panic!("expected a pair request");
        };
        reply.send(Err(PairingRefusal::WrongToken)).ok();

        match next_frame(&mut harness.phone).await {
            Frame::Error(RemoteError { code, .. }) => assert_eq!(code, "pairing_wrong_token"),
            other => panic!("expected an error, got {other:?}"),
        }
        assert!(ended(harness).await.is_err());
    }

    #[tokio::test]
    async fn unpaired_phone_must_start_with_a_pair_request() {
        let mut harness = start_session_as(FAST, Entry::Pairing).await;
        write_secure_frame(
            &mut harness.phone,
            &Frame::Heartbeat(Heartbeat { sequence: 1 }),
        )
        .await
        .unwrap();
        let error = ended(harness).await.unwrap_err();
        assert!(
            error.to_string().contains("instead of a pairing request"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn pinned_phone_repeating_its_request_is_accepted_again() {
        let mut harness = start_session(FAST).await;
        send_pair_request(&mut harness.phone, "stale-token").await;
        assert_eq!(
            next_frame(&mut harness.phone).await,
            Frame::Phone(PhoneEvent::PairAccepted)
        );
        assert!(harness.requests.try_recv().is_err(), "no pin change needed");
    }

    #[tokio::test]
    async fn unpair_from_the_phone_asks_to_forget_it() {
        let mut harness = start_session(FAST).await;
        write_secure_frame(&mut harness.phone, &Frame::Phone(PhoneEvent::Unpair))
            .await
            .unwrap();
        match harness.requests.recv().await {
            Some(PhoneRequest::Forget { name, fingerprint }) => {
                assert_eq!((name.as_str(), fingerprint.as_str()), ("Pixel", "phone"));
            }
            _ => panic!("expected a forget request"),
        }
        assert!(ended(harness).await.is_ok());
    }

    fn sessions() -> PhoneSessions {
        PhoneSessions::new(
            LocalHello {
                device_name: "laptop".to_string(),
                role: Role::Receiver,
                fingerprint: "receiver-fp".to_string(),
            },
            "192.168.0.11:42420".parse().unwrap(),
            std::env::temp_dir().join("edge-kvm-phone-test.log"),
            None,
        )
    }

    async fn open_pairing(
        phones: &mut PhoneSessions,
        pins: &mut PinStore,
        path: &Path,
    ) -> (String, oneshot::Receiver<String>) {
        let (reply, offer) = oneshot::channel();
        let (paired_tx, paired) = oneshot::channel();
        phones
            .handle_request(
                PhoneRequest::OpenPairing {
                    reply,
                    paired: paired_tx,
                },
                pins,
                path,
            )
            .await;
        let uri = offer.await.unwrap().uri;
        let token = uri
            .split('&')
            .find_map(|part| part.strip_prefix("token="))
            .unwrap()
            .to_string();
        assert!(
            uri.contains("fp=receiver-fp") && uri.contains("port=42420"),
            "{uri}"
        );
        (token, paired)
    }

    async fn request_pair(
        phones: &mut PhoneSessions,
        pins: &mut PinStore,
        path: &Path,
        name: &str,
        fingerprint: &str,
        token: &str,
    ) -> Result<PinnedPhone, PairingRefusal> {
        let (reply, outcome) = oneshot::channel();
        phones
            .handle_request(
                PhoneRequest::Pair {
                    name: name.to_string(),
                    fingerprint: fingerprint.to_string(),
                    ip: "192.168.0.21".parse().unwrap(),
                    token: token.to_string(),
                    reply,
                },
                pins,
                path,
            )
            .await;
        outcome.await.unwrap()
    }

    #[tokio::test]
    async fn the_token_pins_exactly_one_phone_and_is_then_used_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let mut pins = PinStore::default();
        pins.pin("Main PC", "pc-key");
        let mut phones = sessions();
        let (token, paired) = open_pairing(&mut phones, &mut pins, &path).await;

        assert_eq!(
            request_pair(&mut phones, &mut pins, &path, "Pixel", "key-a", "wrong").await,
            Err(PairingRefusal::WrongToken)
        );
        assert!(
            request_pair(&mut phones, &mut pins, &path, "Pixel", "key-a", &token)
                .await
                .is_ok()
        );
        assert_eq!(paired.await.unwrap(), "Pixel");
        // A second phone racing with the same token loses.
        assert_eq!(
            request_pair(&mut phones, &mut pins, &path, "Tablet", "key-b", &token).await,
            Err(PairingRefusal::Closed)
        );

        let saved = PinStore::load_or_default(&path).await.unwrap();
        assert!(saved.phone_status("Pixel", "key-a").is_trusted());
        assert!(saved.phone("Tablet").is_none());
        assert!(saved.status("Main PC", "pc-key").is_trusted());
    }

    #[tokio::test]
    async fn a_pc_key_cannot_pair_as_a_phone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let mut pins = PinStore::default();
        pins.pin("Main PC", "pc-key");
        let mut phones = sessions();
        let (token, _paired) = open_pairing(&mut phones, &mut pins, &path).await;

        assert_eq!(
            request_pair(&mut phones, &mut pins, &path, "Pixel", "pc-key", &token).await,
            Err(PairingRefusal::Failed)
        );
        assert!(pins.phones.is_empty());
    }

    #[tokio::test]
    async fn a_failed_save_keeps_the_token_usable() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the pin file should be makes the save fail.
        let blocked = dir.path().join("pins.toml");
        std::fs::create_dir(&blocked).unwrap();
        let mut pins = PinStore::default();
        let mut phones = sessions();
        let (token, _paired) = open_pairing(&mut phones, &mut pins, &blocked).await;

        assert_eq!(
            request_pair(&mut phones, &mut pins, &blocked, "Pixel", "key-a", &token).await,
            Err(PairingRefusal::Failed)
        );
        assert!(pins.phones.is_empty(), "the in-memory pin is rolled back");

        let path = dir.path().join("pins-ok.toml");
        assert!(
            request_pair(&mut phones, &mut pins, &path, "Pixel", "key-a", &token)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn re_pairing_a_phone_replaces_its_old_key_and_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let mut pins = pins_with_phone("Old name", "key-a");
        pins.pin_phone(
            "Pixel",
            PinnedPhone::new("old-key", PhoneFeature::all(), BTreeSet::new()),
        );
        let mut phones = sessions();
        let (token, _paired) = open_pairing(&mut phones, &mut pins, &path).await;

        assert!(
            request_pair(&mut phones, &mut pins, &path, "Pixel", "key-a", &token)
                .await
                .is_ok()
        );
        assert!(pins.phone_status("Pixel", "key-a").is_trusted());
        assert!(pins.phone("Old name").is_none(), "one pin per phone key");
    }

    #[tokio::test]
    async fn unpair_removes_and_saves_the_pin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let mut pins = pins_with_phone("Pixel", "key-a");
        let mut phones = sessions();

        for expected in [Ok(true), Ok(false)] {
            let (reply, result) = oneshot::channel();
            phones
                .handle_request(
                    PhoneRequest::Unpair {
                        name: "Pixel".to_string(),
                        reply,
                    },
                    &mut pins,
                    &path,
                )
                .await;
            assert_eq!(result.await.unwrap(), expected);
        }
        assert!(
            PinStore::load_or_default(&path)
                .await
                .unwrap()
                .phones
                .is_empty()
        );
    }

    #[tokio::test]
    async fn audio_is_refused_when_the_pin_does_not_allow_it() {
        // The test harness pins the phone with no features.
        let mut harness = start_session(FAST).await;
        write_secure_frame(
            &mut harness.phone,
            &Frame::Phone(PhoneEvent::AudioRequest {
                direction: Some(AudioDirection::ToPhone),
                udp_port: 9,
            }),
        )
        .await
        .unwrap();
        match next_frame(&mut harness.phone).await {
            Frame::Phone(PhoneEvent::AudioStopped { reason }) => {
                assert!(reason.contains("isn't allowed"), "{reason}");
            }
            other => panic!("expected AudioStopped, got {other:?}"),
        }
    }
    #[tokio::test]
    async fn window_focus_requires_negotiation_and_permission() {
        let request = Frame::Phone(PhoneEvent::WindowFocusSubscribe { enabled: true });
        let mut old = start_session(FAST).await;
        write_secure_frame(&mut old.phone, &request).await.unwrap();
        assert!(
            ended(old)
                .await
                .unwrap_err()
                .to_string()
                .contains("not negotiated")
        );

        let mut denied = start_session_with_focus(FAST, pinned(), true).await;
        write_secure_frame(&mut denied.phone, &request)
            .await
            .unwrap();
        match next_frame(&mut denied.phone).await {
            Frame::Phone(PhoneEvent::WindowFocusUpdate {
                state: WindowFocusState::Unavailable { reason },
                ..
            }) => {
                assert!(reason.contains("not allowed"));
            }
            other => panic!("expected permission refusal, got {other:?}"),
        }
        // Metadata permission never admits input or receiver-only focus updates.
        assert!(matches!(
            classify_phone_frame(&Frame::Phone(PhoneEvent::WindowFocusUpdate {
                sequence: 1,
                sampled_at_ms: 0,
                state: WindowFocusState::NoWindow,
            })),
            PhoneFrame::NotAllowed(_)
        ));
    }

    #[tokio::test]
    async fn window_focus_subscription_sends_snapshot_and_stops() {
        let mut harness = start_session_with_focus(
            PhoneTimings::DEFAULT,
            Entry::Pinned(PinnedPhone {
                fingerprint: "phone".into(),
                allowed_features: BTreeSet::from([PhoneFeature::WindowFocus]),
                extra_features: BTreeSet::new(),
            }),
            true,
        )
        .await;
        // Advertising support alone must not start a feed.
        assert!(
            time::timeout(
                Duration::from_millis(100),
                read_secure_frame(&mut harness.phone)
            )
            .await
            .is_err()
        );
        write_secure_frame(
            &mut harness.phone,
            &Frame::Phone(PhoneEvent::WindowFocusSubscribe { enabled: true }),
        )
        .await
        .unwrap();
        assert!(matches!(
            next_frame(&mut harness.phone).await,
            Frame::Phone(PhoneEvent::WindowFocusUpdate { sequence: 1, .. })
        ));
        write_secure_frame(
            &mut harness.phone,
            &Frame::Phone(PhoneEvent::WindowFocusSubscribe { enabled: false }),
        )
        .await
        .unwrap();
        // Barrier: processing this echo also means the unsubscribe was processed.
        write_secure_frame(
            &mut harness.phone,
            &Frame::Heartbeat(Heartbeat { sequence: 17 }),
        )
        .await
        .unwrap();
        while next_frame(&mut harness.phone).await != Frame::Heartbeat(Heartbeat { sequence: 17 }) {
        }
        assert!(
            time::timeout(
                Duration::from_millis(300),
                read_secure_frame(&mut harness.phone)
            )
            .await
            .is_err()
        );
    }
    #[tokio::test]
    async fn remote_view_requires_negotiation_and_separate_permissions() {
        let request = Frame::Phone(PhoneEvent::RemoteViewRequest {
            view_id: 1,
            enabled: true,
            control: false,
        });
        let mut old = start_session(FAST).await;
        write_secure_frame(&mut old.phone, &request).await.unwrap();
        assert!(
            ended(old)
                .await
                .unwrap_err()
                .to_string()
                .contains("not negotiated")
        );
        let mut denied = start_session_with_features(FAST, pinned(), false, true).await;
        write_secure_frame(&mut denied.phone, &request)
            .await
            .unwrap();
        assert!(matches!(
            next_frame(&mut denied.phone).await,
            Frame::Phone(PhoneEvent::RemoteViewStatus {
                active: false,
                error: Some(_),
                ..
            })
        ));
        let mut view_only = start_session_with_features(
            FAST,
            Entry::Pinned(PinnedPhone {
                fingerprint: "phone".into(),
                allowed_features: BTreeSet::from([PhoneFeature::RemoteView]),
                extra_features: BTreeSet::new(),
            }),
            false,
            true,
        )
        .await;
        write_secure_frame(
            &mut view_only.phone,
            &Frame::Phone(PhoneEvent::RemoteViewRequest {
                view_id: 1,
                enabled: true,
                control: true,
            }),
        )
        .await
        .unwrap();
        match next_frame(&mut view_only.phone).await {
            Frame::Phone(PhoneEvent::RemoteViewStatus {
                active: false,
                error: Some(reason),
                ..
            }) => assert!(reason.contains("Touch control permission")),
            other => panic!("expected input permission refusal, got {other:?}"),
        }
        assert!(matches!(
            classify_phone_frame(&Frame::Phone(PhoneEvent::RemoteViewStatus {
                view_id: 1,
                active: true,
                control: true,
                error: None
            })),
            PhoneFrame::NotAllowed(_)
        ));
    }

    #[tokio::test]
    async fn replaced_and_disconnected_views_do_not_resume_on_reconnect() {
        let entry = || {
            Entry::Pinned(PinnedPhone {
                fingerprint: "phone".into(),
                allowed_features: BTreeSet::from([PhoneFeature::RemoteView]),
                extra_features: BTreeSet::new(),
            })
        };
        let mut session = start_session_with_features(FAST, entry(), false, true).await;
        for view_id in 1..=2 {
            write_secure_frame(
                &mut session.phone,
                &Frame::Phone(PhoneEvent::RemoteViewRequest {
                    view_id,
                    enabled: true,
                    control: false,
                }),
            )
            .await
            .unwrap();
            assert!(matches!(
                next_frame(&mut session.phone).await,
                Frame::Phone(PhoneEvent::RemoteViewStatus {
                    view_id: received,
                    active: true,
                    control: false,
                    error: None,
                }) if received == view_id
            ));
        }
        write_secure_frame(
            &mut session.phone,
            &Frame::Phone(PhoneEvent::RemoteViewRequest {
                view_id: 3,
                enabled: false,
                control: false,
            }),
        )
        .await
        .unwrap();
        assert!(matches!(
            next_frame(&mut session.phone).await,
            Frame::Phone(PhoneEvent::RemoteViewStatus {
                view_id: 3,
                active: false,
                control: false,
                error: None,
            })
        ));
        drop(session.phone);
        time::timeout(Duration::from_secs(5), session.ended)
            .await
            .expect("session should end")
            .unwrap()
            .unwrap();

        let mut reopened = start_session_with_features(FAST, entry(), false, true).await;
        write_secure_frame(
            &mut reopened.phone,
            &Frame::Heartbeat(Heartbeat { sequence: 77 }),
        )
        .await
        .unwrap();
        loop {
            match next_frame(&mut reopened.phone).await {
                Frame::Heartbeat(Heartbeat { sequence: 77 }) => break,
                Frame::Phone(PhoneEvent::RemoteViewStatus { .. }) => {
                    panic!("a view resumed after reconnect")
                }
                _ => {}
            }
        }
        assert!(
            time::timeout(Duration::from_millis(150), async {
                loop {
                    if let Frame::Phone(PhoneEvent::RemoteViewStatus { .. }) =
                        read_secure_frame(&mut reopened.phone).await.unwrap()
                    {
                        panic!("a view resumed after reconnect");
                    }
                }
            })
            .await
            .is_err()
        );
    }

    // ---- Live grants ----

    /// A pinned phone with a running session that speaks `phone-grants-v1`.
    struct GrantHarness {
        phones: PhoneSessions,
        pins: PinStore,
        path: PathBuf,
        phone: NoiseSession<TcpStream>,
        _dir: tempfile::TempDir,
    }

    async fn start_grant_session(extra: &[&str], accepts_grants: bool) -> GrantHarness {
        start_media_session(extra, accepts_grants, None).await
    }

    async fn start_media_session(
        extra: &[&str],
        accepts_grants: bool,
        media: Option<MediaHub>,
    ) -> GrantHarness {
        start_hub_session(extra, accepts_grants, media, None).await
    }

    async fn start_hub_session(
        extra: &[&str],
        accepts_grants: bool,
        media: Option<MediaHub>,
        files_hub: Option<FilesHub>,
    ) -> GrantHarness {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pins.toml");
        let phone_identity = IdentityKey::generate().unwrap();
        let fingerprint = phone_identity.fingerprint();
        let mut pins = PinStore::default();
        pins.pin_phone(
            "Pixel",
            PinnedPhone::new(
                fingerprint.clone(),
                PhoneFeature::legacy(),
                extra.iter().map(|grant| grant.to_string()).collect(),
            ),
        );
        pins.save(&path).await.unwrap();
        let mut phones = sessions();
        let media_negotiated = media.is_some();
        let reverse_negotiated = media.as_ref().is_some_and(|hub| hub.publishing().is_some());
        if let Some(hub) = media {
            phones.set_media_hub(hub);
        }
        let files_negotiated = files_hub.is_some();
        if let Some(hub) = files_hub {
            phones.set_files_hub(hub);
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let receiver_identity = IdentityKey::generate().unwrap();
        let accept = tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            let (session, _) = accept_noise_session(stream, &receiver_identity)
                .await
                .unwrap();
            (session, peer)
        });
        let stream = TcpStream::connect(addr).await.unwrap();
        let (mut phone, _) = initiate_noise_session(stream, &phone_identity, None)
            .await
            .unwrap();
        let (session, peer) = accept.await.unwrap();
        let mut extensions = vec![HYPR_PHONE_EXTENSION.to_string()];
        if accepts_grants {
            extensions.push(PHONE_GRANTS_EXTENSION.to_string());
        }
        if media_negotiated {
            extensions.push(MEDIA_REMOTE_EXTENSION.to_string());
        }
        if reverse_negotiated {
            extensions.push(MEDIA_REMOTE_REVERSE_EXTENSION.to_string());
        }
        if files_negotiated {
            extensions.push(FILE_TRANSFER_EXTENSION.to_string());
        }
        phones.start(
            session,
            peer,
            "Pixel".into(),
            fingerprint,
            &extensions,
            &pins,
        );
        assert!(matches!(
            read_secure_frame(&mut phone).await.unwrap(),
            Frame::Hello(_)
        ));
        GrantHarness {
            phones,
            pins,
            path,
            phone,
            _dir: dir,
        }
    }

    /// The next frame that isn't a receiver ping.
    async fn next_event(phone: &mut NoiseSession<TcpStream>) -> Frame {
        loop {
            let frame = time::timeout(Duration::from_secs(5), read_secure_frame(phone))
                .await
                .expect("a frame from the receiver")
                .unwrap();
            if !matches!(frame, Frame::Heartbeat(_)) {
                return frame;
            }
        }
    }

    fn granted(frame: Frame) -> (Vec<String>, u64) {
        match frame {
            Frame::Phone(PhoneEvent::GrantsChanged {
                features,
                generation,
            }) => (features, generation),
            other => panic!("expected GrantsChanged, got {other:?}"),
        }
    }

    impl GrantHarness {
        /// Sends a grant change and runs the receiver loop until it's answered.
        async fn set(
            &mut self,
            grant: &str,
            enabled: bool,
            expected: Option<&str>,
        ) -> GrantOutcome {
            let (reply, mut outcome) = oneshot::channel();
            self.phones
                .handle_request(
                    PhoneRequest::SetGrant {
                        target: "Pixel".into(),
                        expected: expected.map(str::to_string),
                        grant: grant.into(),
                        enabled,
                        reply,
                    },
                    &mut self.pins,
                    &self.path,
                )
                .await;
            loop {
                if let Ok(outcome) = outcome.try_recv() {
                    return outcome;
                }
                let request = time::timeout(Duration::from_secs(15), self.phones.next_request())
                    .await
                    .expect("the revocation settles");
                self.phones
                    .handle_request(request, &mut self.pins, &self.path)
                    .await;
            }
        }

        async fn saved(&self) -> PinnedPhone {
            PinStore::load_or_default(&self.path)
                .await
                .unwrap()
                .phone("Pixel")
                .cloned()
                .unwrap()
        }
    }

    #[tokio::test]
    async fn a_legacy_pin_is_granted_media_while_connected() {
        let mut harness = start_grant_session(&[], true).await;
        let (features, generation) = granted(next_event(&mut harness.phone).await);
        assert!(!features.contains(&"media".to_string()));
        assert_eq!(generation, 0);

        let outcome = harness.set("media", true, None).await;
        assert_eq!(outcome, GrantOutcome::Ok { warning: None });
        let (features, generation) = granted(next_event(&mut harness.phone).await);
        assert!(features.contains(&"media".to_string()));
        assert_eq!(generation, 1);
        assert!(harness.saved().await.allows("media"));
    }

    #[tokio::test]
    async fn off_then_on_still_runs_the_revocation_first() {
        let mut harness = start_grant_session(&["media"], true).await;
        granted(next_event(&mut harness.phone).await);

        // Queue both before the session handles either.
        let (off_reply, off) = oneshot::channel();
        harness
            .phones
            .handle_request(
                PhoneRequest::SetGrant {
                    target: "Pixel".into(),
                    expected: None,
                    grant: "media".into(),
                    enabled: false,
                    reply: off_reply,
                },
                &mut harness.pins,
                &harness.path,
            )
            .await;
        assert_eq!(
            harness.set("media", true, None).await,
            GrantOutcome::Ok { warning: None }
        );
        let (first, first_generation) = granted(next_event(&mut harness.phone).await);
        let (second, second_generation) = granted(next_event(&mut harness.phone).await);
        assert!(!first.contains(&"media".to_string()), "revoked first");
        assert!(second.contains(&"media".to_string()));
        assert!(first_generation < second_generation);

        let request = harness.phones.next_request().await;
        harness
            .phones
            .handle_request(request, &mut harness.pins, &harness.path)
            .await;
        assert_eq!(off.await.unwrap(), GrantOutcome::Ok { warning: None });
        assert!(
            harness.saved().await.allows("media"),
            "the later grant wins"
        );
    }

    #[tokio::test]
    async fn an_old_phone_is_closed_on_a_grant_change() {
        let mut harness = start_grant_session(&["media"], false).await;
        assert_eq!(
            harness.set("media", false, None).await,
            GrantOutcome::Ok { warning: None }
        );
        let closed = time::timeout(Duration::from_secs(5), async {
            loop {
                match read_secure_frame(&mut harness.phone).await {
                    Ok(Frame::Heartbeat(_)) => {}
                    Ok(other) => panic!("an old phone got {other:?}"),
                    Err(_) => break,
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "the session closes so the phone reconnects");
        assert!(!harness.saved().await.allows("media"));
    }

    #[tokio::test]
    async fn a_replaced_pin_is_not_edited() {
        let mut harness = start_grant_session(&[], true).await;
        assert_eq!(
            harness.set("media", true, Some("someone-else")).await,
            GrantOutcome::PinChanged
        );
        assert!(!harness.pins.phone("Pixel").unwrap().allows("media"));
        assert_eq!(
            harness.set("teleport", true, None).await,
            GrantOutcome::Error(
                "phones can't be granted teleport; use one of: media, files".into()
            )
        );
    }

    #[tokio::test]
    async fn save_failures_fail_closed() {
        let mut harness = start_grant_session(&["files"], true).await;
        granted(next_event(&mut harness.phone).await);
        harness.phones.save_fault = Some(edge_crypto::SaveFault::BeforeRename);

        // A grant that can't be saved changes nothing.
        let outcome = harness.set("media", true, None).await;
        assert!(matches!(outcome, GrantOutcome::Error(_)), "{outcome:?}");
        assert!(!harness.pins.phone("Pixel").unwrap().allows("media"));

        // A revocation that can't be saved still holds for this run.
        let outcome = harness.set("files", false, None).await;
        assert!(
            matches!(outcome, GrantOutcome::RevokedNotSaved(_)),
            "{outcome:?}"
        );
        let (features, _) = granted(next_event(&mut harness.phone).await);
        assert!(!features.contains(&"files".to_string()));
        assert!(!harness.pins.phone("Pixel").unwrap().allows("files"));
        assert!(
            harness.saved().await.allows("files"),
            "the old file is untouched"
        );
    }

    #[tokio::test]
    async fn a_save_that_replaced_the_file_is_applied_with_a_warning() {
        let mut harness = start_grant_session(&["files"], true).await;
        granted(next_event(&mut harness.phone).await);
        harness.phones.save_fault = Some(edge_crypto::SaveFault::DirectorySync);

        let granted_outcome = harness.set("media", true, None).await;
        assert!(matches!(
            granted_outcome,
            GrantOutcome::Ok { warning: Some(_) }
        ));
        let revoked_outcome = harness.set("files", false, None).await;
        assert!(matches!(
            revoked_outcome,
            GrantOutcome::Ok { warning: Some(_) }
        ));

        // Live state, the reports and a reload after a restart all agree.
        let live = harness.pins.phone("Pixel").unwrap().clone();
        assert!(live.allows("media") && !live.allows("files"));
        assert_eq!(harness.saved().await, live);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_that_never_acknowledges_is_stopped_before_the_revocation_returns() {
        let (exited_tx, exited) = watch::channel(());
        let stuck = tokio::spawn(async move {
            let _exited = exited_tx;
            std::future::pending::<()>().await;
        });
        let (_done, acknowledged) = oneshot::channel::<()>();
        let result = settle_revocation(acknowledged, stuck.abort_handle(), exited).await;
        assert_eq!(result, Ok(()));
        assert!(stuck.is_finished(), "the session task has stopped");
    }

    #[tokio::test]
    async fn revocations_never_race_admission() {
        // Admission and grant changes both run on the receiver loop, so a
        // session admitted after a revocation starts without the grant.
        for _ in 0..20 {
            let mut harness = start_grant_session(&["media"], true).await;
            granted(next_event(&mut harness.phone).await);
            harness.set("media", false, None).await;
            assert!(!harness.pins.phone("Pixel").unwrap().allows("media"));
            match admit_phone(
                &harness.pins,
                "Pixel",
                &harness.pins.phone("Pixel").unwrap().fingerprint,
                false,
            ) {
                PhoneAdmission::Accept(phone) => assert!(!phone.allows("media")),
                other => panic!("{other:?}"),
            }
        }
    }

    // ---- Media remote ----

    use crate::media_test_support::{FakePlayer, FakeState, PrivateBus};

    async fn media_hub(bus: &PrivateBus) -> MediaHub {
        let watcher =
            crate::media_mpris::spawn_on(bus.connect().await, crate::media_mpris::Mode::Background)
                .await
                .unwrap();
        MediaHub::with_watcher(Some(watcher))
    }

    async fn send_event(phone: &mut NoiseSession<TcpStream>, event: PhoneEvent) {
        write_secure_frame(phone, &Frame::Phone(event))
            .await
            .unwrap();
    }

    /// The next frame matching `wanted`, skipping pings and other frames.
    async fn wait_event(
        phone: &mut NoiseSession<TcpStream>,
        what: &str,
        wanted: impl Fn(&PhoneEvent) -> bool,
    ) -> PhoneEvent {
        let found = time::timeout(Duration::from_secs(5), async {
            loop {
                if let Frame::Phone(event) = next_event(phone).await
                    && wanted(&event)
                {
                    return event;
                }
            }
        })
        .await;
        found.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    fn is_media(event: &PhoneEvent) -> bool {
        matches!(
            event,
            PhoneEvent::MediaSnapshot { .. }
                | PhoneEvent::MediaState { .. }
                | PhoneEvent::MediaArtwork { .. }
                | PhoneEvent::MediaCommandResult { .. }
        )
    }

    macro_rules! private_bus {
        () => {
            match PrivateBus::start() {
                Some(bus) => bus,
                None => {
                    eprintln!("skipped: dbus-daemon isn't available");
                    return;
                }
            }
        };
    }

    #[tokio::test]
    async fn a_media_subscription_shows_players_and_commands_control_them() {
        let bus = private_bus!();
        let player = FakePlayer::start(&bus, "fake", FakeState::default()).await;
        let hub = media_hub(&bus).await;
        let mut harness = start_media_session(&["media"], true, Some(hub)).await;
        let phone = &mut harness.phone;
        send_event(
            phone,
            PhoneEvent::MediaSubscribe {
                mode: MediaSubscription::Background,
            },
        )
        .await;
        let PhoneEvent::MediaSnapshot {
            players, suggested, ..
        } = wait_event(
            phone,
            "a snapshot",
            |e| matches!(e, PhoneEvent::MediaSnapshot { players, .. } if !players.is_empty()),
        )
        .await
        else {
            unreachable!()
        };
        assert_eq!(players.len(), 1);
        assert_eq!(players[0].app_name, "Fake");
        let id = players[0].player_id;
        assert_eq!(suggested, Some(id));
        let PhoneEvent::MediaState { state, .. } = wait_event(phone, "its state", |e| {
            matches!(e, PhoneEvent::MediaState { .. })
        })
        .await
        else {
            unreachable!()
        };
        assert_eq!(state.title, "Track 1");
        assert_eq!(state.status, edge_protocol::MediaPlaybackStatus::Playing);
        let token = state.track_token;

        send_event(
            phone,
            PhoneEvent::MediaCommand {
                request_id: 1,
                player_id: id,
                command: MediaCommandKind::Pause,
            },
        )
        .await;
        wait_event(phone, "the pause result", |e| {
            matches!(
                e,
                PhoneEvent::MediaCommandResult {
                    request_id: 1,
                    error: None
                }
            )
        })
        .await;
        wait_event(phone, "the paused state", |e| {
            matches!(e, PhoneEvent::MediaState { state, .. }
                if state.status == edge_protocol::MediaPlaybackStatus::Paused)
        })
        .await;
        assert!(player.calls().contains(&"Pause".to_string()));

        player
            .set(|state| {
                state.track = 2;
                state.title = "Track 2".into();
            })
            .await;
        wait_event(
            phone,
            "the new track",
            |e| matches!(e, PhoneEvent::MediaState { state, .. } if state.title == "Track 2"),
        )
        .await;
        send_event(
            phone,
            PhoneEvent::MediaCommand {
                request_id: 2,
                player_id: id,
                command: MediaCommandKind::SeekTo {
                    track_token: token,
                    position_us: 5_000_000,
                },
            },
        )
        .await;
        wait_event(phone, "TrackChanged", |e| {
            matches!(
                e,
                PhoneEvent::MediaCommandResult {
                    request_id: 2,
                    error: Some(edge_protocol::MediaCommandError::TrackChanged),
                }
            )
        })
        .await;
        send_event(
            phone,
            PhoneEvent::MediaCommand {
                request_id: 3,
                player_id: id + 50,
                command: MediaCommandKind::Play,
            },
        )
        .await;
        wait_event(phone, "UnknownPlayer", |e| {
            matches!(
                e,
                PhoneEvent::MediaCommandResult {
                    request_id: 3,
                    error: Some(edge_protocol::MediaCommandError::UnknownPlayer),
                }
            )
        })
        .await;
    }

    fn noisy_png(path: &Path) {
        let mut seed = 12345_u32;
        let image = image::RgbImage::from_fn(700, 700, |_, _| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let [a, b, c, _] = seed.to_le_bytes();
            image::Rgb([a, b, c])
        });
        image
            .save_with_format(path, image::ImageFormat::Png)
            .unwrap();
    }

    /// The phone's own players (`media-remote-reverse-v1`).
    fn phone_player_state(
        status: edge_protocol::MediaPlaybackStatus,
    ) -> edge_protocol::MediaPlayerState {
        edge_protocol::MediaPlayerState {
            player_id: 1,
            track_token: 1,
            status,
            title: "Episode 12".into(),
            artists: vec!["A Podcast".into()],
            album: String::new(),
            length_us: Some(3_600_000_000),
            position_us: 60_000_000,
            rate_permille: 1000,
            art_hash: None,
            shuffle: None,
            loop_mode: None,
            volume_permille: None,
            capabilities: edge_protocol::MediaCapabilities {
                play: true,
                pause: true,
                seek: true,
                ..Default::default()
            },
        }
    }

    async fn published_phone_players(bus: &PrivateBus, count: usize) -> Vec<String> {
        let connection = bus.connect().await;
        let dbus = zbus::fdo::DBusProxy::new(&connection).await.unwrap();
        let found = time::timeout(Duration::from_secs(5), async {
            loop {
                let names: Vec<String> = dbus
                    .list_names()
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|name| name.to_string())
                    .filter(|name| name.starts_with("org.mpris.MediaPlayer2.hyprkvm.phone_"))
                    .collect();
                if names.len() == count {
                    return names;
                }
                time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        found.unwrap_or_else(|_| panic!("expected {count} published phone players"))
    }

    #[tokio::test]
    async fn the_phones_own_players_are_published_while_media_is_granted() {
        use crate::phone_players::{PublishBus, Publishing};
        let bus = private_bus!();
        let art = tempfile::tempdir().unwrap();
        let hub = MediaHub::with_publishing(
            None,
            Publishing {
                bus: PublishBus::Address(bus.address().to_string()),
                art_root: art.path().to_path_buf(),
            },
        );
        let mut harness = start_media_session(&["media"], true, Some(hub)).await;
        let subscribed = |e: &PhoneEvent| matches!(e, PhoneEvent::MediaSubscribe { .. });
        assert_eq!(
            wait_event(&mut harness.phone, "a subscription", subscribed).await,
            PhoneEvent::MediaSubscribe {
                mode: MediaSubscription::Background
            }
        );
        send_event(
            &mut harness.phone,
            PhoneEvent::MediaSnapshot {
                epoch: 1,
                players: vec![edge_protocol::MediaPlayer {
                    player_id: 1,
                    app_name: "Podcasts".into(),
                }],
                suggested: Some(1),
            },
        )
        .await;
        send_event(
            &mut harness.phone,
            PhoneEvent::MediaState {
                epoch: 1,
                state: phone_player_state(edge_protocol::MediaPlaybackStatus::Playing),
            },
        )
        .await;
        let names = published_phone_players(&bus, 1).await;

        // A media key on the computer pauses the phone.
        let client = bus.connect().await;
        let player = zbus::Proxy::new(
            &client,
            names[0].clone(),
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
        )
        .await
        .unwrap();
        let status = time::timeout(Duration::from_secs(5), async {
            loop {
                let status: String = player.get_property("PlaybackStatus").await.unwrap();
                if status == "Playing" {
                    return status;
                }
                time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(status.is_ok(), "the state reaches the bus");
        let _: () = player.call("PlayPause", &()).await.unwrap();
        let command = wait_event(&mut harness.phone, "a command", |e| {
            matches!(e, PhoneEvent::MediaCommand { .. })
        })
        .await;
        assert!(matches!(
            command,
            PhoneEvent::MediaCommand {
                player_id: 1,
                command: MediaCommandKind::Pause,
                ..
            }
        ));

        // Revoked: unpublished. A state already on its way is dropped quietly.
        assert_eq!(
            harness.set("media", false, None).await,
            GrantOutcome::Ok { warning: None }
        );
        published_phone_players(&bus, 0).await;
        send_event(
            &mut harness.phone,
            PhoneEvent::MediaState {
                epoch: 1,
                state: phone_player_state(edge_protocol::MediaPlaybackStatus::Paused),
            },
        )
        .await;

        // Granted again (so the session survived): a fresh subscription.
        assert_eq!(
            harness.set("media", true, None).await,
            GrantOutcome::Ok { warning: None }
        );
        assert_eq!(
            wait_event(&mut harness.phone, "a new subscription", subscribed).await,
            PhoneEvent::MediaSubscribe {
                mode: MediaSubscription::Background
            }
        );
    }

    #[tokio::test]
    async fn media_follows_the_grant_and_stops_completely_on_revocation() {
        let bus = private_bus!();
        let dir = tempfile::tempdir().unwrap();
        let art = dir.path().join("cover");
        noisy_png(&art);
        let _player = FakePlayer::start(
            &bus,
            "fake",
            FakeState {
                art_url: Some(format!("file://{}", art.display())),
                ..FakeState::default()
            },
        )
        .await;
        let hub = media_hub(&bus).await;
        let mut harness = start_media_session(&[], true, Some(hub)).await;
        granted(next_event(&mut harness.phone).await);

        // Not granted: the subscription waits, and commands are refused.
        send_event(
            &mut harness.phone,
            PhoneEvent::MediaSubscribe {
                mode: MediaSubscription::Background,
            },
        )
        .await;
        send_event(
            &mut harness.phone,
            PhoneEvent::MediaCommand {
                request_id: 9,
                player_id: 1,
                command: MediaCommandKind::Play,
            },
        )
        .await;
        let refused = wait_event(&mut harness.phone, "a result", is_media).await;
        assert_eq!(
            refused,
            PhoneEvent::MediaCommandResult {
                request_id: 9,
                error: Some(edge_protocol::MediaCommandError::PermissionDenied),
            }
        );

        // Granting starts the waiting subscription, artwork included.
        assert_eq!(
            harness.set("media", true, None).await,
            GrantOutcome::Ok { warning: None }
        );
        let (features, _) = granted(next_event(&mut harness.phone).await);
        assert!(features.contains(&"media".to_string()));
        wait_event(&mut harness.phone, "a snapshot", |e| {
            matches!(e, PhoneEvent::MediaSnapshot { .. })
        })
        .await;
        let PhoneEvent::MediaState { state, .. } = wait_event(
            &mut harness.phone,
            "a state with artwork",
            |e| matches!(e, PhoneEvent::MediaState { state, .. } if state.art_hash.is_some()),
        )
        .await
        else {
            unreachable!()
        };
        let hash = state.art_hash.unwrap();
        let PhoneEvent::MediaArtwork { total_bytes, .. } = wait_event(
            &mut harness.phone,
            "the first chunk",
            |e| matches!(e, PhoneEvent::MediaArtwork { hash: h, offset: 0, .. } if *h == hash),
        )
        .await
        else {
            unreachable!()
        };
        assert!(total_bytes as usize <= edge_protocol::MEDIA_ARTWORK_MAX_BYTES);

        // Revoke, possibly mid-artwork. Everything after the phone hears of
        // the revocation was sent after cleanup: none of it may be media.
        assert_eq!(
            harness.set("media", false, None).await,
            GrantOutcome::Ok { warning: None }
        );
        loop {
            match next_event(&mut harness.phone).await {
                Frame::Phone(PhoneEvent::GrantsChanged { features, .. }) => {
                    assert!(!features.contains(&"media".to_string()));
                    break;
                }
                Frame::Phone(event) if is_media(&event) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        let quiet = time::timeout(Duration::from_millis(500), async {
            loop {
                if let Frame::Phone(event) = next_event(&mut harness.phone).await {
                    return event;
                }
            }
        })
        .await;
        assert!(quiet.is_err(), "sent after revocation: {quiet:?}");
    }

    // ---- File transfer ----

    fn files_hub(dir: &Path) -> FilesHub {
        FilesHub::new(crate::files_hub::FilesSettings {
            download_dir: dir.join("Downloads/hyprKvm"),
            records_dir: dir.join("state/files"),
            limits: edge_files::manifest::Limits::default(),
            mode: edge_protocol::FilesMode::AutoAccept,
            label: "Downloads/hyprKvm on laptop".into(),
        })
    }

    /// A source in memory, for the phone's side.
    struct Bytes(Vec<u8>);

    impl edge_files::sender::Source for Bytes {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
            let start = (offset as usize).min(self.0.len());
            let n = (self.0.len() - start).min(buf.len());
            buf[..n].copy_from_slice(&self.0[start..start + n]);
            Ok(n)
        }

        fn unchanged(&mut self) -> std::io::Result<bool> {
            Ok(true)
        }
    }

    fn file_frame(event: &PhoneEvent) -> bool {
        matches!(
            event,
            PhoneEvent::FileDecision { .. }
                | PhoneEvent::FileReplayPage { .. }
                | PhoneEvent::FileReplayEnd { .. }
                | PhoneEvent::FileCredit { .. }
                | PhoneEvent::FileResult { .. }
                | PhoneEvent::FileCancel { .. }
                | PhoneEvent::FileProbeAck { .. }
        )
    }

    /// Plays the phone's side of a send until it finishes or fails.
    async fn phone_sends(
        phone: &mut NoiseSession<TcpStream>,
        sender: &mut edge_files::sender::Sender,
    ) -> Vec<edge_files::sender::Update> {
        let now = || crate::files_hub::unix_ms();
        let mut updates = Vec::new();
        for frame in sender.offer(now()) {
            write_secure_frame(phone, &frame).await.unwrap();
        }
        let deadline = time::Instant::now() + Duration::from_secs(20);
        while !sender.is_finished() {
            assert!(
                time::Instant::now() < deadline,
                "the send never finished: {updates:?}"
            );
            let read = time::timeout(Duration::from_millis(20), read_secure_frame(phone)).await;
            if let Ok(frame) = read {
                match frame.unwrap() {
                    Frame::Phone(event) if file_frame(&event) => {
                        for out in sender.handle(event, now()) {
                            match out {
                                edge_files::sender::Out::Send(frame) => {
                                    write_secure_frame(phone, &frame).await.unwrap()
                                }
                                edge_files::sender::Out::Update(update) => updates.push(update),
                            }
                        }
                    }
                    Frame::Heartbeat(beat) if beat.sequence & RECEIVER_PING_BIT != 0 => {
                        write_secure_frame(phone, &Frame::Heartbeat(beat))
                            .await
                            .unwrap();
                    }
                    _ => {}
                }
            }
            let mut outs = sender.tick(now());
            outs.extend(std::iter::from_fn(|| sender.next_chunk(now())));
            for out in outs {
                match out {
                    edge_files::sender::Out::Send(frame) => {
                        write_secure_frame(phone, &frame).await.unwrap()
                    }
                    edge_files::sender::Out::Update(update) => updates.push(update),
                }
            }
        }
        updates
    }

    #[tokio::test]
    async fn a_phone_sends_files_into_the_download_folder() {
        let dir = tempfile::tempdir().unwrap();
        let hub = files_hub(dir.path());
        let mut harness = start_hub_session(&["files"], true, None, Some(hub.clone())).await;
        let info = wait_event(&mut harness.phone, "FilesInfo", |e| {
            matches!(e, PhoneEvent::FilesInfo { .. })
        })
        .await;
        assert!(
            matches!(info, PhoneEvent::FilesInfo { destination_label, .. } if destination_label.contains("hyprKvm"))
        );

        let photo: Vec<u8> = (0..300_000_u32).map(|n| (n % 251) as u8).collect();
        let files = vec![edge_files::sender::OutgoingFile {
            entry: edge_protocol::ManifestEntry {
                index: 0,
                name: "IMG_0001.jpg".into(),
                size: photo.len() as u64,
                mime: "image/jpeg".into(),
                modified_ms: 1,
            },
            source: Box::new(Bytes(photo.clone())),
        }];
        let mut sender =
            edge_files::sender::Sender::new([5; 16], files, crate::files_hub::unix_ms());
        let updates = phone_sends(&mut harness.phone, &mut sender).await;
        assert!(
            updates
                .iter()
                .any(|u| matches!(u, edge_files::sender::Update::Finished { .. })),
            "{updates:?}"
        );
        let saved = std::fs::read(dir.path().join("Downloads/hyprKvm/IMG_0001.jpg")).unwrap();
        assert_eq!(saved, photo);
        let listed = hub.list();
        assert!(
            listed[0].incoming && listed[0].state.starts_with("saved to"),
            "{listed:?}"
        );
    }

    #[tokio::test]
    async fn without_the_grant_offers_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut harness = start_hub_session(&[], true, None, Some(files_hub(dir.path()))).await;
        granted(next_event(&mut harness.phone).await);
        let files = vec![edge_files::sender::OutgoingFile {
            entry: edge_protocol::ManifestEntry {
                index: 0,
                name: "a".into(),
                size: 1,
                mime: "x".into(),
                modified_ms: 0,
            },
            source: Box::new(Bytes(vec![1])),
        }];
        let mut sender = edge_files::sender::Sender::new([6; 16], files, 0);
        for frame in sender.offer(0) {
            write_secure_frame(&mut harness.phone, &frame)
                .await
                .unwrap();
        }
        let refused = wait_event(&mut harness.phone, "a decision", |e| {
            matches!(e, PhoneEvent::FileDecision { .. })
        })
        .await;
        assert_eq!(
            refused,
            PhoneEvent::FileDecision {
                transfer_id: [6; 16],
                outcome: FileDecisionOutcome::Rejected(FileRejection::NotPermitted),
            }
        );
    }

    #[tokio::test]
    async fn the_computer_sends_files_to_the_phone_and_revocation_stops_them() {
        let dir = tempfile::tempdir().unwrap();
        let hub = files_hub(dir.path());
        let mut harness = start_hub_session(&["files"], true, None, Some(hub.clone())).await;
        let source = dir.path().join("report.pdf");
        let body: Vec<u8> = (0..500_000_u32).map(|n| (n % 241) as u8).collect();
        std::fs::write(&source, &body).unwrap();

        // `send-files` through the receiver loop.
        let (reply, queued) = oneshot::channel();
        harness
            .phones
            .handle_request(
                PhoneRequest::SendFiles {
                    device: "Pixel".into(),
                    paths: vec![source.clone()],
                    reply,
                },
                &mut harness.pins,
                &harness.path,
            )
            .await;
        let id = queued.await.unwrap().unwrap();
        assert_eq!(id.len(), 8);

        // The phone receives with the shared engine, in memory.
        let mut phone_receiver = edge_files::receiver::Receiver::new(
            edge_files::storage::MemStorage::new(),
            "computer",
            edge_files::receiver::Config {
                limits: edge_files::manifest::Limits::default(),
                mode: edge_protocol::FilesMode::AutoAccept,
            },
            0,
        )
        .unwrap();
        let deadline = time::Instant::now() + Duration::from_secs(20);
        let mut finished = false;
        while !finished {
            assert!(time::Instant::now() < deadline, "never finished");
            let frame = next_event(&mut harness.phone).await;
            let Frame::Phone(event) = frame else { continue };
            if !matches!(
                event,
                PhoneEvent::FileOfferStart { .. }
                    | PhoneEvent::FileOfferPage { .. }
                    | PhoneEvent::FileOfferEnd { .. }
                    | PhoneEvent::FileChunk { .. }
                    | PhoneEvent::FileDone { .. }
                    | PhoneEvent::FileProbe { .. }
            ) {
                continue;
            }
            for out in phone_receiver.handle(event, crate::files_hub::unix_ms()) {
                match out {
                    edge_files::receiver::Out::Send(frame) => {
                        write_secure_frame(&mut harness.phone, &frame)
                            .await
                            .unwrap();
                    }
                    edge_files::receiver::Out::Update(edge_files::receiver::Update::Finished {
                        ..
                    }) => {
                        finished = true;
                    }
                    edge_files::receiver::Out::Update(_) => {}
                }
            }
        }
        assert_eq!(
            phone_receiver.storage().published_files()["report.pdf"],
            body
        );

        // Revoke while a second send is underway: nothing more after.
        let (reply, queued) = oneshot::channel();
        harness
            .phones
            .handle_request(
                PhoneRequest::SendFiles {
                    device: "Pixel".into(),
                    paths: vec![source],
                    reply,
                },
                &mut harness.pins,
                &harness.path,
            )
            .await;
        queued.await.unwrap().unwrap();
        wait_event(&mut harness.phone, "the second offer", |e| {
            matches!(e, PhoneEvent::FileOfferEnd { .. })
        })
        .await;
        assert_eq!(
            harness.set("files", false, None).await,
            GrantOutcome::Ok { warning: None }
        );
        loop {
            if let Frame::Phone(PhoneEvent::GrantsChanged { features, .. }) =
                next_event(&mut harness.phone).await
            {
                assert!(!features.contains(&"files".to_string()));
                break;
            }
        }
        let quiet = time::timeout(Duration::from_millis(500), async {
            loop {
                if let Frame::Phone(event) = next_event(&mut harness.phone).await
                    && format!("{event:?}").starts_with("File")
                {
                    return event;
                }
            }
        })
        .await;
        assert!(quiet.is_err(), "file frame after revocation: {quiet:?}");
    }
}
