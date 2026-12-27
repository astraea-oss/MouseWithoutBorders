//! The framed control protocol (`edge_control::protocol`) on the receiver's
//! control socket, shared by hyprKvm, the CLI subcommands, and the legacy
//! settings windows.
//!
//! The receiver stays the only owner of sessions, pins and the config file.
//! Every request maps onto `ReceiverHub`, `PhoneSessions`, `FilesHub`, or
//! `systemd`; nothing here edits pins directly.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use edge_common::AppConfig;
use edge_control::{
    SettingsDraft,
    framing::{FrameError, parse_preamble, read_frame_async, supports, write_frame_async},
    protocol::{
        ClientMessage, ControlError, DeviceGrants, DeviceKind, ErrorKind, Event, FileTransfer,
        Hello, Outcome, PROTOCOL_VERSION, PeerGrant, PhoneGrant, PhoneMediaAction,
        PhonePairingOffer, PhonePairingUpdate, Reply, Request, ServerMessage, SettingsView,
        Snapshot, TransferAction,
    },
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite},
    sync::{mpsc, oneshot, watch},
    time,
};

use crate::{
    append_portable_log,
    files_hub::{FilesHub, TransferView},
    notification_setup::NotificationControl,
    phone::{GrantOutcome, PairingOffer, PhoneRequest},
    phone_files::FilesAction,
    receiver_hub::{CommandError, ReceiverCommand, ReceiverHub},
};

/// Requests a client may queue before the server stops reading from it.
const REQUEST_QUEUE: usize = 16;
const PHONE_LIST_TIMEOUT: Duration = Duration::from_millis(500);
/// Sending reads the clipboard, which can take a moment for an image.
const PHONE_SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// Revoking waits for the phone to stop the feature, and then for its
/// session to end if it doesn't (5 s each).
const PHONE_GRANT_TIMEOUT: Duration = Duration::from_secs(12);

/// What the server needs from the running receiver.
#[derive(Clone)]
pub(crate) struct ControlContext {
    pub requests: mpsc::UnboundedSender<PhoneRequest>,
    pub hub: ReceiverHub,
    pub files: Option<FilesHub>,
    pub notifications: Option<NotificationControl>,
    pub config_path: PathBuf,
    pub log_path: PathBuf,
}

/// Serves one framed control client from the start of its stream.
pub(crate) async fn serve(
    mut reader: impl AsyncRead + Send + Unpin + 'static,
    mut writer: impl AsyncWrite + Unpin,
    context: ControlContext,
) -> Result<(), FrameError> {
    let mut preamble = [0; 8];
    reader.read_exact(&mut preamble).await?;
    let version = parse_preamble(preamble)?;
    if !supports(version) {
        write_frame_async(
            &mut writer,
            &ServerMessage::Incompatible {
                server_protocol: PROTOCOL_VERSION,
            },
        )
        .await?;
        return Ok(());
    }
    write_frame_async(&mut writer, &ServerMessage::Hello(hello(&context))).await?;

    // Reading happens on its own task so a half-read frame is never lost to
    // a select! branch being cancelled.
    let (incoming_tx, mut incoming) = mpsc::channel(REQUEST_QUEUE);
    let read_task = tokio::spawn(async move {
        loop {
            let message = read_frame_async::<ClientMessage>(&mut reader).await;
            let fatal = matches!(
                message,
                Err(FrameError::Closed | FrameError::TooLarge(_) | FrameError::Io(_))
            );
            if incoming_tx.send(message).await.is_err() || fatal {
                break;
            }
        }
    });
    let _read_task = crate::AbortOnDropTask(read_task);

    let mut connection = Connection {
        context,
        status: None,
        transfers_watch: None,
        pairing: None,
        download_dir: None,
    };
    let result = loop {
        tokio::select! {
            message = incoming.recv() => {
                let message = match message {
                    Some(Ok(message)) => message,
                    Some(Err(FrameError::Malformed(error))) => {
                        // The frame boundary is intact, so keep the connection.
                        let outcome = Outcome::Error(ControlError::new(
                            ErrorKind::BadRequest,
                            format!("unreadable request: {error}"),
                        ));
                        write_frame_async(&mut writer, &ServerMessage::Response { id: 0, outcome }).await?;
                        continue;
                    }
                    Some(Err(error)) => break Err(error),
                    None => break Ok(()),
                };
                let (outcome, after) = connection.handle(message.request).await;
                write_frame_async(&mut writer, &ServerMessage::Response { id: message.id, outcome }).await?;
                match after {
                    After::Nothing => {}
                    After::Restart => {
                        let event = Event::Stopping { restarting: true };
                        write_frame_async(&mut writer, &ServerMessage::Event { event }).await.ok();
                        restart_receiver(&connection.context);
                    }
                }
            }
            changed = watch_changed(&mut connection.status) => {
                if changed.is_err() {
                    // The hub closed its watch channel: the receiver is shutting down.
                    let event = Event::Stopping { restarting: false };
                    write_frame_async(&mut writer, &ServerMessage::Event { event }).await.ok();
                    break Ok(());
                }
                let snapshot = connection
                    .status
                    .as_mut()
                    .map(|rx| rx.borrow_and_update().clone())
                    .unwrap_or_else(|| connection.context.hub.snapshot());
                let event = Event::Snapshot(Box::new(snapshot));
                write_frame_async(&mut writer, &ServerMessage::Event { event }).await?;
            }
            changed = watch_changed(&mut connection.transfers_watch) => {
                if changed.is_err() {
                    connection.transfers_watch = None;
                    continue;
                }
                let list = connection
                    .transfers_watch
                    .as_mut()
                    .map(|rx| rx.borrow_and_update().clone())
                    .unwrap_or_default();
                let folder = connection.download_dir().await;
                let transfers = list
                    .into_iter()
                    .map(|view| file_transfer(view, folder.as_deref()))
                    .collect();
                let event = Event::Transfers { transfers };
                write_frame_async(&mut writer, &ServerMessage::Event { event }).await?;
            }
            outcome = paired(&mut connection.pairing) => {
                connection.pairing = None;
                let update = match outcome {
                    Some(name) => {
                        append_portable_log(&connection.context.log_path, format!("hyprKvm paired phone {name}"));
                        PhonePairingUpdate::Paired { name }
                    }
                    None => PhonePairingUpdate::Closed,
                };
                let event = Event::PhonePairing(update);
                write_frame_async(&mut writer, &ServerMessage::Event { event }).await?;
            }
        }
    };
    connection.close_pairing();
    result
}

