//! MPRIS players on the session bus, as [`edge_media::PlayerState`]s.
//!
//! Ordering is what makes this hard. The signal match rules are installed
//! before anything is read, so no change can fall between a read and its
//! subscription. A player's `GetAll` reply is applied first, then every
//! signal from that player in arrival order, **including signals sent before
//! the reply**. Dropping those by serial number looks safe but isn't: a
//! player can build the reply, then send a change signal from another
//! thread, then send the reply, so the older serial carries the newer state.
//! Applying an old signal is harmless instead: every later change produces a
//! later signal, so the last one applied is always current. `Seeked` follows
//! the same rule; a `Seeked` older than our last `Position` read also
//! triggers a fresh read, because `Position` changes without signals.
//!
//! The bus daemon itself can't be ordered that way: dbus-broker stamps every
//! message it sends with serial 0xFFFFFFFF. Discovery instead replays every
//! queued `NameOwnerChanged` on top of `ListNames`, in order. Each event is
//! absolute ("this name now belongs to X"), and applying it is idempotent, so
//! replaying events the list already reflects converges on the same state. See `docs/plans/media-remote.md`.
//!
//! One process can own several MPRIS connections (VLC registers both
//! `org.mpris.MediaPlayer2.vlc` and `…vlc.instance<pid>` on separate
//! connections). They are the same player, so only the first connection per
//! process is used; the others wait in reserve and take over if it closes.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use edge_media::{
    Command, CommandError, LoopMode, Metadata, PlaybackStatus, PlayerState, Position, Selection,
};
use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot, watch};
use zbus::{
    Connection, MatchRule, Message, MessageStream,
    message::Type as MessageType,
    zvariant::{ObjectPath, OwnedValue, Value},
};

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_NAMESPACE: &str = "org.mpris.MediaPlayer2";
const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT_INTERFACE: &str = "org.mpris.MediaPlayer2";
const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// Names this backend publishes for phone players (media plan M4). Never
/// mirrored back to a phone.
const OWN_PREFIX: &str = "org.mpris.MediaPlayer2.hyprkvm.";
/// A player that doesn't answer within this is skipped, not waited on.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// How often positions are re-read while someone is looking.
const FOREGROUND_POSITION_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) type PlayerId = u64;

/// How much the consumer wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// State changes only.
    Background,
    /// Also correct position drift every two seconds.
    Foreground,
}

/// One player as last seen.
#[derive(Debug, Clone)]
pub(crate) struct PlayerView {
    pub id: PlayerId,
    /// Well-known name, e.g. `org.mpris.MediaPlayer2.spotify`.
    pub bus_name: String,
    /// Unique connection name, e.g. `:1.42`.
    pub owner: String,
    pub desktop_entry: Option<String>,
    pub pid: Option<u32>,
    /// Metadata keys the player sent, for the feasibility record.
    pub metadata_keys: Vec<String>,
    pub state: PlayerState,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Snapshot {
    pub players: Vec<PlayerView>,
    pub selected: Option<PlayerId>,
    pub suggested: Option<PlayerId>,
    pub manual: Option<PlayerId>,
}

enum Request {
    Command {
        player: PlayerId,
        command: Command,
        reply: oneshot::Sender<Result<(), CommandError>>,
    },
    Choose {
        player: Option<PlayerId>,
        reply: oneshot::Sender<bool>,
    },
    Mode(Mode),
}

/// A running MPRIS watcher. Dropping every handle stops it.
#[derive(Clone)]
pub(crate) struct MprisHandle {
    snapshot: watch::Receiver<Arc<Snapshot>>,
    requests: mpsc::Sender<Request>,
}

impl MprisHandle {
    pub fn snapshot(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.snapshot.clone()
    }

    pub async fn command(&self, player: PlayerId, command: Command) -> Result<(), CommandError> {
        let (reply, answer) = oneshot::channel();
        self.requests
            .send(Request::Command {
                player,
                command,
                reply,
            })
            .await
            .map_err(|_| CommandError::Failed("media watcher stopped".into()))?;
        answer
            .await
            .unwrap_or_else(|_| Err(CommandError::Failed("media watcher stopped".into())))
    }

    /// Chooses a player, or `None` to follow the suggestion again. False if
    /// that player doesn't exist.
    pub async fn choose(&self, player: Option<PlayerId>) -> bool {
        let (reply, answer) = oneshot::channel();
        if self
            .requests
            .send(Request::Choose { player, reply })
            .await
            .is_err()
        {
            return false;
        }
        answer.await.unwrap_or(false)
    }

