//! One phone session's file transfers: a receiver for what the phone sends,
//! and one outgoing send at a time. Owned by the session; stopping it (on
//! revocation or disconnect) ends both, and an unfinished send goes back to
//! the hub to be retried on the next connection.

use std::time::{Duration, Instant};

use anyhow::Result;
use edge_files::{
    receiver::{self, Config, Receiver},
    sender::{self, Sender},
    storage::RealStorage,
};
use edge_protocol::{
    FileCancelReason, FileDecisionOutcome, FileRejection, Frame, PhoneEvent, scheduler::BulkClass,
};
use tokio::time;

use crate::{
    files_hub::{FilesHub, TransferView, notify, unix_ms},
    phone::TaggedOutbox,
};

/// What a command from the CLI or tray asks of a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilesAction {
    Accept,
    Decline,
    Cancel,
    /// A send was queued for this phone.
    Wake,
}

/// Frames for the session to queue: control frames, and the sender's data
/// (chunks and `FileDone`, which must stay in order) for the files bulk lane.
#[derive(Debug, Default)]
pub(crate) struct Outgoing {
    pub control: Vec<Frame>,
}

pub(crate) struct PhoneFiles {
    hub: FilesHub,
    phone: String,
    phone_name: String,
    receiver: Receiver<RealStorage>,
    sender: Option<Sender>,
    /// For "Received 3 files from Pixel".
    saved: u32,
    /// Of those, already here (identical) and not saved again.
    duplicates: u32,
    /// The hub's mode the receiver was last configured with.
    mode: edge_protocol::FilesMode,
}

/// Runs disk work without stalling other tasks on this runtime thread.
fn blocking<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor()) {
        Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
        _ => work(),
    }
}

impl PhoneFiles {
    /// Starts for a phone that negotiated files and holds the grant. The
    /// first frames announce where files go and offer any queued send.
    /// `duplicates`: the phone understands "already there" results; files
    /// already in the download folder are kept either way, never copied
    /// again.
    pub fn start(
        hub: FilesHub,
        phone: &str,
        phone_name: &str,
        duplicates: bool,
    ) -> anyhow::Result<(Self, Outgoing)> {
        let settings = hub.settings().clone();
        let storage = RealStorage::new(&settings.download_dir, &settings.records_dir);
        let config = Config {
            limits: settings.limits,
            mode: settings.mode,
        };
        let mut receiver = blocking(|| Receiver::new(storage, phone, config, unix_ms()))?;
        receiver.set_dedupe(true, duplicates);
        let mut files = Self {
            hub,
            phone: phone.into(),
            phone_name: phone_name.into(),
            receiver,
            sender: None,
            saved: 0,
            duplicates: 0,
            mode: settings.mode,
        };
        let mut out = Outgoing::default();
        out.control.push(Frame::Phone(PhoneEvent::FilesInfo {
            destination_label: settings.label,
            max_file_bytes: settings.limits.max_file_bytes,
            max_batch_files: settings.limits.max_batch_files,
            mode: settings.mode,
        }));
        out.control.extend(files.next_send());
        Ok((files, out))
    }

    /// Offers the next queued send if none is running.
    fn next_send(&mut self) -> Vec<Frame> {
        if self.sender.is_some() {
            return Vec::new();
        }
        let Some(mut sender) = self.hub.take_send(&self.phone) else {
            return Vec::new();
        };
        let frames = sender.offer(unix_ms());
        self.hub.modify(sender.transfer_id(), |view| {
            view.state = "offered to the phone".into()
        });
        self.sender = Some(sender);
        frames
    }

    /// Follows a change to auto-accept made while running.
    fn sync_mode(&mut self) {
        let mode = self.hub.mode();
        if mode != self.mode {
            self.mode = mode;
            let limits = self.hub.settings().limits;
            self.receiver.set_config(Config { limits, mode });
        }
    }