fn hello(context: &ControlContext) -> Hello {
    let state_dir = edge_common::default_state_dir();
    Hello {
        protocol: PROTOCOL_VERSION,
        backend_version: env!("CARGO_PKG_VERSION").to_string(),
        platform: "linux".to_string(),
        pid: std::process::id(),
        executable: std::env::current_exe().unwrap_or_default(),
        config_path: absolute(&context.config_path),
        log_path: absolute(&context.log_path),
        state_dir: absolute(&state_dir),
        service_managed: std::env::var_os("EDGE_KVM_SERVICE_MANAGED").is_some(),
    }
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Waits for a watch receiver to change, or forever when not subscribed.
async fn watch_changed<T>(
    rx: &mut Option<watch::Receiver<T>>,
) -> Result<(), watch::error::RecvError> {
    match rx {
        Some(rx) => rx.changed().await,
        None => std::future::pending().await,
    }
}

struct PendingPairing {
    paired: oneshot::Receiver<String>,
    deadline: time::Instant,
}

/// The paired phone's name, or `None` once the window closes or expires.
async fn paired(pairing: &mut Option<PendingPairing>) -> Option<String> {
    match pairing {
        Some(pending) => time::timeout_at(pending.deadline, &mut pending.paired)
            .await
            .ok()
            .and_then(Result::ok),
        None => std::future::pending().await,
    }
}

enum After {
    Nothing,
    Restart,
}

struct Connection {
    context: ControlContext,
    status: Option<watch::Receiver<Snapshot>>,
    transfers_watch: Option<watch::Receiver<Vec<TransferView>>>,
    pairing: Option<PendingPairing>,
    /// Where files from phones are saved, read once per connection.
    download_dir: Option<PathBuf>,
}

fn file_transfer(view: TransferView, folder: Option<&Path>) -> FileTransfer {
    FileTransfer {
        id: hex::encode(view.id),
        phone: view.phone,
        phone_name: view.phone_name,
        folder: view
            .incoming
            .then(|| folder.map(Path::to_path_buf))
            .flatten(),
        incoming: view.incoming,
        state: view.state,
        files: view.files,
        sizes: view.sizes,
        duplicates: view.duplicates,
        done_bytes: view.done_bytes,
        total_bytes: view.total_bytes,
    }
}

fn error(kind: ErrorKind, message: impl Into<String>) -> Outcome {
    Outcome::Error(ControlError::new(kind, message))
}

fn command_error(err: CommandError) -> Outcome {
    let kind = match err {
        CommandError::Unavailable(_) => ErrorKind::Unavailable,
        CommandError::Busy(_) => ErrorKind::Busy,
    };
    error(kind, err.message())
}

fn grant_name(grant: PhoneGrant) -> &'static str {
    match grant {
        PhoneGrant::Media => edge_crypto::GRANT_MEDIA,
        PhoneGrant::Files => edge_crypto::GRANT_FILES,
    }
}

fn peer_grant_name(grant: PeerGrant) -> &'static str {
    match grant {
        PeerGrant::Files => edge_crypto::GRANT_FILES,
    }
}

fn grant_outcome(
    result: Result<Result<GrantOutcome, oneshot::error::RecvError>, time::error::Elapsed>,
    device_label: &str,
) -> Result<(Outcome, After), Outcome> {
    match result {
        Ok(Ok(GrantOutcome::Ok { warning })) => {
            if let Some(warning) = warning {
                tracing::warn!(%warning, "{device_label} grant changed");
            }
            Ok(done())
        }
        Ok(Ok(GrantOutcome::RevokedNotSaved(why))) => Err(error(
            ErrorKind::Failed,
            format!("Off for now, but the saved setting couldn't be updated: {why}"),
        )),
        Ok(Ok(GrantOutcome::NotFound)) => Err(error(
            ErrorKind::NotFound,
            format!("That {device_label} is no longer paired"),
        )),
        Ok(Ok(GrantOutcome::PinChanged)) => Err(error(
            ErrorKind::Conflict,
            format!("That {device_label} was paired again with another key; try again"),
        )),
        Ok(Ok(GrantOutcome::Error(text))) => Err(error(ErrorKind::Failed, text)),
        Ok(Err(_)) => Err(error(
            ErrorKind::Unavailable,
            "phone sessions aren't running",
        )),
        Err(_) => Err(error(
            ErrorKind::Failed,
            "the change didn't finish in time",
        )),
    }
}

fn done() -> (Outcome, After) {
    (Outcome::Ok(Reply::Done), After::Nothing)
}

impl Connection {
    async fn handle(&mut self, request: Request) -> (Outcome, After) {
        match self.try_handle(request).await {
            Ok(result) => result,
            Err(outcome) => (outcome, After::Nothing),
        }
    }

