//! The sending side of one transfer: offers the manifest, follows the
//! receiver's replay (skipping committed files, resuming partial ones),
//! sends chunks in order within credit and the pacer's rate, and retries a
//! file once from the start if its hash doesn't match.

use std::collections::{BTreeMap, VecDeque};

use edge_protocol::{
    FILE_CHUNK_BYTES, FileCancelReason, FileDecisionOutcome, FileOutcome, FileRejection, Frame,
    ManifestEntry, PhoneEvent, ReplayState,
};
use sha2::{Digest, Sha256};

use crate::manifest;

/// No credit, or no answer while waiting, for this long stalls the transfer.
pub const STALL_MS: u64 = 30_000;
/// An unfinished transfer is retried (on reconnect) for this long.
pub const RETRY_WINDOW_MS: u64 = 24 * 3600 * 1000;
/// Probes while sending, and how long without an answer is stale.
const PROBE_EVERY_MS: u64 = 1_000;
const PROBE_STALE_MS: u64 = 3_000;
/// Probes before the first chunk, for the idle baseline.
const BASELINE_PROBES: usize = 3;
/// Sent unpaced to measure the link, then paced at 80% of that.
const MEASURE_BYTES: u64 = 4 * 1024 * 1024;
/// Round trip this much over the baseline halves the rate.
const RTT_MARGIN_MS: f64 = 50.0;

/// A file to send: read at any offset, and still the file that was offered.
pub trait Source: Send {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize>;
    /// False if its size, modification time or identity changed.
    fn unchanged(&mut self) -> std::io::Result<bool>;
}

pub struct OutgoingFile {
    pub entry: ManifestEntry,
    pub source: Box<dyn Source>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    Accepted {
        transfer_id: [u8; 16],
    },
    Progress {
        transfer_id: [u8; 16],
        sent: u64,
        total_bytes: u64,
    },
    Saved {
        transfer_id: [u8; 16],
        index: u32,
        name: String,
        /// The receiver already had it and kept that copy.
        duplicate: bool,
    },
    Finished {
        transfer_id: [u8; 16],
    },
    Failed {
        transfer_id: [u8; 16],
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)] // Short-lived; boxing every frame buys nothing.
pub enum Out {
    Send(Frame),
    Update(Update),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Offering,
    Replaying,
    /// Measuring the idle round trip before the first chunk.
    Probing {
        since_ms: u64,
    },
    Sending,
    Finished,
    Failed,
}

struct Current {
    index: u32,
    offset: u64,
    hasher: Sha256,
}

pub struct Sender {
    transfer_id: [u8; 16],
    entries: Vec<ManifestEntry>,
    sources: Vec<Box<dyn Source>>,
    total_bytes: u64,
    phase: Phase,
    replay: BTreeMap<u32, ReplayState>,
    /// Files still to send, in order (a hash mismatch re-queues one).
    queue: VecDeque<(u32, u64)>,
    current: Option<Current>,
    credit: u64,
    /// Files whose hash failed once already.
    retried: Vec<u32>,
    committed: BTreeMap<u32, String>,
    sent: u64,
    last_progress_ms: u64,
    pub first_offer_ms: u64,
    pacer: Pacer,
}

impl Sender {
    pub fn new(transfer_id: [u8; 16], files: Vec<OutgoingFile>, now_ms: u64) -> Self {
        let (entries, sources): (Vec<_>, Vec<_>) = files
            .into_iter()
            .enumerate()
            .map(|(index, file)| {
                let mut entry = file.entry;
                entry.index = index as u32;
                (entry, file.source)
            })
            .unzip();
        Self {
            transfer_id,
            total_bytes: entries.iter().map(|entry| entry.size).sum(),
            entries,
            sources,
            phase: Phase::Offering,
            replay: BTreeMap::new(),
            queue: VecDeque::new(),
            current: None,
            credit: 0,
            retried: Vec::new(),
            committed: BTreeMap::new(),
            sent: 0,
            last_progress_ms: now_ms,
            first_offer_ms: now_ms,
            pacer: Pacer::default(),
        }
    }

    pub fn transfer_id(&self) -> [u8; 16] {
        self.transfer_id
    }

