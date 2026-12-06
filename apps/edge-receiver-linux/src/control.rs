//! Control socket for the running receiver.
//!
//! `edge-receiver-linux pair-phone`, `unpair-phone` and `list-phones` talk to
//! the running receiver over `$XDG_RUNTIME_DIR/edge-kvm/control.sock` (mode
//! 0600 in a 0700 directory) and never edit pin files themselves. The socket
//! lives in the runtime directory, so the portable config and state are
//! untouched.
//!
//! Protocol: the client sends one command line; the receiver answers with
//! lines of `<keyword> <value>`.
//!
//! ```text
//! pair-phone          → uri <link>, expires <seconds>, then paired <name> | closed
//! unpair-phone <name> → unpaired <name> | not-paired | error <message>
//! list-phones         → phone <name> connected|disconnected …, then end
//! status              → summary <text>, [peer <name>], [ping <ms>], diag <key>=<value> …, then end
//! arm-pairing         → ok | error <message>
//! phone-grants <name|fingerprint>
//!                     → device <name>, fingerprint <fp>, connected yes|no,
//!                       grant <name> on|off …, then end | not-found
//! peer-grants <name|fingerprint>
//!                     → the same for a paired computer
//! phone-grant <grant> on|off <expected fp|-> <name|fingerprint>
//! peer-grant <grant> on|off <expected fp|-> <name|fingerprint>
//!                     → [warning <text>], then ok | revoked-not-saved <message>
//!                       | not-found | pin-changed | error <message>
//! send-files {"device": …, "paths": […]}
//!                     → queued <id> | error <message>
//! transfers           → transfer <json> …, then end
//! transfer-accept|transfer-decline|transfer-cancel <id prefix>
//!                     → ok | error <message>
//! ```
//!
//! Device names may contain spaces, so they come last.
//!
//! The settings window uses the same commands. A client that starts with a
//! NUL byte speaks the framed protocol in `control_v1` instead.

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use clap::Subcommand;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot},
    time,
};

use crate::{
    AbortOnDropTask, append_portable_log,
    control_v1::ControlContext,
    files_hub::TransferView,
    phone::{GrantOutcome, PairingOffer, PhoneGrants, PhoneRequest},
    phone_files::FilesAction,
    tray::{ReceiverTrayHandle, TrayCommand, TrayStatus},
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
    tray: Option<ReceiverTrayHandle>,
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
                tray,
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
            if let Err(error) = handle_client(stream, context).await {
                tracing::debug!(%error, "control client ended");
            }
        });
    }
}

