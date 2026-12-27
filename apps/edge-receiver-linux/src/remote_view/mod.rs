//! Unified Remote View & Video/UDP session module.
//!
//! Collapses JPEG (`grim`) and HEVC+UDP (`wlr-screencopy` + NVENC) behind one
//! deep session loop (`run_session`) parameterized over two narrow ports:
//! `FrameSource` and `DatagramOpener`, plus an internal `InputExecutor` port
//! for Touch Control.

mod input;
mod jpeg;
mod target;
mod udp;
mod video;

use std::{
    collections::VecDeque,
    net::SocketAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use edge_common::ClipboardConfig;
use edge_control::protocol::Snapshot;
use edge_protocol::{
    FocusRect, FocusedWindow, PhoneEvent, REMOTE_VIEW_CHUNK_BYTES, REMOTE_VIEW_MAX_JPEG,
    RemoteAction, RemoteViewFrame,
};
use tokio::{
    sync::{OwnedMutexGuard, mpsc, watch},
    time::Instant,
};

use self::{
    input::{BoxFuture, HyprlandInputExecutor, InputExecutor, SentFrame},
    jpeg::GrimJpegSource,
    target::same_target,
    udp::{DatagramOpener, TokioUdpOpener, UdpHealth, UdpLink},
    video::{Mode, NvencVideoSource},
};

pub(crate) use self::{
    udp::enabled as udp_enabled,
    video::{available as video_available, use_own_registry},
};

enum CommandMessage {
    Ack(u64),
    Input(u64, RemoteAction),
    Size(u16, u16),
    Keyframe,
    Mode(bool),
    Udp(SocketAddr, edge_video::Keys),
}

enum FramePayload {
    Jpeg,
    Video { keyframe: bool, codec: String },
}

struct ProducedFrame {
    pub window: FocusedWindow,
    pub crop: FocusRect,
    pub data: Vec<u8>,
    pub width: u16,
    pub height: u16,
    pub payload: FramePayload,
    pub capture: Duration,
    pub encode: Duration,
}

/// Frame acquisition port: `GrimJpegSource`, `NvencVideoSource`, or a test fake.
trait FrameSource: Send {
    fn is_video(&self) -> bool;
    fn max_in_flight(&self) -> usize;
    fn history_cap(&self) -> usize;
    fn next_frame(&mut self) -> BoxFuture<'_, Option<Result<ProducedFrame>>>;
    fn resize(&mut self, _width: u16, _height: u16) {}
    fn request_keyframe(&mut self) {}
    fn set_mode(&mut self, _mode: Mode) {}
    fn set_max_kbps(&mut self, _kbps: Option<u32>) {}
}

pub(crate) struct RemoteView {
    pub view_id: u64,
    pub control: bool,
    /// Frames are an HEVC stream rather than JPEGs.
    pub video: bool,
    commands: mpsc::Sender<CommandMessage>,
    events: mpsc::Receiver<PhoneEvent>,
    task: crate::AbortOnDropTask,
}

struct SessionConfig {
    view_id: u64,
    control: bool,
    _owner: Option<OwnedMutexGuard<()>>,
    control_state: Option<watch::Receiver<Snapshot>>,
    chunked: bool,
}

impl RemoteView {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        view_id: u64,
        control: bool,
        clipboard: Option<ClipboardConfig>,
        owner: Option<OwnedMutexGuard<()>>,
        control_state: Option<watch::Receiver<Snapshot>>,
        chunked: bool,
        size: Option<(u16, u16)>,
        video: bool,
    ) -> Self {
        let config = SessionConfig {
            view_id,
            control,
            _owner: owner,
            control_state,
            chunked,
        };
        let input = HyprlandInputExecutor::new(clipboard);
        if video {
            Self::start_with(config, NvencVideoSource::spawn(), TokioUdpOpener, input)
        } else {
            Self::start_with(
                config,
                GrimJpegSource::new(chunked, size),
                TokioUdpOpener,
                input,
            )
        }
    }

    fn start_with<S, O, I>(config: SessionConfig, source: S, udp_opener: O, input: I) -> Self
    where
        S: FrameSource + 'static,
        O: DatagramOpener + 'static,
        I: InputExecutor + 'static,
    {
        let view_id = config.view_id;
        let control = config.control;
        let video = source.is_video();
        let (commands, receiver) = mpsc::channel(8);
        let (sender, events) = mpsc::channel(2);
        let task = tokio::spawn(run_session(
            config, source, udp_opener, input, receiver, sender,
        ));
        Self {
            view_id,
            control,
            video,
            commands,
            events,
            task: crate::AbortOnDropTask(task),
        }
    }

    pub fn ack(&self, frame_id: u64) {
        let _ = self.commands.try_send(CommandMessage::Ack(frame_id));
    }

    pub fn keyframe(&self) {
        let _ = self.commands.try_send(CommandMessage::Keyframe);
    }

    pub fn set_mode(&self, media: bool) {
        let _ = self.commands.try_send(CommandMessage::Mode(media));
    }

    pub fn udp(&self, phone: SocketAddr, keys: edge_video::Keys) {
        let _ = self.commands.try_send(CommandMessage::Udp(phone, keys));
    }

    pub fn resize(&self, width: u16, height: u16) {
        let _ = self.commands.try_send(CommandMessage::Size(width, height));
    }

    pub fn input(&self, frame_id: u64, action: RemoteAction) -> Result<()> {
        ensure!(self.control, "Enable touch control first");
        self.commands
            .try_send(CommandMessage::Input(frame_id, action))
            .context("Too many pending actions")
    }

    pub async fn stop(mut self) {
        self.task.0.abort();
        let _ = (&mut self.task.0).await;
    }
}

