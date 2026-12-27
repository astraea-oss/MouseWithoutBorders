//! The only operations the bundled pages can ask for. Protocol actions go
//! through [`control_request`], which enforces an exhaustive allowlist of
//! UI-permitted [`Request`] variants and handles offline settings via
//! [`edge_control::SettingsStore`]. Local desktop operations (file dialogs,
//! QR rendering, opening logs/received files, window management, starting the
//! backend) remain explicit commands here.

use std::{path::PathBuf, sync::Arc};

use edge_control::{
    SettingsStore,
    protocol::{ErrorKind, PhonePairingOffer, Reply, Request},
};
use serde::Serialize;
use tauri::State;

use crate::backend::{Backend, UiError, UiState};

type Result<T> = std::result::Result<T, UiError>;

fn unexpected(reply: Reply) -> UiError {
    UiError::new(
        ErrorKind::Failed,
        format!("unexpected reply from the backend: {reply:?}"),
    )
}

fn offline_store(offline_config: Option<PathBuf>) -> Result<SettingsStore> {
    let path = offline_config.ok_or_else(|| {
        UiError::new(
            ErrorKind::Unavailable,
            "start the backend once so hyprKvm knows which settings file it uses",
        )
    })?;
    Ok(SettingsStore::new(path, cfg!(windows)))
}

/// Exhaustive allowlist of [`Request`] variants JavaScript pages may invoke
/// through [`control_request`]. Adding a new `Request` variant in
/// `edge-control` requires an explicit allow/deny decision here.
fn is_allowed_from_ui(request: &Request) -> bool {
    match request {
        Request::SetInputForwarding { .. }
        | Request::SetController { .. }
        | Request::SetAudio { .. }
        | Request::Disconnect
        | Request::Reconnect
        | Request::ArmComputerPairing
        | Request::CancelPhonePairing
        | Request::UnpairPhone { .. }
        | Request::Settings
        | Request::ValidateSettings { .. }
        | Request::SaveSettings { .. }
        | Request::Autostart
        | Request::SetAutostart { .. }
        | Request::Notifications
        | Request::InstallNotificationBridge { .. }
        | Request::SendClipboardToPhone { .. }
        | Request::StopPhoneView { .. }
        | Request::PhoneMediaCommand { .. }
        | Request::SetPhoneGrant { .. }
        | Request::TransferAction { .. }
        | Request::SetFilesAutoAccept { .. }
        | Request::Quit => true,
        // Owned by Backend's subscription, dedicated local Tauri commands, or CLI-only.
        Request::Subscribe
        | Request::Snapshot
        | Request::StartPhonePairing
        | Request::Diagnostics
        | Request::DeviceGrants { .. }
        | Request::SetPeerGrant { .. }
        | Request::Transfers
        | Request::SendFilesToPhone { .. } => false,
    }
}

/// Validates and dispatches one control protocol request, falling back to
/// [`SettingsStore`] for offline settings operations.
async fn dispatch_control<F, Fut>(
    connected: bool,
    offline_config: Option<PathBuf>,
    request: Request,
    send_online: F,
) -> Result<Reply>
where
    F: FnOnce(Request) -> Fut,
    Fut: std::future::Future<Output = Result<Reply>>,
{
    if !is_allowed_from_ui(&request) {
        return Err(UiError::new(
            ErrorKind::BadRequest,
            "this request is not allowed from the UI directly",
        ));
    }
    if !connected {
        match request {
            Request::Settings => {
                let view = offline_store(offline_config)?.load().await?;
                return Ok(Reply::Settings(Box::new(view)));
            }
            Request::ValidateSettings { draft } => {
                let errors = offline_store(offline_config)?.validate(&draft, None).await?;
                return Ok(Reply::Validation { errors });
            }
            Request::SaveSettings { draft, base } => {
                offline_store(offline_config)?
                    .save(&draft, &base, None)
                    .await?;
                return Ok(Reply::Saved { restarting: false });
            }
            _ => {}
        }
    }
    send_online(request).await
}