    /// [`Self::set_mode`] from synchronous code, such as a drop guard. A
    /// full queue drops it; the next change sets the mode again.
    pub fn try_set_mode(&self, mode: Mode) {
        self.requests.try_send(Request::Mode(mode)).ok();
    }
}

/// Connects to the session bus and starts watching. Fails only if the bus or
/// its match rules are unavailable; players coming and going are normal.
pub(crate) async fn spawn(mode: Mode) -> Result<MprisHandle> {
    let connection = Connection::session()
        .await
        .context("no session bus for MPRIS")?;
    spawn_on(connection, mode).await
}

/// [`spawn`] on a given bus connection (a private bus, in tests).
pub(crate) async fn spawn_on(connection: Connection, mode: Mode) -> Result<MprisHandle> {
    let (events_tx, events) = mpsc::unbounded_channel();

    // Install both match rules before reading anything, so no change can fall
    // between a read and its subscription.
    let owners = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender("org.freedesktop.DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .arg0ns(MPRIS_NAMESPACE)?
        .build();
    // PropertiesChanged and Seeked share the path, so one stream keeps their
    // relative order.
    let players = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .path(MPRIS_PATH)?
        .build();
    for rule in [owners, players] {
        let mut stream = MessageStream::for_match_rule(rule, &connection, Some(1024)).await?;
        let events_tx = events_tx.clone();
        // Forward into an unbounded queue: a full zbus queue would stop the
        // socket reader, and with it the replies our loop is waiting for.
        tokio::spawn(async move {
            while let Some(message) = stream.next().await {
                match message {
                    Ok(message) => {
                        if events_tx.send(message).is_err() {
                            break;
                        }
                    }
                    Err(error) => tracing::debug!(%error, "MPRIS signal stream error"),
                }
            }
        });
    }

    let (snapshot_tx, snapshot) = watch::channel(Arc::new(Snapshot::default()));
    let (requests, requests_rx) = mpsc::channel(32);
    let mut watcher = Watcher {
        connection,
        mode,
        players: BTreeMap::new(),
        names: HashMap::new(),
        reserve: HashMap::new(),
        next_id: 1,
        selection: Selection::new(),
        snapshot: snapshot_tx,
    };
    watcher.discover().await?;
    watcher.publish();
    tokio::spawn(watcher.run(events, requests_rx));
    Ok(MprisHandle { snapshot, requests })
}

struct Player {
    bus_name: String,
    owner: String,
    desktop_entry: Option<String>,
    pid: Option<u32>,
    metadata_keys: Vec<String>,
    state: PlayerState,
    /// Serial of the newest message the position came from.
    position_serial: u32,
    /// Whether the optional writable properties exist.
    has_shuffle: bool,
    has_loop: bool,
    has_volume: bool,
}

impl Player {
    fn view(&self, id: PlayerId) -> PlayerView {
        PlayerView {
            id,
            bus_name: self.bus_name.clone(),
            owner: self.owner.clone(),
            desktop_entry: self.desktop_entry.clone(),
            pid: self.pid,
            metadata_keys: self.metadata_keys.clone(),
            state: self.state.clone(),
        }
    }

    /// Applies `Player` interface properties. Returns whether playback state
    /// changed in a way that makes the position worth re-reading.
    fn apply(&mut self, properties: &HashMap<String, OwnedValue>, now: Instant) -> bool {
        let mut refresh = false;
        for (name, value) in properties {
            let value: &Value = value;
            match name.as_str() {
                "PlaybackStatus" => {
                    let status = match as_str(value).as_deref() {
                        Some("Playing") => PlaybackStatus::Playing,
                        Some("Paused") => PlaybackStatus::Paused,
                        _ => PlaybackStatus::Stopped,
                    };
                    if status != self.state.status {
                        // Freeze or restart extrapolation at this moment.
                        let at = self.state.estimated_position(now);
                        self.state.position = Position::new(at, self.state.position.rate, now);
                        self.state.status = status;
                        refresh = true;
                    }
                }
                "Metadata" => {
                    let (metadata, keys) = parse_metadata(value);
                    self.metadata_keys = keys;
                    if self.state.set_metadata(metadata) {
                        refresh = true;
                    }
                }
                "Rate" => {
                    if let Some(rate) = as_f64(value).filter(|rate| rate.is_finite()) {
                        let at = self.state.estimated_position(now);
                        self.state.position = Position::new(at, rate, now);
                        refresh = true;
                    }
                }
                "Position" => {
                    if let Some(at) = as_i64(value) {
                        self.state.position =
                            Position::new(micros(at), self.state.position.rate, now);
                    }
                }
                "Shuffle" => {
                    self.has_shuffle = true;
                    self.state.shuffle = as_bool(value);
                }
                "LoopStatus" => {
                    self.has_loop = true;
                    self.state.loop_mode = match as_str(value).as_deref() {
                        Some("Track") => Some(LoopMode::Track),
                        Some("Playlist") => Some(LoopMode::Playlist),
                        Some("None") => Some(LoopMode::None),
                        _ => None,
                    };
                }
                "Volume" => {
                    self.has_volume = true;
                    self.state.volume = as_f64(value)
                        .filter(|volume| volume.is_finite())
                        .map(|volume| volume.clamp(0.0, 1.0));
                }
                "CanPlay" => self.state.capabilities.can_play = as_bool(value) == Some(true),
                "CanPause" => self.state.capabilities.can_pause = as_bool(value) == Some(true),
                "CanGoNext" => self.state.capabilities.can_go_next = as_bool(value) == Some(true),
                "CanGoPrevious" => {
                    self.state.capabilities.can_go_previous = as_bool(value) == Some(true)
                }
                "CanSeek" => self.state.capabilities.can_seek = as_bool(value) == Some(true),
                "CanControl" => self.state.capabilities.can_control = as_bool(value) == Some(true),
                _ => {}
            }
        }
        let caps = &mut self.state.capabilities;
        // The optional properties are writable only when the player is
        // controllable at all.
        caps.shuffle = self.has_shuffle && caps.can_control;
        caps.loop_mode = self.has_loop && caps.can_control;
        caps.volume = self.has_volume && caps.can_control;
        refresh
    }
}

struct Watcher {
    connection: Connection,
    mode: Mode,
    players: BTreeMap<PlayerId, Player>,
    /// Well-known name → unique owner.
    names: HashMap<String, String>,
    /// Further connections of a process that already has a player: owner →
    /// (well-known name, pid).
    reserve: HashMap<String, (String, u32)>,
    next_id: PlayerId,
    selection: Selection<PlayerId>,
    snapshot: watch::Sender<Arc<Snapshot>>,
}

impl Watcher {
    /// Lists the players already running. Owner changes queued meanwhile are
    /// applied afterwards.
    async fn discover(&mut self) -> Result<()> {
        let reply = self
            .call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "ListNames",
                &(),
            )
            .await?;
        let names: Vec<String> = reply.body().deserialize()?;
        for name in names.into_iter().filter(|name| is_player_name(name)) {
            let owner = self
                .call(
                    "org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "GetNameOwner",
                    &(name.as_str(),),
                )
                .await
                .and_then(|reply| Ok(reply.body().deserialize::<String>()?));
            // A player that left between the two calls has a NameOwnerChanged
            // queued for it, which is applied next.
            if let Ok(owner) = owner {
                self.add_name(name, owner).await;
            }
        }
        Ok(())
    }

    async fn run(
        mut self,
        mut events: mpsc::UnboundedReceiver<Message>,
        mut requests: mpsc::Receiver<Request>,
    ) {
        let mut position_tick = tokio::time::interval(FOREGROUND_POSITION_INTERVAL);
        position_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                Some(message) = events.recv() => {
                    self.handle_signal(&message).await;
                    // Apply everything already queued before publishing once.
                    while let Ok(message) = events.try_recv() {
                        self.handle_signal(&message).await;
                    }
                }
                request = requests.recv() => match request {
                    Some(request) => self.handle_request(request).await,
                    None => break,
                },
                _ = position_tick.tick(), if self.mode == Mode::Foreground => {
                    let playing: Vec<_> = self
                        .players
                        .iter()
                        .filter(|(_, player)| player.state.status == PlaybackStatus::Playing)
                        .map(|(id, _)| *id)
                        .collect();
                    for id in playing {
                        self.refresh_position(id).await;
                    }
                }
                else => break,
            }
            self.publish();
        }
    }

    async fn handle_request(&mut self, request: Request) {
        match request {
            Request::Command {
                player,
                command,
                reply,
            } => {
                let result = self.command(player, command).await;
                reply.send(result).ok();
            }
            Request::Choose { player, reply } => {
                let chosen = match player {
                    Some(id) => self.selection.choose(id),
                    None => {
                        self.selection.clear_choice();
                        true
                    }
                };
                reply.send(chosen).ok();
            }
            Request::Mode(mode) => self.mode = mode,
        }
    }

    async fn handle_signal(&mut self, message: &Message) {
        let header = message.header();
        let (Some(interface), Some(member)) = (header.interface(), header.member()) else {
            return;
        };
        let message_serial = serial(message);
        match (interface.as_str(), member.as_str()) {
            ("org.freedesktop.DBus", "NameOwnerChanged") => {
                let Ok((name, old, new)) = message.body().deserialize::<(String, String, String)>()
                else {
                    return;
                };
                if !is_player_name(&name) {
                    return;
                }
                if !old.is_empty() && self.names.get(&name) == Some(&old) {
                    self.remove_name(&name).await;
                }
                if !new.is_empty() {
                    self.add_name(name, new).await;
                }
            }
            (PROPERTIES_INTERFACE, "PropertiesChanged") => {
                let Some(id) = self.player_for(message) else {
                    return;
                };
                let Ok((interface, changed, invalidated)) =
                    message
                        .body()
                        .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                else {
                    return;
                };
                let player = self.players.get_mut(&id).expect("looked up above");
                let now = Instant::now();
                match interface.as_str() {
                    PLAYER_INTERFACE => {
                        let refresh = player.apply(&changed, now);
                        self.selection.observe(&id, player.state.status);
                        if !invalidated.is_empty() {
                            // Values we must ask for: rebuild from a new reply.
                            self.initialise(id).await;
                        } else if refresh {
                            self.refresh_position(id).await;
                        }
                    }
                    ROOT_INTERFACE => {
                        if let Some(identity) = changed.get("Identity").and_then(|v| as_str(v)) {
                            player.state.app_name = identity;
                            edge_media::truncate_utf8(
                                &mut player.state.app_name,
                                edge_media::MAX_APP_NAME_BYTES,
                            );
                        }
                    }
                    _ => {}
                }
            }
            (PLAYER_INTERFACE, "Seeked") => {
                let Some(id) = self.player_for(message) else {
                    return;
                };
                let player = self.players.get_mut(&id).expect("looked up above");
                let Ok(at) = message.body().deserialize::<i64>() else {
                    return;
                };
                player.state.position =
                    Position::new(micros(at), player.state.position.rate, Instant::now());
                if message_serial > player.position_serial {
                    player.position_serial = message_serial;
                } else {
                    // Older than our last read: that read may be newer.
                    self.refresh_position(id).await;
                }
            }
            _ => {}
        }
    }

    fn player_for(&self, message: &Message) -> Option<PlayerId> {
        let header = message.header();
        let sender = header.sender()?.as_str();
        self.players
            .iter()
            .find(|(_, player)| player.owner == sender)
            .map(|(id, _)| *id)
    }

    async fn add_name(&mut self, name: String, owner: String) {
        if name.starts_with(OWN_PREFIX) {
            return;
        }
        // Absolute: whoever had this name before no longer has it.
        if self
            .names
            .get(&name)
            .is_some_and(|previous| *previous != owner)
        {
            self.remove_name(&name).await;
        }
        let known = self.players.values().any(|player| player.owner == owner)
            || self.reserve.contains_key(&owner);
        self.names.insert(name.clone(), owner.clone());
        if known {
            return;
        }
        let pid = self.pid_of(&owner).await;
        if let Some(pid) = pid
            && self.players.values().any(|player| player.pid == Some(pid))
        {
            self.reserve.insert(owner, (name, pid));
            return;
        }
        self.add_player(name, owner, pid).await;
    }

    async fn add_player(&mut self, name: String, owner: String, pid: Option<u32>) {
        let id = self.next_id;
        self.next_id += 1;
        self.players.insert(
            id,
            Player {
                bus_name: name,
                owner,
                desktop_entry: None,
                pid,
                metadata_keys: Vec::new(),
                state: PlayerState::new(String::new(), Instant::now()),
                position_serial: 0,
                has_shuffle: false,
                has_loop: false,
                has_volume: false,
            },
        );
        if !self.initialise(id).await {
            self.players.remove(&id);
        }
    }

    async fn remove_name(&mut self, name: &str) {
        let Some(owner) = self.names.remove(name) else {
            return;
        };
        if self.names.values().any(|other| *other == owner) {
            return;
        }
        if self.reserve.remove(&owner).is_some() {
            return;
        }
        let gone: Vec<_> = self
            .players
            .iter()
            .filter(|(_, player)| player.owner == owner)
            .map(|(id, player)| (*id, player.pid))
            .collect();
        for (id, pid) in gone {
            self.players.remove(&id);
            self.selection.remove(&id);
            // The same process may still have another connection.
            let Some(pid) = pid else {
                continue;
            };
            let successor = self
                .reserve
                .iter()
                .find(|(_, (_, reserved))| *reserved == pid)
                .map(|(owner, _)| owner.clone());
            if let Some(owner) = successor
                && let Some((name, pid)) = self.reserve.remove(&owner)
            {
                self.add_player(name, owner, Some(pid)).await;
            }
        }
    }

    /// The process behind a connection, when the bus will say.
    async fn pid_of(&self, owner: &str) -> Option<u32> {
        let reply = self
            .call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetConnectionUnixProcessID",
                &(owner,),
            )
            .await
            .ok()?;
        reply.body().deserialize::<u32>().ok()
    }

    /// (Re)builds a player's state from `GetAll`. False if it didn't answer.
    async fn initialise(&mut self, id: PlayerId) -> bool {
        let Some(owner) = self.players.get(&id).map(|player| player.owner.clone()) else {
            return false;
        };
        let root = self
            .call(
                &owner,
                MPRIS_PATH,
                PROPERTIES_INTERFACE,
                "GetAll",
                &(ROOT_INTERFACE,),
            )
            .await
            .and_then(|reply| Ok(reply.body().deserialize::<HashMap<String, OwnedValue>>()?));
        let reply = match self
            .call(
                &owner,
                MPRIS_PATH,
                PROPERTIES_INTERFACE,
                "GetAll",
                &(PLAYER_INTERFACE,),
            )
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                tracing::debug!(%owner, %error, "MPRIS player did not answer GetAll");
                return false;
            }
        };
        let Ok(properties) = reply.body().deserialize::<HashMap<String, OwnedValue>>() else {
            return false;
        };
        let Some(player) = self.players.get_mut(&id) else {
            return false;
        };
        let now = Instant::now();
        if let Ok(root) = &root {
            let identity = root.get("Identity").and_then(|v| as_str(v));
            player.state.app_name = identity
                .unwrap_or_else(|| player.bus_name.trim_start_matches(MPRIS_PREFIX).to_owned());
            edge_media::truncate_utf8(&mut player.state.app_name, edge_media::MAX_APP_NAME_BYTES);
            player.desktop_entry = root.get("DesktopEntry").and_then(|v| as_str(v));
        }
        player.has_shuffle = false;
        player.has_loop = false;
        player.has_volume = false;
        player.apply(&properties, now);
        player.position_serial = serial(&reply);
        self.selection.observe(&id, player.state.status);
        true
    }

    async fn refresh_position(&mut self, id: PlayerId) {
        let Some(owner) = self.players.get(&id).map(|player| player.owner.clone()) else {
            return;
        };
        let Ok(reply) = self
            .call(
                &owner,
                MPRIS_PATH,
                PROPERTIES_INTERFACE,
                "Get",
                &(PLAYER_INTERFACE, "Position"),
            )
            .await
        else {
            return;
        };
        let reply_serial = serial(&reply);
        let Ok(value) = reply.body().deserialize::<OwnedValue>() else {
            return;
        };
        let Some(player) = self.players.get_mut(&id) else {
            return;
        };
        if reply_serial <= player.position_serial {
            return;
        }
        if let Some(at) = as_i64(&value) {
            player.state.position =
                Position::new(micros(at), player.state.position.rate, Instant::now());
            player.position_serial = reply_serial;
        }
    }

    async fn command(&mut self, id: PlayerId, command: Command) -> Result<(), CommandError> {
        let player = self.players.get(&id).ok_or(CommandError::UnknownPlayer)?;
        player.state.check(&command)?;
        let owner = player.owner.clone();
        let result = match command {
            Command::Play | Command::Pause | Command::Next | Command::Previous => {
                let method = match command {
                    Command::Play => "Play",
                    Command::Pause => "Pause",
                    Command::Next => "Next",
                    _ => "Previous",
                };
                self.call(&owner, MPRIS_PATH, PLAYER_INTERFACE, method, &())
                    .await
            }
            Command::SeekTo { position, .. } => self.seek(id, position).await,
            Command::SetShuffle(on) => self.set_property(id, "Shuffle", Value::from(on)).await,
            Command::SetLoop(mode) => {
                let mode = match mode {
                    LoopMode::None => "None",
                    LoopMode::Track => "Track",
                    LoopMode::Playlist => "Playlist",
                };
                self.set_property(id, "LoopStatus", Value::from(mode)).await
            }
            Command::SetVolume(volume) => {
                self.set_property(id, "Volume", Value::from(volume.clamp(0.0, 1.0)))
                    .await
            }
        };
        result
            .map(drop)
            .map_err(|error| CommandError::Failed(format!("{error:#}")))?;
        // Players don't signal ordinary position changes; read it now.
        self.refresh_position(id).await;
        Ok(())
    }

    /// Absolute seek. `SetPosition` needs the current track's id; without
    /// one, seek relative to a freshly read position.
    async fn seek(&mut self, id: PlayerId, position: Duration) -> Result<Message> {
        let player = self
            .players
            .get(&id)
            .ok_or_else(|| anyhow!("player gone"))?;
        let owner = player.owner.clone();
        let target = i64::try_from(position.as_micros()).unwrap_or(i64::MAX);
        let track = player
            .state
            .metadata
            .track_id
            .as_deref()
            .and_then(|track| ObjectPath::try_from(track).ok())
            .filter(|track| track.as_str() != "/org/mpris/MediaPlayer2/TrackList/NoTrack")
            .map(|track| track.into_owned());
        if let Some(track) = track {
            return self
                .call(
                    &owner,
                    MPRIS_PATH,
                    PLAYER_INTERFACE,
                    "SetPosition",
                    &(track, target),
                )
                .await;
        }
        self.refresh_position(id).await;
        let current = self
            .players
            .get(&id)
            .map(|player| player.state.estimated_position(Instant::now()))
            .ok_or_else(|| anyhow!("player gone"))?;
        let current = i64::try_from(current.as_micros()).unwrap_or(i64::MAX);
        self.call(
            &owner,
            MPRIS_PATH,
            PLAYER_INTERFACE,
            "Seek",
            &(target.saturating_sub(current),),
        )
        .await
    }

    async fn set_property(&self, id: PlayerId, name: &str, value: Value<'_>) -> Result<Message> {
        let owner = &self
            .players
            .get(&id)
            .ok_or_else(|| anyhow!("player gone"))?
            .owner;
        self.call(
            owner,
            MPRIS_PATH,
            PROPERTIES_INTERFACE,
            "Set",
            &(PLAYER_INTERFACE, name, value),
        )
        .await
    }

    async fn call<B>(
        &self,
        destination: &str,
        path: &str,
        interface: &str,
        method: &str,
        body: &B,
    ) -> Result<Message>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        tokio::time::timeout(
            CALL_TIMEOUT,
            self.connection
                .call_method(Some(destination), path, Some(interface), method, body),
        )
        .await
        .with_context(|| format!("{destination} did not answer {method}"))?
        .with_context(|| format!("{destination} {method}"))
    }

    fn publish(&self) {
        let players = self
            .players
            .iter()
            .map(|(id, player)| player.view(*id))
            .collect();
        self.snapshot.send_replace(Arc::new(Snapshot {
            players,
            selected: self.selection.selected().copied(),
            suggested: self.selection.suggested().copied(),
            manual: self.selection.manual().copied(),
        }));
    }
}

