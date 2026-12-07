//! The phone's media players on this computer (media remote M4,
//! `media-remote-reverse-v1`).
//!
//! Each player the phone reports is published on the session bus as
//! `org.mpris.MediaPlayer2.hyprkvm.phone_<n>`, so `playerctl`, desktop shells
//! and the keyboard's media keys show and control it. The MPRIS watcher
//! (`media_mpris`) ignores these names, so they never go back to a phone.
//!
//! The phone holds the truth: setting a property here sends a command, and
//! the new value appears only when the phone reports it.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Once,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use edge_protocol::{
    Frame, MEDIA_ARTWORK_MAX_BYTES, MediaCommandError, MediaCommandKind, MediaLoop,
    MediaPlaybackStatus, MediaPlayer, MediaPlayerState, MediaSubscription, PhoneEvent,
};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use zbus::{
    Connection,
    connection::Builder,
    fdo, interface,
    object_server::SignalEmitter,
    zvariant::{ObjectPath, OwnedValue, Value},
};

const PATH: &str = "/org/mpris/MediaPlayer2";
const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// Must stay under the watcher's ignored prefix.
const NAME_PREFIX: &str = "org.mpris.MediaPlayer2.hyprkvm.phone_";
const TRACK_PREFIX: &str = "/org/hyprkvm/phone/track/";
const NO_TRACK: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";
/// Finished thumbnails kept on disk per phone.
const ART_KEPT: usize = 16;
/// A reported position this far from the extrapolated one is a seek.
const SEEK_JUMP: Duration = Duration::from_secs(1);

static NEXT_NAME: AtomicU64 = AtomicU64::new(1);
static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

/// Where phone players are published.
#[derive(Debug, Clone)]
pub(crate) struct Publishing {
    pub bus: PublishBus,
    /// Thumbnails go in a directory of their own under here.
    pub art_root: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) enum PublishBus {
    Session,
    /// Tests: a private bus.
    #[cfg_attr(not(test), allow(dead_code))]
    Address(String),
}

impl Publishing {
    /// The session bus, with thumbnails under `$XDG_RUNTIME_DIR`. `None`
    /// without a runtime directory.
    pub fn session() -> Option<Self> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
        Some(Self {
            bus: PublishBus::Session,
            art_root: PathBuf::from(runtime).join("edge-kvm/phone-media"),
        })
    }
}

/// The subscription a computer sends: state changes only. MPRIS clients read
/// the position on demand, and it is extrapolated here.
pub(crate) fn subscribe_frame(on: bool) -> Frame {
    Frame::Phone(PhoneEvent::MediaSubscribe {
        mode: if on {
            MediaSubscription::Background
        } else {
            MediaSubscription::Off
        },
    })
}

/// One player, as its D-Bus interfaces see it.
struct PlayerData {
    identity: String,
    /// The app, as the phone names it.
    app: String,
    state: Option<MediaPlayerState>,
    /// When `state` arrived; its position is as of then.
    received: Instant,
    /// `file://` URL of the finished thumbnail.
    art_url: Option<String>,
}

