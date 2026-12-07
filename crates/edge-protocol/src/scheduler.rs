//! Which frame a session writes next, when several kinds of traffic share one
//! connection (file transfer plan, "Transport and fairness").
//!
//! - **Control** frames (pings, acknowledgements, commands, credit) go first,
//!   in a lane bounded at [`CONTROL_LIMIT`]. A lane that stays full means the
//!   peer isn't reading.
//! - **Latest-value** frames keep one slot per key; a newer value replaces the
//!   queued one. They go with control.
//! - **Bulk** streams (video, clipboard images, artwork, files) each offer one
//!   chunk at a time. After [`CONTROL_BEFORE_BULK`] control frames in a row
//!   while bulk waits, the next write is bulk, so a control frame waits behind
//!   at most one chunk. Bulk classes take turns in the cycle
//!   `V C V A V C V F`, skipping classes with nothing ready.
//! - The clipboard's starvation rule ([`ImageTransferSchedule`]) can make a
//!   clipboard chunk due: it then goes next, ahead of everything, and counts
//!   as clipboard's next turn in the cycle.

use std::collections::VecDeque;

use crate::{ClipboardEvent, Frame};

pub const CONTROL_LIMIT: usize = 256;
/// Control frames sent in a row while bulk waits, before bulk gets a turn.
pub const CONTROL_BEFORE_BULK: u32 = 12;
pub const MAX_HIGH_PRIORITY_FRAMES_BEFORE_IMAGE_CHUNK: u8 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BulkClass {
    Video,
    Clipboard,
    Artwork,
    Files,
}

impl BulkClass {
    fn slot(self) -> usize {
        match self {
            Self::Video => 0,
            Self::Clipboard => 1,
            Self::Artwork => 2,
            Self::Files => 3,
        }
    }
}

use BulkClass::{Artwork as A, Clipboard as C, Files as F, Video as V};
const CYCLE: [BulkClass; 8] = [V, C, V, A, V, C, V, F];