    /// A file frame from the phone.
    pub async fn handle(&mut self, event: PhoneEvent) -> Outgoing {
        self.sync_mode();
        let now = unix_ms();
        let for_sender = match &event {
            PhoneEvent::FileDecision { transfer_id, .. }
            | PhoneEvent::FileReplayPage { transfer_id, .. }
            | PhoneEvent::FileReplayEnd { transfer_id }
            | PhoneEvent::FileCredit { transfer_id, .. }
            | PhoneEvent::FileResult { transfer_id, .. } => Some(*transfer_id),
            PhoneEvent::FileCancel { transfer_id, .. } => self
                .sender
                .as_ref()
                .filter(|sender| sender.transfer_id() == *transfer_id)
                .map(|_| *transfer_id),
            PhoneEvent::FileProbeAck { .. } => self.sender.as_ref().map(Sender::transfer_id),
            _ => None,
        };
        let mut out = Outgoing::default();
        if let Some(id) = for_sender {
            if let Some(sender) = self.sender.as_mut().filter(|s| s.transfer_id() == id) {
                let results = sender.handle(event, now);
                self.sender_results(results, &mut out).await;
            }
        } else {
            let results = blocking(|| self.receiver.handle(event, now));
            self.receiver_results(results, &mut out).await;
        }
        out
    }

    async fn sender_results(&mut self, results: Vec<sender::Out>, out: &mut Outgoing) {
        for result in results {
            match result {
                sender::Out::Send(frame) => out.control.push(frame),
                sender::Out::Update(update) => self.sender_update(update).await,
            }
        }
        if self.sender.as_ref().is_some_and(Sender::is_finished) {
            self.sender = None;
            out.control.extend(self.next_send());
        }
    }

    async fn sender_update(&mut self, update: sender::Update) {
        match update {
            sender::Update::Accepted { transfer_id } => {
                self.hub
                    .modify(transfer_id, |view| view.state = "sending".into());
            }
            sender::Update::Progress {
                transfer_id, sent, ..
            } => {
                self.hub.modify(transfer_id, |view| view.done_bytes = sent);
            }
            sender::Update::Saved { .. } => {}
            sender::Update::Finished { transfer_id } => {
                self.hub.modify(transfer_id, |view| {
                    view.state = "sent".into();
                    view.done_bytes = view.total_bytes;
                });
                notify(
                    &format!("Sent to {}", self.phone_name),
                    "The phone saved the files.",
                )
                .await;
            }
            sender::Update::Failed {
                transfer_id,
                reason,
            } => {
                self.hub
                    .modify(transfer_id, |view| view.state = format!("failed: {reason}"));
                notify(&format!("Couldn't send to {}", self.phone_name), &reason).await;
            }
        }
    }

    async fn receiver_results(&mut self, results: Vec<receiver::Out>, out: &mut Outgoing) {
        for result in results {
            match result {
                receiver::Out::Send(frame) => out.control.push(frame),
                receiver::Out::Update(update) => self.receiver_update(update).await,
            }
        }
    }