pub(crate) async fn changed(view: &mut Option<RemoteView>) -> Option<PhoneEvent> {
    if let Some(view) = view
        && let Some(event) = view.events.recv().await
    {
        return Some(event);
    }
    std::future::pending().await
}

#[derive(Default)]
struct Stats {
    frames: u32,
    keyframes: u32,
    bytes: usize,
    capture: Duration,
    encode: Duration,
    acked: u32,
    ack: Duration,
    since: Option<Instant>,
}

impl Stats {
    fn report(&mut self, view_id: u64, video: bool) {
        let since = *self.since.get_or_insert_with(Instant::now);
        let elapsed = since.elapsed();
        if elapsed < Duration::from_secs(10) || self.frames == 0 {
            return;
        }
        let per = |d: Duration, n: u32| d.as_secs_f64() * 1000.0 / f64::from(n.max(1));
        tracing::info!(
            view_id,
            mode = if video { "hevc" } else { "jpeg" },
            fps = format!("{:.1}", f64::from(self.frames) / elapsed.as_secs_f64()),
            kb_per_s = (self.bytes as f64 / 1024.0 / elapsed.as_secs_f64()).round(),
            kb_per_frame = (self.bytes as f64 / 1024.0 / f64::from(self.frames)).round(),
            keyframes = self.keyframes,
            capture_ms = format!("{:.1}", per(self.capture, self.frames)),
            encode_ms = format!("{:.1}", per(self.encode, self.frames)),
            ack_ms = format!("{:.1}", per(self.ack, self.acked)),
            "remote view"
        );
        *self = Self {
            since: Some(Instant::now()),
            ..Self::default()
        };
    }
}

async fn watch_input_busy(control_state: &mut Option<watch::Receiver<Snapshot>>) -> bool {
    match control_state {
        Some(rx) => match rx.changed().await {
            Ok(()) => rx.borrow_and_update().remote_input_active,
            Err(_) => {
                *control_state = None;
                false
            }
        },
        None => std::future::pending().await,
    }
}