fn is_player_name(name: &str) -> bool {
    name.starts_with(MPRIS_PREFIX) && !name.starts_with(OWN_PREFIX)
}

fn serial(message: &Message) -> u32 {
    message.primary_header().serial_num().get()
}

fn micros(at: i64) -> Duration {
    Duration::from_micros(at.max(0) as u64)
}

fn parse_metadata(value: &Value) -> (Metadata, Vec<String>) {
    let mut metadata = Metadata::default();
    let mut keys = Vec::new();
    let Value::Dict(dict) = unwrap_variant(value) else {
        return (metadata, keys);
    };
    for (key, value) in dict.iter() {
        let Some(key) = as_str(key) else {
            continue;
        };
        match key.as_str() {
            "mpris:trackid" => metadata.track_id = as_str(value),
            "xesam:title" => metadata.title = as_str(value).unwrap_or_default(),
            "xesam:artist" => metadata.artists = as_strings(value),
            "xesam:album" => metadata.album = as_str(value).unwrap_or_default(),
            "mpris:length" => {
                metadata.length = as_i64(value).filter(|length| *length > 0).map(micros)
            }
            "mpris:artUrl" => metadata.art_url = as_str(value).filter(|url| !url.is_empty()),
            _ => {}
        }
        keys.push(key);
    }
    keys.sort();
    (metadata, keys)
}

