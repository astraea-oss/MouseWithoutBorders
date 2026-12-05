//! A session's outgoing frames: the session queues them with an [`Outbox`]
//! and never waits; one writer task owns the encrypted writer and writes them
//! in [`FrameScheduler`] order, each within [`WRITE_TIMEOUT`].
//!
//! The session learns that the connection failed (a write error, a stuck
//! write, or a control lane that stayed full) from [`Outbox::closed`].

use std::{
    future::Future,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use tokio::sync::{Notify, watch};

use crate::{
    Frame,
    scheduler::{BulkClass, FrameScheduler, ImageTransferSchedule, LatestKey, Tag},
};

/// A single frame write that takes longer than this means the peer stopped
/// reading; the session closes rather than stalling silently.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Something that can write one encrypted frame.
pub trait FrameWrite: Send + 'static {
    fn write_frame(&mut self, frame: &Frame) -> impl Future<Output = Result<(), String>> + Send;
}

struct State {
    scheduler: FrameScheduler,
    clipboard: ImageTransferSchedule,
    /// The tag of the frame being written right now.
    writing: Option<Tag>,
    closed: Option<String>,
}

struct Shared {
    state: Mutex<State>,
    /// Wakes the writer: something was queued, or the outbox is closing.
    work: Notify,
    /// Wakes the session: a bulk slot or the writer became free.
    progress: watch::Sender<u64>,
    closed: watch::Sender<Option<String>>,
}

/// The session's handle. Cloning shares the same queue.
#[derive(Clone)]
pub struct Outbox {
    shared: Arc<Shared>,
}

/// Owns the writer task; dropping it stops the task.
pub struct OutboxTask(tokio::task::JoinHandle<()>);

impl Drop for OutboxTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Outbox {
    /// Starts the writer task for `writer`.
    pub fn start<W: FrameWrite>(writer: W) -> (Self, OutboxTask) {
        let (progress, _) = watch::channel(0);
        let (closed, _) = watch::channel(None);
        let outbox = Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    scheduler: FrameScheduler::default(),
                    clipboard: ImageTransferSchedule::default(),
                    writing: None,
                    closed: None,
                }),
                work: Notify::new(),
                progress,
                closed,
            }),
        };
        let task = tokio::spawn(write_loop(Arc::clone(&outbox.shared), writer));
        (outbox, OutboxTask(task))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Queues a control frame. Fails if the connection is gone or the control
    /// lane is full (the peer isn't reading), which ends the session.
    pub fn control(&self, frame: Frame) -> Result<(), String> {
        self.control_tagged(frame, None)
    }

    pub fn control_tagged(&self, frame: Frame, tag: Tag) -> Result<(), String> {
        let mut state = self.state();
        if let Some(error) = &state.closed {
            return Err(error.clone());
        }
        if state.scheduler.push_control(frame, tag).is_err() {
            let error = "the peer stopped reading (control queue full)".to_string();
            state.closed = Some(error.clone());
            drop(state);
            self.shared.closed.send_replace(Some(error.clone()));
            self.shared.work.notify_one();
            return Err(error);
        }
        drop(state);
        self.shared.work.notify_one();
        Ok(())
    }

    /// Queues a value that replaces any queued one with the same key.
    pub fn latest(&self, key: LatestKey, frame: Frame, tag: Tag) -> Result<(), String> {
        let mut state = self.state();
        if let Some(error) = &state.closed {
            return Err(error.clone());
        }
        state.scheduler.push_latest(key, frame, tag);
        drop(state);
        self.shared.work.notify_one();
        Ok(())
    }

    /// Whether a bulk chunk of this class can be offered now.
    pub fn bulk_free(&self, class: BulkClass) -> bool {
        self.state().scheduler.bulk_free(class)
    }

    /// Offers a bulk chunk; false if that class's slot is taken (check
    /// [`Self::bulk_free`] first).
    pub fn bulk(&self, class: BulkClass, frame: Frame, tag: Tag) -> Result<bool, String> {
        let mut state = self.state();
        if let Some(error) = &state.closed {
            return Err(error.clone());
        }
        let queued = state.scheduler.push_bulk(class, frame, tag);
        drop(state);
        self.shared.work.notify_one();
        Ok(queued)
    }

    /// Counts a received frame toward the clipboard's starvation budget.
    pub fn record_received(&self, frame: &Frame) {
        self.state().clipboard.record_received_frame(frame);
    }

    /// Changes whenever a frame was written, so a session waiting for a bulk
    /// slot can try again.
    pub fn progress(&self) -> watch::Receiver<u64> {
        self.shared.progress.subscribe()
    }

    /// Resolves with the reason once the connection can't be written to.
    pub async fn closed(&self) -> String {
        let mut closed = self.shared.closed.subscribe();
        loop {
            if let Some(error) = closed.borrow_and_update().clone() {
                return error;
            }
            if closed.changed().await.is_err() {
                return "the writer stopped".into();
            }
        }
    }

    /// Drops every queued frame tagged `tag`, and waits until no frame with
    /// that tag is being written: once this returns, nothing of it is sent.
    pub async fn purge(&self, tag: &'static str) {
        let mut progress = self.progress();
        loop {
            {
                let mut state = self.state();
                state.scheduler.purge(tag);
                if state.writing != Some(Some(tag)) || state.closed.is_some() {
                    return;
                }
            }
            if progress.changed().await.is_err() {
                return;
            }
        }
    }

    /// Waits until everything queued so far has been written (tests, and
    /// flushing before a deliberate close).
    pub async fn flush(&self) {
        let mut progress = self.progress();
        loop {
            {
                let state = self.state();
                if (state.scheduler.is_empty() && state.writing.is_none()) || state.closed.is_some()
                {
                    return;
                }
            }
            if progress.changed().await.is_err() {
                return;
            }
        }
    }
}

