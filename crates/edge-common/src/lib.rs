use std::{
    ffi::OsString,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

#[derive(Debug, thiserror::Error)]
pub enum CommonError {
    #[error("failed to read {path}: {source}")]
    ReadConfig {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to parse {path}: {source}")]
    ParseConfig {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("failed to write {path}: {source}")]
    WriteConfig {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to encode config: {0}")]
    EncodeConfig(toml::ser::Error),
}

pub type Result<T> = std::result::Result<T, CommonError>;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigValidationError {
    #[error("device name must not be empty")]
    EmptyDeviceName,
    #[error("port must be between 1 and 65535")]
    InvalidPort,
    #[error("host must not be empty")]
    EmptyHost,
    #[error("enter the address without a port; the port has its own field")]
    HostHasPort,
    #[error("put an IPv6 address in brackets, like [fd00::1]")]
    UnbracketedIpv6,
    #[error("not a valid IP address or host name")]
    InvalidHost,
    #[error("listen address must include a port")]
    MissingListenPort,
    #[error("listen port is invalid")]
    InvalidListenPort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Controller,
    Receiver,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum PeerPosition {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppConfig {
    pub device_name: String,
    #[serde(default)]
    pub start_with_windows: bool,
    pub preferred_role: Role,
    pub transport: TransportMode,
    #[serde(default)]
    pub listen: Option<String>,
    #[serde(default)]
    pub peer: PeerConfig,
    #[serde(default)]
    pub layout: LayoutConfig,
    #[serde(default)]
    pub input: InputConfig,
    #[serde(default)]
    pub clipboard: ClipboardConfig,
    #[serde(default)]
    pub audio: AudioConfig,
    /// Omitted from saved files while it's all defaults.
    #[serde(default, skip_serializing_if = "PhoneConfig::is_default")]
    pub phone: PhoneConfig,
    #[serde(default, skip_serializing_if = "NotificationConfig::is_default")]
    pub notifications: NotificationConfig,
    #[serde(default, skip_serializing_if = "MediaConfig::is_default")]
    pub media: MediaConfig,
    #[serde(default, skip_serializing_if = "FilesConfig::is_default")]
    pub files: FilesConfig,
}

/// File transfer with phones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilesConfig {
    pub enabled: bool,
    /// Where received files go; `~` is the home directory. Empty means the
    /// XDG download directory's `hyprKvm` folder.
    pub download_dir: String,
    pub max_file_bytes: u64,
    /// Accept files from phones that hold the files grant without asking.
    /// Off by default: hyprKvm's Files popup (or `transfer-accept`) asks.
    pub auto_accept_phones: bool,
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            download_dir: String::new(),
            max_file_bytes: 4 * 1024 * 1024 * 1024,
            auto_accept_phones: false,
        }
    }
}

impl FilesConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The folder received files go into.
    pub fn download_path(&self) -> PathBuf {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let configured = self.download_dir.trim();
        if configured.is_empty() {
            return xdg_download_dir(&home).join("hyprKvm");
        }
        match configured.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None if configured == "~" => home,
            None => PathBuf::from(configured),
        }
    }
}

/// `XDG_DOWNLOAD_DIR` from `user-dirs.dirs`, else `~/Downloads`.
fn xdg_download_dir(home: &Path) -> PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let from_file = std::fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let value = line.trim().strip_prefix("XDG_DOWNLOAD_DIR=")?;
                let value = value.trim_matches('"');
                Some(match value.strip_prefix("$HOME") {
                    Some(rest) => home.join(rest.trim_start_matches('/')),
                    None => PathBuf::from(value),
                })
            })
        });
    from_file.unwrap_or_else(|| home.join("Downloads"))
}

/// The phone media remote.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    /// Fetch `https` artwork that players name by URL (streaming services,
    /// browsers). Off by default: it makes this computer contact the image's
    /// server. Only public addresses are fetched.
    pub fetch_remote_artwork: bool,
}

impl MediaConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Explicit membership in a single-coordinator notification set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(default)]
pub struct NotificationConfig {
    pub enabled: bool,
    pub coordinator_fingerprint: String,
    pub peers: Vec<String>,
}