    async fn try_handle(&mut self, request: Request) -> Result<(Outcome, After), Outcome> {
        Ok(match request {
            Request::Subscribe => {
                let mut status = self.context.hub.subscribe();
                let snapshot = status.borrow_and_update().clone();
                self.status = Some(status);
                if let Some(files) = &self.context.files {
                    let mut rx = files.subscribe();
                    rx.mark_unchanged();
                    self.transfers_watch = Some(rx);
                }
                (snapshot_reply(snapshot), After::Nothing)
            }
            Request::Snapshot => (snapshot_reply(self.context.hub.snapshot()), After::Nothing),
            Request::SetInputForwarding { enabled } => {
                self.context
                    .hub
                    .set_input_forwarding(enabled)
                    .map_err(command_error)?;
                done()
            }
            Request::SetController { controller } => {
                self.context
                    .hub
                    .set_controller(controller)
                    .map_err(command_error)?;
                done()
            }
            Request::SetAudio { target } => {
                self.context.hub.choose_audio(target);
                done()
            }
            Request::Disconnect => {
                self.context.hub.command(ReceiverCommand::Disconnect);
                done()
            }
            Request::Reconnect => {
                self.context.hub.command(ReceiverCommand::Reconnect);
                done()
            }
            Request::ArmComputerPairing => {
                self.context.hub.command(ReceiverCommand::ArmPairing);
                done()
            }
            Request::StartPhonePairing => {
                self.close_pairing();
                let (reply, offer) = oneshot::channel();
                let (paired_tx, paired) = oneshot::channel();
                self.context
                    .requests
                    .send(PhoneRequest::OpenPairing {
                        reply,
                        paired: paired_tx,
                    })
                    .map_err(|_| error(ErrorKind::Unavailable, "phone sessions aren't running"))?;
                let PairingOffer { uri, expires_in } = offer
                    .await
                    .map_err(|_| error(ErrorKind::Failed, "phone pairing didn't open"))?;
                self.pairing = Some(PendingPairing {
                    paired,
                    deadline: time::Instant::now() + expires_in,
                });
                (
                    Outcome::Ok(Reply::PhonePairing(PhonePairingOffer {
                        uri,
                        expires_in_secs: expires_in.as_secs(),
                    })),
                    After::Nothing,
                )
            }
            Request::CancelPhonePairing => {
                self.close_pairing();
                done()
            }
            Request::UnpairPhone { name } => {
                let (reply, result) = oneshot::channel();
                self.context
                    .requests
                    .send(PhoneRequest::Unpair {
                        name: name.clone(),
                        reply,
                    })
                    .map_err(|_| error(ErrorKind::Unavailable, "phone sessions aren't running"))?;
                match result.await {
                    Ok(Ok(true)) => done(),
                    Ok(Ok(false)) => {
                        return Err(error(ErrorKind::NotFound, format!("{name} isn't paired")));
                    }
                    Ok(Err(message)) => return Err(error(ErrorKind::Failed, message)),
                    Err(_) => {
                        return Err(error(ErrorKind::Failed, "no answer from phone sessions"));
                    }
                }
            }
            Request::Settings => {
                let config = self.load_config().await?;
                (
                    Outcome::Ok(Reply::Settings(Box::new(SettingsView {
                        draft: SettingsDraft::from_config(&config),
                        config_path: absolute(&self.context.config_path),
                        connector_only: false,
                        local_address: edge_common::local_ip_toward(&config.peer.host)
                            .map(|ip| ip.to_string()),
                        audio_buffers_ms: edge_control::AUDIO_BUFFERS_MS.to_vec(),
                    }))),
                    After::Nothing,
                )
            }
            Request::ValidateSettings { draft } => {
                let config = self.load_config().await?;
                let setup = self.notification_setup().await;
                let errors = draft.validate(false, &config.notifications, setup.as_ref());
                (Outcome::Ok(Reply::Validation { errors }), After::Nothing)
            }
            Request::SaveSettings { draft, base } => {
                let config = self.load_config().await?;
                if SettingsDraft::from_config(&config) != base {
                    return Err(error(
                        ErrorKind::Conflict,
                        "the settings changed since this page loaded; reload and try again",
                    ));
                }
                let setup = self.notification_setup().await;
                let errors = draft.validate(false, &config.notifications, setup.as_ref());
                if !errors.is_empty() {
                    return Err(Outcome::Error(ControlError::invalid(errors)));
                }
                let updated = draft
                    .apply(&config, false)
                    .map_err(|e| error(ErrorKind::Invalid, format!("{e:#}")))?;
                updated
                    .save(&self.context.config_path)
                    .await
                    .map_err(|e| error(ErrorKind::Failed, format!("couldn't save: {e}")))?;
                append_portable_log(
                    &self.context.log_path,
                    "settings saved from hyprKvm; restarting node",
                );
                (
                    Outcome::Ok(Reply::Saved { restarting: true }),
                    After::Restart,
                )
            }
            Request::Autostart => {
                let enabled = tokio::task::spawn_blocking(crate::systemd::autostart)
                    .await
                    .ok()
                    .flatten();
                (Outcome::Ok(Reply::Autostart { enabled }), After::Nothing)
            }
            Request::SetAutostart { enabled } => {
                tokio::task::spawn_blocking(move || crate::systemd::set_autostart(enabled))
                    .await
                    .map_err(|e| error(ErrorKind::Failed, e.to_string()))?
                    .map_err(|e| error(ErrorKind::Failed, format!("{e:#}")))?;
                done()
            }
            Request::Notifications => {
                let setup = self.notification_setup().await;
                (
                    Outcome::Ok(Reply::Notifications {
                        setup: setup.map(Box::new),
                    }),
                    After::Nothing,
                )
            }
            Request::InstallNotificationBridge { shell_path } => {
                let setup = self.notification_setup().await.ok_or_else(|| {
                    error(ErrorKind::Unavailable, "notification sharing isn't running")
                })?;
                let text = tokio::task::spawn_blocking(move || {
                    crate::notification_setup::install_bridge(&shell_path, &setup.socket_path)
                })
                .await
                .map_err(|e| error(ErrorKind::Failed, e.to_string()))?
                .map_err(|e| error(ErrorKind::Failed, format!("{e:#}")))?;
                (Outcome::Ok(Reply::Message { text }), After::Nothing)
            }
            Request::SendClipboardToPhone { fingerprint } => {
                let (reply, result) = oneshot::channel();
                self.context
                    .requests
                    .send(PhoneRequest::SendClipboard { fingerprint, reply })
                    .map_err(|_| error(ErrorKind::Unavailable, "phone sessions aren't running"))?;
                match time::timeout(PHONE_SEND_TIMEOUT, result).await {
                    Ok(Ok(Ok(text))) => (Outcome::Ok(Reply::Message { text }), After::Nothing),
                    Ok(Ok(Err(text))) => return Err(error(ErrorKind::Failed, text)),
                    Ok(Err(_)) => {
                        return Err(error(ErrorKind::Unavailable, "the phone disconnected"));
                    }
                    Err(_) => {
                        return Err(error(ErrorKind::Failed, "the phone didn't answer in time"));
                    }
                }
            }
            Request::StopPhoneView { fingerprint } => {
                self.context
                    .requests
                    .send(PhoneRequest::StopView { fingerprint })
                    .map_err(|_| error(ErrorKind::Unavailable, "phone sessions aren't running"))?;
                done()
            }
            Request::PhoneMediaCommand {
                fingerprint,
                player_id,
                action,
            } => {
                use edge_protocol::MediaCommandKind;
                let command = match action {
                    PhoneMediaAction::Play => MediaCommandKind::Play,
                    PhoneMediaAction::Pause => MediaCommandKind::Pause,
                    PhoneMediaAction::Next => MediaCommandKind::Next,
                    PhoneMediaAction::Previous => MediaCommandKind::Previous,
                };
                self.context
                    .requests
                    .send(PhoneRequest::PlayerCommand {
                        fingerprint,
                        player_id,
                        command,
                    })
                    .map_err(|_| error(ErrorKind::Unavailable, "phone sessions aren't running"))?;
                done()
            }
            Request::DeviceGrants { kind, target } => {
                let (reply, grants) = oneshot::channel();
                let req = match kind {
                    DeviceKind::Phone => PhoneRequest::Grants {
                        target: target.clone(),
                        reply,
                    },
                    DeviceKind::Peer => PhoneRequest::PeerGrants {
                        target: target.clone(),
                        reply,
                    },
                };
                self.context
                    .requests
                    .send(req)
                    .map_err(|_| error(ErrorKind::Unavailable, "phone sessions aren't running"))?;
                match time::timeout(PHONE_LIST_TIMEOUT, grants).await {
                    Ok(Ok(Some(found))) => (
                        Outcome::Ok(Reply::DeviceGrants(DeviceGrants {
                            name: found.name,
                            fingerprint: found.fingerprint,
                            connected: found.connected,
                            grants: found.grants,
                        })),
                        After::Nothing,
                    ),
                    Ok(Ok(None)) => {
                        return Err(error(
                            ErrorKind::NotFound,
                            format!("nothing called {target} is paired"),
                        ));
                    }
                    Ok(Err(_)) => {
                        return Err(error(ErrorKind::Unavailable, "phone sessions aren't running"));
                    }
                    Err(_) => {
                        return Err(error(ErrorKind::Failed, "no answer from phone sessions"));
                    }
                }
            }
            Request::SetPhoneGrant {
                fingerprint,
                grant,
                enabled,
            } => {
                let (reply, result) = oneshot::channel();
                self.context
                    .requests
                    .send(PhoneRequest::SetGrant {
                        target: fingerprint.clone(),
                        expected: Some(fingerprint),
                        grant: grant_name(grant).to_string(),
                        enabled,
                        reply,
                    })
                    .map_err(|_| error(ErrorKind::Unavailable, "phone sessions aren't running"))?;
                grant_outcome(time::timeout(PHONE_GRANT_TIMEOUT, result).await, "phone")?
            }
            Request::SetPeerGrant {
                fingerprint,
                grant,
                enabled,
            } => {
                let (reply, result) = oneshot::channel();
                self.context
                    .requests
                    .send(PhoneRequest::SetPeerGrant {
                        target: fingerprint.clone(),
                        expected: Some(fingerprint),
                        grant: peer_grant_name(grant).to_string(),
                        enabled,
                        reply,
                    })
                    .map_err(|_| error(ErrorKind::Unavailable, "phone sessions aren't running"))?;
                grant_outcome(time::timeout(PHONE_GRANT_TIMEOUT, result).await, "computer")?
            }
            Request::Transfers => {
                let transfers = self.transfers().await;
                (Outcome::Ok(Reply::Transfers { transfers }), After::Nothing)
            }
            Request::SendFilesToPhone { fingerprint, paths } => {
                let count = paths.len();
                let (reply, result) = oneshot::channel();
                self.context
                    .requests
                    .send(PhoneRequest::SendFiles {
                        device: fingerprint,
                        paths,
                        reply,
                    })
                    .map_err(|_| error(ErrorKind::Unavailable, "phone sessions aren't running"))?;
                match result.await {
                    Ok(Ok(id)) => {
                        let message = if count == 1 {
                            "Sending 1 file".to_string()
                        } else {
                            format!("Sending {count} files")
                        };
                        (
                            Outcome::Ok(Reply::TransferQueued { id, message }),
                            After::Nothing,
                        )
                    }
                    Ok(Err(message)) => return Err(error(ErrorKind::Failed, message)),
                    Err(_) => {
                        return Err(error(ErrorKind::Failed, "no answer from phone sessions"));
                    }
                }
            }
            Request::TransferAction { id, action } => {
                let (reply, result) = oneshot::channel();
                let action = match action {
                    TransferAction::Accept => FilesAction::Accept,
                    TransferAction::Decline => FilesAction::Decline,
                    TransferAction::Cancel => FilesAction::Cancel,
                };
                self.context
                    .requests
                    .send(PhoneRequest::TransferAction { id, action, reply })
                    .map_err(|_| error(ErrorKind::Unavailable, "phone sessions aren't running"))?;
                match result.await {
                    Ok(Ok(())) => done(),
                    Ok(Err(message)) => return Err(error(ErrorKind::Unavailable, message)),
                    Err(_) => {
                        return Err(error(ErrorKind::Failed, "no answer from phone sessions"));
                    }
                }
            }
            Request::SetFilesAutoAccept { enabled } => {
                let mut config = self.load_config().await?;
                config.files.auto_accept_phones = enabled;
                config
                    .save(&self.context.config_path)
                    .await
                    .map_err(|e| error(ErrorKind::Failed, format!("couldn't save: {e}")))?;
                self.context
                    .requests
                    .send(PhoneRequest::SetFilesAutoAccept { enabled })
                    .map_err(|_| error(ErrorKind::Unavailable, "phone sessions aren't running"))?;
                append_portable_log(
                    &self.context.log_path,
                    format!("hyprKvm set auto-accept from phones to {enabled}"),
                );
                done()
            }
            Request::Diagnostics => {
                let report = self.report();
                (Outcome::Ok(Reply::Diagnostics { report }), After::Nothing)
            }
            Request::Quit => {
                append_portable_log(&self.context.log_path, "quit requested from hyprKvm");
                self.context.hub.command(ReceiverCommand::Quit);
                done()
            }
        })
    }

