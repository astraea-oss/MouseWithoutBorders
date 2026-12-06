//! Test support for the media remote: a private `dbus-daemon`, and a fake
//! MPRIS player that answers calls by hand, so tests control exactly when its
//! replies and signals are sent.

use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
};

use futures_util::StreamExt;
use zbus::{
    Connection, Message, MessageStream,
    connection::Builder,
    message::Type as MessageType,
    zvariant::{ObjectPath, OwnedValue, Value},
};

const PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT: &str = "org.mpris.MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// A session bus of our own, stopped on drop. `None` without `dbus-daemon`.
pub(crate) struct PrivateBus {
    child: Child,
    address: String,
}

impl PrivateBus {
    pub fn start() -> Option<Self> {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut address = String::new();
        BufReader::new(child.stdout.take()?)
            .read_line(&mut address)
            .ok()?;
        Some(Self {
            child,
            address: address.trim().to_string(),
        })
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    pub async fn connect(&self) -> Connection {
        Builder::address(self.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap()
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Debug, Clone)]
pub(crate) struct FakeState {
    pub identity: String,
    pub status: &'static str,
    pub track: u32,
    pub title: String,
    pub art_url: Option<String>,
    pub length_us: i64,
    pub position_us: i64,
    pub volume: f64,
    /// While answering the next `GetAll`, pause and signal it between
    /// building the reply and sending it: the signal then has the older
    /// serial but the newer state.
    pub pause_during_get_all: bool,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            identity: "Fake".to_string(),
            status: "Playing",
            track: 1,
            title: "Track 1".to_string(),
            art_url: None,
            length_us: 300_000_000,
            position_us: 0,
            volume: 0.5,
            pause_during_get_all: false,
        }
    }
}

impl FakeState {
    fn track_path(&self) -> String {
        format!("/fake/track/{}", self.track)
    }

    fn player_properties(&self) -> HashMap<String, OwnedValue> {
        let mut metadata: HashMap<String, OwnedValue> = HashMap::new();
        let owned = |value: Value| OwnedValue::try_from(value).unwrap();
        metadata.insert(
            "mpris:trackid".into(),
            owned(Value::from(
                ObjectPath::try_from(self.track_path()).unwrap(),
            )),
        );
        metadata.insert("xesam:title".into(), owned(Value::from(self.title.clone())));
        metadata.insert(
            "xesam:artist".into(),
            owned(Value::from(vec!["Fake Artist".to_string()])),
        );
        metadata.insert("mpris:length".into(), owned(Value::from(self.length_us)));
        if let Some(url) = &self.art_url {
            metadata.insert("mpris:artUrl".into(), owned(Value::from(url.clone())));
        }
        let mut properties: HashMap<String, OwnedValue> = HashMap::new();
        properties.insert(
            "PlaybackStatus".into(),
            owned(Value::from(self.status.to_string())),
        );
        properties.insert("Metadata".into(), owned(Value::from(metadata)));
        properties.insert("Position".into(), owned(Value::from(self.position_us)));
        properties.insert("Rate".into(), owned(Value::from(1.0)));
        properties.insert("Volume".into(), owned(Value::from(self.volume)));
        for capability in [
            "CanPlay",
            "CanPause",
            "CanGoNext",
            "CanGoPrevious",
            "CanSeek",
            "CanControl",
        ] {
            properties.insert(capability.into(), owned(Value::from(true)));
        }
        properties
    }
}