impl NotificationConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// HyprMobile phones paired with this receiver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneConfig {
    /// Pass text sent from a phone on to connected PC peers, so the phone
    /// and every PC share one clipboard. On by default; turn off to keep the
    /// phone's clipboard on this machine only.
    #[serde(default = "default_true")]
    pub forward_clipboard_to_pcs: bool,
    /// Send every copy on this machine to connected phones. Off by default:
    /// a phone then gets this machine's clipboard only when it's sent on
    /// purpose, while copies made on the phone still arrive here.
    #[serde(default)]
    pub send_clipboard_to_phones: bool,
}

impl Default for PhoneConfig {
    fn default() -> Self {
        Self {
            forward_clipboard_to_pcs: true,
            send_clipboard_to_phones: false,
        }
    }
}

impl PhoneConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportMode {
    Connect,
    Listen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioLocalPlayback {
    Redirect,
    Mirror,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(rename = "AudioRoute"))]
#[serde(rename_all = "kebab-case")]
pub enum AudioRoutePreference {
    Disabled,
    LocalToPeer,
    PeerToLocal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioConfig {
    /// Explicit direction for new configs. `None` means migrate the legacy
    /// `enabled` flag as peer-to-local on the connector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<AudioRoutePreference>,
    #[serde(default)]
    pub enabled: bool,
    pub local_playback: AudioLocalPlayback,
    pub jitter_target_ms: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            route: Some(AudioRoutePreference::Disabled),
            enabled: false,
            local_playback: AudioLocalPlayback::Redirect,
            jitter_target_ms: 60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerConfig {
    #[serde(default = "default_peer_name")]
    pub name: String,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub pinned_fingerprint: String,
}

impl Default for PeerConfig {
    fn default() -> Self {
        Self {
            name: default_peer_name(),
            host: String::new(),
            port: default_port(),
            pinned_fingerprint: String::new(),
        }
    }
}

fn default_peer_name() -> String {
    "Peer".to_string()
}

const fn default_port() -> u16 {
    42_420
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct LayoutConfig {
    pub listener_position: PeerPosition,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            listener_position: PeerPosition::Left,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InputConfig {
    pub capture: InputCaptureConfig,
    pub inject: InputInjectConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputCaptureConfig {
    pub backend: String,
    #[serde(default)]
    pub output: String,
    #[serde(default = "default_release_hotkey")]
    pub release_hotkey: String,
    #[serde(default)]
    pub game_compatibility: GameCompatibilityMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputInjectConfig {
    pub backend: String,
    #[serde(default)]
    pub output: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(rename = "GameCompatibility"))]
#[serde(rename_all = "kebab-case")]
pub enum GameCompatibilityMode {
    Compatible,
    Borderless,
    #[default]
    AlwaysEnabled,
}

impl Default for InputCaptureConfig {
    fn default() -> Self {
        Self {
            backend: "auto".to_string(),
            output: String::new(),
            release_hotkey: default_release_hotkey(),
            game_compatibility: GameCompatibilityMode::default(),
        }
    }
}

impl Default for InputInjectConfig {
    fn default() -> Self {
        Self {
            backend: "auto".to_string(),
            output: String::new(),
        }
    }
}

fn default_release_hotkey() -> String {
    "Ctrl+Alt+Pause".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardConfig {
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub images_enabled: bool,
    pub max_bytes: usize,
    #[serde(default = "default_max_image_bytes")]
    pub max_image_bytes: usize,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            images_enabled: true,
            max_bytes: 1_048_576,
            max_image_bytes: default_max_image_bytes(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_max_image_bytes() -> usize {
    4 * 1024 * 1024
}

#[derive(Debug, Deserialize)]
struct ConfigFile {
    device_name: String,
    #[serde(default)]
    start_with_windows: bool,
    #[serde(default)]
    preferred_role: Option<Role>,
    #[serde(default)]
    transport: Option<TransportMode>,
    #[serde(default)]
    role: Option<Role>,
    #[serde(default)]
    release_hotkey: Option<String>,
    #[serde(default)]
    listen: Option<String>,
    #[serde(default)]
    monitor: Option<String>,
    #[serde(default)]
    peer: ConfigPeer,
    #[serde(default)]
    layout: Option<LayoutConfig>,
    #[serde(default)]
    input: ConfigInput,
    #[serde(default)]
    clipboard: ClipboardConfig,
    #[serde(default)]
    audio: Option<AudioConfig>,
    #[serde(default)]
    phone: PhoneConfig,
    #[serde(default)]
    notifications: NotificationConfig,
    #[serde(default)]
    media: MediaConfig,
    #[serde(default)]
    files: FilesConfig,
}

#[derive(Debug, Default, Deserialize)]
struct ConfigPeer {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    pinned_fingerprint: Option<String>,
    #[serde(default)]
    laptop: Option<LegacyPeerConfig>,
}

#[derive(Debug, Deserialize)]
struct LegacyPeerConfig {
    host: String,
    port: u16,
    position: PeerPosition,
    #[serde(default)]
    pinned_fingerprint: String,
}

#[derive(Debug, Default, Deserialize)]
struct ConfigInput {
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    game_compatibility: Option<GameCompatibilityMode>,
    #[serde(default)]
    capture: Option<ConfigInputCapture>,
    #[serde(default)]
    inject: Option<ConfigInputInject>,
}

#[derive(Debug, Default, Deserialize)]
struct ConfigInputCapture {
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    release_hotkey: Option<String>,
    #[serde(default)]
    game_compatibility: Option<GameCompatibilityMode>,
}

#[derive(Debug, Default, Deserialize)]
struct ConfigInputInject {
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    output: Option<String>,
}

impl ConfigFile {
    fn into_app_config(self) -> AppConfig {
        let legacy_role = self.role;
        let preferred_role = self
            .preferred_role
            .or(legacy_role)
            .or(match self.transport {
                Some(TransportMode::Connect) => Some(Role::Controller),
                Some(TransportMode::Listen) => Some(Role::Receiver),
                None => None,
            })
            .unwrap_or(Role::Receiver);
        let transport = self.transport.unwrap_or(match legacy_role {
            Some(Role::Controller) => TransportMode::Connect,
            Some(Role::Receiver) | None => TransportMode::Listen,
        });

        let ConfigPeer {
            name,
            host,
            port,
            pinned_fingerprint,
            laptop,
        } = self.peer;
        let listener_position = self
            .layout
            .map(|layout| layout.listener_position)
            .or_else(|| laptop.as_ref().map(|peer| peer.position))
            .unwrap_or(PeerPosition::Left);
        let peer = PeerConfig {
            name: name.unwrap_or_else(default_peer_name),
            host: host
                .or_else(|| laptop.as_ref().map(|peer| peer.host.clone()))
                .unwrap_or_default(),
            port: port
                .or_else(|| laptop.as_ref().map(|peer| peer.port))
                .unwrap_or_else(default_port),
            pinned_fingerprint: pinned_fingerprint
                .or_else(|| laptop.as_ref().map(|peer| peer.pinned_fingerprint.clone()))
                .unwrap_or_default(),
        };

        let legacy_backend = self.input.backend.unwrap_or_else(|| "auto".to_string());
        let capture = self.input.capture.unwrap_or_default();
        let inject = self.input.inject.unwrap_or_default();
        let input = InputConfig {
            capture: InputCaptureConfig {
                backend: capture.backend.unwrap_or_else(|| legacy_backend.clone()),
                output: capture.output.unwrap_or_default(),
                release_hotkey: capture
                    .release_hotkey
                    .or(self.release_hotkey)
                    .unwrap_or_else(default_release_hotkey),
                game_compatibility: capture
                    .game_compatibility
                    .or(self.input.game_compatibility)
                    .unwrap_or_default(),
            },
            inject: InputInjectConfig {
                backend: inject.backend.unwrap_or(legacy_backend),
                output: inject.output.or(self.monitor).unwrap_or_default(),
            },
        };

        let audio = self.audio.unwrap_or_else(|| AudioConfig {
            route: None,
            enabled: legacy_role == Some(Role::Controller),
            ..AudioConfig::default()
        });

        AppConfig {
            device_name: self.device_name,
            start_with_windows: self.start_with_windows,
            preferred_role,
            transport,
            listen: self.listen,
            peer,
            layout: LayoutConfig { listener_position },
            input,
            clipboard: self.clipboard,
            audio,
            phone: self.phone,
            notifications: self.notifications,
            media: self.media,
            files: self.files,
        }
    }
}

impl<'de> Deserialize<'de> for AppConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(ConfigFile::deserialize(deserializer)?.into_app_config())
    }
}

impl AppConfig {
    pub fn controller_default() -> Self {
        Self {
            device_name: "Main PC".to_string(),
            start_with_windows: false,
            preferred_role: Role::Controller,
            transport: TransportMode::Connect,
            listen: None,
            peer: PeerConfig {
                name: "Linux PC".to_string(),
                host: "192.168.0.11".to_string(),
                port: default_port(),
                pinned_fingerprint: String::new(),
            },
            layout: LayoutConfig::default(),
            input: InputConfig::default(),
            clipboard: ClipboardConfig::default(),
            audio: AudioConfig {
                route: Some(AudioRoutePreference::PeerToLocal),
                enabled: true,
                ..AudioConfig::default()
            },
            phone: PhoneConfig::default(),
            notifications: NotificationConfig::default(),
            media: MediaConfig::default(),
            files: FilesConfig::default(),
        }
    }

    pub fn receiver_default() -> Self {
        Self {
            device_name: "Lua".to_string(),
            start_with_windows: false,
            preferred_role: Role::Receiver,
            transport: TransportMode::Listen,
            listen: Some("0.0.0.0:42420".to_string()),
            peer: PeerConfig::default(),
            layout: LayoutConfig::default(),
            input: InputConfig {
                inject: InputInjectConfig {
                    output: "eDP-1".to_string(),
                    ..InputInjectConfig::default()
                },
                ..InputConfig::default()
            },
            clipboard: ClipboardConfig::default(),
            audio: AudioConfig::default(),
            phone: PhoneConfig::default(),
            notifications: NotificationConfig::default(),
            media: MediaConfig::default(),
            files: FilesConfig::default(),
        }
    }

    pub async fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text =
            tokio::fs::read_to_string(path)
                .await
                .map_err(|source| CommonError::ReadConfig {
                    path: path.to_path_buf(),
                    source,
                })?;
        toml::from_str(&text).map_err(|source| CommonError::ParseConfig {
            path: path.to_path_buf(),
            source,
        })
    }

    pub async fn load_migrating(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text =
            tokio::fs::read_to_string(path)
                .await
                .map_err(|source| CommonError::ReadConfig {
                    path: path.to_path_buf(),
                    source,
                })?;
        let config = toml::from_str::<Self>(&text).map_err(|source| CommonError::ParseConfig {
            path: path.to_path_buf(),
            source,
        })?;
        if config_needs_v2_migration(&text) {
            create_v1_backup(path, text.as_bytes()).await?;
            config.save(path).await?;
        }
        Ok(config)
    }

    pub fn load_blocking(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|source| CommonError::ReadConfig {
            path: path.to_path_buf(),
            source,
        })?;
        toml::from_str(&text).map_err(|source| CommonError::ParseConfig {
            path: path.to_path_buf(),
            source,
        })
    }

    pub async fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|source| CommonError::WriteConfig {
                    path: parent.to_path_buf(),
                    source,
                })?;
        }
        let text = toml::to_string_pretty(self).map_err(CommonError::EncodeConfig)?;
        tokio::fs::write(path, text)
            .await
            .map_err(|source| CommonError::WriteConfig {
                path: path.to_path_buf(),
                source,
            })
    }

    pub fn save_blocking(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| CommonError::WriteConfig {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let text = toml::to_string_pretty(self).map_err(CommonError::EncodeConfig)?;
        std::fs::write(path, text).map_err(|source| CommonError::WriteConfig {
            path: path.to_path_buf(),
            source,
        })
    }
}

fn config_needs_v2_migration(text: &str) -> bool {
    let Ok(toml::Value::Table(root)) = toml::from_str::<toml::Value>(text) else {
        return false;
    };
    root.contains_key("role")
        || root.contains_key("release_hotkey")
        || root.contains_key("monitor")
        || !root.contains_key("preferred_role")
        || !root.contains_key("transport")
        || root
            .get("peer")
            .and_then(toml::Value::as_table)
            .is_some_and(|peer| peer.contains_key("laptop"))
        || root
            .get("input")
            .and_then(toml::Value::as_table)
            .is_some_and(|input| {
                input.contains_key("backend") || input.contains_key("game_compatibility")
            })
}

fn backup_path(path: &Path) -> PathBuf {
    let mut backup = OsString::from(path.as_os_str());
    backup.push(".v1.bak");
    PathBuf::from(backup)
}

async fn create_v1_backup(path: &Path, contents: &[u8]) -> Result<()> {
    let backup = backup_path(path);
    if tokio::fs::try_exists(&backup)
        .await
        .map_err(|source| CommonError::WriteConfig {
            path: backup.clone(),
            source,
        })?
    {
        return Ok(());
    }

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut temporary_name = OsString::from(backup.as_os_str());
    temporary_name.push(format!(".tmp-{}-{nonce}", std::process::id()));
    let temporary = PathBuf::from(temporary_name);
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .await
        .map_err(|source| CommonError::WriteConfig {
            path: temporary.clone(),
            source,
        })?;
    if let Err(source) = file.write_all(contents).await {
        drop(file);
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(CommonError::WriteConfig {
            path: temporary,
            source,
        });
    }
    if let Err(source) = file.sync_all().await {
        drop(file);
        let _ = tokio::fs::remove_file(&temporary).await;
        return Err(CommonError::WriteConfig {
            path: temporary,
            source,
        });
    }
    drop(file);

    match tokio::fs::rename(&temporary, &backup).await {
        Ok(()) => Ok(()),
        Err(_) if tokio::fs::try_exists(&backup).await.unwrap_or(false) => {
            let _ = tokio::fs::remove_file(&temporary).await;
            Ok(())
        }
        Err(source) => {
            let _ = tokio::fs::remove_file(&temporary).await;
            Err(CommonError::WriteConfig {
                path: backup,
                source,
            })
        }
    }
}

pub fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "edge_kvm=info,info".into());

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

pub fn default_state_dir() -> PathBuf {
    std::env::var_os("EDGE_KVM_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| portable_app_dir().join("state"))
}

pub fn portable_config_path(file_name: &str) -> PathBuf {
    std::env::var_os("EDGE_KVM_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| portable_app_dir().join(file_name))
}

pub fn portable_app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The local address on the route to `peer_host` (an IP literal, IPv6 with
/// or without brackets): the address the other computer sees, rather than
/// whatever carries the default route, which may be a VPN. Host names and an
/// empty host fall back to [`detect_primary_local_ip`] so this never waits
/// on DNS.
pub fn local_ip_toward(peer_host: &str) -> Option<IpAddr> {
    let host = peer_host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    let Ok(peer) = host.parse::<IpAddr>() else {
        return detect_primary_local_ip();
    };
    let unspecified: IpAddr = match peer {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => std::net::Ipv6Addr::UNSPECIFIED.into(),
    };
    let toward = || {
        let socket = UdpSocket::bind(SocketAddr::new(unspecified, 0)).ok()?;
        socket.connect(SocketAddr::new(peer, 9)).ok()?;
        Some(socket.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified())
    };
    toward().or_else(detect_primary_local_ip)
}

pub fn detect_primary_local_ip() -> Option<IpAddr> {
    let socket = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).ok()?;
    socket.connect(SocketAddr::from(([1, 1, 1, 1], 80))).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

pub fn parse_listen_port(listen: &str) -> std::result::Result<u16, ConfigValidationError> {
    let (_, port) = split_host_port(listen).ok_or(ConfigValidationError::MissingListenPort)?;
    port.parse()
        .ok()
        .filter(|port| *port != 0)
        .ok_or(ConfigValidationError::InvalidListenPort)
}

pub fn update_listen_port(listen: Option<&str>, port: u16) -> String {
    let host = listen
        .and_then(split_host_port)
        .map(|(host, _)| host)
        .filter(|host| !host.trim().is_empty())
        .unwrap_or("0.0.0.0");

    if host.starts_with('[') && host.ends_with(']') {
        format!("{host}:{port}")
    } else if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

pub fn validate_device_name(name: &str) -> std::result::Result<(), ConfigValidationError> {
    if name.trim().is_empty() {
        Err(ConfigValidationError::EmptyDeviceName)
    } else {
        Ok(())
    }
}

pub fn validate_port(port: u16) -> std::result::Result<(), ConfigValidationError> {
    if port == 0 {
        Err(ConfigValidationError::InvalidPort)
    } else {
        Ok(())
    }
}

/// Accepts what the node can dial as `{host}:{port}`: an IPv4 address, an
/// IPv6 address in brackets, or a DNS host name.
pub fn validate_host(host: &str) -> std::result::Result<(), ConfigValidationError> {
    let host = host.trim();
    if host.is_empty() {
        return Err(ConfigValidationError::EmptyHost);
    }
    if let Some(inner) = host.strip_prefix('[') {
        return match inner.split_once(']') {
            Some((address, "")) if address.parse::<std::net::Ipv6Addr>().is_ok() => Ok(()),
            Some((address, rest))
                if address.parse::<std::net::Ipv6Addr>().is_ok() && rest.starts_with(':') =>
            {
                Err(ConfigValidationError::HostHasPort)
            }
            _ => Err(ConfigValidationError::InvalidHost),
        };
    }
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        return Err(ConfigValidationError::UnbracketedIpv6);
    }
    if let Some((name, port)) = host.rsplit_once(':') {
        return if !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && (name.parse::<Ipv4Addr>().is_ok() || is_host_name(name))
        {
            Err(ConfigValidationError::HostHasPort)
        } else {
            Err(ConfigValidationError::InvalidHost)
        };
    }
    if host.parse::<Ipv4Addr>().is_ok() || is_host_name(host) {
        Ok(())
    } else {
        Err(ConfigValidationError::InvalidHost)
    }
}

/// An RFC 1123 host name: dot-separated labels of letters, digits and
/// hyphens, none starting or ending with a hyphen. A name made only of
/// digits and dots is a mistyped IPv4 address, not a name.
fn is_host_name(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name);
    !name.is_empty()
        && name.len() <= 253
        && !name.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn split_host_port(value: &str) -> Option<(&str, &str)> {
    if let Some(rest) = value.strip_prefix('[') {
        let (host, port) = rest.split_once("]:")?;
        Some((host, port))
    } else {
        value.rsplit_once(':')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_ip_toward_follows_the_route_to_the_peer() {
        let loopback: IpAddr = Ipv4Addr::LOCALHOST.into();
        assert_eq!(local_ip_toward("127.0.0.1"), Some(loopback));
        assert_eq!(
            local_ip_toward("[::1]"),
            Some(std::net::Ipv6Addr::LOCALHOST.into())
        );
        // Host names and an empty host never resolve; they use the default route.
        assert_eq!(local_ip_toward("tera.local"), detect_primary_local_ip());
        assert_eq!(local_ip_toward(""), detect_primary_local_ip());
    }

    #[tokio::test]
    async fn config_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("receiver.toml");
        let expected = AppConfig::receiver_default();

        expected.save(&path).await.unwrap();
        let actual = AppConfig::load(&path).await.unwrap();

        assert_eq!(actual.preferred_role, Role::Receiver);
        assert_eq!(actual.transport, TransportMode::Listen);
        assert_eq!(actual.listen.as_deref(), Some("0.0.0.0:42420"));
        assert_eq!(actual.clipboard.max_bytes, 1_048_576);
        assert!(actual.clipboard.images_enabled);
        assert_eq!(actual.clipboard.max_image_bytes, 4_194_304);
        assert!(!actual.audio.enabled);
        assert_eq!(actual.audio.route, Some(AudioRoutePreference::Disabled));
        assert_eq!(actual.audio.local_playback, AudioLocalPlayback::Redirect);
    }

    #[test]
    fn new_controller_configs_enable_audio() {
        assert!(AppConfig::controller_default().audio.enabled);
        assert_eq!(
            AppConfig::controller_default().audio.route,
            Some(AudioRoutePreference::PeerToLocal)
        );
    }

    #[test]
    fn legacy_config_defaults_audio_to_disabled() {
        let config: AppConfig = toml::from_str(
            r#"
device_name = "Legacy"
role = "receiver"
listen = "0.0.0.0:42420"
"#,
        )
        .unwrap();
        assert!(!config.audio.enabled);
        assert_eq!(config.audio.route, None);
        assert_eq!(config.audio.jitter_target_ms, 60);
    }

    #[test]
    fn legacy_input_config_defaults_to_always_enabled_for_games() {
        let config: AppConfig = toml::from_str(
            r#"
device_name = "Legacy"
role = "controller"

[input]
backend = "auto"
"#,
        )
        .unwrap();
        assert_eq!(
            config.input.capture.game_compatibility,
            GameCompatibilityMode::AlwaysEnabled
        );
    }

    #[test]
    fn phase_zero_v1_controller_config_fixture_loads() {
        let config: AppConfig =
            toml::from_str(include_str!("../fixtures/controller-v1.toml")).unwrap();
        assert_eq!(config.preferred_role, Role::Controller);
        assert_eq!(config.transport, TransportMode::Connect);
        assert_eq!(config.input.capture.release_hotkey, "Ctrl+Alt+Pause");
        assert_eq!(config.peer.host, "192.168.0.11");
        assert_eq!(config.layout.listener_position, PeerPosition::Left);
        assert!(config.clipboard.enabled);
        assert!(config.clipboard.images_enabled);
        assert!(config.audio.enabled);
        assert_eq!(config.audio.route, None);
    }

    #[test]
    fn phase_zero_v1_receiver_config_fixture_loads() {
        let config: AppConfig =
            toml::from_str(include_str!("../fixtures/receiver-v1.toml")).unwrap();

        assert_eq!(config.preferred_role, Role::Receiver);
        assert_eq!(config.transport, TransportMode::Listen);
        assert_eq!(config.listen.as_deref(), Some("0.0.0.0:42420"));
        assert_eq!(config.input.inject.output, "eDP-1");
        assert_eq!(config.input.capture.release_hotkey, "Ctrl+Alt+Pause");
        assert!(config.clipboard.enabled);
        assert!(config.clipboard.images_enabled);
        assert!(!config.audio.enabled);
        assert_eq!(config.audio.route, None);
    }

    #[tokio::test]
    async fn legacy_config_migration_keeps_one_exact_backup_and_writes_v2() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("controller.toml");
        let legacy = include_str!("../fixtures/controller-v1.toml");
        tokio::fs::write(&path, legacy).await.unwrap();

        let config = AppConfig::load_migrating(&path).await.unwrap();
        let backup = tokio::fs::read_to_string(backup_path(&path)).await.unwrap();
        let migrated = tokio::fs::read_to_string(&path).await.unwrap();
        let root = toml::from_str::<toml::Value>(&migrated).unwrap();
        let root = root.as_table().unwrap();

        assert_eq!(backup, legacy);
        assert_eq!(config.transport, TransportMode::Connect);
        assert_eq!(config.peer.host, "192.168.0.11");
        assert_eq!(config.layout.listener_position, PeerPosition::Left);
        assert!(config.audio.enabled);
        assert!(config.clipboard.images_enabled);
        assert!(!root.contains_key("role"));
        assert!(!root.contains_key("release_hotkey"));
        assert!(!root.contains_key("monitor"));
        assert!(root.contains_key("preferred_role"));
        assert!(root.contains_key("transport"));
        assert!(root["peer"].as_table().unwrap().get("laptop").is_none());
    }

    #[test]
    fn update_listen_port_preserves_host() {
        assert_eq!(
            update_listen_port(Some("127.0.0.1:42420"), 42421),
            "127.0.0.1:42421"
        );
        assert_eq!(update_listen_port(None, 42420), "0.0.0.0:42420");
    }

    #[test]
    fn parse_listen_port_rejects_missing_or_zero_port() {
        assert_eq!(parse_listen_port("0.0.0.0:42420").unwrap(), 42420);
        assert_eq!(
            parse_listen_port("0.0.0.0"),
            Err(ConfigValidationError::MissingListenPort)
        );
        assert_eq!(
            parse_listen_port("0.0.0.0:0"),
            Err(ConfigValidationError::InvalidListenPort)
        );
    }

    #[test]
    fn validation_rejects_empty_name_and_host() {
        assert_eq!(
            validate_device_name("  "),
            Err(ConfigValidationError::EmptyDeviceName)
        );
        assert_eq!(validate_host(""), Err(ConfigValidationError::EmptyHost));
        assert_eq!(validate_port(0), Err(ConfigValidationError::InvalidPort));
    }

    #[test]
    fn hosts_must_be_dialable() {
        for ok in [
            "192.168.0.11",
            " 192.168.0.11 ",
            "lua",
            "lua.local",
            "my-pc.example.com.",
            "[fd00::1]",
            "[::1]",
        ] {
            assert_eq!(validate_host(ok), Ok(()), "{ok}");
        }
        for (bad, expected) in [
            ("not a host!", ConfigValidationError::InvalidHost),
            ("lua_pc", ConfigValidationError::InvalidHost),
            ("-lua", ConfigValidationError::InvalidHost),
            ("192.168.0.300", ConfigValidationError::InvalidHost),
            ("192.168.0", ConfigValidationError::InvalidHost),
            ("[fd00::1", ConfigValidationError::InvalidHost),
            ("[lua]", ConfigValidationError::InvalidHost),
            ("http://lua", ConfigValidationError::InvalidHost),
            ("fd00::1", ConfigValidationError::UnbracketedIpv6),
            ("192.168.0.11:42420", ConfigValidationError::HostHasPort),
            ("lua.local:42420", ConfigValidationError::HostHasPort),
            ("[fd00::1]:42420", ConfigValidationError::HostHasPort),
        ] {
            assert_eq!(validate_host(bad), Err(expected), "{bad}");
        }
    }

    #[test]
    fn phone_settings_are_optional_and_share_the_clipboard_by_default() {
        let config = AppConfig::receiver_default();
        assert!(config.phone.forward_clipboard_to_pcs);
        assert!(!config.phone.send_clipboard_to_phones);
        let saved = toml::to_string_pretty(&config).unwrap();
        assert!(!saved.contains("[phone]"), "{saved}");
        let reloaded: AppConfig = toml::from_str(&saved).unwrap();
        assert!(reloaded.phone.forward_clipboard_to_pcs);

        let mut text = saved;
        text.push_str(
            "\n[phone]\nforward_clipboard_to_pcs = false\nsend_clipboard_to_phones = true\n",
        );
        let loaded: AppConfig = toml::from_str(&text).unwrap();
        assert!(!loaded.phone.forward_clipboard_to_pcs);
        assert!(loaded.phone.send_clipboard_to_phones);
    }
    #[test]
    fn explicit_notification_membership_survives_config_roundtrip() {
        let mut config = AppConfig::receiver_default();
        config.notifications = NotificationConfig {
            enabled: true,
            coordinator_fingerprint: "main-fingerprint".into(),
            peers: vec!["laptop-fingerprint".into()],
        };
        let text = toml::to_string(&config).unwrap();
        let restored: AppConfig = toml::from_str(&text).unwrap();
        assert_eq!(restored.notifications, config.notifications);
        assert!(!AppConfig::receiver_default().notifications.enabled);
    }
}
