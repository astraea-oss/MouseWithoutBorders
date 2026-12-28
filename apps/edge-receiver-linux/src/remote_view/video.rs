//! NVENC HEVC video frame source adapter (`phone-window-video-v1`): captures
//! the focused window with `wlr-screencopy` on damage and encodes to HEVC
//! through GStreamer NVENC.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use edge_linux_input::{CapturedRegion, ScreenCopy};
use edge_protocol::{FocusRect, FocusedWindow, REMOTE_VIDEO_MAX_FRAME};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use tokio::sync::mpsc;

use super::{
    FramePayload, FrameSource, ProducedFrame,
    input::BoxFuture,
    target::{ensure_unlocked, same_target, sample_window},
};

const MAX_QUALITY_STEP: u8 = 4;
const QUALITY_STEP: u8 = 4;

/// A still window still gets a frame this often.
pub(super) const KEEPALIVE: Duration = Duration::from_millis(500);

fn registry_path() -> std::path::PathBuf {
    edge_common::default_state_dir().join("gstreamer-registry.bin")
}

/// Points GStreamer at [`registry_path`] instead of the cache it shares with
/// every other program, unless `GST_REGISTRY` is already set. Call before
/// any other thread starts.
pub(crate) fn use_own_registry() {
    if std::env::var_os("GST_REGISTRY").is_none() {
        // SAFETY: called first thing in `main`, while this is the only thread.
        unsafe { std::env::set_var("GST_REGISTRY", registry_path()) };
    }
}

/// Whether this computer can stream video: wlr-screencopy, and GStreamer with
/// NVENC HEVC.
pub(crate) fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| match missing() {
        None => {
            tracing::info!("video remote view available (NVENC HEVC)");
            true
        }
        Some(reason) => {
            tracing::warn!(
                reason,
                "video remote view unavailable; phones get JPEG frames"
            );
            false
        }
    })
}

fn missing() -> Option<String> {
    if std::env::var_os("GST_REGISTRY").is_some_and(|path| path == registry_path().as_os_str()) {
        match std::fs::remove_file(registry_path()) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(%error, "couldn't clear the GStreamer plugin cache"),
        }
    }
    if let Err(error) = gst::init() {
        return Some(format!("GStreamer didn't start: {error}"));
    }
    let absent: Vec<_> = ["nvh265enc", "h265parse", "appsrc", "appsink"]
        .into_iter()
        .filter(|name| gst::ElementFactory::find(name).is_none())
        .collect();
    if !absent.is_empty() {
        let mut reason = format!("GStreamer element(s) not found: {}", absent.join(", "));
        if absent.contains(&"nvh265enc") {
            reason.push_str(" (if the NVIDIA driver was updated since boot, reboot)");
        }
        return Some(reason);
    }
    if let Err(error) = ScreenCopy::connect() {
        return Some(format!("wlr-screencopy unavailable: {error:#}"));
    }
    None
}

/// Text favours sharp still content; Media favours motion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Mode {
    #[default]
    Text,
    Media,
}

impl Mode {
    pub fn interval(self) -> Duration {
        match self {
            Self::Text => Duration::from_millis(100),
            Self::Media => Duration::from_millis(16),
        }
    }

    pub fn in_flight(self) -> usize {
        match self {
            Self::Text => 1,
            Self::Media => 3,
        }
    }

    pub fn max_kbps(self) -> u32 {
        match self {
            Self::Text => 0,
            Self::Media => 20_000,
        }
    }

    fn framerate(self) -> &'static str {
        match self {
            Self::Text => "0/1",
            Self::Media => "60/1",
        }
    }

    fn encoder_settings(self, step: u8) -> String {
        let step = step.min(MAX_QUALITY_STEP);
        let (base, settings) = match self {
            Self::Text => (20, "preset=p4 tune=low-latency rc-mode=vbr"),
            Self::Media => (26, "preset=p1 tune=ultra-low-latency rc-mode=vbr"),
        };
        let quality = base + step * QUALITY_STEP;
        let rate = rate_settings(self.max_kbps());
        if step == 0 {
            format!("{settings} {rate} const-quality={quality} qp-min-i={quality}")
        } else {
            format!(
                "{settings} {rate} const-quality={quality} qp-min-i={quality} qp-min-p={quality}"
            )
        }
    }
}