#[tauri::command]
pub async fn control_request(
    backend: State<'_, Arc<Backend>>,
    request: Request,
) -> Result<Reply> {
    let connected = backend.is_connected();
    let offline = backend.offline_config();
    dispatch_control(connected, offline, request, |req| backend.request(req)).await
}

#[tauri::command]
pub fn ui_state(backend: State<'_, Arc<Backend>>) -> UiState {
    backend.state()
}

#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct PairingCode {
    pub uri: String,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub expires_in_secs: u64,
    /// The link as an SVG QR code, drawn here so the page needs no library.
    pub qr_svg: String,
}

#[tauri::command]
pub async fn start_phone_pairing(backend: State<'_, Arc<Backend>>) -> Result<PairingCode> {
    match backend.request(Request::StartPhonePairing).await? {
        Reply::PhonePairing(PhonePairingOffer {
            uri,
            expires_in_secs,
        }) => Ok(PairingCode {
            qr_svg: qr_svg(&uri)?,
            uri,
            expires_in_secs,
        }),
        other => Err(unexpected(other)),
    }
}

fn qr_svg(data: &str) -> Result<String> {
    use qrcode::{QrCode, render::svg};
    let code = QrCode::new(data.as_bytes())
        .map_err(|e| UiError::new(ErrorKind::Failed, format!("pairing link too long: {e}")))?;
    Ok(code
        .render::<svg::Color>()
        .quiet_zone(false)
        .dark_color(svg::Color("#111111"))
        .light_color(svg::Color("#ffffff"))
        .build())
}

/// Picks files with the desktop's chooser and queues them for a phone.
/// Returns what happened, or `None` if the chooser was cancelled.
#[tauri::command]
pub async fn send_files_to_phone(
    backend: State<'_, Arc<Backend>>,
    window: tauri::WebviewWindow,
    fingerprint: String,
    name: String,
) -> Result<Option<String>> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title(format!("Send to {name}"))
        .set_parent(&window)
        .pick_files()
        .await;
    let Some(picked) = picked else {
        return Ok(None);
    };
    let paths = picked
        .into_iter()
        .map(|file| file.path().to_path_buf())
        .collect();
    match backend
        .request(Request::SendFilesToPhone { fingerprint, paths })
        .await?
    {
        Reply::TransferQueued { message, .. } => Ok(Some(message)),
        Reply::Message { text } => Ok(Some(text)),
        other => Err(unexpected(other)),
    }
}

/// Chooses the folder files from phones are saved in; the page puts it in
/// the settings draft, which the backend validates on Save. `None` if
/// cancelled.
#[tauri::command]
pub async fn choose_download_folder(window: tauri::WebviewWindow) -> Result<Option<String>> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("Save files from phones in")
        .set_parent(&window)
        .pick_folder()
        .await;
    Ok(picked.map(|folder| folder.path().display().to_string()))
}

/// Opens a received file (by its index in the transfer), or with no index
/// the folder it was saved in. Paths come from the backend's report, never
/// from the page.
#[tauri::command]
pub async fn open_received(
    backend: State<'_, Arc<Backend>>,
    id: String,
    index: Option<usize>,
) -> Result<()> {
    let transfer = backend
        .transfer(&id)
        .ok_or_else(|| UiError::new(ErrorKind::NotFound, "that transfer is gone"))?;
    let folder = transfer
        .folder
        .filter(|_| transfer.incoming)
        .ok_or_else(|| UiError::new(ErrorKind::NotFound, "nothing was saved here"))?;
    let path = match index {
        Some(index) => {
            let name = transfer
                .files
                .get(index)
                .ok_or_else(|| UiError::new(ErrorKind::NotFound, "no such file"))?;
            // Saved names are plain file names; never follow one elsewhere.
            if name.contains('/') || name == ".." {
                return Err(UiError::new(ErrorKind::Invalid, "unexpected file name"));
            }
            folder.join(name)
        }
        None => folder,
    };
    crate::launch::open_path(&path).map_err(|e| UiError::new(ErrorKind::Failed, format!("{e:#}")))
}