    pub fn entries(&self) -> &[ManifestEntry] {
        &self.entries
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.phase, Phase::Finished | Phase::Failed)
    }

    /// Whether a reconnect should offer it again.
    pub fn should_retry(&self, now_ms: u64) -> bool {
        !self.is_finished() && now_ms.saturating_sub(self.first_offer_ms) < RETRY_WINDOW_MS
    }

    /// The offer (also on every reconnect, with the same id).
    pub fn offer(&mut self, now_ms: u64) -> Vec<Frame> {
        self.phase = Phase::Offering;
        self.replay.clear();
        self.queue.clear();
        self.current = None;
        self.credit = 0;
        self.last_progress_ms = now_ms;
        self.pacer = Pacer::default();
        let mut frames = vec![Frame::Phone(PhoneEvent::FileOfferStart {
            transfer_id: self.transfer_id,
            file_count: self.entries.len() as u32,
            total_bytes: self.total_bytes,
            manifest_sha256: manifest::manifest_sha256(&self.entries),
        })];
        frames.extend(manifest::offer_pages(self.transfer_id, &self.entries));
        frames.push(Frame::Phone(PhoneEvent::FileOfferEnd {
            transfer_id: self.transfer_id,
        }));
        frames
    }

    fn fail(&mut self, reason: impl Into<String>) -> Vec<Out> {
        self.phase = Phase::Failed;
        vec![Out::Update(Update::Failed {
            transfer_id: self.transfer_id,
            reason: reason.into(),
        })]
    }

    /// Cancels it from this side.
    pub fn cancel(&mut self, reason: FileCancelReason) -> Vec<Out> {
        let mut out = vec![Out::Send(Frame::Phone(PhoneEvent::FileCancel {
            transfer_id: self.transfer_id,
            reason,
        }))];
        out.extend(self.fail(format!("{reason:?}")));
        out
    }

    pub fn handle(&mut self, event: PhoneEvent, now_ms: u64) -> Vec<Out> {
        match event {
            PhoneEvent::FileDecision { outcome, .. } => match outcome {
                FileDecisionOutcome::Accepted => {
                    self.phase = Phase::Replaying;
                    self.last_progress_ms = now_ms;
                    vec![Out::Update(Update::Accepted {
                        transfer_id: self.transfer_id,
                    })]
                }
                FileDecisionOutcome::Rejected(reason) => self.fail(rejection_text(reason)),
            },
            PhoneEvent::FileReplayPage { results, .. } => {
                for entry in results {
                    self.replay.insert(entry.index, entry.state);
                }
                Vec::new()
            }
            PhoneEvent::FileReplayEnd { .. } => self.begin(now_ms),
            PhoneEvent::FileCredit { bytes, .. } => {
                self.credit = self.credit.saturating_add(bytes);
                self.last_progress_ms = now_ms;
                self.pacer.credited(bytes, now_ms);
                Vec::new()
            }
            PhoneEvent::FileResult { index, outcome, .. } => self.result(index, outcome, now_ms),
            PhoneEvent::FileCancel { reason, .. } => {
                self.fail(format!("cancelled by the receiver ({reason:?})"))
            }
            PhoneEvent::FileProbeAck { nonce } => {
                self.pacer.answered(nonce, now_ms);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// The replay is complete: queue what's left and measure the baseline.
    fn begin(&mut self, now_ms: u64) -> Vec<Out> {
        self.queue.clear();
        for entry in &self.entries {
            match self.replay.get(&entry.index) {
                Some(ReplayState::Committed { display_name }) => {
                    self.committed.insert(entry.index, display_name.clone());
                    self.sent += entry.size;
                }
                Some(ReplayState::ResumeAt { offset }) if *offset <= entry.size => {
                    self.queue.push_back((entry.index, *offset));
                    self.sent += offset;
                }
                _ => self.queue.push_back((entry.index, 0)),
            }
        }
        // A resumed source must still be the file that was offered.
        for &(index, _) in &self.queue {
            match self.sources[index as usize].unchanged() {
                Ok(true) => {}
                Ok(false) => return self.cancel(FileCancelReason::SourceChanged),
                Err(_) => return self.cancel(FileCancelReason::SourceUnavailable),
            }
        }
        if self.queue.is_empty() {
            self.phase = Phase::Finished;
            return vec![Out::Update(Update::Finished {
                transfer_id: self.transfer_id,
            })];
        }
        self.phase = Phase::Probing { since_ms: now_ms };
        self.last_progress_ms = now_ms;
        (0..BASELINE_PROBES)
            .map(|_| Out::Send(self.pacer.probe(now_ms)))
            .collect()
    }

    fn result(&mut self, index: u32, outcome: FileOutcome, now_ms: u64) -> Vec<Out> {
        self.last_progress_ms = now_ms;
        let duplicate = matches!(outcome, FileOutcome::Duplicate { .. });
        match outcome {
            FileOutcome::Committed { display_name } | FileOutcome::Duplicate { display_name } => {
                self.committed.insert(index, display_name.clone());
                let mut out = vec![Out::Update(Update::Saved {
                    transfer_id: self.transfer_id,
                    index,
                    name: display_name,
                    duplicate,
                })];
                if self.committed.len() == self.entries.len() {
                    self.phase = Phase::Finished;
                    out.push(Out::Update(Update::Finished {
                        transfer_id: self.transfer_id,
                    }));
                }
                out
            }
            FileOutcome::HashMismatch if !self.retried.contains(&index) => {
                // Once more from the start.
                self.retried.push(index);
                self.sent = self.sent.saturating_sub(self.entries[index as usize].size);
                self.queue.push_back((index, 0));
                Vec::new()
            }
            FileOutcome::HashMismatch => self.cancel(FileCancelReason::SourceChanged),
            FileOutcome::WriteFailed => self.fail("the receiver couldn't save a file"),
            FileOutcome::Cancelled => self.fail("cancelled by the receiver"),
        }
    }

    /// Probes, the end of baseline measuring, and stalls.
    pub fn tick(&mut self, now_ms: u64) -> Vec<Out> {
        let mut out = Vec::new();
        match self.phase {
            Phase::Probing { since_ms } => {
                if self.pacer.samples.len() >= BASELINE_PROBES
                    || now_ms.saturating_sub(since_ms) >= PROBE_EVERY_MS
                {
                    self.pacer.set_baseline(now_ms);
                    self.phase = Phase::Sending;
                }
            }
            Phase::Sending => {
                if self.pacer.probe_due(now_ms) {
                    out.push(Out::Send(self.pacer.probe(now_ms)));
                }
                self.pacer.check_stale(now_ms);
            }
            _ => {}
        }
        let waiting = matches!(self.phase, Phase::Replaying | Phase::Sending)
            && (self.credit == 0 || (self.queue.is_empty() && self.current.is_none()));
        if waiting && now_ms.saturating_sub(self.last_progress_ms) >= STALL_MS {
            out.extend(self.cancel(FileCancelReason::Stalled));
        }
        out
    }

    /// When the pacer next allows a chunk, for the session's timer.
    pub fn next_chunk_at(&self, now_ms: u64) -> Option<u64> {
        if self.phase != Phase::Sending || self.credit == 0 {
            return None;
        }
        if self.current.is_none() && self.queue.is_empty() {
            return None;
        }
        Some(self.pacer.ready_at(now_ms, FILE_CHUNK_BYTES as u64))
    }

    /// The next data frame (a chunk, or `FileDone`), if credit and the pacer
    /// allow one now.
    pub fn next_chunk(&mut self, now_ms: u64) -> Option<Out> {
        if self.phase != Phase::Sending {
            return None;
        }
        if self.current.is_none() {
            let (index, offset) = self.queue.pop_front()?;
            let mut hasher = Sha256::new();
            if offset > 0
                && hash_prefix(&mut *self.sources[index as usize], offset, &mut hasher).is_err()
            {
                return self
                    .cancel(FileCancelReason::SourceUnavailable)
                    .into_iter()
                    .next();
            }
            self.current = Some(Current {
                index,
                offset,
                hasher,
            });
        }
        let current = self.current.as_mut().expect("set above");
        let size = self.entries[current.index as usize].size;
        if current.offset >= size {
            let done = self.current.take().expect("checked");
            return Some(Out::Send(Frame::Phone(PhoneEvent::FileDone {
                transfer_id: self.transfer_id,
                index: done.index,
                sha256: done.hasher.finalize().into(),
            })));
        }
        let want = (size - current.offset)
            .min(FILE_CHUNK_BYTES as u64)
            .min(self.credit) as usize;
        if want == 0 || !self.pacer.take(now_ms, want as u64) {
            return None;
        }
        let mut bytes = vec![0; want];
        let mut read = 0;
        while read < want {
            match self.sources[current.index as usize]
                .read_at(current.offset + read as u64, &mut bytes[read..])
            {
                Ok(0) => {
                    return self
                        .cancel(FileCancelReason::SourceChanged)
                        .into_iter()
                        .next();
                }
                Ok(n) => read += n,
                Err(_) => {
                    return self
                        .cancel(FileCancelReason::SourceUnavailable)
                        .into_iter()
                        .next();
                }
            }
        }
        let current = self.current.as_mut().expect("still set");
        current.hasher.update(&bytes);
        let frame = Frame::Phone(PhoneEvent::FileChunk {
            transfer_id: self.transfer_id,
            index: current.index,
            offset: current.offset,
            bytes,
        });
        current.offset += want as u64;
        self.credit -= want as u64;
        self.sent += want as u64;
        Some(Out::Send(frame))
    }

    pub fn progress(&self) -> Update {
        Update::Progress {
            transfer_id: self.transfer_id,
            sent: self.sent,
            total_bytes: self.total_bytes,
        }
    }

    pub fn committed(&self) -> &BTreeMap<u32, String> {
        &self.committed
    }
}

fn hash_prefix(source: &mut dyn Source, len: u64, hasher: &mut Sha256) -> std::io::Result<()> {
    let mut buf = vec![0; 256 * 1024];
    let mut offset = 0;
    while offset < len {
        let want = ((len - offset) as usize).min(buf.len());
        let read = source.read_at(offset, &mut buf[..want])?;
        if read == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        hasher.update(&buf[..read]);
        offset += read as u64;
    }
    Ok(())
}

pub fn rejection_text(reason: FileRejection) -> &'static str {
    match reason {
        FileRejection::NotPermitted => "file transfer isn't allowed for this device",
        FileRejection::Declined => "declined",
        FileRejection::TimedOut => "nobody answered in time",
        FileRejection::TooLarge => "too large for the receiver",
        FileRejection::NoSpace => "not enough space on the receiver",
        FileRejection::Busy => "the receiver is busy; try again shortly",
        FileRejection::BadManifest => "the receiver rejected the file list",
        FileRejection::CannotAsk => "the receiver can't ask for permission; open HyprMobile",
    }
}

/// Paces chunks so a transfer doesn't fill queues ahead of control traffic
/// (plan, "Pacing"): unpaced for the first 4 MiB to measure, then 80% of
/// that; halved when round trips rise 50 ms over the idle baseline,
/// otherwise up 10% a second; halved and held when probes go unanswered.
#[derive(Debug, Default)]
struct Pacer {
    next_nonce: u64,
    outstanding: BTreeMap<u64, u64>,
    samples: Vec<f64>,
    baseline_ms: Option<f64>,
    /// Bytes per second, once measured.
    rate: Option<f64>,
    allowance: f64,
    last_fill_ms: u64,
    measure_started_ms: Option<u64>,
    measured: u64,
    last_change_ms: u64,
    last_probe_ms: u64,
    last_answer_ms: u64,
    stale: bool,
}

impl Pacer {
    fn probe(&mut self, now_ms: u64) -> Frame {
        self.next_nonce += 1;
        self.outstanding.insert(self.next_nonce, now_ms);
        self.last_probe_ms = now_ms;
        Frame::Phone(PhoneEvent::FileProbe {
            nonce: self.next_nonce,
        })
    }

    fn probe_due(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.last_probe_ms) >= PROBE_EVERY_MS
    }

    fn set_baseline(&mut self, now_ms: u64) {
        let mut samples = self.samples.clone();
        samples.sort_by(f64::total_cmp);
        self.baseline_ms = samples.get(samples.len() / 2).copied();
        self.last_answer_ms = now_ms;
        self.last_fill_ms = now_ms;
    }

    fn answered(&mut self, nonce: u64, now_ms: u64) {
        let Some(sent) = self.outstanding.remove(&nonce) else {
            return;
        };
        let rtt = now_ms.saturating_sub(sent) as f64;
        self.samples.push(rtt);
        self.last_answer_ms = now_ms;
        self.stale = false;
        let (Some(rate), Some(baseline)) = (self.rate, self.baseline_ms) else {
            return;
        };
        if now_ms.saturating_sub(self.last_change_ms) < 1_000 {
            return;
        }
        self.last_change_ms = now_ms;
        self.rate = Some(if rtt > baseline + RTT_MARGIN_MS {
            rate / 2.0
        } else {
            rate * 1.1
        });
    }

    fn check_stale(&mut self, now_ms: u64) {
        if !self.stale
            && !self.outstanding.is_empty()
            && now_ms.saturating_sub(self.last_answer_ms) >= PROBE_STALE_MS
        {
            self.stale = true;
            self.rate = self.rate.map(|rate| rate / 2.0);
            self.last_change_ms = now_ms;
        }
    }

    /// The receiver wrote `bytes`; measures the link over the first 4 MiB.
    fn credited(&mut self, bytes: u64, now_ms: u64) {
        let Some(started) = self.measure_started_ms else {
            return;
        };
        if self.rate.is_some() {
            return;
        }
        self.measured += bytes;
        if self.measured >= MEASURE_BYTES {
            let seconds = (now_ms.saturating_sub(started) as f64 / 1000.0).max(0.001);
            self.rate = Some(0.8 * self.measured as f64 / seconds);
            self.last_change_ms = now_ms;
        }
    }

    fn fill(&mut self, now_ms: u64) {
        if let Some(rate) = self.rate {
            let elapsed = now_ms.saturating_sub(self.last_fill_ms) as f64 / 1000.0;
            self.allowance = (self.allowance + rate * elapsed).min(2.0 * FILE_CHUNK_BYTES as f64);
        }
        self.last_fill_ms = now_ms;
    }

    /// Takes `bytes` of allowance if there is enough.
    fn take(&mut self, now_ms: u64, bytes: u64) -> bool {
        self.measure_started_ms.get_or_insert(now_ms);
        if self.rate.is_none() {
            return true;
        }
        self.fill(now_ms);
        if self.allowance >= bytes as f64 {
            self.allowance -= bytes as f64;
            true
        } else {
            false
        }
    }

    fn ready_at(&self, now_ms: u64, bytes: u64) -> u64 {
        match self.rate {
            None => now_ms,
            Some(rate) if rate > 0.0 => {
                let missing = (bytes as f64 - self.allowance).max(0.0);
                now_ms + (missing / rate * 1000.0).ceil() as u64
            }
            Some(_) => now_ms + 1_000,
        }
    }
}