fn average_kbps(max_kbps: u32) -> u32 {
    max_kbps / 5 * 4
}

fn rate_settings(max_kbps: u32) -> String {
    let average = average_kbps(max_kbps);
    let vbv = max_kbps / 10;
    format!("max-bitrate={max_kbps} bitrate={average} vbv-buffer-size={vbv}")
}

struct Encoder {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
    key: (u32, u32, &'static str, Mode),
    frames: u64,
    max_kbps: u32,
}

impl Encoder {
    fn new(width: u32, height: u32, format: &'static str, mode: Mode, step: u8) -> Result<Self> {
        ensure!(available(), "This computer can't stream video");
        ensure!(
            width >= 144 && height >= 48,
            "The window is too small to stream ({width}x{height})"
        );
        ensure!(
            matches!(format, "BGRx" | "BGRA" | "RGBx" | "RGBA"),
            "Unsupported capture format {format}"
        );
        let description = format!(
            "appsrc name=src is-live=true format=time do-timestamp=false \
               caps=video/x-raw,format={format},width={width},height={height},framerate={framerate} \
             ! nvh265enc name=enc {settings} zerolatency=true bframes=0 gop-size=-1 \
               repeat-sequence-header=true \
             ! h265parse config-interval=-1 \
             ! video/x-h265,stream-format=byte-stream,alignment=au \
             ! appsink name=sink sync=false max-buffers=2",
            settings = mode.encoder_settings(step),
            framerate = mode.framerate(),
        );
        let pipeline = gst::parse::launch(&description)
            .context("Could not build the video encoder")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("Video encoder is not a pipeline"))?;
        let src = pipeline
            .by_name("src")
            .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
            .context("Video encoder has no source")?;
        let sink = pipeline
            .by_name("sink")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            .context("Video encoder has no sink")?;
        pipeline
            .set_state(gst::State::Playing)
            .context("Could not start the video encoder")?;
        Ok(Self {
            pipeline,
            src,
            sink,
            key: (width, height, format, mode),
            frames: 0,
            max_kbps: mode.max_kbps(),
        })
    }

    fn set_max_kbps(&mut self, kbps: Option<u32>) {
        let own = self.key.3.max_kbps();
        if own == 0 {
            return;
        }
        let want = kbps.map_or(own, |kbps| kbps.min(own));
        if want == self.max_kbps {
            return;
        }
        if let Some(encoder) = self.pipeline.by_name("enc") {
            encoder.set_property("max-bitrate", want);
            encoder.set_property("bitrate", average_kbps(want));
            tracing::debug!(kbps = want, "remote video bitrate cap");
        }
        self.max_kbps = want;
    }

    fn encode(&mut self, pixels: Vec<u8>) -> Result<(Vec<u8>, bool, String)> {
        let (width, height, ..) = self.key;
        ensure!(
            pixels.len() == width as usize * height as usize * 4,
            "Frame does not match the encoder size"
        );
        let mut buffer = gst::Buffer::from_mut_slice(pixels);
        {
            let buffer = buffer.get_mut().context("Frame buffer is shared")?;
            buffer.set_pts(gst::ClockTime::from_mseconds(self.frames * 16));
        }
        self.frames += 1;
        self.src
            .push_buffer(buffer)
            .map_err(|error| anyhow::anyhow!("Video encoder refused a frame: {error:?}"))?;
        let sample = self
            .sink
            .try_pull_sample(gst::ClockTime::from_seconds(2))
            .context("Video encoder produced no frame")?;
        let buffer = sample.buffer().context("Encoded frame is empty")?;
        let keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
        let data = buffer.map_readable()?.to_vec();
        ensure!(
            data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1]),
            "Encoded frame is not Annex B"
        );
        Ok((data, keyframe, codec_string(sample.caps())))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn codec_string(caps: Option<&gst::CapsRef>) -> String {
    let level = caps
        .and_then(|caps| caps.structure(0))
        .and_then(|s| s.get::<String>("level").ok())
        .and_then(|level| level.parse::<f64>().ok())
        .map(|level| (level * 30.0).round() as u32)
        .unwrap_or(153);
    format!("hev1.1.6.L{level}.B0")
}