#[tauri::command]
pub fn close_files_popup(app: tauri::AppHandle) {
    crate::windows::close_files(&app);
}

#[tauri::command]
pub async fn diagnostics(backend: State<'_, Arc<Backend>>) -> Result<String> {
    let ui = format!(
        "hyprKvm UI {} ({})\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS
    );
    match backend.request(Request::Diagnostics).await {
        Ok(Reply::Diagnostics { report }) => Ok(ui + &report),
        Ok(other) => Err(unexpected(other)),
        Err(error) => Ok(format!("{ui}backend: {}\n", error.message)),
    }
}

/// Starts the backend: through the user service when one is installed, so
/// there's never a second copy beside it, otherwise the executable that sits
/// next to this one.
#[tauri::command]
pub async fn start_backend(backend: State<'_, Arc<Backend>>) -> Result<String> {
    if backend.is_connected() {
        return Ok("already running".into());
    }
    let how = crate::launch::start_backend()
        .await
        .map_err(|e| UiError::new(ErrorKind::Failed, format!("{e:#}")))?;
    backend.mark_starting();
    Ok(how)
}

#[tauri::command]
pub async fn open_log(backend: State<'_, Arc<Backend>>) -> Result<()> {
    let hello = backend
        .hello()
        .ok_or_else(|| UiError::new(ErrorKind::Unavailable, "the backend isn't connected"))?;
    crate::launch::open_path(&hello.log_path)
        .map_err(|e| UiError::new(ErrorKind::Failed, format!("{e:#}")))
}

