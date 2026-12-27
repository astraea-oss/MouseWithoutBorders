//! The editable settings draft and its validation, shared by every UI and
//! by the backend, which re-validates whatever a UI asks it to save.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use edge_common::{
    AppConfig, AudioLocalPlayback, AudioRoutePreference, GameCompatibilityMode, NotificationConfig,
    PeerPosition, TransportMode, parse_listen_port, update_listen_port, validate_device_name,
    validate_host, validate_port,
};
use serde::{Deserialize, Serialize};

use crate::{
    NotificationSetup,
    protocol::{ControlError, ErrorKind, SettingsView},
};

/// Audio buffer sizes a UI offers.
pub const AUDIO_BUFFERS_MS: [u32; 5] = [40, 60, 80, 120, 160];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ClipboardMode {
    Off,
    Text,
    TextAndImages,
}

/// Everything a settings page edits. Applying it writes these into a config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct SettingsDraft {
    pub device_name: String,
    /// Optional for a Linux node: with an address it dials that computer, and
    /// either way it accepts computers and phones that dial it.
    pub peer_host: String,
    /// Kept as text so a UI can hold what the user typed until validation.
    pub port: String,
    pub position: PeerPosition,
    pub game_compatibility: GameCompatibilityMode,
    pub clipboard: ClipboardMode,
    pub forward_phone_clipboard: bool,
    /// Send every copy here to connected phones, not only on request.
    #[serde(default)]
    pub send_clipboard_to_phones: bool,
    pub audio_route: AudioRoutePreference,
    pub audio_play_local: bool,
    pub jitter_target_ms: u32,
    pub notifications: NotificationConfig,
    /// Where files from phones are saved; empty for the default
    /// (Downloads/hyprKvm).
    #[serde(default)]
    pub files_download_dir: String,
    /// Ask before saving files from phones.
    #[serde(default)]
    pub files_ask: bool,
}

/// Why a draft can't be saved, tied to the field a UI should mark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct FieldError {
    /// The draft field, or `"draft"` when it isn't one field's fault.
    pub field: String,
    pub message: String,
}

impl SettingsDraft {
    pub fn from_config(config: &AppConfig) -> Self {
        // Both computers use one port: the one this node listens on and the
        // one it dials.
        let port = match config.transport {
            TransportMode::Connect => config.peer.port,
            TransportMode::Listen => config
                .listen
                .as_deref()
                .and_then(|listen| parse_listen_port(listen).ok())
                .unwrap_or(42_420),
        };
        Self {
            device_name: config.device_name.clone(),
            peer_host: config.peer.host.clone(),
            port: port.to_string(),
            position: config.layout.listener_position,
            game_compatibility: config.input.capture.game_compatibility,
            clipboard: match (config.clipboard.enabled, config.clipboard.images_enabled) {
                (false, _) => ClipboardMode::Off,
                (true, false) => ClipboardMode::Text,
                (true, true) => ClipboardMode::TextAndImages,
            },
            forward_phone_clipboard: config.phone.forward_clipboard_to_pcs,
            send_clipboard_to_phones: config.phone.send_clipboard_to_phones,
            audio_route: config.audio.route.unwrap_or(if config.audio.enabled {
                AudioRoutePreference::PeerToLocal
            } else {
                AudioRoutePreference::Disabled
            }),
            audio_play_local: config.audio.local_playback == AudioLocalPlayback::Mirror,
            jitter_target_ms: config.audio.jitter_target_ms,
            notifications: config.notifications.clone(),
            files_download_dir: config.files.download_dir.clone(),
            files_ask: !config.files.auto_accept_phones,
        }
    }

    /// Writes the draft into a copy of `original`. `connector_only` is for the
    /// Windows app, which can only dial, so it needs an address.
    pub fn apply(&self, original: &AppConfig, connector_only: bool) -> Result<AppConfig> {
        validate_device_name(&self.device_name)?;
        let port = self.parsed_port()?;

        let mut config = original.clone();
        config.device_name = self.device_name.trim().to_string();
        config.input.capture.game_compatibility = self.game_compatibility;
        config.clipboard.enabled = self.clipboard != ClipboardMode::Off;
        config.clipboard.images_enabled = self.clipboard == ClipboardMode::TextAndImages;
        config.phone.forward_clipboard_to_pcs = self.forward_phone_clipboard;
        config.phone.send_clipboard_to_phones = self.send_clipboard_to_phones;
        config.audio.route = Some(self.audio_route);
        config.audio.enabled = self.audio_route != AudioRoutePreference::Disabled;
        config.audio.local_playback = if self.audio_play_local {
            AudioLocalPlayback::Mirror
        } else {
            AudioLocalPlayback::Redirect
        };
        config.audio.jitter_target_ms = self.jitter_target_ms;
        config.notifications = self.notifications.clone();
        validate_download_dir(&self.files_download_dir)?;
        config.files.download_dir = self.files_download_dir.trim().to_string();
        config.files.auto_accept_phones = !self.files_ask;
        let host = self.peer_host.trim();
        if connector_only || !host.is_empty() {
            validate_host(host)?;
        }
        config.peer.host = host.to_string();
        config.peer.port = port;
        config.layout.listener_position = self.position;
        if !connector_only {
            config.listen = Some(update_listen_port(config.listen.as_deref(), port));
        }
        // Kept for older builds and the Windows app; a Linux node listens
        // either way and dials whenever it has an address.
        config.transport = if connector_only || !host.is_empty() {
            TransportMode::Connect
        } else {
            TransportMode::Listen
        };
        Ok(config)
    }