/// Identifies a latest-value slot, e.g. `("media-state", player_id)`.
pub type LatestKey = (&'static str, u64);

/// What a queued frame belongs to, so a revocation can drop it.
pub type Tag = Option<&'static str>;

#[derive(Debug, Clone, PartialEq)]
pub struct Queued {
    pub frame: Frame,
    pub tag: Tag,
    /// The bulk class it came from, if any.
    pub class: Option<BulkClass>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlFull;

#[derive(Debug, Default)]
pub struct FrameScheduler {
    control: VecDeque<Queued>,
    latest: VecDeque<(LatestKey, Queued)>,
    bulk: [Option<Queued>; 4],
    /// Control frames written in a row while bulk was waiting.
    streak: u32,
    cycle: usize,
}

impl FrameScheduler {
    pub fn push_control(&mut self, frame: Frame, tag: Tag) -> Result<(), ControlFull> {
        if self.control.len() + self.latest.len() >= CONTROL_LIMIT {
            return Err(ControlFull);
        }
        self.control.push_back(Queued {
            frame,
            tag,
            class: None,
        });
        Ok(())
    }

    /// Queues a value that supersedes any queued one with the same key.
    pub fn push_latest(&mut self, key: LatestKey, frame: Frame, tag: Tag) {
        let queued = Queued {
            frame,
            tag,
            class: None,
        };
        match self.latest.iter_mut().find(|(held, _)| *held == key) {
            Some(slot) => slot.1 = queued,
            None => self.latest.push_back((key, queued)),
        }
    }

    pub fn bulk_free(&self, class: BulkClass) -> bool {
        self.bulk[class.slot()].is_none()
    }

    /// Offers a bulk chunk. False if that class already has one waiting.
    pub fn push_bulk(&mut self, class: BulkClass, frame: Frame, tag: Tag) -> bool {
        let slot = &mut self.bulk[class.slot()];
        if slot.is_some() {
            return false;
        }
        *slot = Some(Queued {
            frame,
            tag,
            class: Some(class),
        });
        true
    }

    /// Drops everything queued under `tag`.
    pub fn purge(&mut self, tag: &'static str) {
        self.control.retain(|queued| queued.tag != Some(tag));
        self.latest.retain(|(_, queued)| queued.tag != Some(tag));
        for slot in &mut self.bulk {
            if slot.as_ref().is_some_and(|queued| queued.tag == Some(tag)) {
                *slot = None;
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.control.is_empty() && self.latest.is_empty() && self.bulk.iter().all(Option::is_none)
    }

    pub fn control_len(&self) -> usize {
        self.control.len() + self.latest.len()
    }

    /// The next frame to write. `clipboard_due` is
    /// [`ImageTransferSchedule::image_chunk_is_due`].
    pub fn next(&mut self, clipboard_due: bool) -> Option<Queued> {
        // A transfer's start (and any cancel before it) goes as control, its
        // chunks as bulk. A chunk that overtook its start would be rejected
        // and the whole transfer with it, so clipboard chunks wait while a
        // clipboard control frame is queued.
        let clipboard_held = self
            .control
            .iter()
            .any(|queued| matches!(queued.frame, Frame::Clipboard(_)));
        let ready = |class: BulkClass| !(class == C && clipboard_held);
        if clipboard_due
            && !clipboard_held
            && let Some(chunk) = self.bulk[C.slot()].take()
        {
            // Counts as clipboard's next turn: skip past its next slot.
            let next_c = (0..CYCLE.len())
                .map(|step| (self.cycle + step) % CYCLE.len())
                .find(|&index| CYCLE[index] == C)
                .expect("the cycle has clipboard slots");
            self.cycle = (next_c + 1) % CYCLE.len();
            self.streak = 0;
            return Some(chunk);
        }
        let bulk_waiting = [V, C, A, F]
            .into_iter()
            .any(|class| ready(class) && self.bulk[class.slot()].is_some());
        let control_waiting = !self.control.is_empty() || !self.latest.is_empty();
        if control_waiting && !(bulk_waiting && self.streak >= CONTROL_BEFORE_BULK) {
            self.streak = if bulk_waiting { self.streak + 1 } else { 0 };
            return self
                .control
                .pop_front()
                .or_else(|| self.latest.pop_front().map(|(_, queued)| queued));
        }
        for step in 0..CYCLE.len() {
            let index = (self.cycle + step) % CYCLE.len();
            if !ready(CYCLE[index]) {
                continue;
            }
            if let Some(chunk) = self.bulk[CYCLE[index].slot()].take() {
                self.cycle = (index + 1) % CYCLE.len();
                self.streak = 0;
                return Some(chunk);
            }
        }
        None
    }
}

/// Clipboard image chunks must not starve behind other traffic: after
/// [`MAX_HIGH_PRIORITY_FRAMES_BEFORE_IMAGE_CHUNK`] other frames, sent or
/// received, the next chunk is due.
#[derive(Debug, Default)]
pub struct ImageTransferSchedule {
    high_priority_frames_since_chunk: u8,
}

impl ImageTransferSchedule {
    pub fn record_high_priority_frame(&mut self) {
        self.high_priority_frames_since_chunk =
            self.high_priority_frames_since_chunk.saturating_add(1);
    }

    pub fn record_image_chunk(&mut self) {
        self.high_priority_frames_since_chunk = 0;
    }

    pub fn image_chunk_is_due(&self) -> bool {
        self.high_priority_frames_since_chunk >= MAX_HIGH_PRIORITY_FRAMES_BEFORE_IMAGE_CHUNK
    }

    /// Records a frame this peer sent. Chunks reset the budget; everything else
    /// spends it.
    pub fn record_sent_frame(&mut self, frame: &Frame) {
        if matches!(
            frame,
            Frame::Clipboard(ClipboardEvent::ImageChunk { .. } | ClipboardEvent::TextChunk { .. })
        ) {
            self.record_image_chunk();
        } else {
            self.record_high_priority_frame();
        }
    }

    /// Records a frame this peer received.
    ///
    /// A receiver under remote control sends almost nothing of its own, so a
    /// budget spent only by outbound frames advances at the heartbeat rate and
    /// leaves an outgoing image transfer starved behind inbound input. Inbound
    /// work has to count too. Clipboard frames are excluded: they belong to the
    /// transfer itself and must not spend its own starvation budget.
    pub fn record_received_frame(&mut self, frame: &Frame) {
        if !matches!(frame, Frame::Clipboard(_)) {
            self.record_high_priority_frame();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Heartbeat;

    fn control(n: u64) -> Frame {
        Frame::Heartbeat(Heartbeat { sequence: n })
    }

    fn chunk(class: BulkClass) -> Frame {
        match class {
            C => Frame::Clipboard(ClipboardEvent::ImageChunk {
                transfer_id: 1,
                offset: 0,
                bytes: vec![1],
            }),
            _ => Frame::Heartbeat(Heartbeat {
                sequence: 1_000_000 + class.slot() as u64,
            }),
        }
    }

    /// Runs `writes` writes with every bulk class always ready and control
    /// never empty, optionally with `inbound` received frames per write.
    /// Returns the classes written, in order (None for control).
    fn saturated(writes: usize, inbound: u32) -> Vec<Option<BulkClass>> {
        saturated_with_due(writes, inbound)
            .into_iter()
            .map(|(class, _)| class)
            .collect()
    }

    /// As [`saturated`], with whether the clipboard was due at each write.
    fn saturated_with_due(writes: usize, inbound: u32) -> Vec<(Option<BulkClass>, bool)> {
        let mut scheduler = FrameScheduler::default();
        let mut clipboard = ImageTransferSchedule::default();
        let mut written = Vec::new();
        for n in 0..writes {
            while scheduler.control_len() < 4 {
                scheduler.push_control(control(n as u64), None).unwrap();
            }
            for class in [V, C, A, F] {
                scheduler.push_bulk(class, chunk(class), None);
            }
            let due = clipboard.image_chunk_is_due();
            let next = scheduler.next(due).unwrap();
            clipboard.record_sent_frame(&next.frame);
            for _ in 0..inbound {
                clipboard.record_received_frame(&control(0));
            }
            written.push((next.class, due));
        }
        written
    }

    fn gaps(written: &[Option<BulkClass>], class: Option<BulkClass>) -> Vec<usize> {
        let positions: Vec<usize> = written
            .iter()
            .enumerate()
            .filter(|(_, written)| **written == class)
            .map(|(index, _)| index)
            .collect();
        positions
            .windows(2)
            .map(|pair| pair[1] - pair[0] - 1)
            .collect()
    }

    #[test]
    fn under_full_load_every_class_meets_its_bound() {
        let written = saturated(10_000, 0);
        let bulk: Vec<BulkClass> = written.iter().flatten().copied().collect();
        // Video half, clipboard a quarter, artwork and files an eighth.
        let share = |class| bulk.iter().filter(|c| **c == class).count() as f64 / bulk.len() as f64;
        assert!((share(V) - 0.5).abs() < 0.01);
        assert!((share(C) - 0.25).abs() < 0.01);
        assert!((share(A) - 0.125).abs() < 0.01);
        assert!((share(F) - 0.125).abs() < 0.01);
        // A control frame waits behind at most one bulk chunk.
        assert!(gaps(&written, None).iter().all(|gap| *gap <= 1));
        // At most 12 control frames before bulk gets a turn.
        let mut run = 0;
        for class in &written {
            run = if class.is_none() { run + 1 } else { 0 };
            assert!(run <= CONTROL_BEFORE_BULK);
        }
        // No clipboard chunk waits behind more than 64 other frames (51 by
        // the cycle's arithmetic).
        assert!(
            gaps(&written, Some(C)).iter().all(|gap| *gap <= 51),
            "{:?}",
            gaps(&written, Some(C)).iter().max()
        );
    }

    #[test]
    fn inbound_traffic_makes_clipboard_due_without_a_second_turn() {
        // Enough inbound frames per write to reach 64 between two C slots.
        let detailed = saturated_with_due(10_000, 6);
        let written: Vec<Option<BulkClass>> = detailed.iter().map(|(class, _)| *class).collect();
        assert!(gaps(&written, Some(C)).iter().all(|gap| *gap <= 64));
        assert!(
            detailed
                .iter()
                .any(|(class, due)| *class == Some(C) && *due),
            "the override ran"
        );
        // A due chunk takes clipboard's next cycle slot: the next bulk turn
        // after it is never a cycle turn for clipboard.
        let bulk: Vec<(BulkClass, bool)> = detailed
            .iter()
            .filter_map(|(class, due)| class.map(|class| (class, *due)))
            .collect();
        for pair in bulk.windows(2) {
            if pair[0] == (C, true) {
                assert!(
                    pair[1].0 != C || pair[1].1,
                    "a second turn straight after a due chunk"
                );
            }
        }
    }

    fn image_start() -> Frame {
        Frame::Clipboard(ClipboardEvent::ImageStart {
            transfer_id: 1,
            sequence: 1,
            width: 1,
            height: 1,
            total_bytes: 1,
            content_sha256: [0; 32],
        })
    }

    #[test]
    fn a_due_chunk_never_overtakes_its_transfer_start() {
        // After an idle spell the starvation budget is long spent, so the
        // first chunk of a new image is due the moment it's offered.
        let mut clipboard = ImageTransferSchedule::default();
        for _ in 0..MAX_HIGH_PRIORITY_FRAMES_BEFORE_IMAGE_CHUNK {
            clipboard.record_high_priority_frame();
        }
        assert!(clipboard.image_chunk_is_due());
        let mut scheduler = FrameScheduler::default();
        scheduler.push_control(control(1), None).unwrap();
        scheduler.push_control(image_start(), None).unwrap();
        scheduler.push_bulk(C, chunk(C), None);
        let order: Vec<Frame> =
            std::iter::from_fn(|| scheduler.next(clipboard.image_chunk_is_due()))
                .map(|queued| queued.frame)
                .collect();
        assert_eq!(order, [control(1), image_start(), chunk(C)]);
    }

    #[test]
    fn a_bulk_turn_never_sends_a_chunk_before_its_transfer_start() {
        // Enough control ahead of the start that bulk would get a turn first.
        let mut scheduler = FrameScheduler::default();
        for n in 0..u64::from(CONTROL_BEFORE_BULK) + 4 {
            scheduler.push_control(control(n), None).unwrap();
        }
        scheduler.push_control(image_start(), None).unwrap();
        scheduler.push_bulk(C, chunk(C), None);
        scheduler.push_bulk(F, chunk(F), None);
        let order: Vec<Frame> = std::iter::from_fn(|| scheduler.next(false))
            .map(|queued| queued.frame)
            .collect();
        let start = order
            .iter()
            .position(|frame| *frame == image_start())
            .unwrap();
        let first_chunk = order.iter().position(|frame| *frame == chunk(C)).unwrap();
        assert!(start < first_chunk, "{order:?}");
        // Other bulk classes still get their turn while clipboard waits.
        let files = order.iter().position(|frame| *frame == chunk(F)).unwrap();
        assert!(files < start, "{order:?}");
    }

    #[test]
    fn idle_classes_give_their_turns_away() {
        let mut scheduler = FrameScheduler::default();
        for _ in 0..10 {
            scheduler.push_bulk(F, chunk(F), None);
            assert_eq!(scheduler.next(false).unwrap().class, Some(F));
        }
    }

    #[test]
    fn the_control_lane_is_bounded_and_latest_values_replace() {
        let mut scheduler = FrameScheduler::default();
        for n in 0..CONTROL_LIMIT {
            scheduler.push_control(control(n as u64), None).unwrap();
        }
        assert_eq!(scheduler.push_control(control(0), None), Err(ControlFull));

        let mut scheduler = FrameScheduler::default();
        scheduler.push_latest(("state", 1), control(1), None);
        scheduler.push_latest(("state", 1), control(2), None);
        scheduler.push_latest(("state", 2), control(3), None);
        assert_eq!(scheduler.next(false).unwrap().frame, control(2));
        assert_eq!(scheduler.next(false).unwrap().frame, control(3));
        assert!(scheduler.next(false).is_none());
    }

    #[test]
    fn purging_a_tag_drops_only_its_frames() {
        let mut scheduler = FrameScheduler::default();
        scheduler.push_control(control(1), Some("files")).unwrap();
        scheduler.push_control(control(2), None).unwrap();
        scheduler.push_bulk(F, chunk(F), Some("files"));
        scheduler.push_bulk(A, chunk(A), Some("media"));
        scheduler.purge("files");
        let rest: Vec<Frame> = std::iter::from_fn(|| scheduler.next(false))
            .map(|queued| queued.frame)
            .collect();
        assert_eq!(rest, [control(2), chunk(A)]);
    }
}