#[tauri::command]
pub fn open_phone_pairing(app: tauri::AppHandle) -> Result<()> {
    crate::windows::open_pair_phone(&app)
        .map_err(|e| UiError::new(ErrorKind::Failed, format!("{e:#}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn unreachable_online(_: Request) -> Result<Reply> {
        panic!("online sender should not be called")
    }

    #[tokio::test]
    async fn control_request_rejects_disallowed_requests() {
        for req in [
            Request::Subscribe,
            Request::SendFilesToPhone {
                fingerprint: "fp".into(),
                paths: vec![PathBuf::from("/etc/passwd")],
            },
            Request::DeviceGrants {
                kind: edge_control::protocol::DeviceKind::Phone,
                target: "Pixel".into(),
            },
            Request::SetPeerGrant {
                fingerprint: "fp".into(),
                grant: edge_control::protocol::PeerGrant::Files,
                enabled: true,
            },
        ] {
            let err = dispatch_control(true, None, req, unreachable_online)
                .await
                .unwrap_err();
            assert_eq!(err.kind, ErrorKind::BadRequest);
        }
    }

    #[tokio::test]
    async fn control_request_handles_offline_settings_via_settings_store() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "hyprkvm-ui-offline-settings-{}-{nanos}.toml",
            std::process::id()
        ));
        let mut initial = edge_common::AppConfig::receiver_default();
        // Windows (`connector_only = true`) requires a non-empty peer host.
        initial.peer.host = "192.168.1.10".into();
        initial.save(&path).await.unwrap();

        let Reply::Settings(view) =
            dispatch_control(false, Some(path.clone()), Request::Settings, unreachable_online)
                .await
                .unwrap()
        else {
            panic!("expected Settings reply");
        };

        let mut updated = view.draft.clone();
        updated.device_name = "Offline Edit".into();

        let Reply::Validation { errors } = dispatch_control(
            false,
            Some(path.clone()),
            Request::ValidateSettings {
                draft: updated.clone(),
            },
            unreachable_online,
        )
        .await
        .unwrap()
        else {
            panic!("expected Validation reply");
        };
        assert!(errors.is_empty());

        let Reply::Saved { restarting } = dispatch_control(
            false,
            Some(path.clone()),
            Request::SaveSettings {
                draft: updated,
                base: view.draft,
            },
            unreachable_online,
        )
        .await
        .unwrap()
        else {
            panic!("expected Saved reply");
        };
        assert!(!restarting);

        let reloaded = edge_common::AppConfig::load(&path).await.unwrap();
        assert_eq!(reloaded.device_name, "Offline Edit");
        let _ = std::fs::remove_file(&path);
    }

    /// Generates or verifies `apps/hyprkvm-ui/src/lib/types.gen.ts` from the
    /// Rust control protocol and UI types. Run with `UPDATE_TS=1` to update.
    #[cfg(feature = "ts")]
    #[test]
    fn typescript_bindings_match_rust_types() {
        use ts_rs::TS;
        let cfg = ts_rs::Config::default();

        let decls = [
            edge_common::PeerPosition::decl(&cfg),
            edge_common::GameCompatibilityMode::decl(&cfg),
            edge_common::AudioRoutePreference::decl(&cfg),
            edge_common::NotificationConfig::decl(&cfg),
            edge_control::ClipboardMode::decl(&cfg),
            edge_control::FieldError::decl(&cfg),
            edge_control::SettingsDraft::decl(&cfg),
            edge_control::NotificationComputer::decl(&cfg),
            edge_control::NotificationSetup::decl(&cfg),
            edge_control::protocol::LinkState::decl(&cfg),
            edge_control::protocol::Controller::decl(&cfg),
            edge_control::protocol::AudioTarget::decl(&cfg),
            edge_control::protocol::AudioState::decl(&cfg),
            edge_control::protocol::Capabilities::decl(&cfg),
            edge_control::protocol::Diagnostic::decl(&cfg),
            edge_control::protocol::Hello::decl(&cfg),
            edge_control::protocol::PhoneMediaAction::decl(&cfg),
            edge_control::protocol::PhoneNowPlaying::decl(&cfg),
            edge_control::protocol::PhoneState::decl(&cfg),
            edge_control::protocol::DeviceKind::decl(&cfg),
            edge_control::protocol::PeerGrant::decl(&cfg),
            edge_control::protocol::DeviceGrants::decl(&cfg),
            edge_control::protocol::PhoneGrant::decl(&cfg),
            edge_control::protocol::TransferAction::decl(&cfg),
            edge_control::protocol::FileTransfer::decl(&cfg),
            edge_control::protocol::PhonePairingOffer::decl(&cfg),
            edge_control::protocol::PhonePairingUpdate::decl(&cfg),
            edge_control::protocol::SettingsView::decl(&cfg),
            edge_control::protocol::Snapshot::decl(&cfg),
            edge_control::protocol::ErrorKind::decl(&cfg),
            edge_control::protocol::Request::decl(&cfg),
            edge_control::protocol::Reply::decl(&cfg),
            crate::backend::Connection::decl(&cfg),
            crate::backend::UiState::decl(&cfg),
            crate::backend::UiError::decl(&cfg),
            PairingCode::decl(&cfg),
        ];

        let mut out = String::from(
            "// Generated by `UPDATE_TS=1 cargo test --manifest-path apps/hyprkvm-ui/src-tauri/Cargo.toml --features ts typescript_bindings_match_rust_types`.\n// Do not edit by hand; edit the Rust definitions in edge-common, edge-control, or hyprkvm-ui/src-tauri.\n\n",
        );
        for decl in decls {
            out.push_str("export ");
            out.push_str(&decl);
            out.push_str("\n\n");
        }

        let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../src/lib/types.gen.ts");
        if std::env::var_os("UPDATE_TS").is_some() || !target.exists() {
            std::fs::write(&target, &out).unwrap();
        } else {
            let existing = std::fs::read_to_string(&target).unwrap();
            assert_eq!(
                existing, out,
                "apps/hyprkvm-ui/src/lib/types.gen.ts is out of date; re-run with UPDATE_TS=1"
            );
        }
    }
}