impl PlayerData {
    fn status(&self) -> &'static str {
        match self.state.as_ref().map(|state| state.status) {
            Some(MediaPlaybackStatus::Playing) => "Playing",
            Some(MediaPlaybackStatus::Paused) => "Paused",
            Some(MediaPlaybackStatus::Stopped) | None => "Stopped",
        }
    }

    fn position_us(&self, now: Instant) -> u64 {
        let Some(state) = &self.state else { return 0 };
        let mut position = state.position_us;
        if state.status == MediaPlaybackStatus::Playing && state.rate_permille > 0 {
            let elapsed = now.saturating_duration_since(self.received).as_micros();
            let advanced = elapsed * u128::from(state.rate_permille) / 1000;
            position = position.saturating_add(u64::try_from(advanced).unwrap_or(u64::MAX));
        }
        match state.length_us {
            Some(length) if length > 0 => position.min(length),
            _ => position,
        }
    }

    fn track_path(&self) -> String {
        match &self.state {
            Some(state) => format!("{TRACK_PREFIX}{}", state.track_token),
            None => NO_TRACK.to_string(),
        }
    }

    fn metadata(&self) -> HashMap<String, OwnedValue> {
        let mut metadata = HashMap::new();
        let path = ObjectPath::try_from(self.track_path()).expect("a valid object path");
        metadata.insert("mpris:trackid".into(), owned(Value::from(path)));
        let Some(state) = &self.state else {
            return metadata;
        };
        if let Some(length) = state.length_us {
            metadata.insert(
                "mpris:length".into(),
                owned(Value::from(i64::try_from(length).unwrap_or(i64::MAX))),
            );
        }
        if !state.title.is_empty() {
            metadata.insert(
                "xesam:title".into(),
                owned(Value::from(state.title.clone())),
            );
        }
        if !state.artists.is_empty() {
            metadata.insert(
                "xesam:artist".into(),
                owned(Value::from(state.artists.clone())),
            );
        }
        if !state.album.is_empty() {
            metadata.insert(
                "xesam:album".into(),
                owned(Value::from(state.album.clone())),
            );
        }
        if let Some(url) = &self.art_url {
            metadata.insert("mpris:artUrl".into(), owned(Value::from(url.clone())));
        }
        metadata
    }

    fn caps(&self) -> edge_protocol::MediaCapabilities {
        self.state
            .as_ref()
            .map(|state| state.capabilities)
            .unwrap_or_default()
    }

    fn loop_status(&self) -> &'static str {
        match self.state.as_ref().and_then(|state| state.loop_mode) {
            Some(MediaLoop::Track) => "Track",
            Some(MediaLoop::Playlist) => "Playlist",
            Some(MediaLoop::None) | None => "None",
        }
    }

    fn volume(&self) -> f64 {
        self.state
            .as_ref()
            .and_then(|state| state.volume_permille)
            .map_or(1.0, |volume| f64::from(volume.min(1000)) / 1000.0)
    }

    fn rate(&self) -> f64 {
        match self.state.as_ref().map(|state| state.rate_permille) {
            Some(rate) if rate > 0 => f64::from(rate) / 1000.0,
            _ => 1.0,
        }
    }

    /// The Player properties that change with state, for `PropertiesChanged`.
    fn signalled(&self) -> HashMap<String, OwnedValue> {
        let caps = self.caps();
        let mut properties = HashMap::new();
        let mut put = |name: &str, value: Value| {
            properties.insert(name.to_string(), owned(value));
        };
        put("PlaybackStatus", Value::from(self.status()));
        put("Metadata", Value::from(self.metadata()));
        put("Rate", Value::from(self.rate()));
        put("Volume", Value::from(self.volume()));
        put("LoopStatus", Value::from(self.loop_status()));
        put(
            "Shuffle",
            Value::from(self.state.as_ref().and_then(|s| s.shuffle).unwrap_or(false)),
        );
        put("CanPlay", Value::from(caps.play));
        put("CanPause", Value::from(caps.pause));
        put("CanGoNext", Value::from(caps.next));
        put("CanGoPrevious", Value::from(caps.previous));
        put("CanSeek", Value::from(caps.seek));
        properties
    }
}

fn owned(value: Value<'_>) -> OwnedValue {
    OwnedValue::try_from(value).expect("plain values have no file descriptors")
}

type Shared = Arc<Mutex<PlayerData>>;
type Commands = mpsc::UnboundedSender<(u64, MediaCommandKind)>;

fn lock(data: &Shared) -> std::sync::MutexGuard<'_, PlayerData> {
    data.lock().unwrap_or_else(|poison| poison.into_inner())
}

struct Root {
    data: Shared,
}