    async fn receiver_update(&mut self, update: receiver::Update) {
        let short = |id: [u8; 16]| hex::encode(&id[..4]);
        match update {
            receiver::Update::Offered {
                transfer_id,
                files,
                total_bytes,
            } => {
                self.hub.update(TransferView {
                    id: transfer_id,
                    phone: self.phone.clone(),
                    phone_name: self.phone_name.clone(),
                    incoming: true,
                    state: "waiting for you".into(),
                    files: files.iter().map(|(name, _)| name.clone()).collect(),
                    sizes: files.iter().map(|(_, size)| *size).collect(),
                    duplicates: 0,
                    done_bytes: 0,
                    total_bytes,
                });
                self.hub.asking();
                notify(
                    &format!("{} wants to send {} file(s)", self.phone_name, files.len()),
                    &format!(
                        "Answer in hyprKvm, or run `edge-receiver-linux transfer-accept {}` (or transfer-decline).",
                        short(transfer_id)
                    ),
                )
                .await;
            }
            receiver::Update::Accepted {
                transfer_id,
                files,
                total_bytes,
            } => {
                self.saved = 0;
                self.duplicates = 0;
                let exists = self.hub.list().iter().any(|view| view.id == transfer_id);
                if exists {
                    self.hub
                        .modify(transfer_id, |view| view.state = "receiving".into());
                } else {
                    self.hub.update(TransferView {
                        id: transfer_id,
                        phone: self.phone.clone(),
                        phone_name: self.phone_name.clone(),
                        incoming: true,
                        state: "receiving".into(),
                        files: files.iter().map(|(name, _)| name.clone()).collect(),
                        sizes: files.iter().map(|(_, size)| *size).collect(),
                        duplicates: 0,
                        done_bytes: 0,
                        total_bytes,
                    });
                }
            }
            receiver::Update::Progress {
                transfer_id,
                received,
                ..
            } => self
                .hub
                .modify(transfer_id, |view| view.done_bytes = received),
            receiver::Update::Saved {
                transfer_id,
                index,
                name,
                duplicate,
                ..
            } => {
                self.saved += 1;
                if duplicate {
                    self.duplicates += 1;
                    self.hub.modify(transfer_id, |view| view.duplicates += 1);
                }
                // The name it was saved under, which may differ from the
                // offered one when that was taken.
                self.hub.modify(transfer_id, |view| {
                    let index = index as usize;
                    if index < view.files.len() {
                        view.files[index] = name;
                    } else if !view.files.contains(&name) {
                        view.files.push(name);
                    }
                });
            }
            receiver::Update::Finished { transfer_id } => {
                let folder = self.hub.settings().download_dir.display().to_string();
                self.hub.modify(transfer_id, |view| {
                    view.state = format!("saved to {folder}");
                    view.done_bytes = view.total_bytes;
                });
                let body = match self.duplicates {
                    0 => format!("Saved to {folder}"),
                    n if n == self.saved => format!("All of them were already in {folder}"),
                    n => format!("Saved to {folder}; {n} were already there"),
                };
                notify(
                    &format!("Received {} file(s) from {}", self.saved, self.phone_name),
                    &body,
                )
                .await;
            }
            receiver::Update::Failed {
                transfer_id,
                reason,
            } => {
                self.hub
                    .modify(transfer_id, |view| view.state = format!("failed: {reason}"));
            }
        }
    }

    /// A command for one of this session's transfers.
    pub async fn act(&mut self, id: [u8; 16], action: FilesAction) -> Outgoing {
        let now = unix_ms();
        let mut out = Outgoing::default();
        match action {
            FilesAction::Accept | FilesAction::Decline => {
                let results =
                    blocking(|| self.receiver.decide(id, action == FilesAction::Accept, now));
                if action == FilesAction::Decline {
                    self.hub.modify(id, |view| view.state = "declined".into());
                }
                self.receiver_results(results, &mut out).await;
            }
            FilesAction::Cancel => {
                if let Some(sender) = self.sender.as_mut().filter(|s| s.transfer_id() == id) {
                    let results = sender.cancel(FileCancelReason::Cancelled);
                    self.sender_results(results, &mut out).await;
                } else if self.hub.cancel_queued(id) {
                    self.hub.modify(id, |view| view.state = "cancelled".into());
                } else {
                    let results = blocking(|| self.receiver.cancel(id, now));
                    self.receiver_results(results, &mut out).await;
                }
            }
            FilesAction::Wake => out.control.extend(self.next_send()),
        }
        out
    }

    /// Timeouts and probes; call about once a second.
    pub async fn tick(&mut self) -> Outgoing {
        self.sync_mode();
        let now = unix_ms();
        let mut out = Outgoing::default();
        let results = blocking(|| self.receiver.tick(now));
        self.receiver_results(results, &mut out).await;
        if let Some(sender) = self.sender.as_mut() {
            let results = sender.tick(now);
            self.sender_results(results, &mut out).await;
        }
        out
    }

    /// The next chunk (or `FileDone`) to send, when credit and pacing allow.
    pub async fn next_data(&mut self) -> Option<Frame> {
        let sender = self.sender.as_mut()?;
        match sender.next_chunk(unix_ms())? {
            sender::Out::Send(frame) => {
                let progress = sender.progress();
                self.sender_update(progress).await;
                Some(frame)
            }
            sender::Out::Update(update) => {
                self.sender_update(update).await;
                None
            }
        }
    }

    /// When the sender may next have data, for the session's timer.
    pub fn next_data_at(&self) -> Option<Instant> {
        let now = unix_ms();
        let at = self.sender.as_ref()?.next_chunk_at(now)?;
        Some(Instant::now() + std::time::Duration::from_millis(at.saturating_sub(now)))
    }