/// Typed control messages sent to the background NVENC task (replaces raw
/// `Arc<Mutex<SourceControl>>`).
enum VideoControl {
    RequestKeyframe,
    SetMode(Mode),
    SetMaxKbps(Option<u32>),
}

pub(super) struct NvencVideoSource {
    mode: Mode,
    controls: mpsc::UnboundedSender<VideoControl>,
    frames: mpsc::Receiver<Result<ProducedFrame>>,
    _task: crate::AbortOnDropTask,
}

impl NvencVideoSource {
    pub fn spawn() -> Self {
        let (controls_tx, controls_rx) = mpsc::unbounded_channel();
        let (frames_tx, frames_rx) = mpsc::channel(1);
        let task = tokio::spawn(run_source(controls_rx, frames_tx));
        Self {
            mode: Mode::Text,
            controls: controls_tx,
            frames: frames_rx,
            _task: crate::AbortOnDropTask(task),
        }
    }
}

impl FrameSource for NvencVideoSource {
    fn is_video(&self) -> bool {
        true
    }

    fn max_in_flight(&self) -> usize {
        self.mode.in_flight()
    }

    fn history_cap(&self) -> usize {
        128
    }

    fn next_frame(&mut self) -> BoxFuture<'_, Option<Result<ProducedFrame>>> {
        Box::pin(async move { self.frames.recv().await })
    }

    fn request_keyframe(&mut self) {
        let _ = self.controls.send(VideoControl::RequestKeyframe);
    }

    fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        let _ = self.controls.send(VideoControl::SetMode(mode));
    }

    fn set_max_kbps(&mut self, kbps: Option<u32>) {
        let _ = self.controls.send(VideoControl::SetMaxKbps(kbps));
    }
}

fn region(window: &FocusedWindow, crop: &FocusRect) -> (i32, i32, i32, i32) {
    let monitor = &window.monitor.logical_bounds;
    (
        crop.x - monitor.x,
        crop.y - monitor.y,
        crop.width as i32,
        crop.height as i32,
    )
}

type Job = (Vec<u8>, bool, String, u32, u32, Duration, Duration);