#[interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {}

    fn quit(&self) {}

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn identity(&self) -> String {
        lock(&self.data).identity.clone()
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Player {
    player_id: u64,
    data: Shared,
    commands: Commands,
}

impl Player {
    fn send(&self, command: MediaCommandKind) {
        // The session is gone if this fails, and the name with it.
        let _ = self.commands.send((self.player_id, command));
    }

    fn not_supported(what: &str) -> fdo::Error {
        fdo::Error::NotSupported(format!("the phone's player can't {what}"))
    }
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn next(&self) {
        if lock(&self.data).caps().next {
            self.send(MediaCommandKind::Next);
        }
    }

    fn previous(&self) {
        if lock(&self.data).caps().previous {
            self.send(MediaCommandKind::Previous);
        }
    }

    fn pause(&self) {
        if lock(&self.data).caps().pause {
            self.send(MediaCommandKind::Pause);
        }
    }

    /// Resolved here: the phone gets an explicit Play or Pause.
    fn play_pause(&self) {
        let (playing, caps) = {
            let data = lock(&self.data);
            (data.status() == "Playing", data.caps())
        };
        if playing && caps.pause {
            self.send(MediaCommandKind::Pause);
        } else if !playing && caps.play {
            self.send(MediaCommandKind::Play);
        }
    }

    /// There is no Stop on the wire; pausing is the closest.
    fn stop(&self) {
        self.pause();
    }

    fn play(&self) {
        if lock(&self.data).caps().play {
            self.send(MediaCommandKind::Play);
        }
    }

    /// Relative, in microseconds. Past the end goes to the next track, as
    /// MPRIS says.
    fn seek(&self, offset: i64) {
        let command = {
            let data = lock(&self.data);
            let Some(state) = data.state.as_ref().filter(|state| state.capabilities.seek) else {
                return;
            };
            let target = i128::from(data.position_us(Instant::now())) + i128::from(offset);
            let target = u64::try_from(target.max(0)).unwrap_or(u64::MAX);
            match state.length_us {
                Some(length) if length > 0 && target > length => {
                    state.capabilities.next.then_some(MediaCommandKind::Next)
                }
                _ => Some(MediaCommandKind::SeekTo {
                    track_token: state.track_token,
                    position_us: target,
                }),
            }
        };
        if let Some(command) = command {
            self.send(command);
        }
    }

    /// Ignored unless `track_id` is the current track, as MPRIS says.
    fn set_position(&self, track_id: ObjectPath<'_>, position: i64) {
        let command = {
            let data = lock(&self.data);
            let Some(state) = data.state.as_ref().filter(|state| state.capabilities.seek) else {
                return;
            };
            let Ok(position) = u64::try_from(position) else {
                return;
            };
            if track_id.as_str() != data.track_path()
                || state.length_us.is_some_and(|length| position > length)
            {
                return;
            }
            MediaCommandKind::SeekTo {
                track_token: state.track_token,
                position_us: position,
            }
        };
        self.send(command);
    }

    fn open_uri(&self, _uri: &str) -> fdo::Result<()> {
        Err(Self::not_supported("open addresses"))
    }

    #[zbus(property)]
    fn playback_status(&self) -> String {
        lock(&self.data).status().to_string()
    }

    #[zbus(property)]
    fn loop_status(&self) -> String {
        lock(&self.data).loop_status().to_string()
    }

    #[zbus(property)]
    fn set_loop_status(&mut self, value: String) -> fdo::Result<()> {
        if !lock(&self.data).caps().loop_mode {
            return Err(Self::not_supported("repeat"));
        }
        let mode = match value.as_str() {
            "None" => MediaLoop::None,
            "Track" => MediaLoop::Track,
            "Playlist" => MediaLoop::Playlist,
            _ => {
                return Err(fdo::Error::InvalidArgs(format!(
                    "unknown loop status {value}"
                )));
            }
        };
        self.send(MediaCommandKind::SetLoop(mode));
        Ok(())
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        lock(&self.data).rate()
    }

    /// Rates other than the phone's aren't offered (the range is 1.0–1.0).
    #[zbus(property)]
    fn set_rate(&mut self, _rate: f64) {}

    #[zbus(property)]
    fn shuffle(&self) -> bool {
        lock(&self.data)
            .state
            .as_ref()
            .and_then(|state| state.shuffle)
            .unwrap_or(false)
    }

    #[zbus(property)]
    fn set_shuffle(&mut self, on: bool) -> fdo::Result<()> {
        if !lock(&self.data).caps().shuffle {
            return Err(Self::not_supported("shuffle"));
        }
        self.send(MediaCommandKind::SetShuffle(on));
        Ok(())
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        lock(&self.data).metadata()
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        lock(&self.data).volume()
    }

    #[zbus(property)]
    fn set_volume(&mut self, volume: f64) -> fdo::Result<()> {
        if !lock(&self.data).caps().volume {
            return Err(Self::not_supported("change volume"));
        }
        if !volume.is_finite() {
            return Err(fdo::Error::InvalidArgs("volume must be a number".into()));
        }
        let permille = (volume.clamp(0.0, 1.0) * 1000.0).round() as u16;
        self.send(MediaCommandKind::SetVolume(permille));
        Ok(())
    }

    /// Read on demand; MPRIS never signals ordinary progress.
    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        let position = lock(&self.data).position_us(Instant::now());
        i64::try_from(position).unwrap_or(i64::MAX)
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        lock(&self.data).caps().next
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        lock(&self.data).caps().previous
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        lock(&self.data).caps().play
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        lock(&self.data).caps().pause
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        lock(&self.data).caps().seek
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }

    #[zbus(signal)]
    async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;
}

struct Published {
    /// `None` when the bus couldn't be reached; the player is still tracked
    /// so that isn't retried on every state.
    connection: Option<Connection>,
    data: Shared,
}

/// An artwork thumbnail arriving in chunks.
struct Incoming {
    hash: [u8; 32],
    total: usize,
    bytes: Vec<u8>,
}

/// One phone session's published players.
pub(crate) struct PhonePlayers {
    phone: String,
    publishing: Publishing,
    art_dir: Option<PathBuf>,
    epoch: Option<u64>,
    players: HashMap<u64, Published>,
    incoming: Option<Incoming>,
    /// Finished thumbnails on disk, oldest first: (hash, file URL).
    art: VecDeque<([u8; 32], String)>,
    commands_tx: Commands,
    commands: mpsc::UnboundedReceiver<(u64, MediaCommandKind)>,
    next_request: u64,
    bus_failed: bool,
}