    /// The session is ending: an unfinished send waits for the next one.
    pub fn stop(mut self) {
        if let Some(sender) = self.sender.take() {
            let id = sender.transfer_id();
            self.hub
                .modify(id, |view| view.state = "waiting for the phone".into());
            self.hub.return_send(&self.phone, sender);
        }
    }

    /// The grant was revoked: everything ends, the active partial is
    /// deleted, and nothing is retried.
    pub fn revoke(mut self) {
        let failed = blocking(|| self.receiver.revoke(unix_ms()));
        for result in failed {
            if let receiver::Out::Update(receiver::Update::Failed {
                transfer_id,
                reason,
            }) = result
            {
                self.hub
                    .modify(transfer_id, |view| view.state = format!("failed: {reason}"));
            }
        }
        if let Some(sender) = self.sender.take() {
            self.hub.modify(sender.transfer_id(), |view| {
                view.state = "failed: file transfer was turned off".into()
            });
        }
    }
}

/// Grant-aware file-transfer feature slot for one phone session.
/// Owns startup, live revocation + `TaggedOutbox::purge("files")`, 1 s tick,
/// paced bulk data pumping, and requeuing unfinished sends on drop.
pub(crate) struct FilesFeature {
    hub: Option<FilesHub>,
    phone: String,
    phone_name: String,
    duplicates: bool,
    sink: TaggedOutbox,
    active: Option<PhoneFiles>,
    tick: time::Interval,
}

impl FilesFeature {
    pub fn new(
        hub: Option<FilesHub>,
        phone: String,
        phone_name: String,
        duplicates: bool,
        sink: TaggedOutbox,
    ) -> Self {
        let mut tick = time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        Self {
            hub,
            phone,
            phone_name,
            duplicates,
            sink,
            active: None,
            tick,
        }
    }

    /// Starts file transfer when granted, or revokes and purges all queued
    /// `"files"` frames before returning when revoked.
    pub async fn set_granted(&mut self, granted: bool) -> Result<()> {
        if granted {
            if self.active.is_some() {
                return Ok(());
            }
            let Some(hub) = &self.hub else {
                return Ok(());
            };
            match PhoneFiles::start(hub.clone(), &self.phone, &self.phone_name, self.duplicates) {
                Ok((started, out)) => {
                    self.active = Some(started);
                    self.send_control(out.control)?;
                }
                Err(error) => {
                    tracing::warn!(%error, phone = %self.phone_name, "file transfer unavailable");
                }
            }
        } else {
            if let Some(running) = self.active.take() {
                running.revoke();
            }
            self.sink.purge().await;
        }
        Ok(())
    }

    pub async fn on_event(&mut self, event: PhoneEvent) -> Result<()> {
        anyhow::ensure!(self.hub.is_some(), "file transfer was not negotiated");
        match self.active.as_mut() {
            Some(running) => {
                let out = running.handle(event).await;
                self.send_control(out.control)?;
            }
            None => {
                if let PhoneEvent::FileOfferEnd { transfer_id } = event {
                    self.sink.control(Frame::Phone(PhoneEvent::FileDecision {
                        transfer_id,
                        outcome: FileDecisionOutcome::Rejected(FileRejection::NotPermitted),
                    }))?;
                }
            }
        }
        Ok(())
    }

    pub async fn on_action(&mut self, id: [u8; 16], action: FilesAction) -> Result<()> {
        if let Some(running) = self.active.as_mut() {
            let out = running.act(id, action).await;
            self.send_control(out.control)?;
        }
        Ok(())
    }

    /// Cancellation-safe `select!` driver for 1 s ticks and paced file chunks.
    pub async fn drive(&mut self) -> Result<()> {
        let has_active = self.active.is_some();
        let data_at = self.active.as_ref().and_then(PhoneFiles::next_data_at);
        let bulk_free = self.sink.bulk_free(BulkClass::Files);
        tokio::select! {
            _ = self.tick.tick(), if has_active => {
                if let Some(running) = self.active.as_mut() {
                    let out = running.tick().await;
                    self.send_control(out.control)?;
                }
            }
            () = sleep_until_or_never(data_at), if bulk_free => {
                if let Some(running) = self.active.as_mut()
                    && let Some(frame) = running.next_data().await
                {
                    self.sink.bulk(BulkClass::Files, frame)?;
                }
            }
        }
        Ok(())
    }