async fn handle_client(stream: UnixStream, context: ControlContext) -> Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    let mut first = [0; 1];
    if reader.read(&mut first).await? == 0 {
        return Ok(());
    }
    if first[0] == 0 {
        return Ok(crate::control_v1::serve(reader, writer, context).await?);
    }
    let ControlContext {
        requests,
        tray,
        notifications,
        ..
    } = context;
    let mut line = String::from_utf8_lossy(&first).into_owned();
    BufReader::new(reader).read_line(&mut line).await?;
    let mut words = line.split_whitespace();
    let response = match (words.next(), words.collect::<Vec<_>>().join(" ")) {
        (Some("pair-phone"), _) => {
            let (reply, offer) = oneshot::channel();
            let (paired_tx, paired) = oneshot::channel();
            requests.send(PhoneRequest::OpenPairing {
                reply,
                paired: paired_tx,
            })?;
            let PairingOffer { uri, expires_in } = offer.await?;
            writer
                .write_all(format!("uri {uri}\nexpires {}\n", expires_in.as_secs()).as_bytes())
                .await?;
            match time::timeout(expires_in, paired).await {
                Ok(Ok(name)) => format!("paired {name}\n"),
                // Replaced by a newer pair-phone, or expired.
                Ok(Err(_)) | Err(_) => "closed\n".to_string(),
            }
        }
        (Some("unpair-phone"), name) if !name.is_empty() => {
            let (reply, result) = oneshot::channel();
            requests.send(PhoneRequest::Unpair {
                name: name.clone(),
                reply,
            })?;
            match result.await? {
                Ok(true) => format!("unpaired {name}\n"),
                Ok(false) => "not-paired\n".to_string(),
                Err(error) => format!("error {error}\n"),
            }
        }
        (Some("list-phones"), _) => {
            let (reply, phones) = oneshot::channel();
            requests.send(PhoneRequest::List { reply })?;
            let mut response = String::new();
            for (name, connected) in phones.await? {
                let state = if connected {
                    "connected"
                } else {
                    "disconnected"
                };
                response.push_str(&format!("phone {name} {state}\n"));
            }
            response + "end\n"
        }
        (Some(kind @ ("phone-grants" | "peer-grants")), target) if !target.is_empty() => {
            let (reply, grants) = oneshot::channel();
            requests.send(if kind == "phone-grants" {
                PhoneRequest::Grants { target, reply }
            } else {
                PhoneRequest::PeerGrants { target, reply }
            })?;
            match grants.await? {
                Some(grants) => grants_reply(&grants),
                None => "not-found\n".to_string(),
            }
        }
        (Some(kind @ ("phone-grant" | "peer-grant")), rest) => {
            let mut parts = rest.splitn(4, ' ');
            let (Some(grant), Some(state), Some(expected), Some(target)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                writer
                    .write_all(b"error usage: <grant> on|off <expected fp|-> <device>\n")
                    .await?;
                return Ok(());
            };
            let enabled = match state {
                "on" => true,
                "off" => false,
                _ => {
                    writer.write_all(b"error state must be on or off\n").await?;
                    return Ok(());
                }
            };
            let expected = (expected != "-").then(|| expected.to_string());
            let (reply, outcome) = oneshot::channel();
            let (target, grant) = (target.to_string(), grant.to_string());
            requests.send(if kind == "phone-grant" {
                PhoneRequest::SetGrant {
                    target,
                    expected,
                    grant,
                    enabled,
                    reply,
                }
            } else {
                PhoneRequest::SetPeerGrant {
                    target,
                    expected,
                    grant,
                    enabled,
                    reply,
                }
            })?;
            outcome_reply(&outcome.await?)
        }
        (Some("send-files"), json) => {
            #[derive(serde::Deserialize)]
            struct Send {
                device: String,
                paths: Vec<PathBuf>,
            }
            match serde_json::from_str::<Send>(&json) {
                Ok(send) => {
                    let (reply, result) = oneshot::channel();
                    requests.send(PhoneRequest::SendFiles {
                        device: send.device,
                        paths: send.paths,
                        reply,
                    })?;
                    match result.await? {
                        Ok(id) => format!("queued {id}\n"),
                        Err(error) => format!("error {}\n", error.replace('\n', " ")),
                    }
                }
                Err(error) => format!("error bad request: {error}\n"),
            }
        }
        (Some("transfers"), _) => {
            let (reply, list) = oneshot::channel();
            requests.send(PhoneRequest::Transfers { reply })?;
            let mut response = String::new();
            for view in list.await? {
                response.push_str(&format!("transfer {}\n", transfer_json(&view)));
            }
            response + "end\n"
        }
        (Some(kind @ ("transfer-accept" | "transfer-decline" | "transfer-cancel")), id)
            if !id.is_empty() =>
        {
            let action = match kind {
                "transfer-accept" => FilesAction::Accept,
                "transfer-decline" => FilesAction::Decline,
                _ => FilesAction::Cancel,
            };
            let (reply, result) = oneshot::channel();
            requests.send(PhoneRequest::TransferAction { id, action, reply })?;
            match result.await? {
                Ok(()) => "ok\n".to_string(),
                Err(error) => format!("error {error}\n"),
            }
        }
        (Some("notification-setup"), _) => match &notifications {
            Some(notifications) => match notifications.setup().await {
                Ok(setup) => format!("notifications {}\n", serde_json::to_string(&setup)?),
                Err(error) => format!("error {error:#}\n"),
            },
            None => "error notification settings unavailable\n".into(),
        },
        (Some("status"), _) => match &tray {
            Some(tray) => status_reply(&tray.status().borrow()),
            None => "summary Running\nend\n".to_string(),
        },
        (Some("arm-pairing"), _) => match &tray {
            Some(tray) => {
                tray.command(TrayCommand::ArmPairing);
                "ok\n".to_string()
            }
            None => "error pairing needs the tray; restart without --no-tray\n".to_string(),
        },
        _ => "error unknown command\n".to_string(),
    };
    writer.write_all(response.as_bytes()).await?;
    Ok(())
}

fn transfer_json(view: &TransferView) -> String {
    serde_json::json!({
        "id": view.short_id(),
        "phone": view.phone_name,
        "direction": if view.incoming { "in" } else { "out" },
        "state": view.state,
        "files": view.files,
        "done": view.done_bytes,
        "total": view.total_bytes,
    })
    .to_string()
}