impl PhonePlayers {
    /// `phone` names the players ("Spotify on Pixel").
    pub fn new(phone: &str, publishing: Publishing) -> Self {
        let (commands_tx, commands) = mpsc::unbounded_channel();
        Self {
            phone: phone.to_string(),
            publishing,
            art_dir: None,
            epoch: None,
            players: HashMap::new(),
            incoming: None,
            art: VecDeque::new(),
            commands_tx,
            commands,
            next_request: 0,
            bus_failed: false,
        }
    }

    /// What's playing, for hyprKvm: the player that's playing (the latest
    /// to report, if several are), or else the one that reported last.
    pub fn now_playing(&self) -> Option<edge_control::protocol::PhoneNowPlaying> {
        let mut best: Option<(bool, Instant, u64, &Shared)> = None;
        for (&id, published) in &self.players {
            let data = lock(&published.data);
            let Some(state) = &data.state else { continue };
            let key = (state.status == MediaPlaybackStatus::Playing, data.received);
            if best.as_ref().is_none_or(|(playing, at, ..)| key > (*playing, *at)) {
                best = Some((key.0, key.1, id, &published.data));
            }
        }
        let (_, _, player_id, data) = best?;
        let data = lock(data);
        let state = data.state.as_ref()?;
        Some(edge_control::protocol::PhoneNowPlaying {
            player_id,
            app: data.app.clone(),
            title: state.title.clone(),
            artist: state.artists.join(", "),
            playing: state.status == MediaPlaybackStatus::Playing,
            can_play: state.capabilities.play,
            can_pause: state.capabilities.pause,
            can_next: state.capabilities.next,
            can_previous: state.capabilities.previous,
        })
    }

    /// A control from hyprKvm, sent like one from a desktop client.
    pub fn command(&self, player_id: u64, command: MediaCommandKind) {
        if self.players.contains_key(&player_id) {
            let _ = self.commands_tx.send((player_id, command));
        }
    }

    /// The next control from a desktop client, as a frame for the phone.
    pub async fn next_command(&mut self) -> Frame {
        let (player_id, command) = self
            .commands
            .recv()
            .await
            .expect("the sender lives in self");
        self.next_request += 1;
        Frame::Phone(PhoneEvent::MediaCommand {
            request_id: self.next_request,
            player_id,
            command,
        })
    }

    /// A phone → computer media message.
    pub async fn apply(&mut self, event: PhoneEvent) {
        match event {
            PhoneEvent::MediaSnapshot { epoch, players, .. } => {
                self.snapshot(epoch, players).await;
            }
            PhoneEvent::MediaState { epoch, state } => {
                if self.epoch == Some(epoch) {
                    self.state(state).await;
                }
            }
            PhoneEvent::MediaArtwork {
                hash,
                offset,
                total_bytes,
                bytes,
            } => self.artwork(hash, offset, total_bytes, bytes).await,
            PhoneEvent::MediaCommandResult {
                request_id,
                error: Some(error),
            } => {
                if matches!(
                    error,
                    MediaCommandError::TrackChanged | MediaCommandError::RateLimited
                ) {
                    tracing::debug!(phone = %self.phone, request_id, ?error, "phone media command failed");
                } else {
                    tracing::info!(phone = %self.phone, request_id, ?error, "phone media command failed");
                }
            }
            _ => {}
        }
    }

    async fn snapshot(&mut self, epoch: u64, players: Vec<MediaPlayer>) {
        self.epoch = Some(epoch);
        let listed: Vec<u64> = players.iter().map(|player| player.player_id).collect();
        let gone: Vec<u64> = self
            .players
            .keys()
            .copied()
            .filter(|id| !listed.contains(id))
            .collect();
        for id in gone {
            if let Some(published) = self.players.remove(&id) {
                unpublish(published).await;
            }
        }
        for player in players.into_iter().take(edge_media::MAX_PLAYERS) {
            if self.players.contains_key(&player.player_id) {
                continue;
            }
            let published = self.publish(&player).await;
            self.players.insert(player.player_id, published);
        }
    }

    async fn publish(&mut self, player: &MediaPlayer) -> Published {
        let mut app = player.app_name.clone();
        edge_media::truncate_utf8(&mut app, edge_media::MAX_APP_NAME_BYTES);
        let data = Arc::new(Mutex::new(PlayerData {
            identity: format!("{app} on {}", self.phone),
            app: app.clone(),
            state: None,
            received: Instant::now(),
            art_url: None,
        }));
        let connection = if self.bus_failed {
            None
        } else {
            match self.connect(player.player_id, &data).await {
                Ok(connection) => Some(connection),
                Err(error) => {
                    tracing::warn!(%error, phone = %self.phone, "can't publish the phone's media player");
                    self.bus_failed = true;
                    None
                }
            }
        };
        Published { connection, data }
    }