async fn write_loop<W: FrameWrite>(shared: Arc<Shared>, mut writer: W) {
    loop {
        let next = {
            let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.closed.is_some() {
                return;
            }
            let due = state.clipboard.image_chunk_is_due();
            let next = state.scheduler.next(due);
            state.writing = next.as_ref().map(|queued| queued.tag);
            next
        };
        let Some(queued) = next else {
            shared.work.notified().await;
            continue;
        };
        let result = tokio::time::timeout(WRITE_TIMEOUT, writer.write_frame(&queued.frame)).await;
        let failure = match result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some(format!(
                "a write took over {}s; the peer stopped reading",
                WRITE_TIMEOUT.as_secs()
            )),
        };
        {
            let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            state.writing = None;
            state.clipboard.record_sent_frame(&queued.frame);
            if let Some(error) = &failure {
                state.closed = Some(error.clone());
            }
        }
        shared.progress.send_modify(|count| *count += 1);
        if let Some(error) = failure {
            shared.closed.send_replace(Some(error));
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Heartbeat;

    struct Recorder(tokio::sync::mpsc::UnboundedSender<Frame>, Option<Duration>);

    impl FrameWrite for Recorder {
        async fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
            if let Some(delay) = self.1 {
                tokio::time::sleep(delay).await;
            }
            self.0.send(frame.clone()).map_err(|_| "closed".to_string())
        }
    }

    fn ping(n: u64) -> Frame {
        Frame::Heartbeat(Heartbeat { sequence: n })
    }

    #[tokio::test]
    async fn frames_are_written_in_order_without_the_session_waiting() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (outbox, _task) = Outbox::start(Recorder(tx, None));
        for n in 0..5 {
            outbox.control(ping(n)).unwrap();
        }
        outbox.flush().await;
        for n in 0..5 {
            assert_eq!(rx.recv().await.unwrap(), ping(n));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_write_closes_the_outbox() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (outbox, _task) = Outbox::start(Recorder(tx, Some(Duration::from_secs(60))));
        outbox.control(ping(1)).unwrap();
        let reason = outbox.closed().await;
        assert!(reason.contains("10s"), "{reason}");
        assert!(outbox.control(ping(2)).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_control_lane_closes_the_outbox() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        // Each write takes a while, so the lane fills.
        let (outbox, _task) = Outbox::start(Recorder(tx, Some(Duration::from_secs(5))));
        let mut failed = false;
        for n in 0..300 {
            if outbox.control(ping(n)).is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed);
        assert!(outbox.closed().await.contains("control queue full"));
    }

    #[tokio::test(start_paused = true)]
    async fn purge_waits_for_an_in_flight_frame_of_that_tag() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (outbox, _task) = Outbox::start(Recorder(tx, Some(Duration::from_secs(1))));
        outbox
            .bulk(BulkClass::Files, ping(1), Some("files"))
            .unwrap();
        outbox.control_tagged(ping(2), Some("files")).unwrap();
        outbox.control(ping(3)).unwrap();
        // Let the writer pick something up.
        tokio::time::sleep(Duration::from_millis(10)).await;
        outbox.purge("files").await;
        let written_before: Vec<Frame> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        outbox.flush().await;
        let written_after: Vec<Frame> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        // Whatever was in flight finished before purge returned; nothing
        // tagged was written afterwards.
        assert!(!written_after.contains(&ping(1)) && !written_after.contains(&ping(2)));
        assert!(written_before.len() + written_after.len() >= 1);
        assert!(written_after.contains(&ping(3)) || written_before.contains(&ping(3)));
    }
}