    async fn download_dir(&mut self) -> Option<PathBuf> {
        if self.download_dir.is_none() {
            if let Some(files) = &self.context.files {
                self.download_dir = Some(files.settings().download_dir.clone());
            } else if let Ok(config) = self.load_config().await {
                self.download_dir = Some(config.files.download_path());
            }
        }
        self.download_dir.clone()
    }

    /// Recent transfers, newest first; empty when file transfer isn't enabled.
    async fn transfers(&mut self) -> Vec<FileTransfer> {
        let folder = self.download_dir().await;
        let list = if let Some(files) = &self.context.files {
            files.list()
        } else {
            let (reply, list) = oneshot::channel();
            if self
                .context
                .requests
                .send(PhoneRequest::Transfers { reply })
                .is_err()
            {
                return Vec::new();
            }
            time::timeout(PHONE_LIST_TIMEOUT, list)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        };
        list.into_iter()
            .map(|view| file_transfer(view, folder.as_deref()))
            .collect()
    }

    async fn load_config(&self) -> Result<AppConfig, Outcome> {
        AppConfig::load(&self.context.config_path)
            .await
            .map_err(|e| {
                error(
                    ErrorKind::Failed,
                    format!("couldn't read the settings: {e}"),
                )
            })
    }

    async fn notification_setup(&self) -> Option<edge_control::NotificationSetup> {
        match &self.context.notifications {
            Some(notifications) => notifications.setup().await.ok(),
            None => None,
        }
    }