fn grants_reply(grants: &PhoneGrants) -> String {
    let connected = if grants.connected { "yes" } else { "no" };
    let mut reply = format!(
        "device {}\nfingerprint {}\nconnected {connected}\n",
        grants.name, grants.fingerprint
    );
    for (grant, held) in &grants.grants {
        reply.push_str(&format!(
            "grant {grant} {}\n",
            if *held { "on" } else { "off" }
        ));
    }
    reply + "end\n"
}

fn outcome_reply(outcome: &GrantOutcome) -> String {
    let one_line = |text: &str| text.replace('\n', " ");
    match outcome {
        GrantOutcome::Ok { warning: None } => "ok\n".to_string(),
        GrantOutcome::Ok {
            warning: Some(warning),
        } => format!("warning {}\nok\n", one_line(warning)),
        GrantOutcome::RevokedNotSaved(error) => format!("revoked-not-saved {}\n", one_line(error)),
        GrantOutcome::NotFound => "not-found\n".to_string(),
        GrantOutcome::PinChanged => "pin-changed\n".to_string(),
        GrantOutcome::Error(error) => format!("error {}\n", one_line(error)),
    }
}

fn status_reply(status: &TrayStatus) -> String {
    let mut reply = format!("summary {}\n", status.summary);
    if let Some(peer) = &status.peer {
        reply.push_str(&format!("peer {peer}\n"));
    }
    if let Some(ping) = status.round_trip_ms {
        reply.push_str(&format!("ping {ping}\n"));
    }
    for (key, value) in &status.diagnostics {
        reply.push_str(&format!("diag {key}={}\n", value.replace('\n', " ")));
    }
    reply + "end\n"
}

/// Sends one command line and collects the reply lines.
async fn request_lines(request: &str) -> Result<Vec<String>> {
    let path = socket_path().context("XDG_RUNTIME_DIR isn't set")?;
    let stream = UnixStream::connect(&path).await.with_context(|| {
        format!(
            "can't reach the running receiver at {}; is edge-receiver-linux running?",
            path.display()
        )
    })?;
    let (reader, mut writer) = stream.into_split();
    writer.write_all(format!("{request}\n").as_bytes()).await?;
    let mut lines = BufReader::new(reader).lines();
    let mut reply = Vec::new();
    while let Some(line) = lines.next_line().await? {
        reply.push(line);
    }
    Ok(reply)
}

/// Shows a device's grants; returns its name and key fingerprint.
async fn show_grants(kind: &str, device: &str) -> Result<(String, String)> {
    let (mut name, mut fingerprint) = (String::new(), String::new());
    for line in request_lines(&format!("{kind} {device}")).await? {
        let (keyword, value) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        match keyword {
            "device" => name = value.to_string(),
            "fingerprint" => {
                fingerprint = value.to_string();
                println!("{name} ({fingerprint})");
            }
            "connected" if kind == "phone-grants" => println!("  connected: {value}"),
            "connected" => {}
            "grant" => println!("  {value}"),
            "end" => {}
            "not-found" => anyhow::bail!("nothing called {device} is paired"),
            "error" => anyhow::bail!("{value}"),
            other => anyhow::bail!("unexpected reply from the receiver: {other}"),
        }
    }
    Ok((name, fingerprint))
}