/// A fake player owning `org.mpris.MediaPlayer2.<name>`. Dropping it closes
/// its connection, so the name goes away.
pub(crate) struct FakePlayer {
    connection: Connection,
    state: Arc<Mutex<FakeState>>,
    /// Methods called on it, in order.
    calls: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl FakePlayer {
    pub async fn start(bus: &PrivateBus, name: &str, state: FakeState) -> Self {
        let connection = Builder::address(bus.address.as_str())
            .unwrap()
            .name(format!("org.mpris.MediaPlayer2.{name}"))
            .unwrap()
            .build()
            .await
            .unwrap();
        Self::serve(connection, state)
    }

    /// Another connection of the same process owning `name` too, as VLC does.
    pub async fn second_name(&self, bus: &PrivateBus, name: &str) -> Self {
        let connection = Builder::address(bus.address.as_str())
            .unwrap()
            .name(format!("org.mpris.MediaPlayer2.{name}"))
            .unwrap()
            .build()
            .await
            .unwrap();
        let state = self.state.lock().unwrap().clone();
        Self::serve(connection, state)
    }

    fn serve(connection: Connection, state: FakeState) -> Self {
        let state = Arc::new(Mutex::new(state));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn(serve(
            connection.clone(),
            Arc::clone(&state),
            Arc::clone(&calls),
        ));
        Self {
            connection,
            state,
            calls,
            task,
        }
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub fn state(&self) -> FakeState {
        self.state.lock().unwrap().clone()
    }

    /// Changes the state and signals the player properties.
    pub async fn set(&self, change: impl FnOnce(&mut FakeState)) {
        let properties = {
            let mut state = self.state.lock().unwrap();
            change(&mut state);
            state.player_properties()
        };
        properties_changed(&self.connection, properties).await;
    }
}

impl Drop for FakePlayer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn properties_changed(connection: &Connection, mut changed: HashMap<String, OwnedValue>) {
    changed.remove("Position");
    connection
        .emit_signal(
            None::<()>,
            PATH,
            PROPERTIES,
            "PropertiesChanged",
            &(PLAYER, changed, Vec::<String>::new()),
        )
        .await
        .unwrap();
}

async fn serve(
    connection: Connection,
    state: Arc<Mutex<FakeState>>,
    calls: Arc<Mutex<Vec<String>>>,
) {
    let mut stream = MessageStream::from(&connection);
    while let Some(Ok(message)) = stream.next().await {
        if message.message_type() != MessageType::MethodCall {
            continue;
        }
        let header = message.header();
        if header.path().map(|path| path.as_str()) != Some(PATH) {
            continue;
        }
        let member = header.member().map(|m| m.to_string()).unwrap_or_default();
        calls.lock().unwrap().push(member.clone());
        // zbus numbers a message when its builder is made, so each reply
        // builder is made only when the reply is about to go.
        let reply = || Message::method_return(&header).unwrap();
        let reply = match member.as_str() {
            "GetAll" => {
                let interface: String = message.body().deserialize().unwrap_or_default();
                if interface == ROOT {
                    let mut root: HashMap<String, OwnedValue> = HashMap::new();
                    let identity = state.lock().unwrap().identity.clone();
                    root.insert(
                        "Identity".into(),
                        OwnedValue::try_from(Value::from(identity)).unwrap(),
                    );
                    reply().build(&(root,)).unwrap()
                } else {
                    let (properties, pause) = {
                        let mut state = state.lock().unwrap();
                        let properties = state.player_properties();
                        let pause = std::mem::take(&mut state.pause_during_get_all);
                        if pause {
                            state.status = "Paused";
                        }
                        (properties, pause.then(|| state.player_properties()))
                    };
                    // Signalling first gives the signal the older serial,
                    // while the reply still carries the state from before
                    // the pause.
                    if let Some(paused) = pause {
                        properties_changed(&connection, paused).await;
                    }
                    reply().build(&(properties,)).unwrap()
                }
            }
            "Get" => {
                let (_, property): (String, String) =
                    message.body().deserialize().unwrap_or_default();
                let properties = state.lock().unwrap().player_properties();
                match properties.get(&property) {
                    Some(value) => reply().build(&(value,)).unwrap(),
                    None => continue,
                }
            }
            "Set" => {
                let (_, property, value): (String, String, OwnedValue) =
                    message.body().deserialize().unwrap();
                if property == "Volume" {
                    let volume = f64::try_from(&value).unwrap_or_default();
                    state.lock().unwrap().volume = volume;
                }
                let properties = state.lock().unwrap().player_properties();
                connection.send(&reply().build(&()).unwrap()).await.unwrap();
                properties_changed(&connection, properties).await;
                continue;
            }
            "Play" | "Pause" | "Next" | "Previous" => {
                let properties = {
                    let mut state = state.lock().unwrap();
                    match member.as_str() {
                        "Play" => state.status = "Playing",
                        "Pause" => state.status = "Paused",
                        "Next" => {
                            state.track += 1;
                            state.title = format!("Track {}", state.track);
                            state.position_us = 0;
                        }
                        _ => {
                            state.track = state.track.saturating_sub(1).max(1);
                            state.title = format!("Track {}", state.track);
                            state.position_us = 0;
                        }
                    }
                    state.player_properties()
                };
                connection.send(&reply().build(&()).unwrap()).await.unwrap();
                properties_changed(&connection, properties).await;
                continue;
            }
            "SetPosition" => {
                let body = message.body();
                let (track, position): (ObjectPath, i64) = body.deserialize().unwrap();
                let matches = {
                    let mut state = state.lock().unwrap();
                    let matches = track.as_str() == state.track_path();
                    if matches {
                        state.position_us = position;
                    }
                    matches
                };
                connection.send(&reply().build(&()).unwrap()).await.unwrap();
                if matches {
                    connection
                        .emit_signal(None::<()>, PATH, PLAYER, "Seeked", &(position,))
                        .await
                        .unwrap();
                }
                continue;
            }
            _ => reply().build(&()).unwrap(),
        };
        connection.send(&reply).await.unwrap();
    }
}
