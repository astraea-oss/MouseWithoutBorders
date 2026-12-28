//! Control Endpoint listener and CLI subcommands for the running receiver.
//!
//! All local control callers (hyprKvm, CLI subcommands, and legacy egui
//! windows) speak the framed `edge_control::protocol` over
//! `$XDG_RUNTIME_DIR/edge-kvm/control.sock` (mode 0600 in a 0700 directory).

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use clap::Subcommand;
use edge_control::{
    client::{Client, Events},
    protocol::{
        DeviceGrants, DeviceKind, Event, PeerGrant, PhoneGrant, PhonePairingUpdate, Reply, Request,
        TransferAction,
    },
};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::mpsc,
    time,
};

use crate::{
    AbortOnDropTask, append_portable_log, control_v1::ControlContext, files_hub::FilesHub,
    phone::PhoneRequest, receiver_hub::ReceiverHub,
};

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum ControlCommand {
    /// Show a QR code that pairs a phone with the running receiver.
    PairPhone,
    /// Forget a paired phone and disconnect it.
    UnpairPhone { name: String },
    /// List paired phones.
    ListPhones,
    /// Show what a paired phone may use.
    PhoneGrants {
        /// The phone's name or key fingerprint.
        device: String,
    },
    /// Turn a phone's media or files grant on or off. Turning one off stops
    /// it on a connected phone before this returns.
    PhoneGrant {
        /// The phone's name or key fingerprint.
        device: String,
        /// `media` or `files`.
        grant: String,
        state: GrantState,
    },
    /// Send files to a phone. It saves photos and videos to its gallery and
    /// anything else to Download/HyprMobile.
    SendFiles {
        /// The phone's name or key fingerprint.
        device: String,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// List recent file transfers.
    Transfers,
    /// Accept files a phone offered (when set to ask first).
    TransferAccept {
        /// The transfer id shown by `transfers` (a prefix is enough).
        id: String,
    },
    /// Decline files a phone offered.
    TransferDecline { id: String },
    /// Cancel a transfer in either direction.
    TransferCancel { id: String },
    /// Turn a paired computer's files grant on or off. A computer pair
    /// needs it on both computers.
    PeerGrant {
        /// The computer's name or key fingerprint.
        device: String,
        /// `files`.
        grant: String,
        state: GrantState,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum GrantState {
    On,
    Off,
}

pub(crate) fn socket_path() -> Option<PathBuf> {
    edge_control::endpoint::socket_path()
}

/// Starts serving the control socket. Returns `None` (after logging why) if
/// there's no runtime directory or another receiver already serves it.
pub(crate) async fn spawn_server(
    requests: mpsc::UnboundedSender<PhoneRequest>,
    hub: ReceiverHub,
    files: Option<FilesHub>,
    log_path: &Path,
    notifications: crate::notification_setup::NotificationControl,
    config_path: &Path,
) -> Option<AbortOnDropTask> {
    let Some(path) = socket_path() else {
        append_portable_log(
            log_path,
            "no XDG_RUNTIME_DIR; phone pairing commands are unavailable",
        );
        return None;
    };
    match bind(&path).await {
        Ok(listener) => {
            let context = ControlContext {
                requests,
                hub,
                files,
                notifications: Some(notifications),
                config_path: config_path.to_path_buf(),
                log_path: log_path.to_path_buf(),
            };
            Some(AbortOnDropTask(tokio::spawn(serve(listener, context))))
        }
        Err(error) => {
            tracing::warn!(%error, "control socket unavailable");
            append_portable_log(log_path, format!("control socket unavailable: {error:#}"));
            None
        }
    }
}

async fn bind(path: &Path) -> Result<UnixListener> {
    let dir = path.parent().context("control socket path has no parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    if path.exists() {
        if UnixStream::connect(path).await.is_ok() {
            anyhow::bail!("another receiver is already serving {}", path.display());
        }
        // Left behind by a receiver that didn't exit cleanly.
        std::fs::remove_file(path)?;
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("failed to bind {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

async fn serve(listener: UnixListener, context: ControlContext) {
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                append_portable_log(
                    &context.log_path,
                    format!("control socket accept failed: {error:#}"),
                );
                time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let context = context.clone();
        tokio::spawn(async move {
            let (reader, writer) = stream.into_split();
            if let Err(error) = crate::control_v1::serve(reader, writer, context).await {
                tracing::debug!(%error, "control client ended");
            }
        });
    }
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn parse_phone_grant(grant: &str) -> Result<PhoneGrant> {
    match grant {
        "media" => Ok(PhoneGrant::Media),
        "files" => Ok(PhoneGrant::Files),
        other => anyhow::bail!("unknown phone grant {other:?} (expected `media` or `files`)"),
    }
}

fn parse_peer_grant(grant: &str) -> Result<PeerGrant> {
    match grant {
        "files" => Ok(PeerGrant::Files),
        other => anyhow::bail!("unknown computer grant {other:?} (expected `files`)"),
    }
}

async fn show_grants(client: &Client, kind: DeviceKind, device: &str) -> Result<DeviceGrants> {
    let Reply::DeviceGrants(grants) = client
        .request(Request::DeviceGrants {
            kind,
            target: device.to_string(),
        })
        .await?
    else {
        anyhow::bail!("unexpected reply from the receiver");
    };
    println!("{} ({})", grants.name, grants.fingerprint);
    if kind == DeviceKind::Phone {
        println!(
            "  connected: {}",
            if grants.connected { "yes" } else { "no" }
        );
    }
    for (name, held) in &grants.grants {
        println!("  {name} {}", if *held { "on" } else { "off" });
    }
    Ok(grants)
}

/// Runs a control command against the running receiver and prints the result.
pub(crate) async fn run_client(command: ControlCommand) -> Result<()> {
    let (_hello, client, events) = Client::connect()
        .await
        .context("can't reach the running receiver; is edge-receiver-linux running?")?;
    run_client_with(command, &client, events).await
}

async fn run_client_with(
    command: ControlCommand,
    client: &Client,
    mut events: Events,
) -> Result<()> {
    match command {
        ControlCommand::PairPhone => {
            let Reply::PhonePairing(offer) = client.request(Request::StartPhonePairing).await?
            else {
                anyhow::bail!("unexpected reply from the receiver");
            };
            println!("{}", render_qr(&offer.uri)?);
            println!("Scan this with HyprMobile, or paste the link into the app:");
            println!("{}\n", offer.uri);
            println!(
                "Waiting up to {} minutes for the phone…",
                offer.expires_in_secs / 60
            );
            while let Some(event) = events.recv().await {
                if let Event::PhonePairing(update) = event {
                    match update {
                        PhonePairingUpdate::Paired { name } => {
                            println!("Paired {name}.");
                            return Ok(());
                        }
                        PhonePairingUpdate::Closed => {
                            anyhow::bail!(
                                "pairing closed before a phone paired (expired or replaced)"
                            );
                        }
                    }
                }
            }
            anyhow::bail!("lost the connection to the receiver while waiting for pairing");
        }
        ControlCommand::UnpairPhone { name } => {
            client
                .request(Request::UnpairPhone { name: name.clone() })
                .await?;
            println!("Unpaired {name} and disconnected it.");
        }
        ControlCommand::ListPhones => {
            let Reply::Snapshot(snapshot) = client.request(Request::Snapshot).await? else {
                anyhow::bail!("unexpected reply from the receiver");
            };
            if snapshot.phones.is_empty() {
                println!("No phones are paired.");
            } else {
                for phone in snapshot.phones {
                    let state = if phone.connected {
                        "connected"
                    } else {
                        "disconnected"
                    };
                    println!("{} {state}", phone.name);
                }
            }
        }
        ControlCommand::PhoneGrants { device } => {
            show_grants(client, DeviceKind::Phone, &device).await?;
        }
        ControlCommand::PhoneGrant {
            device,
            grant,
            state,
        } => {
            let parsed = parse_phone_grant(&grant)?;
            let found = show_grants(client, DeviceKind::Phone, &device).await?;
            let enabled = state == GrantState::On;
            let reply = client
                .request_with_timeout(
                    Request::SetPhoneGrant {
                        fingerprint: found.fingerprint,
                        grant: parsed,
                        enabled,
                    },
                    Duration::from_secs(15),
                )
                .await?;
            if let Reply::Message { text } = reply {
                eprintln!("warning: {text}");
            }
            println!(
                "{grant} is now {} for {}.",
                if enabled { "on" } else { "off" },
                found.name
            );
        }
        ControlCommand::PeerGrant {
            device,
            grant,
            state,
        } => {
            let parsed = parse_peer_grant(&grant)?;
            let found = show_grants(client, DeviceKind::Peer, &device).await?;
            let enabled = state == GrantState::On;
            let reply = client
                .request(Request::SetPeerGrant {
                    fingerprint: found.fingerprint,
                    grant: parsed,
                    enabled,
                })
                .await?;
            if let Reply::Message { text } = reply {
                eprintln!("warning: {text}");
            }
            println!(
                "{grant} is now {} for {}.",
                if enabled { "on" } else { "off" },
                found.name
            );
        }
        ControlCommand::SendFiles { device, paths } => {
            let paths: Vec<PathBuf> = paths
                .iter()
                .map(|path| {
                    std::fs::canonicalize(path)
                        .with_context(|| format!("can't find {}", path.display()))
                })
                .collect::<Result<_>>()?;
            let Reply::TransferQueued { id, .. } = client
                .request(Request::SendFilesToPhone {
                    fingerprint: device.clone(),
                    paths,
                })
                .await?
            else {
                anyhow::bail!("unexpected reply from the receiver");
            };
            println!(
                "Queued as {id}; it starts when {device} is connected. See `edge-receiver-linux transfers`."
            );
        }
        ControlCommand::Transfers => {
            let Reply::Transfers { transfers } = client.request(Request::Transfers).await? else {
                anyhow::bail!("unexpected reply from the receiver");
            };
            if transfers.is_empty() {
                println!("No recent transfers.");
            } else {
                for transfer in transfers {
                    let short_id = &transfer.id[..transfer.id.len().min(8)];
                    let arrow = if transfer.incoming { "←" } else { "→" };
                    println!(
                        "{short_id}  {arrow} {}  {}/{}  {} file(s)  {}",
                        transfer.phone_name,
                        human_bytes(transfer.done_bytes),
                        human_bytes(transfer.total_bytes),
                        transfer.files.len(),
                        transfer.state,
                    );
                }
            }
        }
        ControlCommand::TransferAccept { ref id }
        | ControlCommand::TransferDecline { ref id }
        | ControlCommand::TransferCancel { ref id } => {
            let action = match command {
                ControlCommand::TransferAccept { .. } => TransferAction::Accept,
                ControlCommand::TransferDecline { .. } => TransferAction::Decline,
                _ => TransferAction::Cancel,
            };
            client
                .request(Request::TransferAction {
                    id: id.clone(),
                    action,
                })
                .await?;
            println!("Done.");
        }
    }
    Ok(())
}

/// A QR code drawn with half-block characters, light-on-dark so it scans
/// from a dark terminal.
fn render_qr(data: &str) -> Result<String> {
    use qrcode::{QrCode, render::unicode::Dense1x2};

    let code = QrCode::new(data.as_bytes()).context("pairing link is too long for a QR code")?;
    Ok(code
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .quiet_zone(true)
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        phone::{GrantOutcome, PairingOffer, PhoneGrants},
        receiver_hub::HubConfig,
    };

    async fn connect_pair(
        requests_tx: mpsc::UnboundedSender<PhoneRequest>,
        hub: ReceiverHub,
    ) -> (Client, Events) {
        let context = ControlContext {
            requests: requests_tx,
            hub,
            files: None,
            notifications: None,
            config_path: PathBuf::from("receiver.toml"),
            log_path: PathBuf::from("receiver.log"),
        };
        let (client, server) = UnixStream::pair().unwrap();
        tokio::spawn(async move {
            let (reader, writer) = server.into_split();
            crate::control_v1::serve(reader, writer, context).await.ok();
        });
        let (reader, writer) = client.into_split();
        let (_hello, client, events) = Client::handshake(reader, writer).await.unwrap();
        (client, events)
    }

    #[test]
    fn pairing_links_fit_in_a_terminal_qr_code() {
        let uri = "hyprmobile://pair?v=1&fp=bb73d9ee:6e6f1951:991b0dec:b716843a&port=42420\
                   &token=0123456789abcdef0123456789abcdef&addr=192.168.0.11&addr=192.168.1.5";
        let qr = render_qr(uri).unwrap();
        let width = qr.lines().map(|line| line.chars().count()).max().unwrap();
        assert!(width <= 80, "QR is {width} columns wide");
    }

    #[tokio::test]
    async fn cli_pair_phone_and_grant_commands_speak_edge_control() {
        let (requests_tx, mut requests) = mpsc::unbounded_channel();
        let (hub, _commands) = ReceiverHub::new(HubConfig {
            transport: "Listen: 0.0.0.0:42420".into(),
            backend: "hyprland".into(),
            pairing_armed: false,
            notifications_enabled: false,
        });

        let server = tokio::spawn(async move {
            while let Some(req) = requests.recv().await {
                match req {
                    PhoneRequest::OpenPairing { reply, paired } => {
                        let _ = reply.send(PairingOffer {
                            uri: "hyprmobile://pair?v=1".into(),
                            expires_in: Duration::from_secs(300),
                        });
                        let _ = paired.send("Pixel".into());
                    }
                    PhoneRequest::Grants { target, reply } => {
                        assert_eq!(target, "CMF Phone 2 Pro");
                        let _ = reply.send(Some(PhoneGrants {
                            name: "CMF Phone 2 Pro".into(),
                            fingerprint: "aa:bb".into(),
                            connected: true,
                            grants: vec![("media".into(), true)],
                        }));
                    }
                    PhoneRequest::SetGrant {
                        target,
                        expected,
                        grant,
                        enabled,
                        reply,
                    } => {
                        assert_eq!(target, "aa:bb");
                        assert_eq!(expected.as_deref(), Some("aa:bb"));
                        assert_eq!((grant.as_str(), enabled), ("media", false));
                        let _ = reply.send(GrantOutcome::Ok { warning: None });
                    }
                    _ => {}
                }
            }
        });

        let (client, events) = connect_pair(requests_tx.clone(), hub.clone()).await;
        run_client_with(ControlCommand::PairPhone, &client, events)
            .await
            .unwrap();

        let (client, events) = connect_pair(requests_tx, hub).await;
        run_client_with(
            ControlCommand::PhoneGrant {
                device: "CMF Phone 2 Pro".into(),
                grant: "media".into(),
                state: GrantState::Off,
            },
            &client,
            events,
        )
        .await
        .unwrap();
        server.abort();
    }
}
