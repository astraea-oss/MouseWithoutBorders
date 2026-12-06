use edge_common::Role;

pub mod outbox;
pub mod scheduler;

pub use scheduler::{ImageTransferSchedule, MAX_HIGH_PRIORITY_FRAMES_BEFORE_IMAGE_CHUNK};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: u16 = 2;
pub const INITIAL_ROLE_EPOCH: u64 = 1;
pub const DEFAULT_PORT: u16 = 42_420;
pub const MAX_FRAME_BYTES: u32 = 4 * 1024 * 1024;
pub const CLIPBOARD_IMAGE_EXTENSION: &str = "clipboard-image-v1";
pub const INPUT_TOGGLE_EXTENSION: &str = "input-toggle-v1";
pub const PAIRING_CONFIRMATION_EXTENSION: &str = "pairing-confirmation-v1";
pub const AUDIO_ROUTE_EXTENSION: &str = "audio-route-v1";
/// Peers advertising this extension accept large clipboard text as a chunked
/// `TextStart`/`TextChunk`/`TextEnd` transfer instead of a single `TextOffer`.
pub const CLIPBOARD_TEXT_CHUNKS_EXTENSION: &str = "clipboard-text-chunks-v1";
/// Largest serialized frame that fits in one encrypted transport message.
/// Noise caps a transport message at 65,535 bytes, including its 16-byte tag.
pub const MAX_SECURE_FRAME_BYTES: usize = 65_535 - 16;
/// Sent only by HyprMobile phones. A peer advertising it is handled as a
/// phone: restricted frames, phone liveness, and phone pins.
pub const HYPR_PHONE_EXTENSION: &str = "hypr-phone-v1";
/// A phone that mirrors its notifications; the receiver echoes it back when it
/// shows them.
pub const NOTIFICATIONS_EXTENSION: &str = "notifications-v1";
/// Shared desktop notification state; independent of KVM input roles.
pub const NOTIFICATION_SYNC_EXTENSION: &str = "notification-sync-v3";
/// A phone that accepts [`PhoneEvent::AudioInvite`], so the computer can ask
/// it to start a stream.
pub const PHONE_AUDIO_INVITE_EXTENSION: &str = "phone-audio-invite-v1";
/// Opt-in focused-window metadata. Does not grant capture or input access.
pub const PHONE_WINDOW_FOCUS_EXTENSION: &str = "phone-window-focus-v1";
/// Bounded, acknowledged JPEG remote view with frame-scoped actions.
pub const PHONE_WINDOW_VIEW_EXTENSION: &str = "phone-window-view-v1";
/// The receiver accepts the `Super*` [`RemoteKey`]s and delivers them as real
/// key presses, so the compositor's own Super+arrow binds run. Phones only
/// send them when this is advertised; older receivers reject unknown keys.
pub const PHONE_WINDOW_NAVIGATION_EXTENSION: &str = "phone-window-navigation-v1";
pub const REMOTE_VIEW_MAX_JPEG: usize = 48 * 1024;
pub const REMOTE_VIEW_MAX_EDGE: u16 = 960;
/// Both peers: frames may exceed one encrypted message, arriving as
/// [`PhoneEvent::RemoteViewFrameChunk`]s, and the phone reports its frame size
/// with [`PhoneEvent::RemoteViewSize`] so capture can match it.
pub const PHONE_WINDOW_VIEW_CHUNKS_EXTENSION: &str = "phone-window-view-chunks-v1";
/// Chunk payload: leaves room for the event and the Noise tag in 64 KiB.
pub const REMOTE_VIEW_CHUNK_BYTES: usize = 56 * 1024;
/// Per-frame budgets once chunks are negotiated.
pub const REMOTE_VIEW_MAX_CHUNKED_JPEG: usize = 512 * 1024;
pub const REMOTE_VIEW_MAX_CHUNKED_EDGE: u16 = 4096;
/// Both peers, together with [`PHONE_WINDOW_VIEW_CHUNKS_EXTENSION`]: the view is
/// an HEVC stream ([`PhoneEvent::RemoteVideoFrame`]) instead of JPEG frames.
/// Experimental; see the phone's docs/video-pipeline.md.
pub const PHONE_WINDOW_VIDEO_EXTENSION: &str = "phone-window-video-v1";
/// The receiver takes [`RemoteAction::Scroll`] and the `Drag*` actions. Phones
/// send them only when this is advertised; older receivers reject them.
pub const PHONE_WINDOW_GESTURES_EXTENSION: &str = "phone-window-gestures-v1";
/// The receiver takes [`RemoteAction::Type`]. Phones send it only when this is
/// advertised; older receivers reject it.
pub const PHONE_WINDOW_TYPING_EXTENSION: &str = "phone-window-typing-v1";
/// Both peers, with [`PHONE_WINDOW_VIDEO_EXTENSION`]: the phone can switch a
/// video view between Text and Media mode ([`PhoneEvent::RemoteVideoMode`]).
pub const PHONE_WINDOW_VIDEO_MODES_EXTENSION: &str = "phone-window-video-modes-v1";
/// Both peers, with [`PHONE_WINDOW_VIDEO_EXTENSION`]: a video view's frames
/// may travel over their own encrypted UDP stream (`edge-video`), offered
/// with [`PhoneEvent::RemoteVideoUdpOffer`], so they never queue ahead of
/// control traffic on this connection. Until the stream works, and whenever
/// it stops working, frames keep coming over this connection.
pub const PHONE_WINDOW_VIDEO_UDP_EXTENSION: &str = "phone-window-video-udp-v1";
/// Both peers: the receiver reports the phone's grants with
/// [`PhoneEvent::GrantsChanged`] at admission and after every change, instead
/// of closing the session so the phone reconnects.
pub const PHONE_GRANTS_EXTENSION: &str = "phone-grants-v1";
/// Both peers: the phone sees and controls the computer's media players
/// (`Media*` [`PhoneEvent`]s). Needs the phone's `media` grant.
pub const MEDIA_REMOTE_EXTENSION: &str = "media-remote-v1";
/// Both peers: the computer sees and controls the phone's media players. The
/// same `Media*` messages flow the other way: the receiver sends
/// `MediaSubscribe`, `MediaCommand` and `MediaArtworkRequest`; the phone
/// sends `MediaSnapshot`, `MediaState`, `MediaArtwork` and
/// `MediaCommandResult`. The direction says which feature a message belongs
/// to. Needs the phone's `media` grant, and the phone's own opt-in.
pub const MEDIA_REMOTE_REVERSE_EXTENSION: &str = "media-remote-reverse-v1";
/// Both peers: files move over this session (`File*` [`PhoneEvent`]s).
/// Needs the phone's `files` grant.
pub const FILE_TRANSFER_EXTENSION: &str = "file-transfer-v1";
/// The sender understands [`FileOutcome::Duplicate`]: a file the receiver
/// already had, byte for byte, so it kept that copy instead of a new one.
/// Without it the receiver still skips the copy but reports `Committed`.
pub const FILE_DUPLICATES_EXTENSION: &str = "file-transfer-duplicates-v1";
/// File chunk payload.
pub const FILE_CHUNK_BYTES: usize = 56 * 1024;
/// Offer and replay pages are filled up to about this encoded size.
pub const FILE_PAGE_BYTES: usize = 48 * 1024;
/// Longest file name, in UTF-8 bytes, and MIME type.
pub const FILE_NAME_MAX_BYTES: usize = 255;
pub const FILE_MIME_MAX_BYTES: usize = 127;
/// Artwork chunk payload, like remote view chunks.
pub const MEDIA_ARTWORK_CHUNK_BYTES: usize = 56 * 1024;
/// Largest artwork thumbnail.
pub const MEDIA_ARTWORK_MAX_BYTES: usize = 96 * 1024;
/// One encoded video frame, after reassembly (a keyframe of a large window).
pub const REMOTE_VIDEO_MAX_FRAME: usize = 2 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("frame too large: {0} bytes")]
    FrameTooLarge(u32),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("encode error: {0}")]
    Encode(#[from] rmp_serde::encode::Error),
    #[error("decode error: {0}")]
    Decode(#[from] rmp_serde::decode::Error),
}

pub type Result<T> = std::result::Result<T, ProtocolError>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Frame {
    Hello(Hello),
    ScreenInfo(ScreenInfo),
    Input(InputFrame),
    Clipboard(ClipboardEvent),
    Control(ControlFrame),
    Heartbeat(Heartbeat),
    Error(RemoteError),
    Audio(AudioControl),
    Pairing(PairingEvent),
    Role(RoleEvent),
    /// Only exchanged with peers that advertised `hypr-phone-v1`.
    Phone(PhoneEvent),
    /// Phone → receiver, only with `notifications-v1`.
    Notification(NotificationEvent),
    /// Only exchanged by explicitly enrolled PCs advertising notification-sync-v3.
    NotificationSync(NotificationSync),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NotificationKey {
    pub origin: String,
    pub instance: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedNotification {
    pub app_name: String,
    pub title: String,
    pub body: String,
    /// Theme icon name only, never a remote filesystem path.
    pub icon: String,
    /// Bounded phone icon bytes; receivers create their own local cache path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_png: Option<Vec<u8>>,
    pub posted_ms: u64,
    pub urgency: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationOperation {
    pub sequence: u64,
    pub key: NotificationKey,
    /// None is a terminal removal. A removed instance cannot be posted again.
    pub content: Option<SharedNotification>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationRecord {
    pub key: NotificationKey,
    pub source_sequence: u64,
    pub content: Option<SharedNotification>,
}

/// Exact, content-free removal metadata. Numeric source IDs merge into ranges;
/// other lifetime identifiers retain only their key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotificationRemoval {
    Range {
        origin: String,
        prefix: String,
        first: u64,
        last: u64,
    },
    Key(NotificationKey),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotificationSync {
    Submit(NotificationOperation),
    Ack { sequence: u64 },
    SnapshotStart { epoch: String },
    Record(NotificationRecord),
    SnapshotEnd,
    Settings { coordinator: String },
    Removed(NotificationRemoval),
}

impl Frame {
    pub fn input(role_epoch: u64, event: InputEvent) -> Self {
        Self::Input(InputFrame { role_epoch, event })
    }

    pub fn control(role_epoch: u64, event: ControlEvent) -> Self {
        Self::Control(ControlFrame { role_epoch, event })
    }

    pub fn input_event(&self) -> Option<&InputEvent> {
        match self {
            Self::Input(input) => Some(&input.event),
            _ => None,
        }
    }

    pub fn control_event(&self) -> Option<&ControlEvent> {
        match self {
            Self::Control(control) => Some(&control.event),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairingEvent {
    Status { trusted: bool, armed: bool },
    Decision { accepted: bool },
}

/// Phone-only messages. Phones pair with a one-time token from the
/// receiver's QR code instead of the two-sided PC confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PhoneEvent {
    /// Phone → receiver, as the first frame after the receiver's `Hello`.
    /// The phone's name comes from its `Hello`.
    PairRequest {
        token: String,
    },
    /// Receiver → phone: the phone is pinned. Also sent when an already
    /// pinned phone repeats its request, so a lost reply is recovered by
    /// asking again.
    PairAccepted,
    /// Phone → receiver: forget this phone. The receiver removes the pin and
    /// closes the session.
    Unpair,
    /// Phone → receiver: stream audio this way (stopping the other direction),
    /// or stop with `None`. `udp_port` is the phone's audio socket; the
    /// receiver sends to it first so the path works through its firewall.
    AudioRequest {
        direction: Option<AudioDirection>,
        udp_port: u16,
    },
    /// Receiver → phone: keys for the requested stream. Encrypted UDP packets
    /// use the same format as PC audio (`edge-audio`): 5 ms of 48 kHz stereo
    /// 16-bit PCM each.
    AudioStart {
        direction: AudioDirection,
        session_id: [u8; 16],
        session_salt: [u8; 4],
        session_key: [u8; 32],
        jitter_target_ms: u16,
    },
    /// Either way: the stream ended, and why.
    AudioStopped {
        reason: String,
    },
    /// Receiver → phone: please start a stream this way by sending an
    /// `AudioRequest`, which keeps the phone's firewall path working. Only
    /// sent to phones advertising [`PHONE_AUDIO_INVITE_EXTENSION`].
    AudioInvite {
        direction: AudioDirection,
    },
    /// Phone → receiver. Only with phone-window-focus-v1; off by default.
    WindowFocusSubscribe {
        enabled: bool,
    },
    /// Receiver → phone. Sent on subscription and when the sampled state changes.
    /// Sequence starts at 1 for each subscription. No screenshots or input.
    WindowFocusUpdate {
        sequence: u64,
        sampled_at_ms: u64,
        state: WindowFocusState,
    },
    RemoteViewRequest {
        view_id: u64,
        enabled: bool,
        control: bool,
    },
    RemoteViewAck {
        view_id: u64,
        frame_id: u64,
    },
    RemoteViewFrame(RemoteViewFrame),
    RemoteViewStatus {
        view_id: u64,
        active: bool,
        control: bool,
        error: Option<String>,
    },
    RemoteViewInput {
        view_id: u64,
        frame_id: u64,
        action: RemoteAction,
    },
    RemoteViewInputResult {
        view_id: u64,
        error: Option<String>,
    },
    /// Phone → receiver, with [`PHONE_WINDOW_VIEW_CHUNKS_EXTENSION`]: the
    /// on-screen frame in device pixels. Sent when it changes (rotation) and
    /// kept for the session; capture never exceeds what the phone can show.
    RemoteViewSize {
        width: u16,
        height: u16,
    },
    /// Receiver → phone, with [`PHONE_WINDOW_VIEW_CHUNKS_EXTENSION`]: part of a
    /// JPEG too large for one message, in order from offset 0. The frame's
    /// `RemoteViewFrame` follows with an empty `jpeg`, meaning "these chunks".
    RemoteViewFrameChunk {
        view_id: u64,
        frame_id: u64,
        offset: u32,
        total_bytes: u32,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    /// Receiver → phone, with [`PHONE_WINDOW_VIDEO_EXTENSION`]: one HEVC access
    /// unit (Annex B) in `frame.jpeg`, with the same metadata and frame-scoped
    /// input rules as a JPEG frame. Empty means "the chunks just before". Frames
    /// form one decoding chain per view; `keyframe` starts it, and `codec` is the
    /// WebCodecs codec string.
    RemoteVideoFrame {
        frame: RemoteViewFrame,
        keyframe: bool,
        codec: String,
    },
    /// Phone → receiver, with [`PHONE_WINDOW_VIDEO_EXTENSION`]: the decoding
    /// chain broke; start the next frame with a keyframe.
    RemoteVideoKeyframe {
        view_id: u64,
    },
    /// Phone → receiver, with [`PHONE_WINDOW_VIDEO_MODES_EXTENSION`]: Text mode
    /// (`media: false`, the default) favours sharpness at up to 10 fps; Media
    /// mode favours motion at up to 60 fps. Applies from the next keyframe.
    RemoteVideoMode {
        view_id: u64,
        media: bool,
    },
    /// Phone → receiver, with [`PHONE_WINDOW_VIDEO_UDP_EXTENSION`], after a
    /// `RemoteViewRequest`: this view's frames may come to `udp_port` instead.
    RemoteVideoUdpOffer {
        view_id: u64,
        udp_port: u16,
    },
    /// Receiver → phone, with [`PHONE_WINDOW_VIDEO_UDP_EXTENSION`]: the
    /// stream's keys. Datagrams follow from the receiver; the first frame over
    /// UDP is a keyframe. Frames are `RemoteVideoFrame`s, encoded as on this
    /// connection, whole (never as chunks).
    RemoteVideoUdpStart {
        view_id: u64,
        session_id: [u8; 16],
        session_salt: [u8; 4],
        session_key: [u8; 32],
    },
    /// Receiver → phone, with [`PHONE_GRANTS_EXTENSION`]: everything this phone
    /// may now use, by name (`clipboard`, `media`, …). Sent at admission and
    /// after each change; `generation` only grows within a receiver's run.
    GrantsChanged {
        features: Vec<String>,
        generation: u64,
    },
    /// Phone → receiver, with [`MEDIA_REMOTE_EXTENSION`]: how much media
    /// state to send. Answered with a [`PhoneEvent::MediaSnapshot`].
    MediaSubscribe {
        mode: MediaSubscription,
    },
    /// Receiver → phone: every player, after each subscribe and whenever the
    /// set of players changes. A new `epoch` replaces everything the phone
    /// holds; anything carrying another epoch is ignored. A `MediaState`
    /// for each player follows.
    MediaSnapshot {
        epoch: u64,
        players: Vec<MediaPlayer>,
        /// The player the computer would pick; the phone's own choice wins
        /// while that player exists.
        suggested: Option<u64>,
    },
    /// Receiver → phone: one player's state, sent on change.
    MediaState {
        epoch: u64,
        state: MediaPlayerState,
    },
    /// Receiver → phone: part of an artwork thumbnail (a JPEG), in order
    /// from offset 0, one chunk between other frames. `hash` is the SHA-256
    /// of the whole thumbnail.
    MediaArtwork {
        hash: [u8; 32],
        offset: u32,
        total_bytes: u32,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    /// Phone → receiver: send this thumbnail again (cache lost, reconnect).
    MediaArtworkRequest {
        hash: [u8; 32],
    },
    /// Phone → receiver: control a player.
    MediaCommand {
        request_id: u64,
        player_id: u64,
        command: MediaCommandKind,
    },
    /// Receiver → phone: how a `MediaCommand` went. `None` is success.
    MediaCommandResult {
        request_id: u64,
        error: Option<MediaCommandError>,
    },
    /// Receiver of files → sender, with [`FILE_TRANSFER_EXTENSION`]: where
    /// files go and the limits. Sent after negotiation and on change.
    FilesInfo {
        /// Display text only, e.g. "Downloads/hyprKvm on Tera".
        destination_label: String,
        max_file_bytes: u64,
        max_batch_files: u32,
        mode: FilesMode,
    },
    /// Sender → receiver: a batch begins. `transfer_id` is random; offering
    /// the same id again resumes it.
    FileOfferStart {
        transfer_id: [u8; 16],
        file_count: u32,
        total_bytes: u64,
        /// SHA-256 of the canonical manifest (see [`manifest_bytes`]).
        manifest_sha256: [u8; 32],
    },
    /// Sender → receiver: the next manifest entries, in index order.
    FileOfferPage {
        transfer_id: [u8; 16],
        entries: Vec<ManifestEntry>,
    },
    /// Sender → receiver: the manifest is complete.
    FileOfferEnd {
        transfer_id: [u8; 16],
    },
    /// Receiver → sender.
    FileDecision {
        transfer_id: [u8; 16],
        outcome: FileDecisionOutcome,
    },
    /// Receiver → sender, for a re-offered transfer: where each file stands.
    FileReplayPage {
        transfer_id: [u8; 16],
        results: Vec<ReplayEntry>,
    },
    /// Receiver → sender: every replay state was sent; credit may follow.
    FileReplayEnd {
        transfer_id: [u8; 16],
    },
    /// Receiver → sender: permission to send this many more bytes.
    FileCredit {
        transfer_id: [u8; 16],
        bytes: u64,
    },
    /// Sender → receiver: file data, strictly in order, within credit.
    FileChunk {
        transfer_id: [u8; 16],
        index: u32,
        offset: u64,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    /// Sender → receiver: one file is complete.
    FileDone {
        transfer_id: [u8; 16],
        index: u32,
        sha256: [u8; 32],
    },
    /// Receiver → sender: how one file ended.
    FileResult {
        transfer_id: [u8; 16],
        index: u32,
        outcome: FileOutcome,
    },
    /// Either way: the transfer ends.
    FileCancel {
        transfer_id: [u8; 16],
        reason: FileCancelReason,
    },
    /// Sender → receiver while sending: measures control-lane round trips.
    FileProbe {
        nonce: u64,
    },
    FileProbeAck {
        nonce: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilesMode {
    Ask,
    AutoAccept,
}

/// One file in an offer. Serialized as an array in this field order, which
/// the manifest hash depends on: never reorder or add fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub index: u32,
    pub name: String,
    pub size: u64,
    pub mime: String,
    pub modified_ms: u64,
}

/// The canonical manifest encoding: the entries in index order, structs as
/// arrays (`rmp_serde::to_vec`). Its SHA-256 is `manifest_sha256`.
pub fn manifest_bytes(entries: &[ManifestEntry]) -> Vec<u8> {
    rmp_serde::to_vec(entries).expect("manifest entries always encode")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileDecisionOutcome {
    Accepted,
    Rejected(FileRejection),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileRejection {
    NotPermitted,
    Declined,
    TimedOut,
    TooLarge,
    NoSpace,
    Busy,
    BadManifest,
    CannotAsk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayEntry {
    pub index: u32,
    pub state: ReplayState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplayState {
    Committed { display_name: String },
    ResumeAt { offset: u64 },
    Start,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileOutcome {
    Committed {
        display_name: String,
    },
    HashMismatch,
    WriteFailed,
    Cancelled,
    /// Already there as `display_name`; nothing new was saved. Only sent to a
    /// peer that advertises [`FILE_DUPLICATES_EXTENSION`].
    Duplicate {
        display_name: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileCancelReason {
    /// A person cancelled it.
    Cancelled,
    /// 30 s without credit or data.
    Stalled,
    /// The source file changed since it was offered.
    SourceChanged,
    /// The source can no longer be read.
    SourceUnavailable,
    /// A chunk outside credit, out of order or for an unknown file.
    ProtocolError,
    /// The files grant was revoked.
    Revoked,
    NoSpace,
    WriteFailed,
}

/// How much media state a phone wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaSubscription {
    Off,
    /// State changes only: for the lock screen while the app is closed.
    Background,
    /// The media page is visible: also correct position drift.
    Foreground,
}

/// A player in a [`PhoneEvent::MediaSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaPlayer {
    /// Scoped to the session; never reused within it.
    pub player_id: u64,
    /// The application's name, at most 64 bytes.
    pub app_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaPlaybackStatus {
    Playing,
    Paused,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaLoop {
    None,
    Track,
    Playlist,
}

/// What a player supports. The phone shows only these controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MediaCapabilities {
    pub play: bool,
    pub pause: bool,
    pub next: bool,
    pub previous: bool,
    pub seek: bool,
    pub shuffle: bool,
    pub loop_mode: bool,
    pub volume: bool,
}

/// One player's state. Text is UTF-8, cut at character boundaries: title and
/// album to 256 bytes, all artists together to 256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaPlayerState {
    pub player_id: u64,
    /// Changes with the track. A seek names the token it was aimed at.
    pub track_token: u64,
    pub status: MediaPlaybackStatus,
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    pub length_us: Option<u64>,
    /// Position when the frame was sent. The phone anchors it to its own
    /// clock on receipt and advances it at `rate_permille` while playing.
    pub position_us: u64,
    /// Playback rate in thousandths; 1000 is normal speed.
    pub rate_permille: u32,
    /// SHA-256 of the artwork thumbnail, once there is one.
    pub art_hash: Option<[u8; 32]>,
    pub shuffle: Option<bool>,
    pub loop_mode: Option<MediaLoop>,
    /// 0–1000.
    pub volume_permille: Option<u16>,
    pub capabilities: MediaCapabilities,
}

/// Play and Pause are separate: a toggle could invert the state when a
/// callback arrives late.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaCommandKind {
    Play,
    Pause,
    Next,
    Previous,
    /// Absolute. `track_token` is the track's token when the scrub started.
    SeekTo {
        track_token: u64,
        position_us: u64,
    },
    SetShuffle(bool),
    SetLoop(MediaLoop),
    /// 0–1000.
    SetVolume(u16),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaCommandError {
    UnknownPlayer,
    NotSupported,
    TrackChanged,
    PermissionDenied,
    RateLimited,
    Failed(String),
}

/// One JPEG, small enough for a single encrypted message. No queued video backlog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteViewFrame {
    pub view_id: u64,
    pub frame_id: u64,
    pub captured_at_ms: u64,
    pub window: FocusedWindow,
    pub crop: FocusRect,
    pub width: u16,
    pub height: u16,
    /// False until geometry has settled; input still gets revalidated server-side.
    pub interactive: bool,
    #[serde(with = "serde_bytes")]
    pub jpeg: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteAction {
    /// Coordinates normalized to 0..10000 within the displayed crop.
    Tap {
        x: u16,
        y: u16,
        right: bool,
    },
    Key {
        key: RemoteKey,
    },
    /// Explicit clipboard paste, bounded to 2048 UTF-8 bytes.
    Paste {
        text: String,
        terminal: bool,
    },
    /// Scroll at (`x`, `y`) by whole wheel steps; positive `dy` scrolls down
    /// (content moves up), positive `dx` scrolls right. Each at most 10 steps.
    /// Requires [`PHONE_WINDOW_GESTURES_EXTENSION`].
    Scroll {
        x: u16,
        y: u16,
        dx: i8,
        dy: i8,
    },
    /// Press the left button at (`x`, `y`) and hold it. Requires
    /// [`PHONE_WINDOW_GESTURES_EXTENSION`]; the receiver releases it if the
    /// view ends first.
    DragStart {
        x: u16,
        y: u16,
    },
    /// Move while the button is held.
    DragMove {
        x: u16,
        y: u16,
    },
    /// Move to (`x`, `y`) and release.
    DragEnd {
        x: u16,
        y: u16,
    },
    /// Live typing from the phone's keyboard: press Backspace `backspaces`
    /// times, then type `text` (at most 256 UTF-8 bytes). An edit such as an
    /// autocorrected word arrives as one of these. Requires
    /// [`PHONE_WINDOW_TYPING_EXTENSION`].
    Type {
        backspaces: u8,
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteKey {
    Escape,
    Tab,
    Enter,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    SelectAll,
    Copy,
    Paste,
    AddressBar,
    /// Super+arrow, sent through the compositor so its binds run (focus
    /// navigation by default). Requires [`PHONE_WINDOW_NAVIGATION_EXTENSION`].
    SuperLeft,
    SuperRight,
    SuperUp,
    SuperDown,
}

impl RemoteKey {
    /// The arrow's evdev code for a `Super*` key; `None` for every other key.
    pub fn super_arrow(self) -> Option<u16> {
        match self {
            Self::SuperLeft => Some(105),
            Self::SuperRight => Some(106),
            Self::SuperUp => Some(103),
            Self::SuperDown => Some(108),
            _ => None,
        }
    }
}

/// Desktop logical coordinates, NOT encoded-video pixels. Negative origins are valid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusMonitor {
    pub id: i32,
    pub name: String,
    /// Native, untransformed output dimensions.
    pub width_px: u32,
    pub height_px: u32,
    /// Output scale multiplied by 1000.
    pub scale_milli: u32,
    /// Wayland output transform (0..7).
    pub transform: u8,
    pub logical_bounds: FocusRect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusedWindow {
    pub address: String,
    pub app_id: String,
    pub title: String,
    pub workspace_id: i32,
    pub bounds: FocusRect,
    /// Intersection with its monitor. None means outside the visible output.
    pub visible_bounds: Option<FocusRect>,
    pub monitor: FocusMonitor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WindowFocusState {
    Focused { window: FocusedWindow },
    NoWindow,
    Unavailable { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioDirection {
    /// The computer's audio plays on the phone.
    ToPhone,
    /// The phone's media audio plays on the computer.
    FromPhone,
}

/// Mirrors the phone's current notifications (view only). After every
/// (re)connect the phone sends `SnapshotStart`, `Posted` for each current
/// notification, then `SnapshotEnd`; the receiver closes anything it showed
/// that wasn't posted again, so missed removals are fixed and unchanged ones
/// aren't shown twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotificationEvent {
    /// New, or an update to the notification with the same `id`.
    Posted(PhoneNotification),
    Removed {
        id: u64,
    },
    SnapshotStart,
    SnapshotEnd,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneNotification {
    /// Stable for one notification on the phone across updates.
    pub id: u64,
    pub app_name: String,
    pub title: String,
    pub body: String,
    /// A small PNG (the app's icon or the notification's picture).
    pub icon_png: Option<Vec<u8>>,
    /// When the phone posted it, Unix milliseconds.
    pub posted_ms: u64,
}

impl PhoneNotification {
    pub const MAX_APP_NAME_CHARS: usize = 64;
    pub const MAX_TITLE_CHARS: usize = 256;
    pub const MAX_BODY_BYTES: usize = 4096;
    /// MessagePack stores each byte of a `Vec<u8>` as up to two bytes, so
    /// this keeps a notification well inside one 64 KiB Noise frame.
    pub const MAX_ICON_BYTES: usize = 24 * 1024;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u16,
    pub device_name: String,
    pub role: Role,
    pub public_key_fingerprint: String,
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub node_capabilities: Vec<NodeCapability>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Capability {
    AudioV1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeCapability {
    InputCaptureV1,
    InputInjectV1,
    RoleSwitchV1,
    ScreenInfoBothSidesV1,
    AudioCaptureV1,
    AudioPlaybackV1,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputFrame {
    pub role_epoch: u64,
    pub event: InputEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlFrame {
    pub role_epoch: u64,
    pub event: ControlEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodec {
    PcmS16Stereo48Khz,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioStreamState {
    Disabled,
    WaitingForUdp,
    Starting,
    Streaming,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioStopReason {
    UserRequest,
    PeerDisconnected,
    TransportFailure,
    CaptureFailure,
    PlaybackFailure,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioControl {
    /// Listener asks the connector to commit a route. `None` disables audio.
    RequestRoute {
        source_fingerprint: Option<String>,
    },
    /// Connector-authoritative committed route. `None` disables audio.
    SetRoute {
        source_fingerprint: Option<String>,
    },
    Offer {
        udp_port: u16,
        codecs: Vec<AudioCodec>,
    },
    Start {
        udp_port: u16,
        session_id: [u8; 16],
        session_salt: [u8; 4],
        session_key: [u8; 32],
        codec: AudioCodec,
        frame_ms: u16,
        jitter_target_ms: u16,
    },
    SetEnabled {
        enabled: bool,
    },
    State {
        state: AudioStreamState,
        detail: Option<String>,
    },
    Stop {
        reason: AudioStopReason,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScreenInfo {
    pub outputs: Vec<OutputInfo>,
    pub primary_output: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputInfo {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    PointerMotion { dx: f64, dy: f64 },
    PointerButton { button: MouseButton, down: bool },
    PointerWheel { x: f64, y: f64 },
    Key { evdev_code: u16, down: bool },
    AllKeysUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardEvent {
    TextOffer {
        sequence: u64,
        text: String,
    },
    TextRequest,
    ContentRequest,
    ImageStart {
        transfer_id: u64,
        sequence: u64,
        width: u32,
        height: u32,
        total_bytes: u32,
        content_sha256: [u8; 32],
    },
    ImageChunk {
        transfer_id: u64,
        offset: u32,
        bytes: Vec<u8>,
    },
    ImageEnd {
        transfer_id: u64,
    },
    /// Cancels any chunked clipboard transfer, image or text, by transfer id.
    /// The name is kept for wire compatibility with image-only peers.
    ImageCancel {
        transfer_id: u64,
        reason: ClipboardCancelReason,
    },
    /// Starts a chunked UTF-8 text transfer. Only sent to peers that
    /// advertise `CLIPBOARD_TEXT_CHUNKS_EXTENSION`.
    TextStart {
        transfer_id: u64,
        sequence: u64,
        total_bytes: u32,
        content_sha256: [u8; 32],
    },
    TextChunk {
        transfer_id: u64,
        offset: u32,
        bytes: Vec<u8>,
    },
    TextEnd {
        transfer_id: u64,
    },
}

impl ClipboardEvent {
    pub fn image_transfer_id(&self) -> Option<u64> {
        match self {
            Self::ImageStart { transfer_id, .. }
            | Self::ImageChunk { transfer_id, .. }
            | Self::ImageEnd { transfer_id }
            | Self::ImageCancel { transfer_id, .. } => Some(*transfer_id),
            Self::TextStart { .. }
            | Self::TextChunk { .. }
            | Self::TextEnd { .. }
            | Self::TextOffer { .. }
            | Self::TextRequest
            | Self::ContentRequest => None,
        }
    }

    /// Transfer id of any chunked clipboard transfer frame, image or text.
    pub fn transfer_id(&self) -> Option<u64> {
        match self {
            Self::TextStart { transfer_id, .. }
            | Self::TextChunk { transfer_id, .. }
            | Self::TextEnd { transfer_id } => Some(*transfer_id),
            _ => self.image_transfer_id(),
        }
    }

    /// Whether this frame belongs to a chunked text transfer.
    pub fn is_text_transfer(&self) -> bool {
        matches!(
            self,
            Self::TextStart { .. } | Self::TextChunk { .. } | Self::TextEnd { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardCancelReason {
    Replaced,
    Rejected,
    TimedOut,
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlEvent {
    EnterRemote {
        edge: Edge,
        normalized_position: f32,
    },
    LeaveRemote {
        edge: Edge,
        normalized_position: f32,
    },
    ReleaseToLocal {
        reason: ReleaseReason,
    },
    SetInputForwarding {
        enabled: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoleTransitionState {
    Stable,
    Preparing {
        proposed_controller_fingerprint: String,
    },
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleState {
    pub controller_fingerprint: Option<String>,
    pub role_epoch: u64,
    pub transition: RoleTransitionState,
    pub listener_position: Edge,
    pub paused: bool,
    pub failure_detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoleEvent {
    SessionState(RoleState),
    Request {
        controller_fingerprint: String,
    },
    Prepare(RoleState),
    Ready {
        role_epoch: u64,
        capture_ready: bool,
        inject_ready: bool,
        failure_detail: Option<String>,
    },
    Commit(RoleState),
    Applied {
        role_epoch: u64,
    },
    Abort(RoleState),
    SetPaused {
        paused: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReleaseReason {
    Hotkey,
    PeerDisconnected,
    HeartbeatTimeout,
    BackendFailure,
    UserRequest,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub sequence: u64,
}

/// Measures the round trip between PC peers over their regular heartbeats.
///
/// A heartbeat with [`Self::ECHO_REQUEST`] set asks the peer to send it back
/// with [`Self::ECHO_REPLY`] instead. Builds without this ignore both bits,
/// as heartbeat sequences are only ever used for liveness, so against them
/// the round trip just stays unknown. Only one heartbeat every
/// [`Self::INTERVAL`] asks, and the round trip is the average of the last
/// few, so a single slow packet doesn't jump the number around.
#[derive(Debug, Default)]
pub struct HeartbeatPing {
    pending: Option<(u64, std::time::Instant)>,
    last_asked: Option<std::time::Instant>,
    samples: std::collections::VecDeque<std::time::Duration>,
}

impl HeartbeatPing {
    pub const ECHO_REQUEST: u64 = 1 << 62;
    pub const ECHO_REPLY: u64 = 1 << 61;
    const SEQUENCE: u64 = !(Self::ECHO_REQUEST | Self::ECHO_REPLY);
    /// How often a heartbeat asks for an echo.
    pub const INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
    /// Samples averaged, so about ten seconds' worth.
    const SAMPLES: usize = 5;
    /// An echo this late is treated as lost and the next heartbeat asks again.
    const ECHO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    /// The heartbeat to send for `sequence`. It asks for an echo unless one
    /// is still on its way.
    pub fn outgoing(&mut self, sequence: u64, now: std::time::Instant) -> Heartbeat {
        let sequence = sequence & Self::SEQUENCE;
        let waiting = self
            .pending
            .is_some_and(|(_, sent)| now.duration_since(sent) < Self::ECHO_TIMEOUT);
        let too_soon = self
            .last_asked
            .is_some_and(|asked| now.duration_since(asked) < Self::INTERVAL);
        if waiting || too_soon {
            return Heartbeat { sequence };
        }
        self.pending = Some((sequence, now));
        self.last_asked = Some(now);
        Heartbeat {
            sequence: sequence | Self::ECHO_REQUEST,
        }
    }

    /// Handles a received heartbeat, returning the echo to send back if it
    /// asked for one. Returns `None` for echoes, which only update
    /// [`Self::round_trip`].
    pub fn incoming(
        &mut self,
        heartbeat: &Heartbeat,
        now: std::time::Instant,
    ) -> Option<Heartbeat> {
        let sequence = heartbeat.sequence & Self::SEQUENCE;
        if heartbeat.sequence & Self::ECHO_REPLY != 0 {
            if let Some((pending, sent)) = self.pending
                && pending == sequence
            {
                if self.samples.len() == Self::SAMPLES {
                    self.samples.pop_front();
                }
                self.samples.push_back(now.duration_since(sent));
                self.pending = None;
            }
            return None;
        }
        (heartbeat.sequence & Self::ECHO_REQUEST != 0).then_some(Heartbeat {
            sequence: sequence | Self::ECHO_REPLY,
        })
    }

    /// The average of the latest round trips, if the peer echoes heartbeats.
    pub fn round_trip(&self) -> Option<std::time::Duration> {
        let count = u32::try_from(self.samples.len())
            .ok()
            .filter(|count| *count > 0)?;
        Some(self.samples.iter().sum::<std::time::Duration>() / count)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteError {
    pub code: String,
    pub message: String,
}

pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>> {
    rmp_serde::to_vec_named(frame).map_err(ProtocolError::from)
}

/// Returns whether `frame` can be sent as a single encrypted transport message.
pub fn fits_secure_frame(frame: &Frame) -> bool {
    encode_frame(frame).is_ok_and(|payload| payload.len() <= MAX_SECURE_FRAME_BYTES)
}

pub fn decode_frame(bytes: &[u8]) -> Result<Frame> {
    rmp_serde::from_slice(bytes).map_err(ProtocolError::from)
}

pub async fn write_frame<W>(writer: &mut W, frame: &Frame) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let payload = encode_frame(frame)?;
    let len = u32::try_from(payload.len()).map_err(|_| ProtocolError::FrameTooLarge(u32::MAX))?;
    if len > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(len));
    }
    writer.write_u32(len).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<R>(reader: &mut R) -> Result<Frame>
where
    R: AsyncRead + Unpin,
{
    let len = reader.read_u32().await?;
    if len > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(len));
    }
    let mut payload = vec![0; len as usize];
    reader.read_exact(&mut payload).await?;
    decode_frame(&payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[test]
    fn messagepack_round_trip() {
        let frame = Frame::input(
            INITIAL_ROLE_EPOCH,
            InputEvent::Key {
                evdev_code: 30,
                down: true,
            },
        );

        let encoded = encode_frame(&frame).unwrap();
        let decoded = decode_frame(&encoded).unwrap();

        assert_eq!(decoded, frame);
    }

    #[test]
    fn text_transfer_frames_round_trip_and_report_transfer_ids() {
        let frames = [
            ClipboardEvent::TextStart {
                transfer_id: 9,
                sequence: 4,
                total_bytes: 70_000,
                content_sha256: [3; 32],
            },
            ClipboardEvent::TextChunk {
                transfer_id: 9,
                offset: 0,
                bytes: vec![b'a'; 16],
            },
            ClipboardEvent::TextEnd { transfer_id: 9 },
        ];
        for event in frames {
            assert!(event.is_text_transfer());
            assert_eq!(event.transfer_id(), Some(9));
            assert_eq!(event.image_transfer_id(), None);
            let frame = Frame::Clipboard(event);
            assert_eq!(decode_frame(&encode_frame(&frame).unwrap()).unwrap(), frame);
        }
    }

    #[test]
    fn secure_frame_limit_matches_noise_message_size() {
        let fits = Frame::Clipboard(ClipboardEvent::TextOffer {
            sequence: 1,
            text: "a".repeat(MAX_SECURE_FRAME_BYTES - 64),
        });
        assert!(fits_secure_frame(&fits));
        let oversized = Frame::Clipboard(ClipboardEvent::TextOffer {
            sequence: 1,
            text: "a".repeat(MAX_SECURE_FRAME_BYTES),
        });
        assert!(!fits_secure_frame(&oversized));
    }

    #[test]
    fn audio_control_round_trip() {
        let start = Frame::Audio(AudioControl::Start {
            udp_port: 42_421,
            session_id: [7; 16],
            session_salt: [8; 4],
            session_key: [9; 32],
            codec: AudioCodec::PcmS16Stereo48Khz,
            frame_ms: 5,
            jitter_target_ms: 60,
        });
        assert_eq!(decode_frame(&encode_frame(&start).unwrap()).unwrap(), start);
        for source_fingerprint in [None, Some("source-fingerprint".to_string())] {
            let route = Frame::Audio(AudioControl::SetRoute { source_fingerprint });
            assert_eq!(decode_frame(&encode_frame(&route).unwrap()).unwrap(), route);
        }
    }

    #[test]
    fn input_forwarding_control_round_trip() {
        for enabled in [false, true] {
            let frame = Frame::control(
                INITIAL_ROLE_EPOCH,
                ControlEvent::SetInputForwarding { enabled },
            );
            assert_eq!(decode_frame(&encode_frame(&frame).unwrap()).unwrap(), frame);
        }
    }

    #[test]
    fn pairing_events_round_trip() {
        for event in [
            PairingEvent::Status {
                trusted: false,
                armed: true,
            },
            PairingEvent::Decision { accepted: true },
        ] {
            let frame = Frame::Pairing(event);
            assert_eq!(decode_frame(&encode_frame(&frame).unwrap()).unwrap(), frame);
        }
    }

    #[test]
    fn clipboard_event_round_trip_preserves_multiline_unicode() {
        let frame = Frame::Clipboard(ClipboardEvent::TextOffer {
            sequence: 42,
            text: "first line\nemoji: ✨\n日本語".to_string(),
        });

        assert_eq!(decode_frame(&encode_frame(&frame).unwrap()).unwrap(), frame);
    }

    #[test]
    fn image_clipboard_events_round_trip_and_fit_secure_packets() {
        let events = [
            ClipboardEvent::ImageStart {
                transfer_id: 7,
                sequence: 3,
                width: 1920,
                height: 1080,
                total_bytes: 32_768,
                content_sha256: [9; 32],
            },
            ClipboardEvent::ImageChunk {
                transfer_id: 7,
                offset: 0,
                bytes: vec![4; 16 * 1024],
            },
            ClipboardEvent::ImageEnd { transfer_id: 7 },
            ClipboardEvent::ImageCancel {
                transfer_id: 7,
                reason: ClipboardCancelReason::Replaced,
            },
        ];
        for event in events {
            let frame = Frame::Clipboard(event);
            let encoded = encode_frame(&frame).unwrap();
            assert!(encoded.len() < 60 * 1024);
            assert_eq!(decode_frame(&encoded).unwrap(), frame);
        }
    }

    #[derive(Debug, Serialize, Deserialize)]
    struct LegacyHello {
        protocol_version: u16,
        device_name: String,
        role: Role,
        public_key_fingerprint: String,
        capabilities: Vec<Capability>,
    }

    #[derive(Debug, Deserialize)]
    enum LegacyHelloFrame {
        Hello(LegacyHello),
    }

    #[test]
    fn hello_extensions_are_backward_compatible() {
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            device_name: "new".to_string(),
            role: Role::Controller,
            public_key_fingerprint: "fingerprint".to_string(),
            capabilities: vec![Capability::AudioV1],
            extensions: vec![
                CLIPBOARD_IMAGE_EXTENSION.to_string(),
                PAIRING_CONFIRMATION_EXTENSION.to_string(),
            ],
            node_capabilities: vec![NodeCapability::InputCaptureV1],
        };
        let encoded = rmp_serde::to_vec_named(&hello).unwrap();
        let legacy: LegacyHello = rmp_serde::from_slice(&encoded).unwrap();
        assert_eq!(legacy.device_name, "new");

        let encoded_legacy = rmp_serde::to_vec_named(&legacy).unwrap();
        let decoded: Hello = rmp_serde::from_slice(&encoded_legacy).unwrap();
        assert!(decoded.extensions.is_empty());
    }

    #[test]
    fn prospective_v2_hello_reaches_version_check_in_v1_decoder() {
        let encoded = encode_frame(&Frame::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            device_name: "future-peer".to_string(),
            role: Role::Controller,
            public_key_fingerprint: "future-fingerprint".to_string(),
            // A v2 hello deliberately keeps this v1-known enum free of new
            // variants so an old peer can diagnose the version mismatch.
            capabilities: Vec::new(),
            extensions: Vec::new(),
            node_capabilities: vec![
                NodeCapability::InputCaptureV1,
                NodeCapability::InputInjectV1,
            ],
        }))
        .unwrap();

        let LegacyHelloFrame::Hello(legacy) = rmp_serde::from_slice(&encoded).unwrap();
        assert_eq!(legacy.protocol_version, PROTOCOL_VERSION);
        assert!(legacy.capabilities.is_empty());
    }

    #[test]
    fn v2_role_messages_and_epoch_frames_round_trip() {
        let state = RoleState {
            controller_fingerprint: Some("connector-fingerprint".to_string()),
            role_epoch: 7,
            transition: RoleTransitionState::Preparing {
                proposed_controller_fingerprint: "listener-fingerprint".to_string(),
            },
            listener_position: Edge::Left,
            paused: false,
            failure_detail: None,
        };
        let frames = [
            Frame::Role(RoleEvent::Prepare(state.clone())),
            Frame::Role(RoleEvent::Ready {
                role_epoch: 7,
                capture_ready: true,
                inject_ready: true,
                failure_detail: None,
            }),
            Frame::Role(RoleEvent::Commit(RoleState {
                transition: RoleTransitionState::Stable,
                ..state
            })),
            Frame::Role(RoleEvent::Applied { role_epoch: 7 }),
            Frame::input(7, InputEvent::AllKeysUp),
            Frame::control(
                7,
                ControlEvent::EnterRemote {
                    edge: Edge::Left,
                    normalized_position: 0.25,
                },
            ),
        ];

        for frame in frames {
            assert_eq!(decode_frame(&encode_frame(&frame).unwrap()).unwrap(), frame);
        }
    }

    fn decode_hex_fixture(source: &str) -> Vec<u8> {
        let compact = source.split_whitespace().collect::<String>();
        assert_eq!(compact.len() % 2, 0, "hex fixture must contain byte pairs");
        compact
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let text = std::str::from_utf8(pair).unwrap();
                u8::from_str_radix(text, 16).unwrap()
            })
            .collect()
    }

    #[test]
    fn protocol_v1_wire_fixtures_remain_stable() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        enum V1Frame {
            Hello(V1Hello),
            Control(V1ControlEvent),
        }

        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct V1Hello {
            protocol_version: u16,
            device_name: String,
            role: Role,
            public_key_fingerprint: String,
            capabilities: Vec<Capability>,
            extensions: Vec<String>,
        }

        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        enum V1ControlEvent {
            EnterRemote { edge: Edge, normalized_y: f32 },
            SetInputForwarding { enabled: bool },
        }

        let fixtures = [
            (
                V1Frame::Hello(V1Hello {
                    protocol_version: 1,
                    device_name: "fixture-peer".to_string(),
                    role: Role::Controller,
                    public_key_fingerprint: "fixture-fingerprint".to_string(),
                    capabilities: vec![Capability::AudioV1],
                    extensions: vec![INPUT_TOGGLE_EXTENSION.to_string()],
                }),
                include_str!("../fixtures/v1-hello.hex"),
            ),
            (
                V1Frame::Control(V1ControlEvent::EnterRemote {
                    edge: Edge::Left,
                    normalized_y: 0.25,
                }),
                include_str!("../fixtures/v1-enter-remote.hex"),
            ),
            (
                V1Frame::Control(V1ControlEvent::SetInputForwarding { enabled: false }),
                include_str!("../fixtures/v1-input-forwarding.hex"),
            ),
        ];

        for (expected, fixture) in fixtures {
            let fixture = decode_hex_fixture(fixture);
            assert_eq!(
                rmp_serde::from_slice::<V1Frame>(&fixture).unwrap(),
                expected
            );
            assert_eq!(rmp_serde::to_vec_named(&expected).unwrap(), fixture);
        }
    }

    /// Frames exchanged by the protocol v2 Windows and Linux builds (`main`
    /// 86fa623), paired with their frozen encodings. Multi-peer and phone
    /// support must not change any of these bytes.
    fn v2_wire_fixtures() -> Vec<(Frame, &'static str)> {
        let role_state = RoleState {
            controller_fingerprint: Some("controller-fingerprint".to_string()),
            role_epoch: 3,
            transition: RoleTransitionState::Preparing {
                proposed_controller_fingerprint: "receiver-fingerprint".to_string(),
            },
            listener_position: Edge::Right,
            paused: false,
            failure_detail: None,
        };
        vec![
            (
                Frame::Hello(Hello {
                    protocol_version: PROTOCOL_VERSION,
                    device_name: "fixture-receiver".to_string(),
                    role: Role::Receiver,
                    public_key_fingerprint: "receiver-fingerprint".to_string(),
                    capabilities: Vec::new(),
                    extensions: vec![
                        CLIPBOARD_IMAGE_EXTENSION.to_string(),
                        INPUT_TOGGLE_EXTENSION.to_string(),
                        PAIRING_CONFIRMATION_EXTENSION.to_string(),
                        AUDIO_ROUTE_EXTENSION.to_string(),
                    ],
                    node_capabilities: vec![
                        NodeCapability::InputCaptureV1,
                        NodeCapability::InputInjectV1,
                        NodeCapability::RoleSwitchV1,
                        NodeCapability::ScreenInfoBothSidesV1,
                        NodeCapability::AudioCaptureV1,
                        NodeCapability::AudioPlaybackV1,
                    ],
                }),
                include_str!("../fixtures/v2-hello.hex"),
            ),
            (
                Frame::Pairing(PairingEvent::Status {
                    trusted: false,
                    armed: true,
                }),
                include_str!("../fixtures/v2-pairing-status.hex"),
            ),
            (
                Frame::Pairing(PairingEvent::Decision { accepted: true }),
                include_str!("../fixtures/v2-pairing-decision.hex"),
            ),
            (
                Frame::ScreenInfo(ScreenInfo {
                    outputs: vec![OutputInfo {
                        name: "eDP-1".to_string(),
                        width: 2560,
                        height: 1600,
                        scale: 1.5,
                        x: 0,
                        y: -10,
                    }],
                    primary_output: "eDP-1".to_string(),
                }),
                include_str!("../fixtures/v2-screen-info.hex"),
            ),
            (
                Frame::input(3, InputEvent::PointerMotion { dx: 1.5, dy: -2.25 }),
                include_str!("../fixtures/v2-input-motion.hex"),
            ),
            (
                Frame::input(
                    3,
                    InputEvent::Key {
                        evdev_code: 30,
                        down: true,
                    },
                ),
                include_str!("../fixtures/v2-input-key.hex"),
            ),
            (
                Frame::control(
                    3,
                    ControlEvent::ReleaseToLocal {
                        reason: ReleaseReason::HeartbeatTimeout,
                    },
                ),
                include_str!("../fixtures/v2-control-release.hex"),
            ),
            (
                Frame::Clipboard(ClipboardEvent::TextOffer {
                    sequence: 42,
                    text: "line one\nemoji: ✨".to_string(),
                }),
                include_str!("../fixtures/v2-clipboard-text.hex"),
            ),
            (
                Frame::Clipboard(ClipboardEvent::ImageStart {
                    transfer_id: 7,
                    sequence: 43,
                    width: 2,
                    height: 1,
                    total_bytes: 8,
                    content_sha256: [9; 32],
                }),
                include_str!("../fixtures/v2-clipboard-image-start.hex"),
            ),
            (
                Frame::Clipboard(ClipboardEvent::TextStart {
                    transfer_id: 8,
                    sequence: 44,
                    total_bytes: 5,
                    content_sha256: [10; 32],
                }),
                include_str!("../fixtures/v2-clipboard-text-start.hex"),
            ),
            (
                Frame::Clipboard(ClipboardEvent::TextChunk {
                    transfer_id: 8,
                    offset: 0,
                    bytes: b"hello".to_vec(),
                }),
                include_str!("../fixtures/v2-clipboard-text-chunk.hex"),
            ),
            (
                Frame::Clipboard(ClipboardEvent::TextEnd { transfer_id: 8 }),
                include_str!("../fixtures/v2-clipboard-text-end.hex"),
            ),
            (
                Frame::Heartbeat(Heartbeat { sequence: 99 }),
                include_str!("../fixtures/v2-heartbeat.hex"),
            ),
            (
                Frame::Error(RemoteError {
                    code: "pairing_not_armed".to_string(),
                    message: "fixture message".to_string(),
                }),
                include_str!("../fixtures/v2-error.hex"),
            ),
            (
                Frame::Audio(AudioControl::Offer {
                    udp_port: 42_421,
                    codecs: vec![AudioCodec::PcmS16Stereo48Khz],
                }),
                include_str!("../fixtures/v2-audio-offer.hex"),
            ),
            (
                Frame::Audio(AudioControl::Start {
                    udp_port: 42_421,
                    session_id: [7; 16],
                    session_salt: [8; 4],
                    session_key: [9; 32],
                    codec: AudioCodec::PcmS16Stereo48Khz,
                    frame_ms: 5,
                    jitter_target_ms: 60,
                }),
                include_str!("../fixtures/v2-audio-start.hex"),
            ),
            (
                Frame::Audio(AudioControl::SetRoute {
                    source_fingerprint: Some("receiver-fingerprint".to_string()),
                }),
                include_str!("../fixtures/v2-audio-route.hex"),
            ),
            (
                Frame::Role(RoleEvent::SessionState(role_state.clone())),
                include_str!("../fixtures/v2-role-state.hex"),
            ),
            (
                Frame::Role(RoleEvent::Ready {
                    role_epoch: 3,
                    capture_ready: true,
                    inject_ready: false,
                    failure_detail: Some("fixture detail".to_string()),
                }),
                include_str!("../fixtures/v2-role-ready.hex"),
            ),
        ]
    }

    #[test]
    fn the_largest_notification_fits_in_one_noise_frame() {
        let frame = Frame::Notification(NotificationEvent::Posted(PhoneNotification {
            id: u64::MAX,
            app_name: "\u{1F600}".repeat(PhoneNotification::MAX_APP_NAME_CHARS),
            title: "\u{1F600}".repeat(PhoneNotification::MAX_TITLE_CHARS),
            body: "a".repeat(PhoneNotification::MAX_BODY_BYTES),
            icon_png: Some(vec![0xff; PhoneNotification::MAX_ICON_BYTES]),
            posted_ms: u64::MAX,
        }));
        let encoded = encode_frame(&frame).unwrap();
        assert!(encoded.len() + 16 <= 65_535, "{} bytes", encoded.len());
        assert_eq!(decode_frame(&encoded).unwrap(), frame);
    }

    #[test]
    fn shared_notification_snapshots_fit_secure_frames_with_unicode() {
        let key = NotificationKey {
            origin: "01234567:89abcdef:01234567:89abcdef".into(),
            instance: "epoch/42".into(),
        };
        for event in [
            NotificationSync::SnapshotStart {
                epoch: "0".repeat(32),
            },
            NotificationSync::Record(NotificationRecord {
                key,
                source_sequence: u64::MAX,
                content: Some(SharedNotification {
                    app_name: "😀".repeat(64),
                    title: "😀".repeat(256),
                    body: "a".repeat(4096),
                    icon: "mail-unread".into(),
                    icon_png: Some(vec![0xff; PhoneNotification::MAX_ICON_BYTES]),
                    posted_ms: u64::MAX,
                    urgency: 2,
                }),
            }),
            NotificationSync::Removed(NotificationRemoval::Range {
                origin: "01234567:89abcdef:01234567:89abcdef".into(),
                prefix: "epoch".into(),
                first: 0,
                last: u64::MAX,
            }),
            NotificationSync::Removed(NotificationRemoval::Key(NotificationKey {
                origin: "01234567:89abcdef:01234567:89abcdef".into(),
                instance: "phone/test/random-lifetime".into(),
            })),
            NotificationSync::SnapshotEnd,
        ] {
            let frame = Frame::NotificationSync(event);
            let encoded = encode_frame(&frame).unwrap();
            assert!(encoded.len() + 16 <= 65_535);
            assert_eq!(decode_frame(&encoded).unwrap(), frame);
        }
    }

    #[test]
    fn phone_events_round_trip() {
        for event in [
            PhoneEvent::PairRequest {
                token: "0123456789abcdef0123456789abcdef".to_string(),
            },
            PhoneEvent::PairAccepted,
            PhoneEvent::Unpair,
            PhoneEvent::RemoteViewRequest {
                view_id: 2,
                enabled: true,
                control: false,
            },
            PhoneEvent::RemoteViewAck {
                view_id: 2,
                frame_id: 1,
            },
            PhoneEvent::RemoteViewStatus {
                view_id: 2,
                active: true,
                control: false,
                error: None,
            },
            PhoneEvent::RemoteViewInput {
                view_id: 2,
                frame_id: 1,
                action: RemoteAction::Tap {
                    x: 0,
                    y: 10000,
                    right: true,
                },
            },
            PhoneEvent::RemoteViewInput {
                view_id: 2,
                frame_id: 1,
                action: RemoteAction::Paste {
                    text: "日本語 café".into(),
                    terminal: true,
                },
            },
            PhoneEvent::RemoteViewInput {
                view_id: 2,
                frame_id: 1,
                action: RemoteAction::Key {
                    key: RemoteKey::Enter,
                },
            },
            PhoneEvent::RemoteViewInputResult {
                view_id: 2,
                error: Some("stale frame".into()),
            },
            PhoneEvent::WindowFocusSubscribe { enabled: true },
            PhoneEvent::WindowFocusUpdate {
                sequence: 1,
                sampled_at_ms: 123,
                state: WindowFocusState::NoWindow,
            },
            PhoneEvent::WindowFocusUpdate {
                sequence: 2,
                sampled_at_ms: 124,
                state: WindowFocusState::Unavailable {
                    reason: "not running".into(),
                },
            },
            PhoneEvent::AudioRequest {
                direction: Some(AudioDirection::FromPhone),
                udp_port: 40_000,
            },
            PhoneEvent::AudioStart {
                direction: AudioDirection::ToPhone,
                session_id: [1; 16],
                session_salt: [2; 4],
                session_key: [3; 32],
                jitter_target_ms: 80,
            },
            PhoneEvent::AudioStopped {
                reason: "user".into(),
            },
            PhoneEvent::AudioInvite {
                direction: AudioDirection::ToPhone,
            },
            PhoneEvent::RemoteVideoUdpOffer {
                view_id: 2,
                udp_port: 40_001,
            },
            PhoneEvent::RemoteVideoUdpStart {
                view_id: 2,
                session_id: [4; 16],
                session_salt: [5; 4],
                session_key: [6; 32],
            },
        ] {
            let frame = Frame::Phone(event);
            assert_eq!(decode_frame(&encode_frame(&frame).unwrap()).unwrap(), frame);
        }
    }

    #[test]
    fn focused_window_metadata_round_trips_with_negative_coordinates_and_unicode() {
        let frame = Frame::Phone(PhoneEvent::WindowFocusUpdate {
            sequence: 4,
            sampled_at_ms: 1234,
            state: WindowFocusState::Focused {
                window: FocusedWindow {
                    address: "0x123".into(),
                    app_id: "browser".into(),
                    title: "日本語 · café".into(),
                    workspace_id: -99,
                    bounds: FocusRect {
                        x: -900,
                        y: 10,
                        width: 800,
                        height: 1000,
                    },
                    visible_bounds: Some(FocusRect {
                        x: -900,
                        y: 10,
                        width: 800,
                        height: 1000,
                    }),
                    monitor: FocusMonitor {
                        id: 1,
                        name: "DP-1".into(),
                        width_px: 2560,
                        height_px: 1440,
                        scale_milli: 1500,
                        transform: 3,
                        logical_bounds: FocusRect {
                            x: -960,
                            y: 0,
                            width: 960,
                            height: 1707,
                        },
                    },
                },
            },
        });
        let encoded = encode_frame(&frame).unwrap();
        assert!(encoded.len() < MAX_SECURE_FRAME_BYTES);
        assert_eq!(decode_frame(&encoded).unwrap(), frame);
        let Frame::Phone(PhoneEvent::WindowFocusUpdate {
            state: WindowFocusState::Focused { mut window },
            ..
        }) = frame
        else {
            panic!("expected window")
        };
        window.title = "😀".repeat(1024);
        let frame = Frame::Phone(PhoneEvent::RemoteViewFrame(RemoteViewFrame {
            view_id: 3,
            frame_id: 7,
            captured_at_ms: 99,
            crop: window.bounds.clone(),
            window,
            width: 800,
            height: 960,
            interactive: true,
            jpeg: vec![255; REMOTE_VIEW_MAX_JPEG],
        }));
        let bytes = encode_frame(&frame).unwrap();
        assert!(
            bytes.len() < MAX_SECURE_FRAME_BYTES,
            "JPEG must use MessagePack binary encoding"
        );
        assert_eq!(decode_frame(&bytes).unwrap(), frame);
        let chunk = Frame::Phone(PhoneEvent::RemoteViewFrameChunk {
            view_id: u64::MAX,
            frame_id: u64::MAX,
            offset: u32::MAX,
            total_bytes: u32::MAX,
            bytes: vec![255; REMOTE_VIEW_CHUNK_BYTES],
        });
        let bytes = encode_frame(&chunk).unwrap();
        assert!(
            bytes.len() < MAX_SECURE_FRAME_BYTES,
            "a chunk must fit one message"
        );
        assert_eq!(decode_frame(&bytes).unwrap(), chunk);
        const _: () = assert!(REMOTE_VIEW_MAX_CHUNKED_JPEG <= MAX_FRAME_BYTES as usize);
    }

    #[test]
    fn heartbeat_ping_measures_the_round_trip_of_echoed_heartbeats() {
        let start = std::time::Instant::now();
        let mut local = HeartbeatPing::default();
        let mut peer = HeartbeatPing::default();

        let ping = local.outgoing(7, start);
        assert_eq!(ping.sequence, 7 | HeartbeatPing::ECHO_REQUEST);
        // Heartbeats in between don't ask.
        let next = local.outgoing(8, start + std::time::Duration::from_millis(250));
        assert_eq!(next.sequence, 8);
        assert_eq!(peer.incoming(&next, start), None);

        let echo = peer.incoming(&ping, start).expect("peer echoes the ping");
        assert_eq!(echo.sequence, 7 | HeartbeatPing::ECHO_REPLY);
        assert_eq!(
            local.incoming(&echo, start + std::time::Duration::from_millis(4)),
            None
        );
        assert_eq!(
            local.round_trip(),
            Some(std::time::Duration::from_millis(4))
        );
    }

    #[test]
    fn heartbeat_ping_averages_recent_round_trips() {
        let mut now = std::time::Instant::now();
        let mut local = HeartbeatPing::default();
        let mut peer = HeartbeatPing::default();
        for (sequence, millis) in [(1, 2), (2, 4), (3, 12)] {
            let ping = local.outgoing(sequence, now);
            let echo = peer.incoming(&ping, now).unwrap();
            local.incoming(&echo, now + std::time::Duration::from_millis(millis));
            now += HeartbeatPing::INTERVAL;
        }
        assert_eq!(
            local.round_trip(),
            Some(std::time::Duration::from_millis(6))
        );
    }

    #[test]
    fn heartbeat_ping_asks_again_after_a_lost_echo() {
        let start = std::time::Instant::now();
        let mut local = HeartbeatPing::default();
        local.outgoing(1, start);
        let retry = local.outgoing(2, start + std::time::Duration::from_secs(6));
        assert_eq!(retry.sequence, 2 | HeartbeatPing::ECHO_REQUEST);
        // The late echo of the first ping is ignored.
        local.incoming(
            &Heartbeat {
                sequence: 1 | HeartbeatPing::ECHO_REPLY,
            },
            start + std::time::Duration::from_secs(7),
        );
        assert_eq!(local.round_trip(), None);
    }

    #[test]
    fn protocol_v2_wire_fixtures_remain_stable() {
        for (expected, fixture) in v2_wire_fixtures() {
            let fixture = decode_hex_fixture(fixture);
            assert_eq!(decode_frame(&fixture).unwrap(), expected);
            assert_eq!(encode_frame(&expected).unwrap(), fixture, "{expected:?}");
        }
    }
}