fn unwrap_variant<'a, 'v>(value: &'a Value<'v>) -> &'a Value<'v> {
    match value {
        Value::Value(inner) => unwrap_variant(inner),
        other => other,
    }
}

fn as_str(value: &Value) -> Option<String> {
    match unwrap_variant(value) {
        Value::Str(text) => Some(text.as_str().to_owned()),
        Value::ObjectPath(path) => Some(path.as_str().to_owned()),
        _ => None,
    }
}

/// Players disagree on whether artists are a list or one string.
fn as_strings(value: &Value) -> Vec<String> {
    match unwrap_variant(value) {
        Value::Array(array) => array.inner().iter().filter_map(as_str).collect(),
        other => as_str(other).into_iter().collect(),
    }
}

/// Players also disagree on integer widths (the spec says int64).
fn as_i64(value: &Value) -> Option<i64> {
    Some(match unwrap_variant(value) {
        Value::I64(n) => *n,
        Value::U64(n) => i64::try_from(*n).unwrap_or(i64::MAX),
        Value::I32(n) => i64::from(*n),
        Value::U32(n) => i64::from(*n),
        Value::I16(n) => i64::from(*n),
        Value::U16(n) => i64::from(*n),
        Value::U8(n) => i64::from(*n),
        Value::F64(n) if n.is_finite() => *n as i64,
        _ => return None,
    })
}

