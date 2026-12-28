//! The legacy settings and phone pairing windows' adapter over the framed
//! `edge_control` socket. Blocking for the UI thread, with short timeouts so
//! a stuck receiver can't freeze a window.

use std::{path::PathBuf, process::Command, sync::mpsc, time::Duration};

use anyhow::{Context, Result};
use edge_control::{
    client::{Client, Events, RequestError},
    protocol::{ErrorKind, Event, LinkState, PhonePairingUpdate, Reply, Request},
};
use edge_ui::{NodeLink, NodeStatus, PhoneEntry, PhonePairingEvent};

const REPLY_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) struct ControlLink {
    log_path: PathBuf,
    runtime: tokio::runtime::Handle,
    socket_path: Option<PathBuf>,
}

impl ControlLink {
    pub fn new(log_path: PathBuf, runtime: tokio::runtime::Handle) -> Self {
        Self {
            log_path,
            runtime,
            socket_path: None,
        }
    }

    #[cfg(test)]
    fn with_socket(log_path: PathBuf, runtime: tokio::runtime::Handle, socket_path: PathBuf) -> Self {
        Self {
            log_path,
            runtime,
            socket_path: Some(socket_path),
        }
    }

    async fn connect_client(socket_path: Option<&std::path::Path>) -> Result<(Client, Events)> {
        let (_, client, events) = match socket_path {
            Some(path) => Client::connect_path(path).await,
            None => Client::connect().await,
        }
        .context("edge-kvm isn't running")?;
        Ok((client, events))
    }

    fn request(&self, req: Request) -> Result<Reply> {
        let socket_path = self.socket_path.clone();
        self.runtime.block_on(async move {
            let (client, _events) = Self::connect_client(socket_path.as_deref()).await?;
            client
                .request_with_timeout(req, REPLY_TIMEOUT)
                .await
                .map_err(anyhow::Error::from)
        })
    }
}

impl NodeLink for ControlLink {
    fn notifications(&self) -> Option<edge_ui::NotificationSetup> {
        match self.request(Request::Notifications).ok()? {
            Reply::Notifications { setup } => setup.map(|setup| *setup),
            _ => None,
        }
    }

    fn install_notification_bridge(&self, shell: &std::path::Path) -> Result<String> {
        match self.request(Request::InstallNotificationBridge {
            shell_path: shell.to_path_buf(),
        })? {
            Reply::Message { text } => Ok(text),
            _ => anyhow::bail!("unexpected reply from edge-kvm"),
        }
    }

    fn status(&self) -> Option<NodeStatus> {
        let Reply::Snapshot(snapshot) = self.request(Request::Snapshot).ok()? else {
            return None;
        };
        let connected = snapshot.state == LinkState::Connected;
        let mut diagnostics: Vec<(String, String)> = snapshot
            .diagnostics
            .into_iter()
            .map(|entry| (entry.key, entry.value))
            .collect();
        diagnostics.push((
            "last error".to_string(),
            snapshot.last_error.unwrap_or_else(|| "none".to_string()),
        ));
        Some(NodeStatus {
            summary: snapshot.summary,
            connected,
            peer: connected.then_some(snapshot.peer_name).flatten(),
            round_trip_ms: snapshot.round_trip_ms.map(u64::from),
            diagnostics,
        })
    }

    fn phones(&self) -> Option<Vec<PhoneEntry>> {
        let Reply::Snapshot(snapshot) = self.request(Request::Snapshot).ok()? else {
            return None;
        };
        Some(
            snapshot
                .phones
                .into_iter()
                .map(|phone| PhoneEntry {
                    name: phone.name,
                    connected: phone.connected,
                })
                .collect(),
        )
    }