    fn close_pairing(&mut self) {
        if self.pairing.take().is_some() {
            self.context.requests.send(PhoneRequest::ClosePairing).ok();
        }
    }

    fn report(&self) -> String {
        let hello = hello(&self.context);
        let snapshot = self.context.hub.snapshot();
        let mut report = format!(
            "edge-kvm {} (linux)\nconfig: {}\nstate: {}\nlog: {}\nstatus: {}\n",
            hello.backend_version,
            hello.config_path.display(),
            hello.state_dir.display(),
            hello.log_path.display(),
            snapshot.summary,
        );
        for diagnostic in &snapshot.diagnostics {
            report.push_str(&format!("{}: {}\n", diagnostic.key, diagnostic.value));
        }
        report.push_str(&format!(
            "last error: {}\nphones: {}\n",
            snapshot.last_error.as_deref().unwrap_or("none"),
            snapshot.phones.len()
        ));
        report
    }
}

fn snapshot_reply(snapshot: Snapshot) -> Outcome {
    Outcome::Ok(Reply::Snapshot(Box::new(snapshot)))
}

/// Restarts with the saved settings, the same way the settings window does:
/// a helper process stops this one and starts a replacement (or lets the
/// service manager do so).
fn restart_receiver(context: &ControlContext) {
    let pid = std::process::id().to_string();
    let spawned = std::env::current_exe().and_then(|executable| {
        std::process::Command::new(executable)
            .arg("--restart-node")
            .arg(&pid)
            .arg("--config")
            .arg(&context.config_path)
            .spawn()
    });
    if let Err(error) = spawned {
        append_portable_log(
            &context.log_path,
            format!("couldn't start the restart helper: {error}"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        files_hub::FilesSettings,
        phone::PhoneGrants,
        receiver_hub::{ControllerChoice, HubConfig},
    };
    use edge_control::{
        client::Client,
        framing::preamble,
        protocol::{AudioTarget, Controller},
    };
    use tokio::{io::AsyncWriteExt, net::UnixStream};

    fn test_hub() -> (ReceiverHub, mpsc::UnboundedReceiver<ReceiverCommand>) {
        ReceiverHub::new(HubConfig {
            transport: "Listen: 0.0.0.0:42420".into(),
            backend: "hyprland".into(),
            pairing_armed: false,
            notifications_enabled: false,
        })
    }

    fn context(
        dir: &Path,
    ) -> (
        ControlContext,
        mpsc::UnboundedReceiver<PhoneRequest>,
        mpsc::UnboundedReceiver<ReceiverCommand>,
    ) {
        let (requests, received) = mpsc::unbounded_channel();
        let (hub, commands) = test_hub();
        (
            ControlContext {
                requests,
                hub,
                files: None,
                notifications: None,
                config_path: dir.join("receiver.toml"),
                log_path: dir.join("receiver.log"),
            },
            received,
            commands,
        )
    }

    async fn connect(context: ControlContext) -> (Hello, Client, edge_control::client::Events) {
        let (client, server) = UnixStream::pair().unwrap();
        tokio::spawn(async move {
            let (reader, writer) = server.into_split();
            serve(reader, writer, context).await.ok();
        });
        let (reader, writer) = client.into_split();
        Client::handshake(reader, writer).await.unwrap()
    }

    #[tokio::test]
    async fn hello_identifies_the_instance_and_pushes_hub_and_transfer_events() {
        let dir = tempfile::tempdir().unwrap();
        let (mut ctx, _requests, _commands) = context(dir.path());
        let files = FilesHub::new(FilesSettings::from_config(
            &edge_common::FilesConfig::default(),
            "Lua",
            dir.path(),
        ));
        ctx.files = Some(files.clone());
        let hub = ctx.hub.clone();

        let (hello, client, mut events) = connect(ctx).await;
        assert_eq!(hello.protocol, PROTOCOL_VERSION);
        assert_eq!(hello.pid, std::process::id());
        assert!(hello.config_path.ends_with("receiver.toml"));
        let Reply::Snapshot(snapshot) = client.request(Request::Subscribe).await.unwrap() else {
            panic!("expected a snapshot");
        };
        assert!(snapshot.revision > 0);

        // Hub state change pushes Event::Snapshot immediately.
        hub.connected("Main PC".into());
        let Some(Event::Snapshot(pushed)) = events.recv().await else {
            panic!("expected Snapshot event");
        };
        assert_eq!(pushed.peer_name.as_deref(), Some("Main PC"));

        // FilesHub update pushes Event::Transfers immediately with zero polling.
        files.update(TransferView {
            id: [0x11; 16],
            phone: "aa:bb".into(),
            phone_name: "Pixel".into(),
            incoming: true,
            state: "receiving".into(),
            files: vec!["photo.jpg".into()],
            sizes: vec![42],
            duplicates: 0,
            done_bytes: 10,
            total_bytes: 42,
        });
        let Some(Event::Transfers { transfers }) = events.recv().await else {
            panic!("expected Transfers event");
        };
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].phone_name, "Pixel");

        // Hub shutdown delivers Event::Stopping cleanly without a tray.
        hub.shutdown();
        assert_eq!(
            events.recv().await,
            Some(Event::Stopping { restarting: false })
        );
    }

    #[tokio::test]
    async fn hub_commands_work_headless_without_a_tray() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _requests, mut commands) = context(dir.path());
        let hub = ctx.hub.clone();
        let (_hello, client, _events) = connect(ctx).await;

        // Disconnected: SetInputForwarding is Unavailable.
        let err = client
            .request(Request::SetInputForwarding { enabled: false })
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            edge_control::client::RequestError::Control(ControlError {
                kind: ErrorKind::Unavailable,
                ..
            })
        ));

        hub.connected("Main PC".into());
        hub.role_assignment("Lua".into(), "Main PC".into(), false, true);

        client
            .request(Request::SetInputForwarding { enabled: false })
            .await
            .unwrap();
        assert!(matches!(
            commands.recv().await,
            Some(ReceiverCommand::SetInputForwarding(false))
        ));

        client
            .request(Request::SetController {
                controller: Controller::Local,
            })
            .await
            .unwrap();
        assert!(matches!(
            commands.recv().await,
            Some(ReceiverCommand::SetController(ControllerChoice::Local))
        ));

        client
            .request(Request::SetAudio {
                target: AudioTarget::ToPeer,
            })
            .await
            .unwrap();
        assert!(matches!(
            commands.recv().await,
            Some(ReceiverCommand::SetAudio(crate::receiver_hub::AudioChoice::Local))
        ));

        client.request(Request::ArmComputerPairing).await.unwrap();
        assert!(matches!(
            commands.recv().await,
            Some(ReceiverCommand::ArmPairing)
        ));

        client.request(Request::Disconnect).await.unwrap();
        assert!(matches!(
            commands.recv().await,
            Some(ReceiverCommand::Disconnect)
        ));

        client.request(Request::Reconnect).await.unwrap();
        assert!(matches!(
            commands.recv().await,
            Some(ReceiverCommand::Reconnect)
        ));

        client.request(Request::Quit).await.unwrap();
        assert!(matches!(commands.recv().await, Some(ReceiverCommand::Quit)));
    }

    fn answer_files(
        mut requests: mpsc::UnboundedReceiver<PhoneRequest>,
    ) -> mpsc::UnboundedReceiver<String> {
        let (seen_tx, seen) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(request) = requests.recv().await {
                match request {
                    PhoneRequest::Transfers { reply } => {
                        reply
                            .send(vec![TransferView {
                                id: [0xab; 16],
                                phone: "aa:bb".into(),
                                phone_name: "CMF Phone".into(),
                                incoming: true,
                                state: "waiting for you".into(),
                                files: vec!["a.jpg".into(), "b.pdf".into()],
                                sizes: vec![3, 5],
                                duplicates: 0,
                                done_bytes: 0,
                                total_bytes: 8,
                            }])
                            .ok();
                    }
                    PhoneRequest::SendFiles {
                        device,
                        paths,
                        reply,
                    } => {
                        seen_tx.send(format!("send {device} {}", paths.len())).ok();
                        reply.send(Ok("ab12".into())).ok();
                    }
                    PhoneRequest::TransferAction { id, action, reply } => {
                        seen_tx.send(format!("{action:?} {id}")).ok();
                        reply.send(Ok(())).ok();
                    }
                    PhoneRequest::SetFilesAutoAccept { enabled } => {
                        seen_tx.send(format!("auto {enabled}")).ok();
                    }
                    _ => {}
                }
            }
        });
        seen
    }

    #[tokio::test]
    async fn file_requests_reach_the_phone_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let (context, requests, _commands) = context(dir.path());
        AppConfig::receiver_default()
            .save(&context.config_path)
            .await
            .unwrap();
        let mut seen = answer_files(requests);
        let (_hello, client, _events) = connect(context.clone()).await;

        let Reply::Transfers { transfers } = client.request(Request::Transfers).await.unwrap()
        else {
            panic!("expected transfers");
        };
        assert_eq!(transfers.len(), 1);
        assert_eq!(transfers[0].id, "ab".repeat(16));
        assert_eq!(transfers[0].sizes, [3, 5]);
        assert!(transfers[0].folder.is_some());

        let reply = client
            .request(Request::SendFilesToPhone {
                fingerprint: "aa:bb".into(),
                paths: vec!["/tmp/a".into(), "/tmp/b".into()],
            })
            .await
            .unwrap();
        assert_eq!(
            reply,
            Reply::TransferQueued {
                id: "ab12".into(),
                message: "Sending 2 files".into(),
            }
        );
        assert_eq!(seen.recv().await.unwrap(), "send aa:bb 2");

        client
            .request(Request::TransferAction {
                id: "abab".into(),
                action: TransferAction::Decline,
            })
            .await
            .unwrap();
        assert_eq!(seen.recv().await.unwrap(), "Decline abab");

        client
            .request(Request::SetFilesAutoAccept { enabled: false })
            .await
            .unwrap();
        assert_eq!(seen.recv().await.unwrap(), "auto false");
        let saved = AppConfig::load(&context.config_path).await.unwrap();
        assert!(!saved.files.auto_accept_phones);
    }

    #[tokio::test]
    async fn grant_queries_and_changes_report_typed_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (context, mut requests, _commands) = context(dir.path());
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut phone_answers = [
                GrantOutcome::Ok { warning: None },
                GrantOutcome::PinChanged,
                GrantOutcome::NotFound,
            ]
            .into_iter();
            while let Some(request) = requests.recv().await {
                match request {
                    PhoneRequest::Grants { target, reply } => {
                        let found = (target == "Pixel").then(|| PhoneGrants {
                            name: "Pixel".into(),
                            fingerprint: "aa:bb".into(),
                            connected: true,
                            grants: vec![("media".into(), true), ("files".into(), false)],
                        });
                        let _ = reply.send(found);
                    }
                    PhoneRequest::PeerGrants { target, reply } => {
                        let found = (target == "Main PC").then(|| PhoneGrants {
                            name: "Main PC".into(),
                            fingerprint: "cc:dd".into(),
                            connected: false,
                            grants: vec![("files".into(), true)],
                        });
                        let _ = reply.send(found);
                    }
                    PhoneRequest::SetGrant {
                        target,
                        expected,
                        grant,
                        enabled,
                        reply,
                    } => {
                        let _ = seen_tx.send((target, expected, grant, enabled));
                        let _ = reply.send(phone_answers.next().unwrap());
                    }
                    PhoneRequest::SetPeerGrant {
                        target,
                        expected,
                        grant,
                        enabled,
                        reply,
                    } => {
                        let _ = seen_tx.send((target, expected, grant, enabled));
                        let _ = reply.send(GrantOutcome::Ok { warning: None });
                    }
                    _ => {}
                }
            }
        });
        let (_hello, client, _events) = connect(context.clone()).await;

        let Reply::DeviceGrants(grants) = client
            .request(Request::DeviceGrants {
                kind: DeviceKind::Phone,
                target: "Pixel".into(),
            })
            .await
            .unwrap()
        else {
            panic!("expected DeviceGrants");
        };
        assert_eq!(grants.fingerprint, "aa:bb");
        assert!(grants.connected);

        let missing = client
            .request(Request::DeviceGrants {
                kind: DeviceKind::Phone,
                target: "Ghost".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(
            missing,
            edge_control::client::RequestError::Control(ControlError {
                kind: ErrorKind::NotFound,
                ..
            })
        ));

        client
            .request(Request::SetPhoneGrant {
                fingerprint: "aa:bb".into(),
                grant: PhoneGrant::Media,
                enabled: true,
            })
            .await
            .unwrap();
        assert_eq!(
            seen.recv().await.unwrap(),
            ("aa:bb".into(), Some("aa:bb".into()), "media".into(), true),
        );

        let conflict = client
            .request(Request::SetPhoneGrant {
                fingerprint: "aa:bb".into(),
                grant: PhoneGrant::Files,
                enabled: false,
            })
            .await
            .unwrap_err();
        assert!(matches!(
            conflict,
            edge_control::client::RequestError::Control(ControlError {
                kind: ErrorKind::Conflict,
                ..
            })
        ));
        assert_eq!(seen.recv().await.unwrap().2, "files");

        let not_found = client
            .request(Request::SetPhoneGrant {
                fingerprint: "aa:bb".into(),
                grant: PhoneGrant::Files,
                enabled: false,
            })
            .await
            .unwrap_err();
        assert!(matches!(
            not_found,
            edge_control::client::RequestError::Control(ControlError {
                kind: ErrorKind::NotFound,
                ..
            })
        ));
        let _ = seen.recv().await.unwrap();

        client
            .request(Request::SetPeerGrant {
                fingerprint: "cc:dd".into(),
                grant: PeerGrant::Files,
                enabled: false,
            })
            .await
            .unwrap();
        assert_eq!(
            seen.recv().await.unwrap(),
            ("cc:dd".into(), Some("cc:dd".into()), "files".into(), false),
        );
    }

    #[tokio::test]
    async fn bad_preamble_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (context, _requests, _commands) = context(dir.path());
        let (client, server) = UnixStream::pair().unwrap();
        let served = tokio::spawn(async move {
            let (reader, writer) = server.into_split();
            serve(reader, writer, context).await
        });
        let (_reader, mut writer) = client.into_split();
        writer.write_all(b"status\n\n").await.unwrap();
        assert!(matches!(
            served.await.unwrap(),
            Err(FrameError::BadPreamble)
        ));
    }

    #[tokio::test]
    async fn other_protocol_versions_are_told_and_closed() {
        let dir = tempfile::tempdir().unwrap();
        let (context, _requests, _commands) = context(dir.path());
        let (client, server) = UnixStream::pair().unwrap();
        tokio::spawn(async move {
            let (reader, writer) = server.into_split();
            serve(reader, writer, context).await.ok();
        });
        let (mut reader, mut writer) = client.into_split();
        writer
            .write_all(&preamble(PROTOCOL_VERSION + 1))
            .await
            .unwrap();
        let reply: ServerMessage = read_frame_async(&mut reader).await.unwrap();
        assert_eq!(
            reply,
            ServerMessage::Incompatible {
                server_protocol: PROTOCOL_VERSION
            }
        );
        assert!(matches!(
            read_frame_async::<ServerMessage>(&mut reader).await,
            Err(FrameError::Closed)
        ));
    }

    #[tokio::test]
    async fn malformed_requests_get_an_error_and_the_connection_survives() {
        let dir = tempfile::tempdir().unwrap();
        let (context, _requests, _commands) = context(dir.path());
        let (client, server) = UnixStream::pair().unwrap();
        tokio::spawn(async move {
            let (reader, writer) = server.into_split();
            serve(reader, writer, context).await.ok();
        });
        let (mut reader, mut writer) = client.into_split();
        writer.write_all(&preamble(PROTOCOL_VERSION)).await.unwrap();
        let _hello: ServerMessage = read_frame_async(&mut reader).await.unwrap();
        let mut bad = 9u32.to_be_bytes().to_vec();
        bad.extend_from_slice(b"not json!");
        writer.write_all(&bad).await.unwrap();
        let reply: ServerMessage = read_frame_async(&mut reader).await.unwrap();
        assert!(matches!(
            reply,
            ServerMessage::Response {
                id: 0,
                outcome: Outcome::Error(ControlError {
                    kind: ErrorKind::BadRequest,
                    ..
                })
            }
        ));
        write_frame_async(
            &mut writer,
            &ClientMessage {
                id: 5,
                request: Request::Snapshot,
            },
        )
        .await
        .unwrap();
        let reply: ServerMessage = read_frame_async(&mut reader).await.unwrap();
        assert!(matches!(reply, ServerMessage::Response { id: 5, .. }));
    }

    #[tokio::test]
    async fn oversized_frames_close_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let (context, _requests, _commands) = context(dir.path());
        let (client, server) = UnixStream::pair().unwrap();
        let served = tokio::spawn(async move {
            let (reader, writer) = server.into_split();
            serve(reader, writer, context).await
        });
        let (mut reader, mut writer) = client.into_split();
        writer.write_all(&preamble(PROTOCOL_VERSION)).await.unwrap();
        let _hello: ServerMessage = read_frame_async(&mut reader).await.unwrap();
        writer.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
        assert!(matches!(
            served.await.unwrap(),
            Err(FrameError::TooLarge(_))
        ));
    }

    #[tokio::test]
    async fn invalid_saves_leave_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (context, _requests, _commands) = context(dir.path());
        let config = AppConfig::receiver_default();
        config.save(&context.config_path).await.unwrap();
        let before = std::fs::read_to_string(&context.config_path).unwrap();
        let (_, client, _events) = connect(context.clone()).await;

        let base = SettingsDraft::from_config(&config);
        let mut draft = base.clone();
        draft.port = "0".into();
        let error = client
            .request(Request::SaveSettings {
                draft: draft.clone(),
                base: base.clone(),
            })
            .await
            .unwrap_err();
        let edge_control::client::RequestError::Control(error) = error else {
            panic!("expected a control error");
        };
        assert_eq!(error.kind, ErrorKind::Invalid);
        assert_eq!(error.fields[0].field, "port");
        assert_eq!(
            std::fs::read_to_string(&context.config_path).unwrap(),
            before
        );

        let mut stale = base.clone();
        stale.device_name = "Somewhere else".into();
        draft.port = "42421".into();
        let error = client
            .request(Request::SaveSettings { draft, base: stale })
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            edge_control::client::RequestError::Control(ControlError {
                kind: ErrorKind::Conflict,
                ..
            })
        ));
        assert_eq!(
            std::fs::read_to_string(&context.config_path).unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn validation_reports_fields_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let (context, _requests, _commands) = context(dir.path());
        AppConfig::receiver_default()
            .save(&context.config_path)
            .await
            .unwrap();
        let (_, client, _events) = connect(context).await;
        let Reply::Settings(view) = client.request(Request::Settings).await.unwrap() else {
            panic!("expected settings");
        };
        let mut draft = view.draft;
        draft.device_name = String::new();
        let Reply::Validation { errors } = client
            .request(Request::ValidateSettings { draft })
            .await
            .unwrap()
        else {
            panic!("expected validation");
        };
        assert_eq!(errors[0].field, "device_name");
    }

    #[tokio::test]
    async fn phone_pairing_reports_the_phone_and_closing_cancels_it() {
        let dir = tempfile::tempdir().unwrap();
        let (context, mut requests, _commands) = context(dir.path());
        let (_, client, mut events) = connect(context.clone()).await;

        let request = tokio::spawn(async move {
            let offer = client.request(Request::StartPhonePairing).await.unwrap();
            (client, offer)
        });
        let Some(PhoneRequest::OpenPairing { reply, paired }) = requests.recv().await else {
            panic!("expected OpenPairing");
        };
        reply
            .send(PairingOffer {
                uri: "hyprmobile://pair?v=1".into(),
                expires_in: Duration::from_secs(300),
            })
            .ok();
        let (client, offer) = request.await.unwrap();
        assert_eq!(
            offer,
            Reply::PhonePairing(PhonePairingOffer {
                uri: "hyprmobile://pair?v=1".into(),
                expires_in_secs: 300
            })
        );
        paired.send("Pixel".into()).unwrap();
        assert_eq!(
            events.recv().await,
            Some(Event::PhonePairing(PhonePairingUpdate::Paired {
                name: "Pixel".into()
            }))
        );

        let request = tokio::spawn(async move {
            client.request(Request::StartPhonePairing).await.unwrap();
            client
        });
        let Some(PhoneRequest::OpenPairing { reply, paired }) = requests.recv().await else {
            panic!("expected OpenPairing");
        };
        reply
            .send(PairingOffer {
                uri: "hyprmobile://pair?v=1".into(),
                expires_in: Duration::from_secs(300),
            })
            .ok();
        drop(request.await.unwrap());
        assert!(matches!(
            requests.recv().await,
            Some(PhoneRequest::ClosePairing)
        ));
        assert!(paired.is_closed());
    }
}