fn as_f64(value: &Value) -> Option<f64> {
    match unwrap_variant(value) {
        Value::F64(n) => Some(*n),
        other => as_i64(other).map(|n| n as f64),
    }
}

fn as_bool(value: &Value) -> Option<bool> {
    match unwrap_variant(value) {
        Value::Bool(flag) => Some(*flag),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::{Array, Dict, Signature};

    fn dict(entries: Vec<(&str, Value<'static>)>) -> Value<'static> {
        let mut dict = Dict::new(&Signature::Str, &Signature::Variant);
        for (key, value) in entries {
            dict.append(Value::from(key.to_owned()), Value::Value(Box::new(value)))
                .unwrap();
        }
        Value::Dict(dict)
    }

    #[test]
    fn metadata_accepts_the_variations_players_send() {
        let mut artists = Array::new(&Signature::Str);
        artists.append(Value::from("A".to_owned())).unwrap();
        artists.append(Value::from("B".to_owned())).unwrap();
        let value = dict(vec![
            (
                "mpris:trackid",
                Value::ObjectPath(ObjectPath::try_from("/t/1").unwrap()),
            ),
            ("xesam:title", Value::from("Song".to_owned())),
            ("xesam:artist", Value::Array(artists)),
            ("mpris:length", Value::U64(3_000_000)),
            ("mpris:artUrl", Value::from("file:///art.png".to_owned())),
            ("xesam:url", Value::from("ignored".to_owned())),
        ]);
        let (metadata, keys) = parse_metadata(&value);
        assert_eq!(metadata.track_id.as_deref(), Some("/t/1"));
        assert_eq!(metadata.title, "Song");
        assert_eq!(metadata.artists, ["A", "B"]);
        assert_eq!(metadata.length, Some(Duration::from_secs(3)));
        assert_eq!(metadata.art_url.as_deref(), Some("file:///art.png"));
        assert!(keys.contains(&"xesam:url".to_owned()));

        // A single-string artist, a string track id and a zero length.
        let value = dict(vec![
            ("mpris:trackid", Value::from("/t/2".to_owned())),
            ("xesam:artist", Value::from("Solo".to_owned())),
            ("mpris:length", Value::I64(0)),
        ]);
        let (metadata, _) = parse_metadata(&value);
        assert_eq!(metadata.track_id.as_deref(), Some("/t/2"));
        assert_eq!(metadata.artists, ["Solo"]);
        assert_eq!(metadata.length, None);
    }

    #[test]
    fn optional_properties_need_can_control_to_be_writable() {
        let mut player = Player {
            bus_name: "org.mpris.MediaPlayer2.test".into(),
            owner: ":1.1".into(),
            desktop_entry: None,
            pid: None,
            metadata_keys: Vec::new(),
            state: PlayerState::new("Test".into(), Instant::now()),
            position_serial: 0,
            has_shuffle: false,
            has_loop: false,
            has_volume: false,
        };
        let properties: HashMap<String, OwnedValue> = [
            ("Shuffle", Value::Bool(true)),
            ("Volume", Value::F64(1.5)),
            ("CanControl", Value::Bool(false)),
            ("PlaybackStatus", Value::from("Playing".to_owned())),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.try_into().unwrap()))
        .collect();
        assert!(player.apply(&properties, Instant::now()));
        assert_eq!(player.state.shuffle, Some(true));
        assert_eq!(player.state.volume, Some(1.0));
        assert_eq!(player.state.status, PlaybackStatus::Playing);
        assert!(!player.state.capabilities.shuffle);
        assert!(!player.state.capabilities.volume);

        let control: HashMap<String, OwnedValue> = [(
            "CanControl".to_owned(),
            Value::Bool(true).try_into().unwrap(),
        )]
        .into();
        player.apply(&control, Instant::now());
        assert!(player.state.capabilities.shuffle);
        assert!(player.state.capabilities.volume);
        assert!(!player.state.capabilities.loop_mode);
    }

    #[test]
    fn own_phone_players_are_not_players() {
        assert!(is_player_name("org.mpris.MediaPlayer2.spotify"));
        assert!(!is_player_name("org.mpris.MediaPlayer2.hyprkvm.phone_1"));
        assert!(!is_player_name("org.mpris.MediaPlayer2"));
    }

    // ---- Against a fake player on a private bus ----

    use crate::media_test_support::{FakePlayer, FakeState, PrivateBus};

    async fn watch(bus: &PrivateBus, mode: Mode) -> MprisHandle {
        spawn_on(bus.connect().await, mode).await.unwrap()
    }

    /// Waits until the snapshot satisfies `done`.
    async fn wait_for(
        handle: &MprisHandle,
        what: &str,
        done: impl Fn(&Snapshot) -> bool,
    ) -> Arc<Snapshot> {
        let mut snapshot = handle.snapshot();
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let current = Arc::clone(&snapshot.borrow_and_update());
                if done(&current) {
                    return current;
                }
                snapshot.changed().await.unwrap();
            }
        })
        .await;
        match result {
            Ok(snapshot) => snapshot,
            Err(_) => panic!("timed out waiting for {what}: {:#?}", snapshot.borrow()),
        }
    }

    fn titles(snapshot: &Snapshot) -> Vec<String> {
        snapshot
            .players
            .iter()
            .map(|player| player.state.metadata.title.clone())
            .collect()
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
    async fn players_already_running_and_starting_during_discovery_both_appear() {
        let bus = private_bus!();
        let _before = FakePlayer::start(&bus, "before", FakeState::default()).await;
        let (handle, _during) = tokio::join!(watch(&bus, Mode::Background), async {
            // Same process, so it would merge with `before`: give it a
            // distinct identity only once `before` is gone below.
            FakePlayer::start(&bus, "during", FakeState::default()).await
        });
        // Both connections belong to this test process, so they are one
        // player with the other held in reserve.
        let snapshot = wait_for(&handle, "one player", |s| s.players.len() == 1).await;
        let first = snapshot.players[0].id;
        drop(_before);
        let snapshot = wait_for(&handle, "the reserve to take over", |s| {
            s.players.len() == 1 && s.players[0].id != first
        })
        .await;
        assert!(snapshot.players[0].bus_name.ends_with("during"));
    }

    #[tokio::test]
    async fn two_names_of_one_process_are_one_player() {
        let bus = private_bus!();
        let vlc = FakePlayer::start(&bus, "vlc", FakeState::default()).await;
        let handle = watch(&bus, Mode::Background).await;
        let _instance = vlc.second_name(&bus, "vlc.instance4242").await;
        wait_for(&handle, "the first player", |s| s.players.len() == 1).await;
        // Give the second name time to be seen; it must not add a player.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(handle.snapshot().borrow().players.len(), 1);
    }

    #[tokio::test]
    async fn a_pause_during_the_first_read_still_shows_paused_without_more_signals() {
        let bus = private_bus!();
        let _player = FakePlayer::start(
            &bus,
            "racy",
            FakeState {
                pause_during_get_all: true,
                ..FakeState::default()
            },
        )
        .await;
        let handle = watch(&bus, Mode::Background).await;
        wait_for(&handle, "the pause", |s| {
            s.players
                .first()
                .is_some_and(|player| player.state.status == PlaybackStatus::Paused)
        })
        .await;
    }

    #[tokio::test]
    async fn a_new_owner_of_a_name_is_a_new_player_and_churn_settles() {
        let bus = private_bus!();
        let handle = watch(&bus, Mode::Background).await;
        let mut last = None;
        for round in 0..3 {
            let player = FakePlayer::start(
                &bus,
                "spotify",
                FakeState {
                    title: format!("Round {round}"),
                    ..FakeState::default()
                },
            )
            .await;
            let snapshot = wait_for(&handle, "the new owner", |s| {
                titles(s) == [format!("Round {round}")]
            })
            .await;
            let id = snapshot.players[0].id;
            assert_ne!(Some(id), last, "a new owner is a new player");
            last = Some(id);
            drop(player);
            wait_for(&handle, "the player to leave", |s| s.players.is_empty()).await;
        }
    }

    #[tokio::test]
    async fn commands_reach_the_player_and_stale_seeks_are_refused() {
        let bus = private_bus!();
        let player = FakePlayer::start(&bus, "fake", FakeState::default()).await;
        let handle = watch(&bus, Mode::Background).await;
        let snapshot = wait_for(&handle, "the player", |s| s.players.len() == 1).await;
        let id = snapshot.players[0].id;
        let token = snapshot.players[0].state.track_token;

        handle.command(id, Command::Pause).await.unwrap();
        wait_for(&handle, "paused", |s| {
            s.players[0].state.status == PlaybackStatus::Paused
        })
        .await;

        handle
            .command(
                id,
                Command::SeekTo {
                    track_token: token,
                    position: Duration::from_secs(90),
                },
            )
            .await
            .unwrap();
        assert_eq!(player.state().position_us, 90_000_000);
        wait_for(&handle, "the seek", |s| {
            s.players[0].state.position.at == Duration::from_secs(90)
        })
        .await;

        handle.command(id, Command::Next).await.unwrap();
        wait_for(&handle, "the next track", |s| {
            s.players[0].state.track_token != token
        })
        .await;
        assert_eq!(
            handle
                .command(
                    id,
                    Command::SeekTo {
                        track_token: token,
                        position: Duration::from_secs(10),
                    },
                )
                .await,
            Err(CommandError::TrackChanged)
        );
        assert_eq!(player.state().position_us, 0, "the new track wasn't seeked");
        assert_eq!(
            handle.command(id + 100, Command::Play).await,
            Err(CommandError::UnknownPlayer)
        );
    }
}