#[cfg(test)]
mod pacer_tests {
    use super::*;

    #[test]
    fn the_rate_follows_round_trips_and_stale_probes() {
        let mut pacer = Pacer::default();
        // Baseline 10 ms.
        for _ in 0..3 {
            let Frame::Phone(PhoneEvent::FileProbe { nonce }) = pacer.probe(0) else {
                unreachable!()
            };
            pacer.answered(nonce, 10);
        }
        pacer.set_baseline(10);
        assert_eq!(pacer.baseline_ms, Some(10.0));
        // 4 MiB written in 1 s: 80% of 4 MiB/s.
        assert!(pacer.take(10, 1));
        pacer.credited(MEASURE_BYTES, 1_010);
        let start = pacer.rate.unwrap();
        assert!((start - 0.8 * MEASURE_BYTES as f64).abs() < MEASURE_BYTES as f64 * 0.01);

        let Frame::Phone(PhoneEvent::FileProbe { nonce }) = pacer.probe(2_000) else {
            unreachable!()
        };
        pacer.answered(nonce, 2_100); // 100 ms: 90 over baseline.
        assert!((pacer.rate.unwrap() - start / 2.0).abs() < 1.0);

        let Frame::Phone(PhoneEvent::FileProbe { nonce }) = pacer.probe(3_200) else {
            unreachable!()
        };
        pacer.answered(nonce, 3_210);
        assert!((pacer.rate.unwrap() - start / 2.0 * 1.1).abs() < 1.0);

        let before = pacer.rate.unwrap();
        pacer.probe(4_000);
        pacer.check_stale(6_300);
        assert!((pacer.rate.unwrap() - before / 2.0).abs() < 1.0);
        assert!(pacer.stale);
    }
}