    async fn connect(&self, player_id: u64, data: &Shared) -> Result<Connection> {
        let name = format!("{NAME_PREFIX}{}", NEXT_NAME.fetch_add(1, Ordering::Relaxed));
        let builder = match &self.publishing.bus {
            PublishBus::Session => Builder::session()?,
            PublishBus::Address(address) => Builder::address(address.as_str())?,
        };
        let connection = builder
            .name(name.as_str())?
            .serve_at(
                PATH,
                Root {
                    data: Arc::clone(data),
                },
            )?
            .serve_at(
                PATH,
                Player {
                    player_id,
                    data: Arc::clone(data),
                    commands: self.commands_tx.clone(),
                },
            )?
            .build()
            .await
            .with_context(|| format!("couldn't own {name}"))?;
        tracing::info!(phone = %self.phone, %name, "published a phone media player");
        Ok(connection)
    }

    async fn state(&mut self, state: MediaPlayerState) {
        let Some(published) = self.players.get(&state.player_id) else {
            return;
        };
        let now = Instant::now();
        let art_url = state.art_hash.and_then(|hash| {
            self.art
                .iter()
                .find(|(done, _)| *done == hash)
                .map(|(_, url)| url.clone())
        });
        let (before, after, seeked) = {
            let mut data = lock(&published.data);
            let before = data.signalled();
            let expected = data.position_us(now);
            let same_track = data
                .state
                .as_ref()
                .is_some_and(|old| old.track_token == state.track_token);
            let jumped = expected.abs_diff(state.position_us) > SEEK_JUMP.as_micros() as u64;
            let seeked = (same_track && jumped).then_some(state.position_us);
            data.state = Some(state);
            data.received = now;
            data.art_url = art_url;
            (before, data.signalled(), seeked)
        };
        if let Some(connection) = &published.connection {
            emit_changes(connection, &before, &after).await;
            if let Some(position) = seeked {
                let position = i64::try_from(position).unwrap_or(i64::MAX);
                emit_seeked(connection, position).await;
            }
        }
    }

    async fn artwork(&mut self, hash: [u8; 32], offset: u32, total: u32, bytes: Vec<u8>) {
        let total = total as usize;
        if offset == 0 {
            if total == 0 || total > MEDIA_ARTWORK_MAX_BYTES {
                tracing::debug!(phone = %self.phone, total, "ignoring oversized phone artwork");
                self.incoming = None;
                return;
            }
            self.incoming = Some(Incoming {
                hash,
                total,
                bytes: Vec::with_capacity(total),
            });
        }
        let Some(incoming) = self.incoming.as_mut() else {
            return;
        };
        if incoming.hash != hash
            || incoming.total != total
            || offset as usize != incoming.bytes.len()
            || incoming.bytes.len() + bytes.len() > total
        {
            // Out of order: drop it. The next track's art starts afresh.
            self.incoming = None;
            return;
        }
        incoming.bytes.extend_from_slice(&bytes);
        if incoming.bytes.len() < total {
            return;
        }
        let Some(incoming) = self.incoming.take() else {
            return;
        };
        if <[u8; 32]>::from(Sha256::digest(&incoming.bytes)) != hash {
            tracing::debug!(phone = %self.phone, "phone artwork didn't match its hash");
            return;
        }
        match self.store_art(hash, incoming.bytes).await {
            Ok(url) => self.art_ready(hash, url).await,
            Err(error) => {
                tracing::debug!(%error, phone = %self.phone, "couldn't keep the phone's artwork")
            }
        }
    }

