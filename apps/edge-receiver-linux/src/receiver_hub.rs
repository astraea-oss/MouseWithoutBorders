//! In-process runtime state, command dispatch, and Live Snapshot publication
//! for the Linux receiver.
//!
//! `ReceiverHub` is the sole owner of live computer-link state, paired and
//! connected phone inventory, audio route exclusivity, and Remote Input Busy
//! tracking. The optional D-Bus tray, Control Endpoint server, and session
//! loops are adapters at its seam, so `--no-tray` runs with identical
//! capabilities.

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use edge_control::protocol::{
    AudioState, AudioTarget as WireAudioTarget, Capabilities, Controller, Diagnostic, LinkState,
    PhoneNowPlaying, PhoneState, Snapshot,
};
use edge_protocol::AudioDirection;
use tokio::{
    sync::{mpsc, watch},
    time,
};

use crate::phone::PhoneRequest;

/// Counters and the round trip flush into the snapshot at most this often so
/// menus and UIs aren't redrawn on every input event or heartbeat.
const LIVE_UPDATE_INTERVAL: Duration = Duration::from_secs(1);
/// Stored in place of a round trip that hasn't been measured.
const NO_ROUND_TRIP: u64 = u64::MAX;
/// The shown ping changes at most this often.
const ROUND_TRIP_REFRESH: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(crate) enum ReceiverCommand {
    OpenSettings,
    AddPhone,
    ArmPairing,
    Disconnect,
    Reconnect,
    SetInputForwarding(bool),
    SetAudio(AudioChoice),
    SetController(ControllerChoice),
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControllerChoice {
    Local,
    Peer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioChoice {
    Off,
    Local,
    Peer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandError {
    Unavailable(&'static str),
    Busy(&'static str),
}

impl CommandError {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Unavailable(msg) | Self::Busy(msg) => msg,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct HubConfig {
    pub transport: String,
    pub backend: String,
    pub pairing_armed: bool,
    pub notifications_enabled: bool,
}

#[derive(Debug, Clone)]
struct ConnectedPhone {
    fingerprint: String,
    name: String,
    round_trip: Option<Duration>,
    audio: Option<AudioDirection>,
    accepts_audio_invite: bool,
    grants: Vec<String>,
    view: Option<bool>,
    now_playing: Option<PhoneNowPlaying>,
}

/// Updated from session loops without locking the hub state.
struct LiveCounters {
    input_events: AtomicU64,
    clipboard_events: AtomicU64,
    round_trip_micros: AtomicU64,
    round_trip_shown_at: Mutex<Option<std::time::Instant>>,
    dirty: AtomicBool,
}

impl LiveCounters {
    fn new() -> Self {
        Self {
            input_events: AtomicU64::new(0),
            clipboard_events: AtomicU64::new(0),
            round_trip_micros: AtomicU64::new(NO_ROUND_TRIP),
            round_trip_shown_at: Mutex::new(None),
            dirty: AtomicBool::new(false),
        }
    }

    fn round_trip(&self) -> Option<Duration> {
        match self.round_trip_micros.load(Ordering::Relaxed) {
            NO_ROUND_TRIP => None,
            micros => Some(Duration::from_micros(micros)),
        }
    }
}

struct HubState {
    link: LinkState,
    transport: String,
    backend: String,
    pairing_armed: bool,
    notifications_enabled: bool,
    connected_peer: Option<String>,
    round_trip: Option<Duration>,
    connections: u64,
    input_events: u64,
    clipboard_events: u64,
    input_forwarding_enabled: bool,
    audio_choice: AudioChoice,
    local_audio_available: bool,
    peer_audio_available: bool,
    local_device_name: Option<String>,
    peer_device_name: Option<String>,
    local_is_controller: bool,
    kvm_input_active: bool,
    role_switch_available: bool,
    role_switching: bool,
    last_error: Option<String>,
    connected_phones: Vec<ConnectedPhone>,
    paired_phone_names: Vec<String>,
    phone_requests: Option<mpsc::UnboundedSender<PhoneRequest>>,
    received_dir: Option<PathBuf>,
    revision: u64,
}

impl HubState {
    fn new(config: HubConfig) -> Self {
        Self {
            link: LinkState::Starting,
            transport: config.transport,
            backend: config.backend,
            pairing_armed: config.pairing_armed,
            notifications_enabled: config.notifications_enabled,
            connected_peer: None,
            round_trip: None,
            connections: 0,
            input_events: 0,
            clipboard_events: 0,
            input_forwarding_enabled: true,
            audio_choice: AudioChoice::Off,
            local_audio_available: false,
            peer_audio_available: false,
            local_device_name: None,
            peer_device_name: None,
            local_is_controller: true,
            kvm_input_active: false,
            role_switch_available: false,
            role_switching: false,
            last_error: None,
            connected_phones: Vec::new(),
            paired_phone_names: Vec::new(),
            phone_requests: None,
            received_dir: None,
            revision: 1,
        }
    }

    fn phone_mut(&mut self, fingerprint: &str) -> Option<&mut ConnectedPhone> {
        self.connected_phones
            .iter_mut()
            .find(|phone| phone.fingerprint == fingerprint)
    }

    fn peer_name(&self) -> &str {
        self.peer_device_name
            .as_deref()
            .or(self.connected_peer.as_deref())
            .unwrap_or("the other computer")
    }

    fn summary(&self) -> String {
        let peer = self.peer_name();
        let summary = match self.link {
            LinkState::Starting => "Connecting…".to_string(),
            LinkState::Listening if self.pairing_armed => {
                "Ready to pair: confirm on both computers".to_string()
            }
            LinkState::Listening => "Waiting for a computer".to_string(),
            LinkState::Connected if self.role_switching => {
                format!("Switching control with {peer}…")
            }
            LinkState::Connected if self.local_is_controller => format!("Controlling {peer}"),
            LinkState::Connected => format!("{peer} is controlling this computer"),
            LinkState::Paused => "Disconnected".to_string(),
            LinkState::Error => format!(
                "Error: {}",
                shorten(self.last_error.as_deref().unwrap_or("unknown"), 60)
            ),
        };
        match self.round_trip {
            Some(round_trip) if self.link == LinkState::Connected => {
                format!("{summary} · {}", format_round_trip(round_trip))
            }
            _ => summary,
        }
    }

    fn audio_state(&self) -> AudioState {
        let connected = self.link == LinkState::Connected;
        let phone = self
            .connected_phones
            .iter()
            .find_map(|phone| Some((phone.fingerprint.clone(), phone.audio?)));
        let (target, from_phone) = match (phone, self.audio_choice) {
            (Some((fingerprint, AudioDirection::ToPhone)), _) => {
                (WireAudioTarget::ToPhone { fingerprint }, None)
            }
            (Some((fingerprint, AudioDirection::FromPhone)), _) => {
                (WireAudioTarget::Off, Some(fingerprint))
            }
            (None, AudioChoice::Off) => (WireAudioTarget::Off, None),
            (None, AudioChoice::Local) => (WireAudioTarget::ToPeer, None),
            (None, AudioChoice::Peer) => (WireAudioTarget::FromPeer, None),
        };
        AudioState {
            target,
            from_phone,
            to_peer_available: connected && self.local_audio_available,
            from_peer_available: connected && self.peer_audio_available,
        }
    }

    fn build_snapshot(&self, revision: u64) -> Snapshot {
        let connected = self.link == LinkState::Connected;
        let millis = |rtt: Duration| u32::try_from(rtt.as_millis()).unwrap_or(u32::MAX);
        let mut phones: Vec<PhoneState> = self
            .connected_phones
            .iter()
            .map(|phone| PhoneState {
                fingerprint: phone.fingerprint.clone(),
                name: phone.name.clone(),
                connected: true,
                round_trip_ms: phone.round_trip.map(millis),
                accepts_audio: phone.accepts_audio_invite,
                viewing: phone.view.is_some(),
                controlling: phone.view == Some(true),
                files: phone
                    .grants
                    .iter()
                    .any(|grant| grant == edge_crypto::GRANT_FILES),
                media: phone
                    .grants
                    .iter()
                    .any(|grant| grant == edge_crypto::GRANT_MEDIA),
                now_playing: phone.now_playing.clone(),
            })
            .collect();
        for name in &self.paired_phone_names {
            if !phones.iter().any(|phone| phone.name == *name) {
                phones.push(PhoneState {
                    fingerprint: String::new(),
                    name: name.clone(),
                    connected: false,
                    round_trip_ms: None,
                    accepts_audio: false,
                    viewing: false,
                    controlling: false,
                    files: false,
                    media: false,
                    now_playing: None,
                });
            }
        }
        phones.sort_by(|a, b| a.name.cmp(&b.name));

        Snapshot {
            revision,
            state: self.link,
            summary: self.summary(),
            local_name: self.local_device_name.clone(),
            peer_name: self
                .peer_device_name
                .clone()
                .or_else(|| self.connected_peer.clone()),
            round_trip_ms: self.round_trip.filter(|_| connected).map(millis),
            controller: if self.local_is_controller {
                Controller::Local
            } else {
                Controller::Peer
            },
            can_switch_controller: connected && self.role_switch_available,
            switching_controller: self.role_switching,
            input_forwarding: self.input_forwarding_enabled,
            remote_input_active: connected && (self.kvm_input_active || self.role_switching),
            audio: self.audio_state(),
            pairing_armed: self.pairing_armed,
            phones_supported: self.phone_requests.is_some(),
            phones,
            last_error: self.last_error.clone(),
            capabilities: Capabilities {
                phones: self.phone_requests.is_some(),
                notifications: self.notifications_enabled,
                autostart: true,
                listens: true,
                view_host: false,
            },
            diagnostics: [
                ("transport", self.transport.clone()),
                ("input backend", self.backend.clone()),
                ("connections", self.connections.to_string()),
                ("input events", self.input_events.to_string()),
                ("clipboard events", self.clipboard_events.to_string()),
            ]
            .into_iter()
            .map(|(key, value)| Diagnostic {
                key: key.to_string(),
                value,
            })
            .collect(),
        }
    }
}

struct Inner {
    state: Mutex<HubState>,
    live: LiveCounters,
    /// `None` after `shutdown()`, closing all `watch::Receiver<Snapshot>`
    /// subscribers so control clients receive `Event::Stopping`.
    watch_tx: Mutex<Option<watch::Sender<Snapshot>>>,
    latest: Mutex<Snapshot>,
    commands: mpsc::UnboundedSender<ReceiverCommand>,
}

#[derive(Clone)]
pub(crate) struct ReceiverHub {
    inner: Arc<Inner>,
}

impl ReceiverHub {
    pub fn new(config: HubConfig) -> (Self, mpsc::UnboundedReceiver<ReceiverCommand>) {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let state = HubState::new(config);
        let initial = state.build_snapshot(state.revision);
        let (watch_tx, _) = watch::channel(initial.clone());
        let inner = Arc::new(Inner {
            state: Mutex::new(state),
            live: LiveCounters::new(),
            watch_tx: Mutex::new(Some(watch_tx)),
            latest: Mutex::new(initial),
            commands,
        });
        if tokio::runtime::Handle::try_current().is_ok() {
            spawn_live_updates(Arc::downgrade(&inner));
        }
        (Self { inner }, command_rx)
    }

    pub fn subscribe(&self) -> watch::Receiver<Snapshot> {
        let guard = self
            .inner
            .watch_tx
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(tx) = guard.as_ref() {
            tx.subscribe()
        } else {
            let latest = self.snapshot();
            let (_tx, rx) = watch::channel(latest);
            rx
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.inner
            .latest
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    pub fn remote_input_busy(&self) -> bool {
        self.inner
            .latest
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remote_input_active
    }

    pub fn received_dir(&self) -> Option<PathBuf> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .received_dir
            .clone()
    }

    pub fn phone_requests(&self) -> Option<mpsc::UnboundedSender<PhoneRequest>> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .phone_requests
            .clone()
    }

    /// Closes the snapshot watch channel so subscribed control clients and the
    /// optional tray adapter observe shutdown cleanly.
    pub fn shutdown(&self) {
        self.inner
            .watch_tx
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
    }

    pub fn command(&self, command: ReceiverCommand) {
        let _ = self.inner.commands.send(command);
    }

    pub fn set_input_forwarding(&self, enabled: bool) -> Result<(), CommandError> {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.link != LinkState::Connected {
            return Err(CommandError::Unavailable("no computer is connected"));
        }
        drop(state);
        let _ = self
            .inner
            .commands
            .send(ReceiverCommand::SetInputForwarding(enabled));
        Ok(())
    }

    pub fn set_controller(&self, controller: Controller) -> Result<(), CommandError> {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let can_switch = state.link == LinkState::Connected && state.role_switch_available;
        if !can_switch {
            return Err(CommandError::Unavailable(
                "control can't be handed over right now",
            ));
        }
        if state.role_switching {
            return Err(CommandError::Busy("control is already changing hands"));
        }
        drop(state);
        let choice = match controller {
            Controller::Local => ControllerChoice::Local,
            Controller::Peer => ControllerChoice::Peer,
        };
        let _ = self
            .inner
            .commands
            .send(ReceiverCommand::SetController(choice));
        Ok(())
    }

    /// Stops whatever else is playing, then starts `target`.
    pub fn choose_audio(&self, target: WireAudioTarget) {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let requests = state.phone_requests.clone();
        for phone in &state.connected_phones {
            let keep = matches!(
                &target,
                WireAudioTarget::ToPhone { fingerprint } if *fingerprint == phone.fingerprint
            );
            if phone.audio.is_some() && !keep {
                if let Some(requests) = &requests {
                    let _ = requests.send(PhoneRequest::Audio {
                        fingerprint: phone.fingerprint.clone(),
                        direction: None,
                    });
                }
            }
        }
        match target {
            WireAudioTarget::ToPeer => {
                let _ = self
                    .inner
                    .commands
                    .send(ReceiverCommand::SetAudio(AudioChoice::Local));
            }
            WireAudioTarget::FromPeer => {
                let _ = self
                    .inner
                    .commands
                    .send(ReceiverCommand::SetAudio(AudioChoice::Peer));
            }
            WireAudioTarget::ToPhone { fingerprint } => {
                if state.audio_choice != AudioChoice::Off {
                    let _ = self
                        .inner
                        .commands
                        .send(ReceiverCommand::SetAudio(AudioChoice::Off));
                }
                if let Some(requests) = &requests {
                    let _ = requests.send(PhoneRequest::Audio {
                        fingerprint,
                        direction: Some(AudioDirection::ToPhone),
                    });
                }
            }
            WireAudioTarget::Off => {
                let _ = self
                    .inner
                    .commands
                    .send(ReceiverCommand::SetAudio(AudioChoice::Off));
            }
        }
    }

    pub fn set_received_dir(&self, dir: PathBuf) {
        self.mutate(|state| state.received_dir = Some(dir));
    }

    pub fn set_phone_requests(&self, requests: mpsc::UnboundedSender<PhoneRequest>) {
        self.mutate(|state| state.phone_requests = Some(requests));
    }

    pub fn set_notifications_enabled(&self, enabled: bool) {
        self.mutate(|state| state.notifications_enabled = enabled);
    }

    pub fn set_paired_phones(&self, names: Vec<String>) {
        self.mutate(|state| state.paired_phone_names = names);
    }

    pub fn listening(&self) {
        self.set_round_trip(None);
        self.mutate(|state| {
            state.link = LinkState::Listening;
            state.connected_peer = None;
            state.round_trip = None;
            state.last_error = None;
        });
    }

    pub fn pairing_armed(&self, armed: bool) {
        self.mutate(|state| state.pairing_armed = armed);
    }

    pub fn connected(&self, peer: String) {
        self.set_round_trip(None);
        let input_events = self.inner.live.input_events.load(Ordering::Relaxed);
        let clipboard_events = self.inner.live.clipboard_events.load(Ordering::Relaxed);
        self.mutate(|state| {
            state.link = LinkState::Connected;
            state.connected_peer = Some(peer);
            state.round_trip = None;
            state.connections = state.connections.saturating_add(1);
            state.input_events = input_events;
            state.clipboard_events = clipboard_events;
            state.last_error = None;
        });
    }

    pub fn disconnected(&self, error: Option<String>) {
        self.set_round_trip(None);
        let input_events = self.inner.live.input_events.load(Ordering::Relaxed);
        let clipboard_events = self.inner.live.clipboard_events.load(Ordering::Relaxed);
        self.mutate(|state| {
            state.link = if error.is_some() {
                LinkState::Error
            } else {
                LinkState::Listening
            };
            state.connected_peer = None;
            state.round_trip = None;
            state.input_events = input_events;
            state.clipboard_events = clipboard_events;
            state.last_error = error;
        });
    }

    pub fn disconnected_by_user(&self) {
        self.set_round_trip(None);
        let input_events = self.inner.live.input_events.load(Ordering::Relaxed);
        let clipboard_events = self.inner.live.clipboard_events.load(Ordering::Relaxed);
        self.mutate(|state| {
            state.link = LinkState::Paused;
            state.connected_peer = None;
            state.round_trip = None;
            state.input_events = input_events;
            state.clipboard_events = clipboard_events;
            state.last_error = None;
        });
    }

    pub fn input_event(&self) {
        self.inner.live.input_events.fetch_add(1, Ordering::Relaxed);
        self.inner.live.dirty.store(true, Ordering::Release);
    }

    pub fn clipboard_event(&self) {
        self.inner
            .live
            .clipboard_events
            .fetch_add(1, Ordering::Relaxed);
        self.inner.live.dirty.store(true, Ordering::Release);
    }

    pub fn peer_round_trip(&self, round_trip: Option<Duration>) {
        let shown = self.inner.live.round_trip();
        if shown.map(|rtt| rtt.as_millis()) == round_trip.map(|rtt| rtt.as_millis()) {
            return;
        }
        let mut shown_at = self
            .inner
            .live
            .round_trip_shown_at
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let due = shown.is_none() || shown_at.is_none_or(|at| at.elapsed() >= ROUND_TRIP_REFRESH);
        if due {
            *shown_at = Some(std::time::Instant::now());
            self.set_round_trip(round_trip);
            self.inner.live.dirty.store(true, Ordering::Release);
        }
    }

    fn set_round_trip(&self, round_trip: Option<Duration>) {
        let micros = round_trip.map_or(NO_ROUND_TRIP, |rtt| {
            u64::try_from(rtt.as_micros()).unwrap_or(NO_ROUND_TRIP - 1)
        });
        self.inner
            .live
            .round_trip_micros
            .store(micros, Ordering::Relaxed);
    }

    pub fn input_forwarding(&self, enabled: bool) {
        self.mutate(|state| state.input_forwarding_enabled = enabled);
    }

    pub fn session_paused(&self, paused: bool) {
        self.mutate(|state| {
            state.link = if paused {
                LinkState::Paused
            } else {
                LinkState::Connected
            };
            state.role_switching = false;
            state.last_error = None;
        });
    }

    pub fn audio_route(&self, choice: AudioChoice, local_available: bool, peer_available: bool) {
        self.mutate(|state| {
            state.audio_choice = choice;
            state.local_audio_available = local_available;
            state.peer_audio_available = peer_available;
        });
    }

    /// A KVM role assignment is not an active capture. Phones only yield while
    /// capture/input is actually entered or a role switch is in progress.
    pub fn input_activity(&self, active: bool) {
        self.mutate(|state| state.kvm_input_active = active);
    }

    pub fn role_assignment(
        &self,
        local_device_name: String,
        peer_device_name: String,
        local_is_controller: bool,
        available: bool,
    ) {
        self.mutate(|state| {
            state.local_device_name = Some(local_device_name);
            state.peer_device_name = Some(peer_device_name);
            state.local_is_controller = local_is_controller;
            state.role_switch_available = available;
            state.role_switching = false;
            state.last_error = None;
        });
    }

    pub fn role_switching(&self, switching: bool) {
        self.mutate(|state| state.role_switching = switching);
    }

    pub fn role_failure(&self, error: String) {
        self.mutate(|state| {
            state.role_switching = false;
            state.last_error = Some(error);
        });
    }

    pub fn error(&self, error: String) {
        self.set_round_trip(None);
        self.mutate(|state| {
            state.link = LinkState::Error;
            state.connected_peer = None;
            state.round_trip = None;
            state.last_error = Some(error);
        });
    }

    pub fn phone_connected(
        &self,
        fingerprint: String,
        name: String,
        accepts_audio_invite: bool,
        grants: Vec<String>,
    ) {
        self.mutate(|state| {
            state
                .connected_phones
                .retain(|phone| phone.fingerprint != fingerprint);
            state.connected_phones.push(ConnectedPhone {
                fingerprint,
                name,
                round_trip: None,
                audio: None,
                accepts_audio_invite,
                grants,
                view: None,
                now_playing: None,
            });
            state.connected_phones.sort_by(|a, b| a.name.cmp(&b.name));
        });
    }

    pub fn phone_round_trip(&self, fingerprint: &str, round_trip: Duration) {
        self.mutate(|state| {
            if let Some(phone) = state.phone_mut(fingerprint) {
                phone.round_trip = Some(round_trip);
            }
        });
    }

    pub fn phone_audio(&self, fingerprint: &str, audio: Option<AudioDirection>) {
        self.mutate(|state| {
            if let Some(phone) = state.phone_mut(fingerprint) {
                phone.audio = audio;
            }
        });
    }

    pub fn phone_grants(&self, fingerprint: &str, grants: Vec<String>) {
        self.mutate(|state| {
            if let Some(phone) = state.phone_mut(fingerprint) {
                phone.grants = grants;
            }
        });
    }

    pub fn phone_view(&self, fingerprint: &str, view: Option<bool>) {
        self.mutate(|state| {
            if let Some(phone) = state.phone_mut(fingerprint) {
                phone.view = view;
            }
        });
    }

    pub fn phone_now_playing(&self, fingerprint: &str, now_playing: Option<PhoneNowPlaying>) {
        self.mutate(|state| {
            if let Some(phone) = state.phone_mut(fingerprint) {
                phone.now_playing = now_playing;
            }
        });
    }

    pub fn phone_disconnected(&self, fingerprint: &str) {
        self.mutate(|state| {
            state
                .connected_phones
                .retain(|phone| phone.fingerprint != fingerprint);
        });
    }

    fn mutate(&self, f: impl FnOnce(&mut HubState)) {
        mutate_inner(&self.inner, f);
    }
}

fn mutate_inner(inner: &Inner, f: impl FnOnce(&mut HubState)) {
    let mut state = inner
        .state
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    f(&mut state);
    let candidate = state.build_snapshot(state.revision);
    let mut latest = inner
        .latest
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    // Compare ignoring revision so no-op mutations don't bump revision or wake subscribers.
    let mut previous = latest.clone();
    previous.revision = candidate.revision;
    if previous == candidate {
        return;
    }
    state.revision = state.revision.saturating_add(1);
    let mut next = candidate;
    next.revision = state.revision;
    *latest = next.clone();
    drop(latest);
    // Publish while still holding `state` so concurrent mutations cannot
    // deliver snapshots out of revision order, and use `send_replace` so
    // headless mode (0 subscribers) still stores the latest snapshot.
    if let Some(tx) = inner
        .watch_tx
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .as_ref()
    {
        let _ = tx.send_replace(next);
    }
    drop(state);
}

fn spawn_live_updates(weak: Weak<Inner>) {
    tokio::spawn(async move {
        let mut interval = time::interval(LIVE_UPDATE_INTERVAL);
        interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let Some(inner) = weak.upgrade() else {
                break;
            };
            if !inner.live.dirty.swap(false, Ordering::AcqRel) {
                continue;
            }
            let input_events = inner.live.input_events.load(Ordering::Relaxed);
            let clipboard_events = inner.live.clipboard_events.load(Ordering::Relaxed);
            let round_trip = inner.live.round_trip();
            mutate_inner(&inner, |state| {
                state.input_events = input_events;
                state.clipboard_events = clipboard_events;
                if state.link == LinkState::Connected {
                    state.round_trip = round_trip;
                }
            });
        }
    });
}

pub(crate) fn format_round_trip(round_trip: Duration) -> String {
    match round_trip.as_millis() {
        0 => "<1 ms".to_string(),
        millis => format!("{millis} ms"),
    }
}

fn shorten(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_hub() -> (ReceiverHub, mpsc::UnboundedReceiver<ReceiverCommand>) {
        ReceiverHub::new(HubConfig {
            transport: "Listen: 0.0.0.0:42420".into(),
            backend: "hyprland".into(),
            pairing_armed: false,
            notifications_enabled: true,
        })
    }

    #[test]
    fn remote_input_busy_tracks_kvm_input_and_role_switching_independently() {
        let (hub, _) = test_hub();
        hub.connected("Main PC".into());
        hub.role_assignment("Lua".into(), "Main PC".into(), false, true);
        assert!(!hub.remote_input_busy());

        // Regression test: setting role_switching first must NOT prevent
        // input_activity(true) from recording kvm_input_active.
        hub.role_switching(true);
        assert!(hub.remote_input_busy());
        hub.input_activity(true);
        hub.role_switching(false);
        assert!(
            hub.remote_input_busy(),
            "kvm_input_active must remain true after role_switching clears"
        );
        hub.input_activity(false);
        assert!(!hub.remote_input_busy());
    }

    #[test]
    fn choose_audio_enforces_exclusivity_across_pc_and_phones() {
        let (hub, mut commands) = test_hub();
        let (req_tx, mut requests) = mpsc::unbounded_channel();
        hub.set_phone_requests(req_tx);
        hub.connected("Main PC".into());
        hub.audio_route(AudioChoice::Local, true, true);
        hub.phone_connected("phone-key".into(), "Pixel".into(), true, Vec::new());

        hub.choose_audio(WireAudioTarget::ToPhone {
            fingerprint: "phone-key".into(),
        });
        assert!(matches!(
            commands.try_recv(),
            Ok(ReceiverCommand::SetAudio(AudioChoice::Off))
        ));
        assert!(matches!(
            requests.try_recv(),
            Ok(PhoneRequest::Audio {
                fingerprint,
                direction: Some(AudioDirection::ToPhone),
            }) if fingerprint == "phone-key"
        ));

        hub.phone_audio("phone-key", Some(AudioDirection::FromPhone));
        hub.choose_audio(WireAudioTarget::FromPeer);
        assert!(matches!(
            requests.try_recv(),
            Ok(PhoneRequest::Audio {
                direction: None,
                ..
            })
        ));
        assert!(matches!(
            commands.try_recv(),
            Ok(ReceiverCommand::SetAudio(AudioChoice::Peer))
        ));
    }

    #[test]
    fn snapshot_merges_connected_and_offline_paired_phones_and_bumps_revision() {
        let (hub, _) = test_hub();
        let rev0 = hub.snapshot().revision;
        assert_eq!(rev0, 1);

        hub.set_paired_phones(vec!["Zeta".into(), "Alpha".into()]);
        let snap1 = hub.snapshot();
        assert_eq!(snap1.revision, 2);
        assert_eq!(snap1.phones.len(), 2);
        assert_eq!(snap1.phones[0].name, "Alpha");
        assert!(!snap1.phones[0].connected);

        // No-op mutation must not bump revision.
        hub.set_paired_phones(vec!["Zeta".into(), "Alpha".into()]);
        assert_eq!(hub.snapshot().revision, 2);

        // Connecting Alpha replaces its offline placeholder with live state.
        hub.phone_connected(
            "fp-alpha".into(),
            "Alpha".into(),
            true,
            vec!["media".into()],
        );
        let snap2 = hub.snapshot();
        assert_eq!(snap2.revision, 3);
        assert_eq!(snap2.phones.len(), 2);
        assert!(snap2.phones[0].connected);
        assert_eq!(snap2.phones[0].fingerprint, "fp-alpha");
        assert!(snap2.phones[0].media);
        assert!(!snap2.phones[1].connected);
    }

    #[test]
    fn command_preconditions_enforced_on_hub() {
        let (hub, mut commands) = test_hub();
        assert_eq!(
            hub.set_input_forwarding(false),
            Err(CommandError::Unavailable("no computer is connected"))
        );
        assert_eq!(
            hub.set_controller(Controller::Local),
            Err(CommandError::Unavailable(
                "control can't be handed over right now"
            ))
        );

        hub.connected("Main PC".into());
        hub.role_assignment("Lua".into(), "Main PC".into(), false, true);
        hub.set_input_forwarding(false).unwrap();
        assert!(matches!(
            commands.try_recv(),
            Ok(ReceiverCommand::SetInputForwarding(false))
        ));

        hub.role_switching(true);
        assert_eq!(
            hub.set_controller(Controller::Local),
            Err(CommandError::Busy("control is already changing hands"))
        );

        hub.role_switching(false);
        hub.set_controller(Controller::Local).unwrap();
        assert!(matches!(
            commands.try_recv(),
            Ok(ReceiverCommand::SetController(ControllerChoice::Local))
        ));
    }

    #[tokio::test]
    async fn shutdown_closes_snapshot_subscribers() {
        let (hub, _) = test_hub();
        let mut rx = hub.subscribe();
        hub.shutdown();
        assert!(rx.changed().await.is_err());
    }

    #[test]
    fn headless_subscription_sees_mutations_made_before_first_subscriber() {
        let (hub, _) = test_hub();
        // Zero subscribers exist while mutations happen (headless --no-tray mode).
        hub.connected("Main PC".into());
        hub.input_activity(true);

        let rx = hub.subscribe();
        let snap = rx.borrow().clone();
        assert_eq!(snap.state, LinkState::Connected);
        assert_eq!(snap.peer_name.as_deref(), Some("Main PC"));
        assert!(snap.remote_input_active);
        assert_eq!(snap.revision, hub.snapshot().revision);
    }
}