    fn parsed_port(&self) -> Result<u16> {
        let port = self
            .port
            .trim()
            .parse::<u16>()
            .ok()
            .context("port must be a number between 1 and 65535")?;
        validate_port(port)?;
        Ok(port)
    }

    /// Every problem with the draft, each tied to its field. Empty means
    /// [`apply`](Self::apply) succeeds.
    pub fn validate(
        &self,
        connector_only: bool,
        saved_notifications: &NotificationConfig,
        setup: Option<&NotificationSetup>,
    ) -> Vec<FieldError> {
        let mut errors = Vec::new();
        let mut push = |field: &str, error: &dyn std::fmt::Display| {
            errors.push(FieldError {
                field: field.to_string(),
                message: error.to_string(),
            });
        };
        if let Err(error) = validate_device_name(&self.device_name) {
            push("device_name", &error);
        }
        if let Err(error) = self.parsed_port() {
            push("port", &error);
        }
        let host = self.peer_host.trim();
        if (connector_only || !host.is_empty())
            && let Err(error) = validate_host(host)
        {
            push("peer_host", &error);
        }
        if !AUDIO_BUFFERS_MS.contains(&self.jitter_target_ms) {
            push(
                "jitter_target_ms",
                &format!("audio buffer must be one of {AUDIO_BUFFERS_MS:?} ms"),
            );
        }
        if self.notifications != *saved_notifications
            && let Err(error) = validate_notification_selection(&self.notifications, setup)
        {
            push("notifications", &error);
        }
        if let Err(error) = validate_download_dir(&self.files_download_dir) {
            push("files_download_dir", &error);
        }
        errors
    }
}

/// A save folder must be absolute (or start with `~/`); empty is the default.
pub fn validate_download_dir(dir: &str) -> Result<()> {
    let dir = dir.trim();
    anyhow::ensure!(
        dir.is_empty()
            || dir == "~"
            || dir.starts_with("~/")
            || std::path::Path::new(dir).is_absolute(),
        "the save folder must be a full path, like ~/Downloads/hyprKvm"
    );
    Ok(())
}

/// Notification enrollment has to name paired computers and keep history
/// with its current owner.
pub fn validate_notification_selection(
    config: &NotificationConfig,
    setup: Option<&NotificationSetup>,
) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }
    let setup = setup.context("Connect to the running node before enabling notifications")?;
    anyhow::ensure!(
        !config.peers.is_empty(),
        "Choose a paired computer to share notifications with"
    );
    anyhow::ensure!(
        config
            .peers
            .iter()
            .all(|id| setup.computers.iter().any(|p| &p.fingerprint == id)),
        "Only paired computers can share notifications; remove any unpaired devices from the selection"
    );
    anyhow::ensure!(
        config.coordinator_fingerprint == setup.identity
            || config.peers.contains(&config.coordinator_fingerprint),
        "Choose an enrolled computer to store history"
    );
    anyhow::ensure!(
        !setup.has_store || config.coordinator_fingerprint == setup.coordinator,
        "History already belongs to another computer; changing its owner requires migration"
    );
    Ok(())
}

/// Loads, validates, and compare-and-swaps the node's settings file for both
/// online backends (`edge-receiver-linux`) and offline UI callers (`hyprkvm-ui`).
#[derive(Debug, Clone)]
pub struct SettingsStore {
    path: PathBuf,
    connector_only: bool,
}

