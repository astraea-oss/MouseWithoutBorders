//! A video view's own UDP stream (`phone-window-video-udp-v1`), so frames
//! never queue ahead of control traffic on the phone's TCP connection.
//!
//! The phone offers a port; the receiver answers with fresh keys over the
//! encrypted connection and probes the port, which also opens the path back
//! through this machine's firewall. Frames switch over at the first keyframe
//! after the phone answers, and switch back to TCP (with a keyframe) if the
//! phone stops answering. See the phone's docs/video-pipeline.md.
//!
//! - `EDGE_KVM_VIDEO_UDP=0` turns it off: phones keep getting frames over TCP.
//! - `EDGE_KVM_VIDEO_UDP_LOSS=<percent>` drops that share of outgoing
//!   datagrams, for testing recovery on a real link.

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result};
use edge_video::{Keys, RateControl, Sender};
use tokio::{net::UdpSocket, time::Instant};

use crate::phone_remote_video::Mode;

/// No answer to the probes this long after the offer: stay on TCP.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);
/// No report this long while frames go over UDP: back to TCP.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) fn enabled() -> bool {
    std::env::var("EDGE_KVM_VIDEO_UDP").map_or(true, |value| value != "0")
}

fn test_loss() -> f64 {
    std::env::var("EDGE_KVM_VIDEO_UDP_LOSS")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .map_or(0.0, |percent| (percent / 100.0).clamp(0.0, 1.0))
}

/// The bitrate range rate control works within, kbit/s.
pub(crate) fn limits(mode: Mode) -> (u32, u32) {
    match mode {
        Mode::Text => (1_000, 20_000),
        Mode::Media => (2_000, 20_000),
    }
}

/// How the stream is doing, for the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Health {
    /// Waiting for the phone's first answer.
    Waiting,
    Working,
    /// Give up on it: the phone never answered, or stopped.
    Failed(&'static str),
}

#[async_trait::async_trait]
pub(crate) trait VideoUdp: Send {
    fn wake(&self) -> Option<Instant>;
    fn confirmed(&self) -> bool;
    fn live(&self) -> bool;
    fn activate(&mut self);
    fn set_mode(&mut self, mode: Mode);
    fn send_frame(&mut self, frame_id: u64, keyframe: bool, payload: Vec<u8>) -> Result<()>;
    async fn flush(&mut self);
    async fn receive(&mut self, buffer: &mut [u8]) -> Option<Option<u32>>;
    fn health(&self) -> Health;
    fn report(&mut self, view_id: u64);
}

pub(crate) struct Stream {
    socket: UdpSocket,
    sender: Sender,
    opened: Instant,
    /// Frames go over this stream (from a keyframe on).
    live: bool,
    /// The bitrate cap last handed to the encoder.
    applied_kbps: Option<u32>,
    loss: f64,
    rng: u64,
    dropped: u64,
    logged: Instant,
}

impl Stream {
    pub async fn open(phone: SocketAddr, keys: &Keys, mode: Mode) -> Result<Self> {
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
        let (min, max) = limits(mode);
        let now = Instant::now();
        let loss = test_loss();
        if loss > 0.0 {
            tracing::warn!(
                percent = loss * 100.0,
                "dropping remote video datagrams for testing"
            );
        }
        Ok(Self {
            socket,
            sender: Sender::new(keys, RateControl::new(min, max), now.into_std()),
            opened: now,
            live: false,
            applied_kbps: None,
            loss,
            rng: 0x2545_f491_4f6c_dd1d ^ u64::from(phone.port()),
            dropped: 0,
            logged: now,
        })
    }

    pub fn set_mode(&mut self, mode: Mode) {
        let (min, max) = limits(mode);
        self.sender.rate_mut().set_limits(min, max);
    }

    pub fn confirmed(&self) -> bool {
        self.sender.confirmed()
    }

    pub fn send_frame(&mut self, frame_id: u64, keyframe: bool, payload: Vec<u8>) -> Result<()> {
        self.sender
            .send_frame(frame_id, keyframe, payload)
            .map_err(anyhow::Error::from)
    }

    /// When there's next something to send.
    pub fn wake(&self) -> Option<Instant> {
        let now = Instant::now();
        self.sender.next_wake(now.into_std()).map(Instant::from_std)
    }

    /// Sends what pacing allows now.
    pub async fn flush(&mut self) {
        let now = Instant::now().into_std();
        while let Some(datagram) = self.sender.poll_transmit(now) {
            if self.loss > 0.0 && self.roll() < self.loss {
                self.dropped += 1;
                continue;
            }
            // A full send buffer or an unreachable port is loss, which the
            // stream already recovers from.
            if let Err(error) = self.socket.send(&datagram).await {
                tracing::debug!(%error, "remote video datagram not sent");
            }
        }
    }

    /// Waits for the phone's next report and handles it. Returns the new
    /// bitrate cap for the encoder when it changed (`Some(None)`: uncapped).
    pub async fn receive(&mut self, buffer: &mut [u8]) -> Option<Option<u32>> {
        let read = match self.socket.recv(buffer).await {
            Ok(read) => read,
            Err(error) => {
                tracing::debug!(%error, "remote video socket");
                // Don't spin on a socket that keeps failing.
                tokio::time::sleep(Duration::from_millis(50)).await;
                return None;
            }
        };
        if let Err(error) = self
            .sender
            .receive(&buffer[..read], Instant::now().into_std())
        {
            tracing::debug!(%error, "ignored a video datagram");
            return None;
        }
        let rate = self.sender.rate();
        let cap = (rate.target_kbps() < rate.max_kbps()).then(|| rate.target_kbps());
        if cap == self.applied_kbps {
            return None;
        }
        self.applied_kbps = cap;
        Some(cap)
    }