/// Resolves the device, shows it, then changes the grant for that exact key.
async fn change_grant(kind: &str, device: &str, grant: &str, state: GrantState) -> Result<()> {
    let listing = if kind == "phone-grant" {
        "phone-grants"
    } else {
        "peer-grants"
    };
    let (name, fingerprint) = show_grants(listing, device).await?;
    let state = match state {
        GrantState::On => "on",
        GrantState::Off => "off",
    };
    let reply = request_lines(&format!("{kind} {grant} {state} {fingerprint} {name}")).await?;
    for line in reply {
        let (keyword, value) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        match keyword {
            "warning" => eprintln!("warning: {value}"),
            "ok" => println!("{grant} is now {state} for {name}."),
            "revoked-not-saved" => anyhow::bail!(
                "{grant} is off for now, but the saved setting couldn't be updated: {value}"
            ),
            "not-found" => anyhow::bail!("{name} is no longer paired"),
            "pin-changed" => anyhow::bail!("{name} was paired again with another key; try again"),
            "error" => anyhow::bail!("{value}"),
            other => anyhow::bail!("unexpected reply from the receiver: {other}"),
        }
    }
    Ok(())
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

/// Prints the transfers the receiver lists.
async fn show_transfers() -> Result<()> {
    let mut any = false;
    for line in request_lines("transfers").await? {
        let Some(json) = line.strip_prefix("transfer ") else {
            continue;
        };
        let view: serde_json::Value = serde_json::from_str(json)?;
        any = true;
        let files = view["files"].as_array().map(Vec::len).unwrap_or(0);
        let arrow = if view["direction"] == "in" {
            "←"
        } else {
            "→"
        };
        println!(
            "{}  {arrow} {}  {}/{}  {} file(s)  {}",
            view["id"].as_str().unwrap_or("?"),
            view["phone"].as_str().unwrap_or("?"),
            human_bytes(view["done"].as_u64().unwrap_or(0)),
            human_bytes(view["total"].as_u64().unwrap_or(0)),
            files,
            view["state"].as_str().unwrap_or(""),
        );
    }
    if !any {
        println!("No recent transfers.");
    }
    Ok(())
}

/// Runs a control command against the running receiver and prints the result.
pub(crate) async fn run_client(command: ControlCommand) -> Result<()> {
    match &command {
        ControlCommand::SendFiles { device, paths } => {
            let paths: Vec<PathBuf> = paths
                .iter()
                .map(|path| {
                    std::fs::canonicalize(path)
                        .with_context(|| format!("can't find {}", path.display()))
                })
                .collect::<Result<_>>()?;
            let request = serde_json::json!({ "device": device, "paths": paths });
            for line in request_lines(&format!("send-files {request}")).await? {
                let (keyword, value) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                match keyword {
                    "queued" => println!(
                        "Queued as {value}; it starts when {device} is connected. See `edge-receiver-linux transfers`."
                    ),
                    "error" => anyhow::bail!("{value}"),
                    other => anyhow::bail!("unexpected reply from the receiver: {other}"),
                }
            }
            return Ok(());
        }
        ControlCommand::Transfers => return show_transfers().await,
        ControlCommand::TransferAccept { id }
        | ControlCommand::TransferDecline { id }
        | ControlCommand::TransferCancel { id } => {
            let kind = match &command {
                ControlCommand::TransferAccept { .. } => "transfer-accept",
                ControlCommand::TransferDecline { .. } => "transfer-decline",
                _ => "transfer-cancel",
            };
            for line in request_lines(&format!("{kind} {id}")).await? {
                let (keyword, value) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                match keyword {
                    "ok" => println!("Done."),
                    "error" => anyhow::bail!("{value}"),
                    other => anyhow::bail!("unexpected reply from the receiver: {other}"),
                }
            }
            return Ok(());
        }
        ControlCommand::PhoneGrants { device } => {
            return show_grants("phone-grants", device).await.map(drop);
        }
        ControlCommand::PhoneGrant {
            device,
            grant,
            state,
        } => return change_grant("phone-grant", device, grant, *state).await,
        ControlCommand::PeerGrant {
            device,
            grant,
            state,
        } => return change_grant("peer-grant", device, grant, *state).await,
        _ => {}
    }
    let path = socket_path().context("XDG_RUNTIME_DIR isn't set")?;
    let stream = UnixStream::connect(&path).await.with_context(|| {
        format!(
            "can't reach the running receiver at {}; is edge-receiver-linux running?",
            path.display()
        )
    })?;
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let request = match &command {
        ControlCommand::PairPhone => "pair-phone".to_string(),
        ControlCommand::UnpairPhone { name } => format!("unpair-phone {name}"),
        ControlCommand::ListPhones => "list-phones".to_string(),
        ControlCommand::PhoneGrants { .. }
        | ControlCommand::PhoneGrant { .. }
        | ControlCommand::PeerGrant { .. }
        | ControlCommand::SendFiles { .. }
        | ControlCommand::Transfers
        | ControlCommand::TransferAccept { .. }
        | ControlCommand::TransferDecline { .. }
        | ControlCommand::TransferCancel { .. } => unreachable!("handled above"),
    };
    writer.write_all(format!("{request}\n").as_bytes()).await?;

    let mut paired_any = false;
    while let Some(line) = lines.next_line().await? {
        let (keyword, value) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        match keyword {
            "uri" => {
                println!("{}", render_qr(value)?);
                println!("Scan this with HyprMobile, or paste the link into the app:");
                println!("{value}\n");
            }
            "expires" => println!(
                "Waiting up to {} minutes for the phone…",
                value.parse::<u64>().unwrap_or(300) / 60
            ),
            "paired" => println!("Paired {value}."),
            "closed" => anyhow::bail!("pairing closed before a phone paired (expired or replaced)"),
            "unpaired" => println!("Unpaired {value} and disconnected it."),
            "not-paired" => anyhow::bail!("no phone with that name is paired"),
            "phone" => {
                paired_any = true;
                println!("{value}");
            }
            "end" if !paired_any => println!("No phones are paired."),
            "end" => {}
            "error" => anyhow::bail!("{value}"),
            other => anyhow::bail!("unexpected reply from the receiver: {other}"),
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

    fn test_context(requests: mpsc::UnboundedSender<PhoneRequest>) -> ControlContext {
        ControlContext {
            requests,
            tray: None,
            notifications: None,
            config_path: PathBuf::from("receiver.toml"),
            log_path: PathBuf::from("receiver.log"),
        }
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
    async fn pair_phone_reports_the_link_and_the_paired_phone() {
        let (requests_tx, mut requests) = mpsc::unbounded_channel();
        let (client, server) = UnixStream::pair().unwrap();
        tokio::spawn(handle_client(server, test_context(requests_tx)));
        let (reader, mut writer) = client.into_split();
        writer.write_all(b"pair-phone\n").await.unwrap();

        let Some(PhoneRequest::OpenPairing { reply, paired }) = requests.recv().await else {
            panic!("expected an OpenPairing request");
        };
        reply
            .send(PairingOffer {
                uri: "hyprmobile://pair?v=1".to_string(),
                expires_in: Duration::from_secs(300),
            })
            .ok();
        paired.send("Pixel".to_string()).unwrap();

        let mut lines = BufReader::new(reader).lines();
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            "uri hyprmobile://pair?v=1"
        );
        assert_eq!(lines.next_line().await.unwrap().unwrap(), "expires 300");
        assert_eq!(lines.next_line().await.unwrap().unwrap(), "paired Pixel");
    }

    #[test]
    fn status_reply_lists_the_status_then_diagnostics() {
        let status = TrayStatus {
            remote_input_busy: false,
            summary: "Main PC is controlling this computer · 4 ms".to_string(),
            connected: true,
            peer: Some("Main PC".to_string()),
            round_trip_ms: Some(4),
            diagnostics: vec![("last error", "none".to_string())],
            snapshot: crate::control_v1::headless_snapshot(),
        };
        assert_eq!(
            status_reply(&status),
            "summary Main PC is controlling this computer · 4 ms\npeer Main PC\nping 4\ndiag last error=none\nend\n"
        );
    }

    #[tokio::test]
    async fn unknown_commands_are_refused() {
        let (requests_tx, _requests) = mpsc::unbounded_channel();
        let (client, server) = UnixStream::pair().unwrap();
        tokio::spawn(handle_client(server, test_context(requests_tx)));
        let (reader, mut writer) = client.into_split();
        writer.write_all(b"format-disk\n").await.unwrap();
        let mut lines = BufReader::new(reader).lines();
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            "error unknown command"
        );
    }

    #[tokio::test]
    async fn grant_commands_take_names_with_spaces_and_report_typed_results() {
        let (requests_tx, mut requests) = mpsc::unbounded_channel();
        let (client, server) = UnixStream::pair().unwrap();
        tokio::spawn(handle_client(server, test_context(requests_tx)));
        let (reader, mut writer) = client.into_split();
        writer
            .write_all(b"phone-grant media off aa:bb CMF Phone 2 Pro\n")
            .await
            .unwrap();
        let Some(PhoneRequest::SetGrant {
            target,
            expected,
            grant,
            enabled,
            reply,
        }) = requests.recv().await
        else {
            panic!("expected a SetGrant request");
        };
        assert_eq!(target, "CMF Phone 2 Pro");
        assert_eq!(expected.as_deref(), Some("aa:bb"));
        assert_eq!((grant.as_str(), enabled), ("media", false));
        reply
            .send(GrantOutcome::RevokedNotSaved("read-only".into()))
            .unwrap();
        let mut lines = BufReader::new(reader).lines();
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            "revoked-not-saved read-only"
        );
    }
}
