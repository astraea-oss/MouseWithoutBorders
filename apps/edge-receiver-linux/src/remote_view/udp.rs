//! Video Transport Upgrade / Fallback state machine (`UdpLink`) and its narrow
//! `DatagramTransport` / `DatagramOpener` port.
//!
//! `edge_video::Sender` stays inside `UdpLink` so tests with an in-memory
//! datagram adapter exercise real probing, confirmation, keyframe cutover,
//! NACK resend, rate control, and silence fallback.

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result};
use edge_video::{Keys, RateControl, Sender};
use tokio::{net::UdpSocket, time::Instant};

use super::{input::BoxFuture, video::Mode};

/// No answer to the probes this long after the offer: stay on TCP.
pub(super) const CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);
/// No report this long while frames go over UDP: back to TCP.
pub(super) const SILENCE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn enabled() -> bool {
    std::env::var("EDGE_KVM_VIDEO_UDP").map_or(true, |value| value != "0")
}

fn test_loss() -> f64 {
    std::env::var("EDGE_KVM_VIDEO_UDP_LOSS")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .map_or(0.0, |percent| (percent / 100.0).clamp(0.0, 1.0))
}

fn limits(mode: Mode) -> (u32, u32) {
    match mode {
        Mode::Text => (1_000, 20_000),
        Mode::Media => (2_000, 20_000),
    }
}

/// Raw UDP datagram I/O seam: `TokioUdpTransport` in production,
/// `InMemoryDatagramTransport` in tests.
pub(super) trait DatagramTransport: Send {
    fn send<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, std::io::Result<usize>>;
    fn recv<'a>(&'a mut self, buf: &'a mut [u8]) -> BoxFuture<'a, std::io::Result<usize>>;
}

pub(super) trait DatagramOpener: Send {
    fn open(&self, phone: SocketAddr) -> BoxFuture<'_, Result<Box<dyn DatagramTransport>>>;
}

pub(super) struct TokioUdpOpener;

impl DatagramOpener for TokioUdpOpener {
    fn open(&self, phone: SocketAddr) -> BoxFuture<'_, Result<Box<dyn DatagramTransport>>> {
        Box::pin(async move {
            let local: SocketAddr = if phone.is_ipv4() {
                (Ipv4Addr::UNSPECIFIED, 0).into()
            } else {
                (Ipv6Addr::UNSPECIFIED, 0).into()
            };
            let socket = UdpSocket::bind(local)
                .await
                .context("couldn't open a UDP socket for video")?;
            socket
                .connect(phone)
                .await
                .context("couldn't address the phone's video port")?;
            let loss = test_loss();
            if loss > 0.0 {
                tracing::warn!(
                    percent = loss * 100.0,
                    "dropping remote video datagrams for testing"
                );
            }
            Ok(Box::new(TokioUdpTransport {
                socket,
                loss,
                rng: 0x2545_f491_4f6c_dd1d ^ u64::from(phone.port()),
                dropped: 0,
            }) as Box<dyn DatagramTransport>)
        })
    }
}

struct TokioUdpTransport {
    socket: UdpSocket,
    loss: f64,
    rng: u64,
    dropped: u64,
}

impl TokioUdpTransport {
    fn roll(&mut self) -> f64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng >> 11) as f64 / (1_u64 << 53) as f64
    }
}

impl DatagramTransport for TokioUdpTransport {
    fn send<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, std::io::Result<usize>> {
        Box::pin(async move {
            if self.loss > 0.0 && self.roll() < self.loss {
                self.dropped += 1;
                return Ok(data.len());
            }
            self.socket.send(data).await
        })
    }