    pub fn health(&self) -> Health {
        let now = Instant::now();
        match self.sender.heard() {
            None if now.duration_since(self.opened) > CONFIRM_TIMEOUT => {
                Health::Failed("the phone never answered on UDP")
            }
            None => Health::Waiting,
            Some(heard) if self.live && now.into_std().duration_since(heard) > SILENCE_TIMEOUT => {
                Health::Failed("the phone stopped answering on UDP")
            }
            Some(_) => Health::Working,
        }
    }

    /// Logs the stream's numbers every ten seconds while it carries frames.
    pub fn report(&mut self, view_id: u64) {
        if !self.live || self.logged.elapsed() < Duration::from_secs(10) {
            return;
        }
        self.logged = Instant::now();
        let stats = self.sender.stats();
        let ms = |d: Option<Duration>| d.map(|d| format!("{:.1}", d.as_secs_f64() * 1000.0));
        tracing::info!(
            view_id,
            datagrams = stats.datagrams,
            mb = format!("{:.1}", stats.bytes as f64 / 1_048_576.0),
            resent = stats.resent,
            probes = stats.probes,
            test_dropped = self.dropped,
            loss = format!("{:.3}", stats.loss),
            rtt_ms = ms(stats.rtt),
            min_rtt_ms = ms(stats.min_rtt),
            target_kbps = self.sender.rate().target_kbps(),
            "remote video udp"
        );
    }

    fn roll(&mut self) -> f64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng >> 11) as f64 / (1_u64 << 53) as f64
    }
}

#[async_trait::async_trait]
impl VideoUdp for Stream {
    fn wake(&self) -> Option<Instant> {
        self.wake()
    }

    fn confirmed(&self) -> bool {
        self.confirmed()
    }

    fn live(&self) -> bool {
        self.live
    }

    fn activate(&mut self) {
        self.live = true;
    }

    fn set_mode(&mut self, mode: Mode) {
        self.set_mode(mode);
    }

    fn send_frame(&mut self, frame_id: u64, keyframe: bool, payload: Vec<u8>) -> Result<()> {
        self.send_frame(frame_id, keyframe, payload)
    }

    async fn flush(&mut self) {
        self.flush().await;
    }

    async fn receive(&mut self, buffer: &mut [u8]) -> Option<Option<u32>> {
        self.receive(buffer).await
    }

    fn health(&self) -> Health {
        self.health()
    }

    fn report(&mut self, view_id: u64) {
        self.report(view_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn socket_send_errors_are_loss_not_health_failures() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let now = Instant::now();
        let keys = Keys::generate();
        let mut stream = Stream {
            socket,
            sender: Sender::new(&keys, RateControl::new(1_000, 20_000), now.into_std()),
            opened: now,
            live: false,
            applied_kbps: None,
            loss: 0.0,
            rng: 1,
            dropped: 0,
            logged: now,
        };
        assert!(stream.socket.send(b"probe").await.is_err());

        stream.flush().await;
        assert_eq!(stream.sender.stats().probes, 1);
        assert_eq!(stream.health(), Health::Waiting);
    }

    #[tokio::test(start_paused = true)]
    async fn live_health_uses_the_deterministic_clock() {
        let phone = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let phone_addr = phone.local_addr().unwrap();
        let keys = Keys::generate();
        let mut assembler = edge_video::Assembler::new(&keys, 4 * 1024 * 1024);
        let mut stream = Stream::open(phone_addr, &keys, Mode::Text).await.unwrap();
        stream.loss = 0.0;
        stream.flush().await;

        let mut datagram = vec![0_u8; 2048];
        let (read, source) =
            tokio::time::timeout(Duration::from_millis(100), phone.recv_from(&mut datagram))
                .await
                .expect("phone did not receive the UDP probe")
                .unwrap();
        let now = Instant::now().into_std();
        assembler.receive(&datagram[..read], now).unwrap();
        let edge_video::Output::Transmit(report) = assembler.poll(now).unwrap() else {
            panic!("probe did not produce a report");
        };
        phone.send_to(&report, source).await.unwrap();
        tokio::time::timeout(Duration::from_millis(100), stream.receive(&mut datagram))
            .await
            .expect("stream did not receive the UDP report");
        assert!(stream.confirmed());
        stream.activate();
        assert_eq!(stream.health(), Health::Working);

        tokio::time::advance(Duration::from_millis(2_000)).await;
        assert_eq!(stream.health(), Health::Working);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(
            stream.health(),
            Health::Failed("the phone stopped answering on UDP")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unconfirmed_health_uses_the_deterministic_clock() {
        let phone = "127.0.0.1:9".parse().unwrap();
        let stream = Stream::open(phone, &Keys::generate(), Mode::Text)
            .await
            .unwrap();
        assert_eq!(stream.health(), Health::Waiting);
        tokio::time::advance(Duration::from_millis(3_000)).await;
        assert_eq!(stream.health(), Health::Waiting);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(
            stream.health(),
            Health::Failed("the phone never answered on UDP")
        );
    }
}