impl SettingsStore {
    pub fn new(path: impl Into<PathBuf>, connector_only: bool) -> Self {
        Self {
            path: path.into(),
            connector_only,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    async fn load_config(&self) -> Result<AppConfig, ControlError> {
        AppConfig::load(&self.path).await.map_err(|error| {
            ControlError::new(
                ErrorKind::Failed,
                format!("couldn't read {}: {error}", self.path.display()),
            )
        })
    }

    pub async fn load(&self) -> Result<SettingsView, ControlError> {
        let config = self.load_config().await?;
        Ok(SettingsView {
            draft: SettingsDraft::from_config(&config),
            config_path: std::path::absolute(&self.path).unwrap_or_else(|_| self.path.clone()),
            connector_only: self.connector_only,
            local_address: edge_common::local_ip_toward(&config.peer.host)
                .map(|ip| ip.to_string()),
            audio_buffers_ms: AUDIO_BUFFERS_MS.to_vec(),
        })
    }

    pub async fn validate(
        &self,
        draft: &SettingsDraft,
        setup: Option<&NotificationSetup>,
    ) -> Result<Vec<FieldError>, ControlError> {
        let config = self.load_config().await?;
        Ok(draft.validate(self.connector_only, &config.notifications, setup))
    }

    pub async fn save(
        &self,
        draft: &SettingsDraft,
        base: &SettingsDraft,
        setup: Option<&NotificationSetup>,
    ) -> Result<AppConfig, ControlError> {
        let config = self.load_config().await?;
        if SettingsDraft::from_config(&config) != *base {
            return Err(ControlError::new(
                ErrorKind::Conflict,
                "the settings changed since this page loaded; reload and try again",
            ));
        }
        let errors = draft.validate(self.connector_only, &config.notifications, setup);
        if !errors.is_empty() {
            return Err(ControlError::invalid(errors));
        }
        let updated = draft
            .apply(&config, self.connector_only)
            .map_err(|error| ControlError::new(ErrorKind::Invalid, format!("{error:#}")))?;
        updated.save(&self.path).await.map_err(|error| {
            ControlError::new(ErrorKind::Failed, format!("couldn't save: {error}"))
        })?;
        Ok(updated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_survives_a_draft_round_trip() {
        let config = AppConfig::receiver_default();
        let draft = SettingsDraft::from_config(&config);
        let applied = draft.apply(&config, false).unwrap();
        assert_eq!(SettingsDraft::from_config(&applied), draft);
    }

    #[test]
    fn validation_names_each_bad_field() {
        let config = AppConfig::receiver_default();
        let mut draft = SettingsDraft::from_config(&config);
        draft.device_name = "  ".into();
        draft.port = "70000".into();
        draft.jitter_target_ms = 55;
        let fields: Vec<_> = draft
            .validate(false, &config.notifications, None)
            .into_iter()
            .map(|error| error.field)
            .collect();
        assert_eq!(fields, ["device_name", "port", "jitter_target_ms"]);
        assert!(draft.apply(&config, false).is_err());
    }

    #[test]
    fn file_settings_reach_the_config() {
        let config = AppConfig::receiver_default();
        let mut draft = SettingsDraft::from_config(&config);
        assert!(
            draft.files_ask,
            "files from phones wait for an answer by default"
        );
        draft.files_download_dir = "~/Phone".into();
        draft.files_ask = false;
        let applied = draft.apply(&config, false).unwrap();
        assert_eq!(applied.files.download_dir, "~/Phone");
        assert!(applied.files.auto_accept_phones);
        assert_eq!(SettingsDraft::from_config(&applied), draft);

        draft.files_download_dir = "Downloads/relative".into();
        assert!(
            draft
                .validate(false, &config.notifications, None)
                .iter()
                .any(|error| error.field == "files_download_dir")
        );
        assert!(draft.apply(&config, false).is_err());
    }

    #[test]
    fn the_windows_app_needs_an_address() {
        let config = AppConfig::controller_default();
        let mut draft = SettingsDraft::from_config(&config);
        draft.peer_host = String::new();
        assert!(
            draft
                .validate(true, &config.notifications, None)
                .iter()
                .any(|error| error.field == "peer_host")
        );
        assert!(
            draft
                .validate(false, &config.notifications, None)
                .is_empty()
        );
    }

    #[test]
    fn unchanged_notifications_are_not_revalidated() {
        let mut config = AppConfig::receiver_default();
        config.notifications.enabled = true;
        let draft = SettingsDraft::from_config(&config);
        // No setup to check against, but nothing about notifications changed.
        assert!(
            draft
                .validate(false, &config.notifications, None)
                .is_empty()
        );
    }

    fn temp_config_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "edge-control-settings-store-{tag}-{}-{nanos}.toml",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn settings_store_loads_validates_saves_and_detects_conflicts() {
        let path = temp_config_path("cas");
        let initial = AppConfig::receiver_default();
        initial.save(&path).await.unwrap();

        let store = SettingsStore::new(&path, false);
        let view = store.load().await.unwrap();
        assert!(view.config_path.is_absolute());
        assert!(!view.connector_only);
        assert_eq!(view.audio_buffers_ms, AUDIO_BUFFERS_MS);

        // Happy-path save updates the file on disk.
        let mut next = view.draft.clone();
        next.device_name = "Updated Desk".into();
        assert!(store.validate(&next, None).await.unwrap().is_empty());
        let saved = store.save(&next, &view.draft, None).await.unwrap();
        assert_eq!(saved.device_name, "Updated Desk");
        assert_eq!(store.load().await.unwrap().draft.device_name, "Updated Desk");

        // Stale base returns Conflict.
        let conflict = store.save(&next, &view.draft, None).await.unwrap_err();
        assert_eq!(conflict.kind, ErrorKind::Conflict);

        // Invalid draft returns Invalid with field errors.
        let mut bad = next.clone();
        bad.port = "99999".into();
        let invalid = store.save(&bad, &next, None).await.unwrap_err();
        assert_eq!(invalid.kind, ErrorKind::Invalid);
        assert!(invalid.fields.iter().any(|f| f.field == "port"));

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn settings_store_missing_file_returns_failed() {
        let path = temp_config_path("missing");
        let store = SettingsStore::new(&path, true);
        let err = store.load().await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::Failed);
    }
}