    fn recv<'a>(&'a mut self, buf: &'a mut [u8]) -> BoxFuture<'a, std::io::Result<usize>> {
        Box::pin(async move { self.socket.recv(buf).await })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UdpPhase {
    /// Probing the phone's port; waiting for its first report.
    Probing,
    /// Confirmed; waiting for the next keyframe to switch delivery over.
    AwaitingKeyframe,
    /// Actively carrying video frames over UDP.
    Live,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ReportOutcome {
    pub bitrate_cap: Option<Option<u32>>,
    pub request_keyframe: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UdpHealth {
    Ok,
    Failed { was_live: bool, reason: &'static str },
}

pub(super) struct UdpLink {
    transport: Box<dyn DatagramTransport>,
    sender: Sender,
    phase: UdpPhase,
    opened: Instant,
    applied_kbps: Option<u32>,
    logged: Instant,
}

impl UdpLink {
    pub fn new(transport: Box<dyn DatagramTransport>, keys: &Keys, mode: Mode) -> Self {
        let (min, max) = limits(mode);
        let now = Instant::now();
        Self {
            transport,
            sender: Sender::new(keys, RateControl::new(min, max), now.into_std()),
            phase: UdpPhase::Probing,
            opened: now,
            applied_kbps: None,
            logged: now,
        }
    }

    pub fn set_mode(&mut self, mode: Mode) {
        let (min, max) = limits(mode);
        self.sender.rate_mut().set_limits(min, max);
    }

    pub fn wake(&self) -> Option<Instant> {
        let now = Instant::now().into_std();
        self.sender.next_wake(now).map(Instant::from_std)
    }

    pub async fn flush(&mut self) {
        let now = Instant::now().into_std();
        while let Some(datagram) = self.sender.poll_transmit(now) {
            if let Err(error) = self.transport.send(&datagram).await {
                tracing::debug!(%error, "remote video datagram not sent");
            }
        }
    }

    /// Receives one report datagram, updates rate control, immediately
    /// requests a cutover keyframe on first confirmation, and flushes NACK resends.
    pub async fn receive(&mut self, buffer: &mut [u8]) -> ReportOutcome {
        let read = match self.transport.recv(buffer).await {
            Ok(read) => read,
            Err(error) => {
                tracing::debug!(%error, "remote video socket");
                tokio::time::sleep(Duration::from_millis(50)).await;
                return ReportOutcome::default();
            }
        };
        let now = Instant::now().into_std();
        if let Err(error) = self.sender.receive(&buffer[..read], now) {
            tracing::debug!(%error, "ignored a video datagram");
            return ReportOutcome::default();
        }
        self.flush().await;

        let mut outcome = ReportOutcome::default();
        if self.phase == UdpPhase::Probing && self.sender.confirmed() {
            self.phase = UdpPhase::AwaitingKeyframe;
            outcome.request_keyframe = true;
        }
        let rate = self.sender.rate();
        let cap = (rate.target_kbps() < rate.max_kbps()).then(|| rate.target_kbps());
        if cap != self.applied_kbps {
            self.applied_kbps = cap;
            outcome.bitrate_cap = Some(cap);
        }
        outcome
    }

    /// Returns `Ok(true)` if the frame was handed to UDP (either already live
    /// or promoted on this keyframe), `Ok(false)` if delivery should stay on TCP.
    pub async fn try_send_frame(
        &mut self,
        view_id: u64,
        frame_id: u64,
        keyframe: bool,
        encode: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<bool> {
        if self.phase == UdpPhase::AwaitingKeyframe && keyframe {
            self.phase = UdpPhase::Live;
            tracing::info!(view_id, "remote video over UDP");
        }
        if self.phase != UdpPhase::Live {
            return Ok(false);
        }
        let bytes = encode()?;
        self.sender
            .send_frame(frame_id, keyframe, bytes)
            .map_err(anyhow::Error::from)?;
        self.flush().await;
        Ok(true)
    }

    pub fn check_health(&mut self, view_id: u64) -> UdpHealth {
        let now = Instant::now();
        let now_std = now.into_std();
        match self.sender.heard() {
            None if now.duration_since(self.opened) > CONFIRM_TIMEOUT => UdpHealth::Failed {
                was_live: false,
                reason: "the phone never answered on UDP",
            },
            Some(heard)
                if self.phase == UdpPhase::Live
                    && now_std.saturating_duration_since(heard) > SILENCE_TIMEOUT =>
            {
                UdpHealth::Failed {
                    was_live: true,
                    reason: "the phone stopped answering on UDP",
                }
            }
            _ => {
                if self.phase == UdpPhase::Live
                    && now.duration_since(self.logged) >= Duration::from_secs(10)
                {
                    self.logged = now;
                    let stats = self.sender.stats();
                    let ms = |d: Option<Duration>| {
                        d.map(|d| format!("{:.1}", d.as_secs_f64() * 1000.0))
                    };
                    tracing::info!(
                        view_id,
                        datagrams = stats.datagrams,
                        mb = format!("{:.1}", stats.bytes as f64 / 1_048_576.0),
                        resent = stats.resent,
                        probes = stats.probes,
                        loss = format!("{:.3}", stats.loss),
                        rtt_ms = ms(stats.rtt),
                        min_rtt_ms = ms(stats.min_rtt),
                        target_kbps = self.sender.rate().target_kbps(),
                        "remote video udp"
                    );
                }
                UdpHealth::Ok
            }
        }
    }
}