    /// Re-encodes the thumbnail (desktop image decoders never see the
    /// phone's bytes) and writes it to this session's art directory.
    async fn store_art(&mut self, hash: [u8; 32], bytes: Vec<u8>) -> Result<String> {
        let dir = match &self.art_dir {
            Some(dir) => dir.clone(),
            None => {
                let dir = make_art_dir(&self.publishing.art_root)?;
                self.art_dir = Some(dir.clone());
                dir
            }
        };
        let path = dir.join(format!("{}.jpg", hex::encode(hash)));
        let written = path.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let thumbnail = edge_media::artwork::thumbnail(&bytes)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            write_private(&written, &thumbnail.jpeg)
        })
        .await
        .context("artwork task")??;
        let url = format!("file://{}", path.display());
        self.art.retain(|(done, _)| *done != hash);
        self.art.push_back((hash, url.clone()));
        while self.art.len() > ART_KEPT {
            let Some((old, _)) = self.art.pop_front() else {
                break;
            };
            let in_use = self.players.values().any(|published| {
                lock(&published.data)
                    .state
                    .as_ref()
                    .is_some_and(|state| state.art_hash == Some(old))
            });
            if in_use {
                self.art
                    .push_back((old, format!("file://{}", art_path(&dir, old).display())));
                break;
            }
            let _ = std::fs::remove_file(art_path(&dir, old));
        }
        Ok(url)
    }

    async fn art_ready(&mut self, hash: [u8; 32], url: String) {
        for published in self.players.values() {
            let changed = {
                let mut data = lock(&published.data);
                let wants = data
                    .state
                    .as_ref()
                    .is_some_and(|state| state.art_hash == Some(hash));
                if !wants || data.art_url.as_deref() == Some(url.as_str()) {
                    None
                } else {
                    let before = data.signalled();
                    data.art_url = Some(url.clone());
                    Some((before, data.signalled()))
                }
            };
            if let (Some((before, after)), Some(connection)) = (changed, &published.connection) {
                emit_changes(connection, &before, &after).await;
            }
        }
    }

    /// Unpublishes every player and deletes the thumbnails.
    pub async fn stop(mut self) {
        for (_, published) in self.players.drain() {
            unpublish(published).await;
        }
        // Drop removes the art directory.
    }

    #[cfg(test)]
    fn art_dir(&self) -> Option<&Path> {
        self.art_dir.as_deref()
    }
}