    fn send_control(&self, frames: Vec<Frame>) -> Result<()> {
        for frame in frames {
            self.sink.control(frame)?;
        }
        Ok(())
    }
}

impl Drop for FilesFeature {
    fn drop(&mut self) {
        if let Some(files) = self.active.take() {
            files.stop();
        }
    }
}

async fn sleep_until_or_never(at: Option<Instant>) {
    match at {
        Some(at) => time::sleep_until(time::Instant::from_std(at)).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files_hub::FilesSettings;
    use edge_protocol::outbox::{FrameWrite, Outbox};
    use tokio::sync::mpsc;

    struct RecordingWriter(mpsc::UnboundedSender<Frame>);

    impl FrameWrite for RecordingWriter {
        async fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
            self.0.send(frame.clone()).map_err(|e| e.to_string())
        }
    }

    #[tokio::test]
    async fn ungranted_offer_returns_not_permitted_and_revocation_purges_files_tag() {
        let dir = tempfile::tempdir().unwrap();
        let hub = FilesHub::new(FilesSettings::from_config(
            &edge_common::FilesConfig::default(),
            "Lua",
            dir.path(),
        ));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (outbox, _task) = Outbox::start(RecordingWriter(tx));
        let sink = TaggedOutbox::new(outbox, "files");

        let mut feature = FilesFeature::new(
            Some(hub.clone()),
            "fp-phone".into(),
            "Pixel".into(),
            true,
            sink,
        );

        // Negotiated, not granted -> FileOfferEnd gets Rejected(NotPermitted).
        feature
            .on_event(PhoneEvent::FileOfferEnd {
                transfer_id: [9; 16],
            })
            .await
            .unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Frame::Phone(PhoneEvent::FileDecision {
                transfer_id,
                outcome: FileDecisionOutcome::Rejected(FileRejection::NotPermitted),
            })) if transfer_id == [9; 16]
        ));

        // Grant -> emits FilesInfo and offers queued send.
        let file = dir.path().join("hello.txt");
        std::fs::write(&file, b"hello").unwrap();
        let queued_id = hub.queue_send("fp-phone", "Pixel", &[file]).unwrap();
        feature.set_granted(true).await.unwrap();
        assert!(matches!(
            rx.recv().await,
            Some(Frame::Phone(PhoneEvent::FilesInfo { .. }))
        ));
        assert!(matches!(
            rx.recv().await,
            Some(Frame::Phone(PhoneEvent::FileOfferStart { transfer_id, .. })) if transfer_id == queued_id
        ));

        // Revoke -> marks transfer failed, purges tag, and does not requeue.
        feature.set_granted(false).await.unwrap();
        let view = hub.list().into_iter().find(|v| v.id == queued_id).unwrap();
        assert!(view.state.contains("turned off"), "{}", view.state);
        assert!(hub.take_send("fp-phone").is_none());
    }

    #[tokio::test]
    async fn dropping_files_feature_requeues_unfinished_send() {
        let dir = tempfile::tempdir().unwrap();
        let hub = FilesHub::new(FilesSettings::from_config(
            &edge_common::FilesConfig::default(),
            "Lua",
            dir.path(),
        ));
        let (tx, _rx) = mpsc::unbounded_channel();
        let (outbox, _task) = Outbox::start(RecordingWriter(tx));
        let sink = TaggedOutbox::new(outbox, "files");

        let file = dir.path().join("retry.txt");
        std::fs::write(&file, b"retry-me").unwrap();
        let queued_id = hub.queue_send("fp-phone", "Pixel", &[file]).unwrap();

        {
            let mut feature = FilesFeature::new(
                Some(hub.clone()),
                "fp-phone".into(),
                "Pixel".into(),
                true,
                sink,
            );
            feature.set_granted(true).await.unwrap();
        }
        // Dropped without revocation -> send is returned to hub for retry.
        let retried = hub.take_send("fp-phone").expect("unfinished send requeued");
        assert_eq!(retried.transfer_id(), queued_id);
    }
}