    fn unpair_phone(&self, name: &str) -> Result<()> {
        let socket_path = self.socket_path.clone();
        let name = name.to_string();
        self.runtime.block_on(async move {
            let (client, _events) = Self::connect_client(socket_path.as_deref()).await?;
            match client
                .request_with_timeout(Request::UnpairPhone { name }, REPLY_TIMEOUT)
                .await
            {
                Ok(Reply::Done) => Ok(()),
                Err(RequestError::Control(err)) if err.kind == ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err.into()),
                Ok(_) => anyhow::bail!("unexpected reply from edge-kvm"),
            }
        })
    }

    fn arm_pairing(&self) -> Result<()> {
        match self.request(Request::ArmComputerPairing)? {
            Reply::Done => Ok(()),
            _ => anyhow::bail!("unexpected reply from edge-kvm"),
        }
    }

    fn pair_phone(&self) -> Result<mpsc::Receiver<PhonePairingEvent>> {
        let socket_path = self.socket_path.clone();
        let (client, mut events, offer) = self.runtime.block_on(async move {
            let (client, events) = Self::connect_client(socket_path.as_deref()).await?;
            let Reply::PhonePairing(offer) = client
                .request_with_timeout(Request::StartPhonePairing, REPLY_TIMEOUT)
                .await?
            else {
                anyhow::bail!("unexpected reply from edge-kvm");
            };
            Ok::<_, anyhow::Error>((client, events, offer))
        })?;
        let (tx, rx) = mpsc::channel();
        let _ = tx.send(PhonePairingEvent::Offer {
            uri: offer.uri,
            expires_in: Duration::from_secs(offer.expires_in_secs),
        });
        self.runtime.spawn(async move {
            // Keep `client` alive while waiting so closing doesn't cancel pairing.
            let _client = client;
            while let Some(event) = events.recv().await {
                if let Event::PhonePairing(update) = event {
                    let mapped = match update {
                        PhonePairingUpdate::Paired { name } => PhonePairingEvent::Paired(name),
                        PhonePairingUpdate::Closed => PhonePairingEvent::Closed,
                    };
                    let _ = tx.send(mapped);
                    return;
                }
            }
        });
        Ok(rx)
    }

    fn autostart(&self) -> Option<bool> {
        match self.request(Request::Autostart) {
            Ok(Reply::Autostart { enabled }) => enabled,
            _ => crate::systemd::autostart(),
        }
    }

    fn set_autostart(&self, enabled: bool) -> Result<()> {
        match self.request(Request::SetAutostart { enabled }) {
            Ok(Reply::Done) => Ok(()),
            Err(_) => crate::systemd::set_autostart(enabled),
            Ok(_) => anyhow::bail!("unexpected reply from edge-kvm"),
        }
    }

    fn open_log(&self) -> Result<()> {
        Command::new("xdg-open")
            .arg(&self.log_path)
            .spawn()
            .context("failed to run xdg-open")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control_v1::ControlContext,
        phone::{PairingOffer, PhoneRequest},
        receiver_hub::{HubConfig, ReceiverCommand, ReceiverHub},
    };
    use tokio::net::UnixListener;

    #[test]
    fn control_link_round_trips_over_framed_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("control.sock");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (requests_tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let (hub, mut commands) = runtime.block_on(async {
            ReceiverHub::new(HubConfig {
                transport: "Listen: 0.0.0.0:42420".into(),
                backend: "hyprland".into(),
                pairing_armed: false,
                notifications_enabled: false,
            })
        });
        hub.connected("Main PC".into());
        hub.set_paired_phones(vec!["CMF Phone 2 Pro".into(), "Pixel".into()]);
        hub.phone_connected("fp-1".into(), "CMF Phone 2 Pro".into(), true, Vec::new());

        let context = ControlContext {
            requests: requests_tx,
            hub: hub.clone(),
            files: None,
            notifications: None,
            config_path: dir.path().join("receiver.toml"),
            log_path: dir.path().join("receiver.log"),
        };

        let listener = runtime.block_on(async { UnixListener::bind(&socket_path) }).unwrap();
        runtime.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let ctx = context.clone();
                tokio::spawn(async move {
                    let (reader, writer) = stream.into_split();
                    crate::control_v1::serve(reader, writer, ctx).await.ok();
                });
            }
        });
        runtime.spawn(async move {
            while let Some(req) = requests.recv().await {
                match req {
                    PhoneRequest::OpenPairing { reply, paired } => {
                        let _ = reply.send(PairingOffer {
                            uri: "hyprmobile://pair?v=1".into(),
                            expires_in: Duration::from_secs(300),
                        });
                        let _ = paired.send("Pixel".into());
                    }
                    PhoneRequest::Unpair { name, reply } => {
                        let _ = reply.send(Ok(name == "Pixel"));
                    }
                    _ => {}
                }
            }
        });

        let link = ControlLink::with_socket(
            dir.path().join("receiver.log"),
            runtime.handle().clone(),
            socket_path,
        );

        let status = link.status().expect("status");
        assert!(status.connected);
        assert_eq!(status.peer.as_deref(), Some("Main PC"));

        let phones = link.phones().expect("phones");
        assert_eq!(
            phones,
            vec![
                PhoneEntry {
                    name: "CMF Phone 2 Pro".into(),
                    connected: true,
                },
                PhoneEntry {
                    name: "Pixel".into(),
                    connected: false,
                },
            ]
        );

        link.unpair_phone("Pixel").unwrap();
        link.unpair_phone("Missing").unwrap();

        link.arm_pairing().unwrap();
        assert!(matches!(
            commands.try_recv(),
            Ok(ReceiverCommand::ArmPairing)
        ));

        let events = link.pair_phone().unwrap();
        assert_eq!(
            events.recv_timeout(Duration::from_secs(1)).unwrap(),
            PhonePairingEvent::Offer {
                uri: "hyprmobile://pair?v=1".into(),
                expires_in: Duration::from_secs(300),
            }
        );
        assert_eq!(
            events.recv_timeout(Duration::from_secs(1)).unwrap(),
            PhonePairingEvent::Paired("Pixel".into())
        );
    }
}