impl Drop for PhonePlayers {
    fn drop(&mut self) {
        if let Some(dir) = &self.art_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

async fn unpublish(published: Published) {
    if let Some(connection) = published.connection {
        // Closing the connection releases the name.
        if let Err(error) = connection.close().await {
            tracing::debug!(%error, "couldn't close a phone player's connection");
        }
    }
}

async fn emit_changes(
    connection: &Connection,
    before: &HashMap<String, OwnedValue>,
    after: &HashMap<String, OwnedValue>,
) {
    let changed: HashMap<&str, &OwnedValue> = after
        .iter()
        .filter(|(name, value)| before.get(*name) != Some(*value))
        .map(|(name, value)| (name.as_str(), value))
        .collect();
    if changed.is_empty() {
        return;
    }
    if let Err(error) = connection
        .emit_signal(
            None::<()>,
            PATH,
            PROPERTIES_INTERFACE,
            "PropertiesChanged",
            &(PLAYER_INTERFACE, changed, Vec::<String>::new()),
        )
        .await
    {
        tracing::debug!(%error, "couldn't signal a phone player's change");
    }
}

async fn emit_seeked(connection: &Connection, position: i64) {
    if let Err(error) = connection
        .emit_signal(None::<()>, PATH, PLAYER_INTERFACE, "Seeked", &(position,))
        .await
    {
        tracing::debug!(%error, "couldn't signal a phone player's seek");
    }
}

fn art_path(dir: &Path, hash: [u8; 32]) -> PathBuf {
    dir.join(format!("{}.jpg", hex::encode(hash)))
}

/// A fresh directory for one session's thumbnails (mode 0700). The first in
/// this process clears what an earlier run left behind.
fn make_art_dir(root: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    static CLEARED: Once = Once::new();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .with_context(|| format!("couldn't create {}", root.display()))?;
    let pid = std::process::id();
    CLEARED.call_once(|| {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let ours = entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(&format!("{pid}-")));
                if !ours {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
    });
    let dir = root.join(format!(
        "{pid}-{}",
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("couldn't create {}", dir.display()))?;
    Ok(dir)
}

/// Written beside, then renamed into place, so a reader never sees half.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let partial = path.with_extension("part");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)?;
    file.write_all(bytes)?;
    drop(file);
    std::fs::rename(&partial, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use edge_protocol::MediaCapabilities;
    use zbus::Proxy;

    use super::*;
    use crate::media_test_support::PrivateBus;

    fn state(player_id: u64, token: u64, status: MediaPlaybackStatus) -> MediaPlayerState {
        MediaPlayerState {
            player_id,
            track_token: token,
            status,
            title: format!("Song {token}"),
            artists: vec!["Band".into()],
            album: "Album".into(),
            length_us: Some(200_000_000),
            position_us: 10_000_000,
            rate_permille: 1000,
            art_hash: None,
            shuffle: None,
            loop_mode: None,
            volume_permille: Some(500),
            capabilities: MediaCapabilities {
                play: true,
                pause: true,
                next: true,
                previous: true,
                seek: true,
                shuffle: false,
                loop_mode: false,
                volume: true,
            },
        }
    }

    fn players_event(names: &[(u64, &str)]) -> PhoneEvent {
        PhoneEvent::MediaSnapshot {
            epoch: 7,
            players: names
                .iter()
                .map(|(id, name)| MediaPlayer {
                    player_id: *id,
                    app_name: (*name).into(),
                })
                .collect(),
            suggested: None,
        }
    }

    async fn published_names(bus: &PrivateBus) -> Vec<String> {
        let connection = bus.connect().await;
        let dbus = zbus::fdo::DBusProxy::new(&connection).await.unwrap();
        let mut names: Vec<String> = dbus
            .list_names()
            .await
            .unwrap()
            .into_iter()
            .map(|name| name.to_string())
            .filter(|name| name.starts_with(NAME_PREFIX))
            .collect();
        names.sort();
        names
    }

    async fn proxy<'a>(connection: &'a Connection, name: &'a str) -> Proxy<'a> {
        Proxy::new(connection, name.to_string(), PATH, PLAYER_INTERFACE)
            .await
            .unwrap()
    }

    fn setup() -> Option<(PrivateBus, tempfile::TempDir, PhonePlayers)> {
        let Some(bus) = PrivateBus::start() else {
            eprintln!("skipping: no dbus-daemon");
            return None;
        };
        let art = tempfile::tempdir().unwrap();
        let players = PhonePlayers::new(
            "Pixel",
            Publishing {
                bus: PublishBus::Address(bus.address().to_string()),
                art_root: art.path().to_path_buf(),
            },
        );
        Some((bus, art, players))
    }

    #[tokio::test]
    async fn now_playing_prefers_the_player_that_plays_and_takes_commands() {
        let Some((_bus, _art, mut players)) = setup() else {
            return;
        };
        assert_eq!(players.now_playing(), None, "nothing before any state");
        players
            .apply(players_event(&[(1, "Spotify"), (2, "YouTube")]))
            .await;
        players
            .apply(PhoneEvent::MediaState {
                epoch: 7,
                state: state(1, 10, MediaPlaybackStatus::Playing),
            })
            .await;
        players
            .apply(PhoneEvent::MediaState {
                epoch: 7,
                state: state(2, 20, MediaPlaybackStatus::Paused),
            })
            .await;
        let now = players.now_playing().unwrap();
        assert_eq!(
            (now.player_id, now.app.as_str(), now.title.as_str(), now.playing),
            (1, "Spotify", "Song 10", true),
            "a playing player beats one that reported later"
        );
        assert_eq!(now.artist, "Band");

        players
            .apply(PhoneEvent::MediaState {
                epoch: 7,
                state: state(1, 10, MediaPlaybackStatus::Paused),
            })
            .await;
        assert_eq!(
            players.now_playing().unwrap().player_id,
            1,
            "with nothing playing, the latest to report"
        );

        players.command(1, MediaCommandKind::Play);
        players.command(9, MediaCommandKind::Play);
        let Frame::Phone(PhoneEvent::MediaCommand {
            player_id, command, ..
        }) = players.next_command().await
        else {
            panic!("expected a media command");
        };
        assert_eq!((player_id, command), (1, MediaCommandKind::Play));
        assert!(
            players.commands.try_recv().is_err(),
            "an unknown player's command is dropped"
        );
    }

    #[tokio::test]
    async fn phone_players_appear_as_mpris_players_and_take_commands() {
        let Some((bus, _art, mut players)) = setup() else {
            return;
        };
        players.apply(players_event(&[(1, "Spotify")])).await;
        players
            .apply(PhoneEvent::MediaState {
                epoch: 7,
                state: state(1, 3, MediaPlaybackStatus::Playing),
            })
            .await;
        let names = published_names(&bus).await;
        assert_eq!(names.len(), 1, "{names:?}");

        let client = bus.connect().await;
        let root = Proxy::new(&client, names[0].clone(), PATH, "org.mpris.MediaPlayer2")
            .await
            .unwrap();
        let identity: String = root.get_property("Identity").await.unwrap();
        assert_eq!(identity, "Spotify on Pixel");
        let player = proxy(&client, &names[0]).await;
        let status: String = player.get_property("PlaybackStatus").await.unwrap();
        assert_eq!(status, "Playing");
        let metadata: HashMap<String, OwnedValue> = player.get_property("Metadata").await.unwrap();
        assert_eq!(
            String::try_from(metadata["xesam:title"].clone()).unwrap(),
            "Song 3"
        );
        let position: i64 = player.get_property("Position").await.unwrap();
        assert!((10_000_000..12_000_000).contains(&position), "{position}");

        // A toggle becomes an explicit Pause while playing.
        let _: () = player.call("PlayPause", &()).await.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(2), players.next_command())
            .await
            .unwrap();
        assert!(matches!(
            frame,
            Frame::Phone(PhoneEvent::MediaCommand {
                player_id: 1,
                command: MediaCommandKind::Pause,
                ..
            })
        ));
        // SetPosition names the track; another track's id is ignored.
        let current = ObjectPath::try_from(format!("{TRACK_PREFIX}3")).unwrap();
        let stale = ObjectPath::try_from(format!("{TRACK_PREFIX}2")).unwrap();
        let _: () = player
            .call("SetPosition", &(stale, 5_000_000_i64))
            .await
            .unwrap();
        let _: () = player
            .call("SetPosition", &(current, 5_000_000_i64))
            .await
            .unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(2), players.next_command())
            .await
            .unwrap();
        assert!(matches!(
            frame,
            Frame::Phone(PhoneEvent::MediaCommand {
                command: MediaCommandKind::SeekTo {
                    track_token: 3,
                    position_us: 5_000_000
                },
                ..
            })
        ));
        // Volume is a command; the property changes when the phone says so.
        player.set_property("Volume", 0.25_f64).await.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(2), players.next_command())
            .await
            .unwrap();
        assert!(matches!(
            frame,
            Frame::Phone(PhoneEvent::MediaCommand {
                command: MediaCommandKind::SetVolume(250),
                ..
            })
        ));
        // Shuffle isn't supported by this player.
        assert!(player.set_property("Shuffle", true).await.is_err());

        // Gone from the snapshot: unpublished.
        players.apply(players_event(&[])).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(published_names(&bus).await.is_empty());
    }