async fn run_source(
    mut controls: mpsc::UnboundedReceiver<VideoControl>,
    frames: mpsc::Sender<Result<ProducedFrame>>,
) {
    let mut mode = Mode::Text;
    let mut max_kbps: Option<u32> = None;
    let mut copier: Option<ScreenCopy> = None;
    let mut encoder: Option<Encoder> = None;
    let mut last_sent = Instant::now() - KEEPALIVE;
    let mut last_window: Option<FocusedWindow> = None;
    let mut unlocked_at: Option<Instant> = None;
    let mut quality_step = 0_u8;
    loop {
        let started = Instant::now();
        let mut restart = false;
        while let Ok(cmd) = controls.try_recv() {
            match cmd {
                VideoControl::RequestKeyframe => restart = true,
                VideoControl::SetMode(next) => {
                    mode = next;
                    restart = true;
                }
                VideoControl::SetMaxKbps(cap) => max_kbps = cap,
            }
        }
        let check_lock = unlocked_at.is_none_or(|at| at.elapsed() > KEEPALIVE);
        let window = async {
            if check_lock {
                ensure_unlocked().await?;
            }
            sample_window().await
        }
        .await;
        let before = match window {
            Ok(window) => {
                if check_lock {
                    unlocked_at = Some(Instant::now());
                }
                window
            }
            Err(error) => {
                unlocked_at = None;
                if frames.send(Err(error)).await.is_err() {
                    return;
                }
                tokio::time::sleep(KEEPALIVE).await;
                continue;
            }
        };
        let Some(crop) = before.visible_bounds.clone() else {
            if frames
                .send(Err(anyhow::anyhow!(
                    "Selected window is outside the visible monitor"
                )))
                .await
                .is_err()
            {
                return;
            }
            tokio::time::sleep(KEEPALIVE).await;
            continue;
        };
        let moved = last_window
            .as_ref()
            .is_none_or(|w| !same_target(w, &before));
        let wait_for_damage = !(moved || restart || last_sent.elapsed() >= KEEPALIVE);
        let output = before.monitor.name.clone();
        let rect = region(&before, &crop);
        let wait = mode.interval();
        let mut job_copier = copier.take();
        let mut job_encoder = encoder.take();
        let mut step = quality_step;
        let job = tokio::task::spawn_blocking(move || {
            let result: Result<Option<Job>> = (|| {
                if job_copier.is_none() {
                    job_copier =
                        Some(ScreenCopy::connect().context("Screen capture unavailable")?);
                }
                let capture_started = Instant::now();
                let captured = match job_copier.as_mut().unwrap().capture(
                    &output,
                    rect,
                    wait_for_damage,
                    wait,
                ) {
                    Ok(captured) => captured,
                    Err(error) => {
                        job_copier = None;
                        return Err(anyhow::anyhow!(error.to_string()));
                    }
                };
                let capture = capture_started.elapsed();
                let Some(CapturedRegion {
                    width,
                    height,
                    format,
                    mut data,
                }) = captured
                else {
                    return Ok(None);
                };
                let encode_started = Instant::now();
                let key = (width, height, format, mode);
                if restart || job_encoder.as_ref().is_none_or(|e| e.key != key) {
                    job_encoder = None;
                    job_encoder = Some(Encoder::new(width, height, format, mode, step)?);
                }
                job_encoder.as_mut().unwrap().set_max_kbps(max_kbps);
                let (data, keyframe, codec) = loop {
                    let fresh = job_encoder.as_ref().is_some_and(|e| e.frames == 0);
                    let retry = fresh.then(|| data.clone());
                    let encoded = job_encoder.as_mut().unwrap().encode(data)?;
                    if encoded.0.len() <= REMOTE_VIDEO_MAX_FRAME {
                        break encoded;
                    }
                    job_encoder = None;
                    ensure!(
                        step < MAX_QUALITY_STEP,
                        "This window is too detailed to stream at {width}x{height}; make it smaller"
                    );
                    step += 1;
                    tracing::info!(
                        bytes = encoded.0.len(),
                        limit = REMOTE_VIDEO_MAX_FRAME,
                        step,
                        "remote video frame over the phone's limit; coarsening"
                    );
                    let Some(pixels) = retry else {
                        return Ok(None);
                    };
                    job_encoder = Some(Encoder::new(width, height, format, mode, step)?);
                    data = pixels;
                };
                Ok(Some((
                    data,
                    keyframe,
                    codec,
                    width,
                    height,
                    capture,
                    encode_started.elapsed(),
                )))
            })();
            (job_copier, job_encoder, step, result)
        });
        let Ok((kept_copier, kept_encoder, kept_step, result)) = job.await else {
            return;
        };
        copier = kept_copier;
        encoder = kept_encoder;
        quality_step = kept_step;
        let (data, keyframe, codec, width, height, capture, encode) = match result {
            Ok(Some(encoded)) => encoded,
            Ok(None) => continue,
            Err(error) => {
                encoder = None;
                if frames.send(Err(error)).await.is_err() {
                    return;
                }
                tokio::time::sleep(KEEPALIVE).await;
                continue;
            }
        };
        let after = sample_window().await;
        if !after.as_ref().is_ok_and(|a| same_target(&before, a)) {
            last_window = None;
            continue;
        }
        last_window = Some(before.clone());
        last_sent = Instant::now();
        let frame = ProducedFrame {
            window: before,
            crop,
            data,
            width: width as u16,
            height: height as u16,
            payload: FramePayload::Video { keyframe, codec },
            capture,
            encode,
        };
        if frames.send(Ok(frame)).await.is_err() {
            return;
        }
        tokio::time::sleep(mode.interval().saturating_sub(started.elapsed())).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyframes_always_have_a_quality_floor_and_steps_only_coarsen() {
        for mode in [Mode::Text, Mode::Media] {
            let quality = |step| {
                let settings = mode.encoder_settings(step);
                assert!(settings.contains("qp-min-i="), "{settings}");
                assert_eq!(settings.contains("qp-min-p="), step > 0, "{settings}");
                settings
                    .split_whitespace()
                    .find_map(|s| s.strip_prefix("const-quality="))
                    .unwrap()
                    .parse::<u8>()
                    .unwrap()
            };
            for step in 1..=MAX_QUALITY_STEP {
                assert!(quality(step) > quality(step - 1));
            }
            assert_eq!(quality(MAX_QUALITY_STEP + 3), quality(MAX_QUALITY_STEP));
            assert!(quality(MAX_QUALITY_STEP) <= 51);
        }
    }

    #[test]
    fn media_gives_nvenc_what_it_needs_to_hold_the_cap() {
        assert_eq!(Mode::Media.framerate(), "60/1");
        let settings = Mode::Media.encoder_settings(0);
        assert!(
            settings.contains("max-bitrate=20000 bitrate=16000 vbv-buffer-size=2000"),
            "{settings}"
        );
        assert_eq!(Mode::Text.framerate(), "0/1");
        assert!(Mode::Text.encoder_settings(0).contains("max-bitrate=0 "));
    }

    #[test]
    fn modes_trade_sharpness_for_frame_rate() {
        assert_eq!(Mode::default(), Mode::Text);
        assert!(Mode::Media.interval() < Mode::Text.interval());
        assert!(Mode::Media.in_flight() > Mode::Text.in_flight());
        assert!(Mode::Media.interval() <= Duration::from_millis(17));
    }

    #[tokio::test]
    #[ignore = "requires Hyprland, screencopy and NVENC"]
    async fn source_streams_the_focused_window_in_both_modes() {
        for mode in [Mode::Text, Mode::Media] {
            let mut src = NvencVideoSource::spawn();
            src.set_mode(mode);
            let started = Instant::now();
            let (mut frames, mut keyframes, mut bytes) = (0, 0, 0);
            while started.elapsed() < Duration::from_secs(4) {
                let Ok(Some(frame)) = tokio::time::timeout(Duration::from_secs(2), src.next_frame()).await
                else {
                    break;
                };
                let frame = frame.unwrap();
                assert!(frame.data.len() <= REMOTE_VIDEO_MAX_FRAME);
                frames += 1;
                if matches!(frame.payload, FramePayload::Video { keyframe: true, .. }) {
                    keyframes += 1;
                }
                bytes += frame.data.len();
            }
            println!("{mode:?}: {frames} frames in 4 s, {keyframes} keyframes, {} KB/s", bytes / 4 / 1024);
            assert!(frames >= 8);
            assert_eq!(keyframes, 1);
        }
    }

    #[test]
    #[ignore = "requires GStreamer with NVENC"]
    fn encodes_one_access_unit_per_frame_starting_with_a_keyframe() {
        for mode in [Mode::Text, Mode::Media] {
            let mut encoder = Encoder::new(874, 1428, "BGRx", mode, 0).unwrap();
            let (first, key, codec) = encoder.encode(vec![40; 874 * 1428 * 4]).unwrap();
            assert!(key && first.starts_with(&[0, 0, 0, 1]));
            assert!(codec.starts_with("hev1.1.6.L"), "{codec}");
            for i in 0..5 {
                let (delta, key, _) = encoder.encode(vec![40 + i; 874 * 1428 * 4]).unwrap();
                assert!(!key && !delta.is_empty());
            }
        }
    }
}