async fn run_session<S, O, I>(
    config: SessionConfig,
    mut source: S,
    udp_opener: O,
    mut input: I,
    mut commands: mpsc::Receiver<CommandMessage>,
    events: mpsc::Sender<PhoneEvent>,
) where
    S: FrameSource,
    O: DatagramOpener,
    I: InputExecutor,
{
    let SessionConfig {
        view_id,
        control,
        _owner,
        mut control_state,
        chunked,
    } = config;
    let is_video = source.is_video();
    let mut mode = Mode::Text;
    let mut in_flight: VecDeque<(u64, Instant)> = VecDeque::new();
    let mut watchdog = tokio::time::interval(Duration::from_millis(500));
    watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stats = Stats::default();
    let mut history: VecDeque<SentFrame> = VecDeque::new();
    let mut next_id = 0_u64;
    let mut previous: Option<FocusedWindow> = None;
    let mut stable_since = Instant::now();
    let mut last_error: Option<String> = None;
    let mut udp: Option<UdpLink> = None;
    let mut datagram = vec![0_u8; 2048];

    loop {
        let wake = udp.as_ref().and_then(UdpLink::wake);
        let can_produce = in_flight.len() < source.max_in_flight();

        tokio::select! {
            // Proactively release a held drag button if KVM takes over mid-drag.
            busy = watch_input_busy(&mut control_state) => {
                if busy {
                    input.release_held().await;
                }
            }
            // Every UDP report must resolve this select! arm so NACK resends
            // flush immediately, even if the bitrate cap did not change.
            outcome = async {
                match udp.as_mut() {
                    Some(link) => link.receive(&mut datagram).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(cap) = outcome.bitrate_cap {
                    source.set_max_kbps(cap);
                }
                if outcome.request_keyframe {
                    source.request_keyframe();
                }
            }
            _ = async {
                match wake {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(link) = udp.as_mut() {
                    link.flush().await;
                }
            }
            command = commands.recv() => match command {
                Some(CommandMessage::Size(width, height)) => {
                    source.resize(width, height);
                }
                Some(CommandMessage::Udp(phone, keys)) if is_video => {
                    match udp_opener.open(phone).await {
                        Ok(transport) => {
                            tracing::info!(view_id, %phone, "remote video: trying UDP");
                            let mut link = UdpLink::new(transport, &keys, mode);
                            link.flush().await;
                            udp = Some(link);
                        }
                        Err(error) => tracing::warn!(view_id, "remote video stays on TCP: {error:#}"),
                    }
                }
                Some(CommandMessage::Udp(..)) => {}
                Some(CommandMessage::Ack(id)) => {
                    if is_video {
                        while let Some(&(pending, sent)) = in_flight.front() {
                            if pending > id {
                                break;
                            }
                            in_flight.pop_front();
                            if pending == id {
                                stats.acked += 1;
                                stats.ack += sent.elapsed();
                            }
                        }
                    } else if let Some(&(pending, sent)) = in_flight.front()
                        && pending == id
                    {
                        in_flight.pop_front();
                        stats.acked += 1;
                        stats.ack += sent.elapsed();
                    }
                    stats.report(view_id, is_video);
                }
                Some(CommandMessage::Input(id, action)) => {
                    let busy = control_state
                        .as_ref()
                        .is_some_and(|s| s.borrow().remote_input_active);
                    let result = if !control || busy {
                        input.release_held().await;
                        Err(anyhow::anyhow!("That image is no longer current"))
                    } else {
                        match history.iter().find(|f| f.id == id) {
                            None => {
                                input.release_held().await;
                                Err(anyhow::anyhow!("That image is no longer current"))
                            }
                            Some(frame) if !frame.interactive => {
                                input.release_held().await;
                                Err(anyhow::anyhow!("Wait for the window to settle"))
                            }
                            Some(frame) if frame.sent.elapsed() >= Duration::from_secs(2) => {
                                input.release_held().await;
                                Err(anyhow::anyhow!(
                                    "That image is too old; wait for a fresh frame"
                                ))
                            }
                            Some(frame) => input.execute(frame, action).await,
                        }
                    };
                    if events
                        .send(PhoneEvent::RemoteViewInputResult {
                            view_id,
                            error: result.err().map(|e| e.to_string()),
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Some(CommandMessage::Keyframe) if is_video => {
                    in_flight.clear();
                    source.request_keyframe();
                }
                Some(CommandMessage::Mode(media)) if is_video => {
                    mode = if media { Mode::Media } else { Mode::Text };
                    if let Some(link) = udp.as_mut() {
                        link.set_mode(mode);
                    }
                    source.set_mode(mode);
                }
                Some(CommandMessage::Keyframe | CommandMessage::Mode(_)) => {}
                None => break,
            },
            produced = source.next_frame(), if can_produce => match produced {
                Some(Ok(produced)) => {
                    let ProducedFrame {
                        window,
                        crop,
                        data,
                        width,
                        height,
                        payload,
                        capture,
                        encode,
                    } = produced;
                    if !previous.as_ref().is_some_and(|w| same_target(w, &window)) {
                        history.clear();
                        stable_since = Instant::now();
                    }
                    previous = Some(window.clone());
                    next_id += 1;
                    let interactive = control && stable_since.elapsed() >= Duration::from_secs(1);
                    let frame = RemoteViewFrame {
                        view_id,
                        frame_id: next_id,
                        captured_at_ms: SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64,
                        window: window.clone(),
                        crop: crop.clone(),
                        width,
                        height,
                        interactive,
                        jpeg: data,
                    };
                    let keyframe = matches!(payload, FramePayload::Video { keyframe: true, .. });
                    stats.frames += 1;
                    stats.keyframes += u32::from(keyframe);
                    stats.bytes += frame.jpeg.len();
                    stats.capture += capture;
                    stats.encode += encode;

                    history.push_back(SentFrame {
                        id: next_id,
                        window,
                        crop,
                        interactive,
                        sent: Instant::now(),
                    });
                    let cap = source.history_cap();
                    while history.len() > cap {
                        history.pop_front();
                    }
                    if last_error.take().is_some()
                        && events
                            .send(PhoneEvent::RemoteViewStatus {
                                view_id,
                                active: true,
                                control,
                                error: None,
                            })
                            .await
                            .is_err()
                    {
                        break;
                    }

                    match payload {
                        FramePayload::Jpeg => {
                            let (frame, chunks) = split_frame(frame, chunked);
                            let mut closed = false;
                            for chunk in chunks {
                                if events.send(chunk).await.is_err() {
                                    closed = true;
                                    break;
                                }
                            }
                            if closed
                                || events
                                    .send(PhoneEvent::RemoteViewFrame(frame))
                                    .await
                                    .is_err()
                            {
                                break;
                            }
                        }
                        FramePayload::Video { keyframe, codec } => {
                            let sent_udp = if let Some(link) = udp.as_mut() {
                                let event = edge_protocol::Frame::Phone(
                                    PhoneEvent::RemoteVideoFrame {
                                        frame: frame.clone(),
                                        keyframe,
                                        codec: codec.clone(),
                                    },
                                );
                                match link
                                    .try_send_frame(view_id, next_id, keyframe, || {
                                        edge_protocol::encode_frame(&event)
                                            .map_err(anyhow::Error::from)
                                    })
                                    .await
                                {
                                    Ok(sent) => sent,
                                    Err(error) => {
                                        tracing::warn!(
                                            view_id,
                                            "remote video frame not sent: {error:#}"
                                        );
                                        source.request_keyframe();
                                        continue;
                                    }
                                }
                            } else {
                                false
                            };
                            if !sent_udp {
                                let (frame, chunks) = split_frame(frame, chunked);
                                let mut closed = false;
                                for chunk in chunks {
                                    if events.send(chunk).await.is_err() {
                                        closed = true;
                                        break;
                                    }
                                }
                                if closed
                                    || events
                                        .send(PhoneEvent::RemoteVideoFrame {
                                            frame,
                                            keyframe,
                                            codec,
                                        })
                                        .await
                                        .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    in_flight.push_back((next_id, Instant::now()));
                }
                Some(Err(error)) => {
                    history.clear();
                    previous = None;
                    let reason = error.to_string();
                    if last_error.as_ref() != Some(&reason) {
                        last_error = Some(reason.clone());
                        if events
                            .send(PhoneEvent::RemoteViewStatus {
                                view_id,
                                active: true,
                                control,
                                error: Some(reason),
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                None => break,
            },
            _ = watchdog.tick() => {
                if let Some(link) = udp.as_mut()
                    && let UdpHealth::Failed { was_live, reason } = link.check_health(view_id)
                {
                    udp = None;
                    tracing::warn!(view_id, "remote video back on TCP: {reason}");
                    if was_live {
                        in_flight.clear();
                        source.set_max_kbps(None);
                        source.request_keyframe();
                    }
                }
                if in_flight
                    .front()
                    .is_some_and(|(_, sent)| sent.elapsed() > Duration::from_secs(4))
                {
                    let _ = events
                        .send(PhoneEvent::RemoteViewStatus {
                            view_id,
                            active: false,
                            control: false,
                            error: Some(
                                "Phone stopped displaying frames; open live view again".into(),
                            ),
                        })
                        .await;
                    break;
                }
            }
        }
    }
    input.release_held().await;
}

/// A frame too large for one message becomes ordered chunks, then the frame
/// itself with an empty `jpeg`. Small frames, and phones without chunk
/// support, keep the single-message form.
fn split_frame(mut frame: RemoteViewFrame, chunked: bool) -> (RemoteViewFrame, Vec<PhoneEvent>) {
    if !chunked || frame.jpeg.len() <= REMOTE_VIEW_MAX_JPEG {
        return (frame, Vec::new());
    }
    let jpeg = std::mem::take(&mut frame.jpeg);
    let total_bytes = jpeg.len() as u32;
    let chunks = jpeg
        .chunks(REMOTE_VIEW_CHUNK_BYTES)
        .enumerate()
        .map(|(index, bytes)| PhoneEvent::RemoteViewFrameChunk {
            view_id: frame.view_id,
            frame_id: frame.frame_id,
            offset: (index * REMOTE_VIEW_CHUNK_BYTES) as u32,
            total_bytes,
            bytes: bytes.to_vec(),
        })
        .collect();
    (frame, chunks)
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::{Arc, Mutex};

    use edge_protocol::RemoteKey;
    use edge_video::{Assembler, Keys, Output};

    use super::*;
    use crate::remote_view::udp::DatagramTransport;

    pub(super) fn fixture() -> FocusedWindow {
        let bounds = FocusRect {
            x: -900,
            y: 10,
            width: 800,
            height: 1000,
        };
        FocusedWindow {
            address: "0x123".into(),
            app_id: "test".into(),
            title: "Test".into(),
            workspace_id: 1,
            bounds: bounds.clone(),
            visible_bounds: Some(bounds),
            monitor: edge_protocol::FocusMonitor {
                id: 1,
                name: "DP-1".into(),
                width_px: 1440,
                height_px: 2560,
                scale_milli: 1000,
                transform: 0,
                logical_bounds: FocusRect {
                    x: -1440,
                    y: 0,
                    width: 1440,
                    height: 2560,
                },
            },
        }
    }

    #[derive(Debug, Default)]
    struct SourceLog {
        resizes: Vec<(u16, u16)>,
        keyframes: usize,
        modes: Vec<Mode>,
        max_kbps: Vec<Option<u32>>,
    }

    struct FakeFrameSource {
        video: bool,
        mode: Mode,
        rx: mpsc::UnboundedReceiver<Result<ProducedFrame>>,
        log: Arc<Mutex<SourceLog>>,
    }

    impl FakeFrameSource {
        fn new(
            video: bool,
        ) -> (
            Self,
            mpsc::UnboundedSender<Result<ProducedFrame>>,
            Arc<Mutex<SourceLog>>,
        ) {
            let (tx, rx) = mpsc::unbounded_channel();
            let log = Arc::new(Mutex::new(SourceLog::default()));
            (
                Self {
                    video,
                    mode: Mode::Text,
                    rx,
                    log: Arc::clone(&log),
                },
                tx,
                log,
            )
        }
    }

    impl FrameSource for FakeFrameSource {
        fn is_video(&self) -> bool {
            self.video
        }

        fn max_in_flight(&self) -> usize {
            if self.video {
                self.mode.in_flight()
            } else {
                1
            }
        }

        fn history_cap(&self) -> usize {
            if self.video { 128 } else { 4 }
        }

        fn next_frame(&mut self) -> BoxFuture<'_, Option<Result<ProducedFrame>>> {
            Box::pin(async move { self.rx.recv().await })
        }

        fn resize(&mut self, width: u16, height: u16) {
            self.log.lock().unwrap().resizes.push((width, height));
        }

        fn request_keyframe(&mut self) {
            self.log.lock().unwrap().keyframes += 1;
        }

        fn set_mode(&mut self, mode: Mode) {
            self.mode = mode;
            self.log.lock().unwrap().modes.push(mode);
        }

        fn set_max_kbps(&mut self, kbps: Option<u32>) {
            self.log.lock().unwrap().max_kbps.push(kbps);
        }
    }

    #[derive(Default)]
    struct InputLog {
        executed: Vec<(u64, RemoteAction)>,
        releases: usize,
    }

    struct FakeInputExecutor {
        log: Arc<Mutex<InputLog>>,
    }

    impl FakeInputExecutor {
        fn new() -> (Self, Arc<Mutex<InputLog>>) {
            let log = Arc::new(Mutex::new(InputLog::default()));
            (Self { log: Arc::clone(&log) }, log)
        }
    }

    impl InputExecutor for FakeInputExecutor {
        fn execute<'a>(&'a mut self, frame: &'a SentFrame, action: RemoteAction) -> BoxFuture<'a, Result<()>> {
            let id = frame.id;
            Box::pin(async move {
                self.log.lock().unwrap().executed.push((id, action));
                Ok(())
            })
        }

        fn release_held(&mut self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.log.lock().unwrap().releases += 1;
            })
        }
    }

    struct InMemoryDatagramTransport {
        to_phone: mpsc::UnboundedSender<Vec<u8>>,
        from_phone: mpsc::UnboundedReceiver<Vec<u8>>,
    }

    impl DatagramTransport for InMemoryDatagramTransport {
        fn send<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, std::io::Result<usize>> {
            let bytes = data.to_vec();
            Box::pin(async move {
                let len = bytes.len();
                let _ = self.to_phone.send(bytes);
                Ok(len)
            })
        }

        fn recv<'a>(&'a mut self, buf: &'a mut [u8]) -> BoxFuture<'a, std::io::Result<usize>> {
            Box::pin(async move {
                match self.from_phone.recv().await {
                    Some(bytes) => {
                        let n = bytes.len().min(buf.len());
                        buf[..n].copy_from_slice(&bytes[..n]);
                        Ok(n)
                    }
                    None => std::future::pending().await,
                }
            })
        }
    }

    struct FakeDatagramOpener {
        transport: Mutex<Option<InMemoryDatagramTransport>>,
    }

    impl FakeDatagramOpener {
        fn channel_pair() -> (
            Self,
            mpsc::UnboundedReceiver<Vec<u8>>,
            mpsc::UnboundedSender<Vec<u8>>,
        ) {
            let (to_phone_tx, to_phone_rx) = mpsc::unbounded_channel();
            let (from_phone_tx, from_phone_rx) = mpsc::unbounded_channel();
            (
                Self {
                    transport: Mutex::new(Some(InMemoryDatagramTransport {
                        to_phone: to_phone_tx,
                        from_phone: from_phone_rx,
                    })),
                },
                to_phone_rx,
                from_phone_tx,
            )
        }
    }

    impl DatagramOpener for FakeDatagramOpener {
        fn open(&self, _phone: SocketAddr) -> BoxFuture<'_, Result<Box<dyn DatagramTransport>>> {
            let transport = self.transport.lock().unwrap().take();
            Box::pin(async move {
                let transport = transport.context("no fake transport")?;
                Ok(Box::new(transport) as Box<dyn DatagramTransport>)
            })
        }
    }

    fn jpeg_frame(window: FocusedWindow) -> ProducedFrame {
        ProducedFrame {
            crop: window.bounds.clone(),
            window,
            data: vec![0xff, 0xd8, 0xff, 0xd9],
            width: 640,
            height: 800,
            payload: FramePayload::Jpeg,
            capture: Duration::from_millis(5),
            encode: Duration::ZERO,
        }
    }

    fn video_frame(window: FocusedWindow, keyframe: bool, tag: u8) -> ProducedFrame {
        ProducedFrame {
            crop: window.bounds.clone(),
            window,
            data: vec![0, 0, 0, 1, tag],
            width: 640,
            height: 800,
            payload: FramePayload::Video {
                keyframe,
                codec: "hev1.1.6.L153.B0".into(),
            },
            capture: Duration::from_millis(2),
            encode: Duration::from_millis(3),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn jpeg_waits_for_matching_ack_and_stalls_after_four_seconds() {
        let (source, tx, log) = FakeFrameSource::new(false);
        let (opener, _, _) = FakeDatagramOpener::channel_pair();
        let (input, _) = FakeInputExecutor::new();
        let mut view = RemoteView::start_with(
            SessionConfig {
                view_id: 8,
                control: false,
                _owner: None,
                control_state: None,
                chunked: false,
            },
            source,
            opener,
            input,
        );

        tx.send(Ok(jpeg_frame(fixture()))).unwrap();
        tx.send(Ok(jpeg_frame(fixture()))).unwrap();
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteViewFrame(RemoteViewFrame { frame_id: 1, .. }))
        ));

        // Wrong ack does not release the in-flight slot.
        view.ack(99);
        view.resize(1080, 1920);
        tokio::task::yield_now().await;
        assert!(view.events.try_recv().is_err());
        assert_eq!(log.lock().unwrap().resizes, vec![(1080, 1920)]);

        // Matching ack lets frame 2 through.
        view.ack(1);
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteViewFrame(RemoteViewFrame { frame_id: 2, .. }))
        ));

        // Unacked frame 2 triggers 4 s stall watchdog.
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteViewStatus { active: false, error: Some(_), .. })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn video_modes_control_in_flight_window_and_cumulative_acks() {
        let (source, tx, log) = FakeFrameSource::new(true);
        let (opener, _, _) = FakeDatagramOpener::channel_pair();
        let (input, _) = FakeInputExecutor::new();
        let mut view = RemoteView::start_with(
            SessionConfig {
                view_id: 2,
                control: false,
                _owner: None,
                control_state: None,
                chunked: true,
            },
            source,
            opener,
            input,
        );

        // Text mode: 1 in flight.
        for i in 0..4 {
            tx.send(Ok(video_frame(fixture(), i == 0, i as u8))).unwrap();
        }
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteVideoFrame {
                frame: RemoteViewFrame { frame_id: 1, .. },
                keyframe: true,
                ..
            })
        ));
        tokio::task::yield_now().await;
        assert!(view.events.try_recv().is_err());

        // Switch to Media mode (3 in flight) + ack frame 1 -> frames 2, 3, 4 flow.
        view.set_mode(true);
        view.ack(1);
        for expected in 2..=4 {
            let Some(PhoneEvent::RemoteVideoFrame { frame, .. }) = view.events.recv().await else {
                panic!("expected frame {expected}");
            };
            assert_eq!(frame.frame_id, expected);
        }
        assert_eq!(log.lock().unwrap().modes, vec![Mode::Media]);

        // Cumulative ack(4) clears all 3 in-flight frames.
        view.ack(4);
        tx.send(Ok(video_frame(fixture(), false, 9))).unwrap();
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteVideoFrame {
                frame: RemoteViewFrame { frame_id: 5, .. },
                ..
            })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn udp_upgrades_immediately_on_confirm_and_falls_back_to_tcp_on_silence() {
        let (source, tx, log) = FakeFrameSource::new(true);
        let (opener, mut to_phone, from_phone) = FakeDatagramOpener::channel_pair();
        let (input, _) = FakeInputExecutor::new();
        let mut view = RemoteView::start_with(
            SessionConfig {
                view_id: 3,
                control: false,
                _owner: None,
                control_state: None,
                chunked: true,
            },
            source,
            opener,
            input,
        );

        let keys = Keys::generate();
        let mut assembler = Assembler::new(&keys, 4 * 1024 * 1024);
        view.udp("127.0.0.1:45000".parse().unwrap(), keys);

        // Probe arrives immediately on UDP open; phone answers with a report.
        let probe = to_phone.recv().await.unwrap();
        let now = Instant::now().into_std();
        assembler.receive(&probe, now).unwrap();
        let Some(Output::Transmit(report)) = assembler.poll(now) else {
            panic!("expected probe report");
        };
        from_phone.send(report).unwrap();

        // First report immediately requests a cutover keyframe (no 500ms watchdog wait).
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(log.lock().unwrap().keyframes, 1);

        // Delta frame before keyframe stays on TCP.
        tx.send(Ok(video_frame(fixture(), false, 1))).unwrap();
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteVideoFrame {
                frame: RemoteViewFrame { frame_id: 1, .. },
                keyframe: false,
                ..
            })
        ));
        view.ack(1);

        // Next keyframe promotes to UDP and reassembles cleanly on the phone.
        tx.send(Ok(video_frame(fixture(), true, 2))).unwrap();
        let mut got_frame = None;
        for _ in 0..8 {
            let pkt = to_phone.recv().await.unwrap();
            let now = Instant::now().into_std();
            assembler.receive(&pkt, now).unwrap();
            while let Some(out) = assembler.poll(now) {
                if let Output::Frame(frame) = out {
                    got_frame = Some(frame);
                }
            }
            if got_frame.is_some() {
                break;
            }
        }
        let assembled = got_frame.expect("keyframe delivered over UDP");
        assert_eq!(assembled.id, 2);
        assert!(assembled.keyframe);
        view.ack(2);

        // Silence > 2 s while live triggers fallback to TCP: resets bitrate cap & requests keyframe.
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(log.lock().unwrap().keyframes >= 2);
        assert!(log.lock().unwrap().max_kbps.contains(&None));

        // Subsequent frame goes over TCP again.
        tx.send(Ok(video_frame(fixture(), true, 3))).unwrap();
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteVideoFrame {
                frame: RemoteViewFrame { frame_id: 3, .. },
                keyframe: true,
                ..
            })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn udp_confirm_timeout_drops_udp_and_stays_on_tcp() {
        let (source, tx, log) = FakeFrameSource::new(true);
        let (opener, mut to_phone, _from_phone) = FakeDatagramOpener::channel_pair();
        let (input, _) = FakeInputExecutor::new();
        let mut view = RemoteView::start_with(
            SessionConfig {
                view_id: 4,
                control: false,
                _owner: None,
                control_state: None,
                chunked: true,
            },
            source,
            opener,
            input,
        );

        view.udp("127.0.0.1:45001".parse().unwrap(), Keys::generate());
        let _probe = to_phone.recv().await.unwrap();

        // Phone never answers for > 3 s -> UDP dropped cleanly, no keyframe restart needed.
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert_eq!(log.lock().unwrap().keyframes, 0);

        tx.send(Ok(video_frame(fixture(), true, 7))).unwrap();
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteVideoFrame {
                frame: RemoteViewFrame { frame_id: 1, .. },
                ..
            })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn input_gating_stability_error_dedup_and_proactive_drag_release() {
        let (source, tx, _) = FakeFrameSource::new(false);
        let (opener, _, _) = FakeDatagramOpener::channel_pair();
        let (input, input_log) = FakeInputExecutor::new();
        let (snap_tx, snap_rx) = watch::channel(Snapshot::default());
        let mut view = RemoteView::start_with(
            SessionConfig {
                view_id: 9,
                control: true,
                _owner: None,
                control_state: Some(snap_rx),
                chunked: false,
            },
            source,
            opener,
            input,
        );

        // Duplicate errors emit status once; next ok frame clears error.
        tx.send(Err(anyhow::anyhow!("Desktop is locked"))).unwrap();
        tx.send(Err(anyhow::anyhow!("Desktop is locked"))).unwrap();
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteViewStatus { active: true, error: Some(e), .. }) if e.contains("locked")
        ));
        tokio::task::yield_now().await;
        assert!(view.events.try_recv().is_err());

        // Frame 1 arrives before 1 s settle -> interactive == false -> input rejected.
        tx.send(Ok(jpeg_frame(fixture()))).unwrap();
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteViewStatus { active: true, error: None, .. })
        ));
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteViewFrame(RemoteViewFrame { frame_id: 1, interactive: false, .. }))
        ));
        view.input(1, RemoteAction::Key { key: RemoteKey::Enter }).unwrap();
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteViewInputResult { error: Some(e), .. }) if e.contains("settle")
        ));
        view.ack(1);

        // Advance > 1 s on same target -> frame 2 is interactive -> input executes!
        tokio::time::advance(Duration::from_millis(1100)).await;
        tx.send(Ok(jpeg_frame(fixture()))).unwrap();
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteViewFrame(RemoteViewFrame { frame_id: 2, interactive: true, .. }))
        ));
        view.input(2, RemoteAction::DragStart { x: 100, y: 100 }).unwrap();
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteViewInputResult { error: None, .. })
        ));
        assert_eq!(input_log.lock().unwrap().executed.len(), 1);

        // KVM takes over mid-drag -> proactive release_held() fires without waiting for next input!
        let releases_before = input_log.lock().unwrap().releases;
        let mut busy = Snapshot::default();
        busy.remote_input_active = true;
        snap_tx.send(busy).unwrap();
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert_eq!(input_log.lock().unwrap().releases, releases_before + 1);

        // While busy, input is rejected.
        view.input(2, RemoteAction::Key { key: RemoteKey::Enter }).unwrap();
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteViewInputResult { error: Some(_), .. })
        ));

        // Clear busy, advance > 2 s -> frame 2 is too old.
        snap_tx.send(Snapshot::default()).unwrap();
        tokio::time::advance(Duration::from_secs(3)).await;
        view.input(2, RemoteAction::Key { key: RemoteKey::Enter }).unwrap();
        assert!(matches!(
            view.events.recv().await,
            Some(PhoneEvent::RemoteViewInputResult { error: Some(e), .. }) if e.contains("old")
        ));
    }

    #[test]
    fn large_frames_split_into_ordered_chunks_only_for_chunk_phones() {
        let frame = |len| RemoteViewFrame {
            view_id: 2,
            frame_id: 5,
            captured_at_ms: 0,
            window: fixture(),
            crop: fixture().bounds,
            width: 10,
            height: 10,
            interactive: false,
            jpeg: vec![7; len],
        };
        let (whole, chunks) = split_frame(frame(REMOTE_VIEW_MAX_JPEG), true);
        assert!(chunks.is_empty() && whole.jpeg.len() == REMOTE_VIEW_MAX_JPEG);
        let (whole, chunks) = split_frame(frame(200_000), false);
        assert!(chunks.is_empty() && whole.jpeg.len() == 200_000);
        let (last, chunks) = split_frame(frame(200_000), true);
        assert!(last.jpeg.is_empty());
        assert_eq!(
            chunks.len(),
            200_000_usize.div_ceil(REMOTE_VIEW_CHUNK_BYTES)
        );
        let mut joined = Vec::new();
        for chunk in chunks {
            let PhoneEvent::RemoteViewFrameChunk {
                view_id: 2,
                frame_id: 5,
                offset,
                total_bytes: 200_000,
                bytes,
            } = chunk
            else {
                panic!("unexpected chunk {chunk:?}");
            };
            assert_eq!(offset as usize, joined.len());
            assert!(bytes.len() <= REMOTE_VIEW_CHUNK_BYTES);
            joined.extend(bytes);
        }
        assert_eq!(joined, vec![7; 200_000]);
    }
}