    #[tokio::test]
    async fn stale_epochs_are_ignored_and_stop_unpublishes() {
        let Some((bus, _art, mut players)) = setup() else {
            return;
        };
        players
            .apply(players_event(&[(1, "Podcasts"), (2, "YouTube")]))
            .await;
        assert_eq!(published_names(&bus).await.len(), 2);
        players
            .apply(PhoneEvent::MediaState {
                epoch: 6,
                state: state(1, 1, MediaPlaybackStatus::Playing),
            })
            .await;
        assert!(lock(&players.players[&1].data).state.is_none());
        players.stop().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(published_names(&bus).await.is_empty());
    }

    #[tokio::test]
    async fn a_session_that_just_ends_unpublishes_too() {
        let Some((bus, _art, mut players)) = setup() else {
            return;
        };
        players.apply(players_event(&[(1, "Podcasts")])).await;
        assert_eq!(published_names(&bus).await.len(), 1);
        drop(players);
        for _ in 0..100 {
            if published_names(&bus).await.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the name outlived the session");
    }

    #[tokio::test]
    async fn artwork_is_checked_reencoded_and_named_in_metadata() {
        let Some((bus, art, mut players)) = setup() else {
            return;
        };
        players.apply(players_event(&[(1, "Spotify")])).await;
        let mut jpeg = Vec::new();
        image::RgbImage::from_pixel(64, 64, image::Rgb([200, 30, 30]))
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        let hash: [u8; 32] = Sha256::digest(&jpeg).into();
        let mut with_art = state(1, 1, MediaPlaybackStatus::Paused);
        with_art.art_hash = Some(hash);
        players
            .apply(PhoneEvent::MediaState {
                epoch: 7,
                state: with_art,
            })
            .await;
        // A bad hash is dropped.
        players
            .apply(PhoneEvent::MediaArtwork {
                hash: [9; 32],
                offset: 0,
                total_bytes: jpeg.len() as u32,
                bytes: jpeg.clone(),
            })
            .await;
        assert!(lock(&players.players[&1].data).art_url.is_none());
        // In two chunks.
        let half = jpeg.len() / 2;
        for (offset, bytes) in [(0, &jpeg[..half]), (half, &jpeg[half..])] {
            players
                .apply(PhoneEvent::MediaArtwork {
                    hash,
                    offset: offset as u32,
                    total_bytes: jpeg.len() as u32,
                    bytes: bytes.to_vec(),
                })
                .await;
        }
        let url = lock(&players.players[&1].data).art_url.clone().unwrap();
        let path = url.strip_prefix("file://").unwrap();
        assert!(Path::new(path).starts_with(art.path()));
        assert!(image::open(path).is_ok());

        let names = published_names(&bus).await;
        let client = bus.connect().await;
        let player = proxy(&client, &names[0]).await;
        let metadata: HashMap<String, OwnedValue> = player.get_property("Metadata").await.unwrap();
        assert_eq!(
            String::try_from(metadata["mpris:artUrl"].clone()).unwrap(),
            url
        );
        let dir = players.art_dir().unwrap().to_path_buf();
        players.stop().await;
        assert!(!dir.exists(), "thumbnails are deleted with the session");
    }
}
