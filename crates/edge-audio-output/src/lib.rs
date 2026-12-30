//! Clock-driven audio playback shared by every platform.
//!
//! Decoded 48 kHz stereo frames are pushed into a lock-free ring. The audio
//! device pulls from that ring in its own callback, so playback is paced by
//! the output clock rather than by packet arrival. The ring absorbs network
//! bursts and gaps, and a small playback-rate correction keeps it near its
//! target depth so sender and receiver clock drift never accumulates.

use std::{
    cell::UnsafeCell,
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use edge_audio::{CHANNELS, FRAME_MS, SAMPLE_RATE};

#[cfg(any(windows, target_os = "linux"))]
mod device;
#[cfg(any(windows, target_os = "linux"))]
pub use device::{AudioPlayer, play_test_tone};

/// Silence the device plays before starting, and after an underrun.
pub const OUTPUT_PREBUFFER_MS: u32 = 30;
/// Queue depth the rate correction steers towards.
pub const OUTPUT_TARGET_MS: u32 = 60;
/// Queue depth used for a while after audio arrived late, so the next short
/// network stall is less likely to be heard.
pub const OUTPUT_ROUGH_TARGET_MS: u32 = 120;
/// How long playback must run without trouble before the queue shrinks again.
const ROUGH_PERIOD_MS: u32 = 60_000;
/// Longest delay allowed to build up. Beyond it, playback skips to the newest
/// audio and counts what it skipped.
pub const OUTPUT_QUEUE_LIMIT_MS: u32 = 240;
/// Room above the queue limit for audio that arrives all at once after a
/// network stall, so the newest audio is kept and the oldest is skipped.
pub const OUTPUT_BURST_ROOM_MS: u32 = 4_000;
/// Largest playback-rate adjustment, ±0.5 %.
const MAX_CLOCK_CORRECTION: f64 = 0.005;
/// Full correction is reached when the smoothed queue is 25 % off target.
const CLOCK_CORRECTION_GAIN: f64 = 4.0;
/// Smoothing applied to the queue depth once per pushed 5 ms frame. A time
/// constant of about half a second ignores burst-to-burst swings, which would
/// otherwise wobble the pitch, while staying far faster than the correction
/// loop itself, so the loop stays well damped.
const QUEUE_SMOOTHING: f64 = 0.01;
/// Fade length for underruns and restarts: 1 ms at 48 kHz.
const FADE_FRAMES: usize = 48;
/// Minimum spacing between audio loss warnings. The first loss is reported
/// immediately; losses inside this window are added to the next warning.
pub const AUDIO_LOSS_WARNING_INTERVAL: Duration = Duration::from_millis(250);

/// Single-producer, single-consumer ring of interleaved output samples.
struct AudioRing {
    samples: Box<[UnsafeCell<f32>]>,
    capacity: usize,
    read: AtomicUsize,
    write: AtomicUsize,
    /// Depth the producer's rate correction steers towards, in samples. The
    /// consumer raises it while the network is rough.
    target: AtomicUsize,
}

// The private ring is accessible only through the unique, non-cloneable
// producer and consumer handles below. Their mutation requires &mut self,
// so safe callers cannot create concurrent producers or consumers. The producer writes
// only slots outside the consumer's readable range and publishes them with
// Release; the callback reads only published slots after an Acquire load.
unsafe impl Sync for AudioRing {}

/// Unique writer for the single-producer audio ring.
struct AudioProducer(Arc<AudioRing>);

/// Unique reader for the single-consumer audio ring.
struct AudioConsumer(Arc<AudioRing>);

fn audio_ring(capacity: usize) -> (AudioProducer, AudioConsumer) {
    let ring = Arc::new(AudioRing::new(capacity));
    (AudioProducer(ring.clone()), AudioConsumer(ring))
}

impl AudioProducer {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn target(&self) -> usize {
        self.0.target.load(Ordering::Relaxed)
    }

    fn push_slice_aligned(&mut self, input: &[f32], alignment: usize) -> usize {
        self.0.push_slice_aligned(input, alignment)
    }
}

impl AudioConsumer {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn pop(&mut self) -> Option<f32> {
        self.0.pop()
    }

    fn set_target(&self, samples: usize) {
        self.0.target.store(samples, Ordering::Relaxed);
    }

    /// Discards up to `count` of the oldest samples and returns how many.
    fn skip(&mut self, count: usize) -> usize {
        let count = count.min(self.0.len());
        let read = self.0.read.load(Ordering::Relaxed);
        self.0
            .read
            .store(read.wrapping_add(count), Ordering::Release);
        count
    }
}

impl AudioRing {
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(2);
        let samples = (0..capacity)
            .map(|_| UnsafeCell::new(0.0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            samples,
            capacity,
            read: AtomicUsize::new(0),
            write: AtomicUsize::new(0),
            target: AtomicUsize::new(0),
        }
    }

    pub fn len(&self) -> usize {
        self.write
            .load(Ordering::Acquire)
            .wrapping_sub(self.read.load(Ordering::Acquire))
            .min(self.capacity)
    }

    /// Pushes whole frames of `alignment` samples and returns how many samples
    /// were accepted.
    pub fn push_slice_aligned(&self, input: &[f32], alignment: usize) -> usize {
        let write = self.write.load(Ordering::Relaxed);
        let read = self.read.load(Ordering::Acquire);
        let available = self.capacity.saturating_sub(write.wrapping_sub(read));
        let alignment = alignment.max(1);
        let count = input.len().min(available) / alignment * alignment;
        for (offset, sample) in input[..count].iter().enumerate() {
            let index = write.wrapping_add(offset) % self.capacity;
            // SAFETY: this is the single producer, and free-space accounting
            // guarantees the consumer cannot currently access this slot.
            unsafe { *self.samples[index].get() = *sample };
        }
        self.write
            .store(write.wrapping_add(count), Ordering::Release);
        count
    }

    pub fn pop(&self) -> Option<f32> {
        let read = self.read.load(Ordering::Relaxed);
        if read == self.write.load(Ordering::Acquire) {
            return None;
        }
        let index = read % self.capacity;
        // SAFETY: this is the single consumer, and the producer published
        // this slot before advancing write with Release ordering.
        let sample = unsafe { *self.samples[index].get() };
        self.read.store(read.wrapping_add(1), Ordering::Release);
        Some(sample)
    }
}

/// Counters shared between the network task, the player, and the callback.
#[derive(Default)]
pub struct PlaybackStats {
    pub authenticated_packets: AtomicU64,
    pub rejected_packets: AtomicU64,
    pub late_packets: AtomicU64,
    pub concealed_packets: AtomicU64,
    pub output_underruns: AtomicU64,
    /// Output frames (one sample per channel) discarded because the output
    /// queue was full.
    pub dropped_output_frames: AtomicU64,
    pub queued_output_samples: AtomicUsize,
    pub output_samples_per_ms: AtomicUsize,
    pub output_frames_per_ms: AtomicUsize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlaybackStatsSnapshot {
    pub authenticated_packets: u64,
    pub rejected_packets: u64,
    pub late_packets: u64,
    pub concealed_packets: u64,
    pub output_underruns: u64,
    pub dropped_output_frames: u64,
    /// Duration of the discarded output frames.
    pub dropped_output_ms: u64,
    pub queued_output_ms: usize,
}

impl PlaybackStats {
    pub fn snapshot(&self) -> PlaybackStatsSnapshot {
        let samples_per_ms = self.output_samples_per_ms.load(Ordering::Relaxed).max(1);
        let frames_per_ms = self.output_frames_per_ms.load(Ordering::Relaxed).max(1) as u64;
        let dropped_output_frames = self.dropped_output_frames.load(Ordering::Relaxed);
        PlaybackStatsSnapshot {
            authenticated_packets: self.authenticated_packets.load(Ordering::Relaxed),
            rejected_packets: self.rejected_packets.load(Ordering::Relaxed),
            late_packets: self.late_packets.load(Ordering::Relaxed),
            concealed_packets: self.concealed_packets.load(Ordering::Relaxed),
            output_underruns: self.output_underruns.load(Ordering::Relaxed),
            dropped_output_frames,
            dropped_output_ms: dropped_output_frames / frames_per_ms,
            queued_output_ms: self.queued_output_samples.load(Ordering::Relaxed) / samples_per_ms,
        }
    }
}

/// Audio lost since the previous warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioLossReport {
    /// Packets that never arrived and were replaced with faded silence.
    pub concealed_packets: u64,
    pub concealed_ms: u64,
    /// Decoded audio discarded because the output queue was full.
    pub dropped_output_ms: u64,
    /// Output frames behind `dropped_output_ms`, kept for sub-millisecond losses.
    pub dropped_output_frames: u64,
}

/// Turns the running loss counters into prompt, rate-limited warnings.
#[derive(Debug, Default)]
pub struct AudioLossReporter {
    reported: PlaybackStatsSnapshot,
    last_warning: Option<Instant>,
}

impl AudioLossReporter {
    /// Returns the losses since the last report when there are any and the
    /// warning interval has passed. Losses held back by the interval stay
    /// pending and are included in the next report.
    pub fn check(
        &mut self,
        current: &PlaybackStatsSnapshot,
        now: Instant,
    ) -> Option<AudioLossReport> {
        let concealed_packets = current
            .concealed_packets
            .saturating_sub(self.reported.concealed_packets);
        let dropped_output_frames = current
            .dropped_output_frames
            .saturating_sub(self.reported.dropped_output_frames);
        if concealed_packets == 0 && dropped_output_frames == 0 {
            return None;
        }
        if self
            .last_warning
            .is_some_and(|last| now.saturating_duration_since(last) < AUDIO_LOSS_WARNING_INTERVAL)
        {
            return None;
        }
        let report = AudioLossReport {
            concealed_packets,
            concealed_ms: concealed_packets * u64::from(FRAME_MS),
            dropped_output_ms: current
                .dropped_output_ms
                .saturating_sub(self.reported.dropped_output_ms),
            dropped_output_frames,
        };
        self.reported = *current;
        self.last_warning = Some(now);
        Some(report)
    }
}

pub fn duration_samples(rate: u32, channels: usize, duration_ms: u32) -> usize {
    ((rate as u64 * channels as u64 * duration_ms as u64) / 1_000) as usize
}

/// Resamples 48 kHz stereo to the device rate and channel count, with a
/// variable rate scale used for clock-drift correction.
pub struct OutputConverter {
    output_rate: u32,
    output_channels: usize,
    source_position: f64,
    input_frames: VecDeque<[f32; CHANNELS]>,
}

impl OutputConverter {
    pub fn new(output_rate: u32, output_channels: usize) -> Self {
        Self {
            output_rate,
            output_channels,
            source_position: 0.0,
            input_frames: VecDeque::new(),
        }
    }

    pub fn output_channels(&self) -> usize {
        self.output_channels
    }

    pub fn convert(&mut self, input: &[f32], rate_scale: f64) -> Vec<f32> {
        if input.is_empty() || self.output_channels == 0 || self.output_rate == 0 {
            return Vec::new();
        }
        self.input_frames
            .extend(input.as_chunks::<CHANNELS>().0.iter().copied());
        let step = SAMPLE_RATE as f64 / (self.output_rate as f64 * rate_scale);
        let estimated_frames = ((self.input_frames.len() as f64 - self.source_position).max(0.0)
            / step)
            .ceil() as usize;
        let mut output = Vec::with_capacity(estimated_frames * self.output_channels);
        while self.source_position + 1.0 < self.input_frames.len() as f64 {
            let left_index = self.source_position.floor() as usize;
            let fraction = (self.source_position - left_index as f64) as f32;
            let left = self.input_frames[left_index];
            let right = self.input_frames[left_index + 1];
            let stereo = [
                left[0] + (right[0] - left[0]) * fraction,
                left[1] + (right[1] - left[1]) * fraction,
            ];
            for channel in 0..self.output_channels {
                output.push(match channel {
                    0 => stereo[0],
                    1 => stereo[1],
                    _ => (stereo[0] + stereo[1]) * 0.5,
                });
            }
            self.source_position += step;
        }
        // Downsampling can step past this chunk. Carry the remaining position
        // into the next chunk instead of draining beyond the buffered frames.
        let consumed = (self.source_position.floor() as usize).min(self.input_frames.len());
        self.input_frames.drain(..consumed);
        self.source_position -= consumed as f64;
        output
    }
}

/// Playback-rate scale that steers the smoothed queue towards its target.
/// Values above 1.0 stretch the input to refill a short queue.
pub fn clock_correction(queued_samples: f64, target_samples: usize) -> f64 {
    let target = target_samples.max(1) as f64;
    let error = (target - queued_samples) / target;
    1.0 + (error * CLOCK_CORRECTION_GAIN * MAX_CLOCK_CORRECTION)
        .clamp(-MAX_CLOCK_CORRECTION, MAX_CLOCK_CORRECTION)
}

/// Exponentially smoothed queue depth used by the drift correction.
#[derive(Debug, Default)]
pub struct QueueAverage {
    value: Option<f64>,
}

impl QueueAverage {
    pub fn update(&mut self, queued_samples: usize) -> f64 {
        let queued = queued_samples as f64;
        let value = match self.value {
            Some(value) => value + QUEUE_SMOOTHING * (queued - value),
            None => queued,
        };
        self.value = Some(value);
        value
    }
}

/// Queue depths used by the output callback, in interleaved samples.
#[derive(Debug, Clone, Copy)]
struct PlayoutDepths {
    prebuffer: usize,
    target: usize,
    rough_target: usize,
    limit: usize,
    /// Trouble-free playback needed before returning to `target`.
    rough_period: usize,
}

impl PlayoutDepths {
    fn new(rate: u32, channels: usize, limit_ms: u32) -> Self {
        let samples = |ms| duration_samples(rate, channels, ms);
        Self {
            prebuffer: samples(OUTPUT_PREBUFFER_MS),
            target: samples(OUTPUT_TARGET_MS),
            rough_target: samples(OUTPUT_ROUGH_TARGET_MS),
            limit: samples(limit_ms),
            rough_period: samples(ROUGH_PERIOD_MS),
        }
    }
}

/// Output-callback state: prebuffering, underrun detection, skipping to the
/// newest audio after a stall, and short fades so none of these produce a hard
/// step.
struct PlayoutState {
    ring: AudioConsumer,
    stats: Arc<PlaybackStats>,
    channels: usize,
    depths: PlayoutDepths,
    playing: bool,
    /// Fading out before skipping to the newest audio.
    skipping: bool,
    /// Samples left to play before the queue may shrink to its normal depth.
    rough_remaining: usize,
    gain: f32,
    last_frame: Vec<f32>,
}

impl PlayoutState {
    pub fn new(
        ring: AudioConsumer,
        stats: Arc<PlaybackStats>,
        channels: usize,
        depths: PlayoutDepths,
    ) -> Self {
        let channels = channels.max(1);
        ring.set_target(depths.target);
        Self {
            ring,
            stats,
            channels,
            depths,
            playing: false,
            skipping: false,
            rough_remaining: 0,
            gain: 0.0,
            last_frame: vec![0.0; channels],
        }
    }

    /// Fills interleaved output samples from the ring.
    pub fn render(&mut self, output: &mut [f32]) {
        let step = 1.0 / FADE_FRAMES as f32;
        self.recover(output.len());
        if self.ring.len() > self.depths.limit {
            self.skipping = true;
        }
        for frame in output.chunks_mut(self.channels) {
            if self.skipping && self.gain < step * 0.5 {
                self.skip_to_newest();
            }
            if !self.playing && self.ring.len() >= self.depths.prebuffer.max(self.channels) {
                self.playing = true;
            }
            if self.playing && self.ring.len() >= self.channels {
                for sample in &mut self.last_frame {
                    *sample = self.ring.pop().unwrap_or(0.0);
                }
                self.gain = if self.skipping {
                    (self.gain - step).max(0.0)
                } else {
                    (self.gain + step).min(1.0)
                };
            } else {
                if self.playing {
                    self.playing = false;
                    self.expect_rough();
                    self.stats.output_underruns.fetch_add(1, Ordering::Relaxed);
                }
                // Decay the last real frame instead of jumping to silence.
                self.gain = (self.gain - step).max(0.0);
            }
            for (out, sample) in frame.iter_mut().zip(&self.last_frame) {
                *out = sample * self.gain;
            }
        }
        self.stats
            .queued_output_samples
            .store(self.ring.len(), Ordering::Relaxed);
    }

    /// Drops the oldest audio so that playback continues close to live.
    fn skip_to_newest(&mut self) {
        self.skipping = false;
        self.expect_rough();
        let excess = self.ring.len().saturating_sub(self.depths.rough_target);
        let skipped = self.ring.skip(excess / self.channels * self.channels);
        self.stats
            .dropped_output_frames
            .fetch_add((skipped / self.channels) as u64, Ordering::Relaxed);
    }

    /// Keeps a deeper queue for a while, because stalls tend to come in groups.
    fn expect_rough(&mut self) {
        self.rough_remaining = self.depths.rough_period;
        self.ring.set_target(self.depths.rough_target);
    }

    fn recover(&mut self, played: usize) {
        if self.rough_remaining > 0 && self.playing {
            self.rough_remaining = self.rough_remaining.saturating_sub(played);
            if self.rough_remaining == 0 {
                self.ring.set_target(self.depths.target);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use edge_audio::SAMPLES_PER_CHANNEL;

    #[test]
    fn resampler_preserves_duration_and_channels() {
        let input = vec![0.25; 480 * 2];
        let mut converter = OutputConverter::new(44_100, 2);
        let mut output = Vec::new();
        for frame in input.as_chunks::<{ SAMPLES_PER_CHANNEL * CHANNELS }>().0 {
            output.extend(converter.convert(frame, 1.0));
        }
        assert_eq!(output.len(), 441 * 2);
        assert!(
            output
                .iter()
                .all(|sample| (*sample - 0.25).abs() < f32::EPSILON)
        );
    }

    #[test]
    fn downsampling_carries_skipped_frames_across_short_chunks() {
        let mut converter = OutputConverter::new(8_000, 2);
        let mut output = Vec::new();
        for _ in 0..240 {
            output.extend(converter.convert(&[0.25; 4], 1.0));
        }
        assert_eq!(output.len(), 80 * 2);
        assert!(output.iter().all(|sample| *sample == 0.25));
    }

    #[test]
    fn audio_ring_is_bounded_and_preserves_order() {
        let (mut producer, mut consumer) = audio_ring(4);
        assert_eq!(producer.push_slice_aligned(&[1.0, 2.0, 3.0], 1), 3);
        assert_eq!(consumer.pop(), Some(1.0));
        assert_eq!(producer.push_slice_aligned(&[4.0, 5.0, 6.0], 1), 2);
        assert_eq!(consumer.len(), 4);
        assert_eq!(consumer.pop(), Some(2.0));
        assert_eq!(consumer.pop(), Some(3.0));
        assert_eq!(consumer.pop(), Some(4.0));
        assert_eq!(consumer.pop(), Some(5.0));
        assert_eq!(consumer.pop(), None);

        let (mut frame_producer, _) = audio_ring(5);
        assert_eq!(
            frame_producer.push_slice_aligned(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], 2),
            4
        );
    }

    #[test]
    fn audio_ring_preserves_order_across_threads_and_wraps() {
        let (mut producer, mut consumer) = audio_ring(257);
        let writer = std::thread::spawn(move || {
            for value in 0..20_000 {
                while producer.push_slice_aligned(&[value as f32], 1) == 0 {
                    std::thread::yield_now();
                }
            }
        });
        for expected in 0..20_000 {
            let sample = loop {
                if let Some(sample) = consumer.pop() {
                    break sample;
                }
                std::thread::yield_now();
            };
            assert_eq!(sample, expected as f32);
        }
        writer.join().unwrap();
        assert_eq!(consumer.pop(), None);
    }

    #[test]
    fn clock_correction_is_bounded_and_steers_to_target() {
        assert_eq!(clock_correction(100.0, 100), 1.0);
        assert!(clock_correction(90.0, 100) > 1.0);
        assert!(clock_correction(110.0, 100) < 1.0);
        assert!((clock_correction(75.0, 100) - (1.0 + MAX_CLOCK_CORRECTION)).abs() < 1e-12);
        assert!((clock_correction(0.0, 100) - 1.0).abs() <= MAX_CLOCK_CORRECTION + f64::EPSILON);
        assert!(
            (clock_correction(10_000.0, 100) - 1.0).abs() <= MAX_CLOCK_CORRECTION + f64::EPSILON
        );
    }

    #[test]
    fn dropped_output_is_reported_in_milliseconds() {
        let stats = PlaybackStats::default();
        stats.output_frames_per_ms.store(48, Ordering::Relaxed);
        stats.dropped_output_frames.store(51_237, Ordering::Relaxed);
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.dropped_output_frames, 51_237);
        assert_eq!(snapshot.dropped_output_ms, 1_067);
    }

    #[test]
    fn loss_reporter_warns_immediately_then_batches() {
        let mut reporter = AudioLossReporter::default();
        let start = Instant::now();
        let mut current = PlaybackStatsSnapshot::default();
        assert_eq!(reporter.check(&current, start), None, "no loss, no warning");

        current.concealed_packets = 2;
        assert_eq!(
            reporter.check(&current, start),
            Some(AudioLossReport {
                concealed_packets: 2,
                concealed_ms: 10,
                dropped_output_ms: 0,
                dropped_output_frames: 0,
            }),
            "first loss is reported immediately"
        );

        current.concealed_packets = 5;
        current.dropped_output_frames = 4_800;
        current.dropped_output_ms = 100;
        let soon = start + Duration::from_millis(100);
        assert_eq!(
            reporter.check(&current, soon),
            None,
            "held inside the interval"
        );

        let later = start + AUDIO_LOSS_WARNING_INTERVAL;
        assert_eq!(
            reporter.check(&current, later),
            Some(AudioLossReport {
                concealed_packets: 3,
                concealed_ms: 15,
                dropped_output_ms: 100,
                dropped_output_frames: 4_800,
            }),
            "held losses are included in the next warning"
        );
        assert_eq!(
            reporter.check(&current, later + AUDIO_LOSS_WARNING_INTERVAL),
            None
        );
    }

    #[test]
    fn queue_average_smooths_burst_swings() {
        let mut average = QueueAverage::default();
        assert_eq!(average.update(1_000), 1_000.0);
        let mut last = 0.0;
        for step in 0..400 {
            // Alternate between a full and an empty burst position.
            last = average.update(if step % 4 == 0 { 2_000 } else { 667 });
        }
        assert!(
            (last - 1_000.0).abs() < 100.0,
            "average stays near the mean: {last}"
        );
    }

    #[test]
    fn playout_prebuffers_fades_in_and_fades_out_on_underrun() {
        let (mut producer, consumer) = audio_ring(4_096);
        let stats = Arc::new(PlaybackStats::default());
        let mut playout = PlayoutState::new(consumer, stats.clone(), 2, TEST_DEPTHS);

        let mut output = vec![1.0; 40];
        playout.render(&mut output);
        assert!(
            output.iter().all(|sample| *sample == 0.0),
            "silent before prebuffer"
        );

        producer.push_slice_aligned(&vec![0.5; 400], 2);
        let mut output = vec![0.0; 400];
        playout.render(&mut output);
        assert!(
            output[0] > 0.0 && output[0] < 0.05,
            "fade-in starts quietly"
        );
        assert!(
            (output[FADE_FRAMES * 2] - 0.5).abs() < 1e-6,
            "reaches full level"
        );
        assert_eq!(stats.output_underruns.load(Ordering::Relaxed), 0);

        let mut output = vec![1.0; 200];
        playout.render(&mut output);
        assert_eq!(stats.output_underruns.load(Ordering::Relaxed), 1);
        assert!(
            output[0] > 0.45 && output[0] < 0.5,
            "underrun decays from the last frame"
        );
        assert!(output.windows(2).all(|pair| pair[1] <= pair[0] + 1e-6));
        assert_eq!(*output.last().unwrap(), 0.0, "fully silent after the fade");
    }

    /// Stereo, so each frame is two samples.
    const TEST_DEPTHS: PlayoutDepths = PlayoutDepths {
        prebuffer: 200,
        target: 400,
        rough_target: 800,
        limit: 1_600,
        rough_period: 4_000,
    };

    fn ramp(from: usize, to: usize) -> Vec<f32> {
        (from..to)
            .flat_map(|frame| [frame as f32, frame as f32])
            .collect()
    }

    #[test]
    fn a_late_burst_skips_to_the_newest_audio() {
        let (mut producer, consumer) = audio_ring(100_000);
        let stats = Arc::new(PlaybackStats::default());
        let mut playout = PlayoutState::new(consumer, stats.clone(), 2, TEST_DEPTHS);

        producer.push_slice_aligned(&ramp(0, 200), 2);
        playout.render(&mut [0.0; 200]);
        assert_eq!(stats.dropped_output_frames.load(Ordering::Relaxed), 0);

        // A stall ends: 10,000 frames arrive at once.
        assert_eq!(
            producer.push_slice_aligned(&ramp(200, 10_200), 2),
            20_000,
            "the ring has room for the whole burst"
        );
        let mut output = vec![0.0; 400];
        playout.render(&mut output);

        // Everything between the fade-out and the last 400 frames is skipped.
        let played = 100 + FADE_FRAMES;
        assert_eq!(
            stats.dropped_output_frames.load(Ordering::Relaxed) as usize,
            10_200 - played - 400
        );
        assert_eq!(output[399], 9_951.0, "playing the newest audio");
        assert!(output[FADE_FRAMES * 2 - 1] < 0.1, "faded out first");
        assert!(output[FADE_FRAMES * 2] < 9_800.0 * 0.05, "then faded in");
        assert_eq!(stats.output_underruns.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_burst_within_the_limit_is_played_in_full() {
        let (mut producer, consumer) = audio_ring(100_000);
        let stats = Arc::new(PlaybackStats::default());
        let mut playout = PlayoutState::new(consumer, stats.clone(), 2, TEST_DEPTHS);
        producer.push_slice_aligned(&vec![0.5; 1_600], 2);
        playout.render(&mut [0.0; 1_600]);
        assert_eq!(stats.dropped_output_frames.load(Ordering::Relaxed), 0);
        assert_eq!(stats.output_underruns.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_queue_stays_deeper_after_trouble_then_shrinks() {
        let (mut producer, consumer) = audio_ring(100_000);
        let stats = Arc::new(PlaybackStats::default());
        let mut playout = PlayoutState::new(consumer, stats, 2, TEST_DEPTHS);
        assert_eq!(producer.target(), 400);

        producer.push_slice_aligned(&vec![0.5; 200], 2);
        playout.render(&mut [0.0; 400]);
        assert_eq!(producer.target(), 800, "ran dry");

        // Silence while nothing arrives does not count as smooth playback.
        for _ in 0..20 {
            playout.render(&mut [0.0; 400]);
        }
        assert_eq!(producer.target(), 800);

        for _ in 0..12 {
            producer.push_slice_aligned(&vec![0.5; 400], 2);
            playout.render(&mut [0.0; 400]);
        }
        assert_eq!(producer.target(), 400, "back to normal");
    }
}
