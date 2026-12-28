//! Unified per-peer clipboard synchronization driver for dialed PC sessions,
//! accepted PC sessions, and phone sessions.
//!
//! `ClipboardSession` hides local change watching, off-loop `BackgroundClipboardRead`
//! generation tracking, chunk pacing, incoming transfer expiry, Echo Suppression,
//! Local-Copy-Wins conflict resolution, and Phone-Origin Withholding behind one
//! transport-agnostic interface that returns outgoing `Frame`s.

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use anyhow::Result;
use edge_clipboard::{
    CanonicalImage, ClipboardChangeTracker, ClipboardContentId, ClipboardError, ClipboardItem,
    ClipboardPeerFeatures, IncomingClipboardTransfer, OutgoingClipboardTransfer, TransferLimits,
};
use edge_common::{AppConfig, ClipboardConfig};
use edge_linux_input::{
    read_clipboard_item, read_clipboard_text, write_clipboard_image, write_clipboard_text,
};
use edge_protocol::{ClipboardCancelReason, ClipboardEvent, Frame};
use tokio::{task::JoinHandle, time};

use crate::{
    clipboard_hub::{ClipboardChanges, PhoneOrigin},
    fits_secure_frame,
};

const CHUNK_PACE: Duration = Duration::from_millis(2);
const EXPIRY_POLL: Duration = Duration::from_secs(1);

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Local clipboard I/O seam: `WaylandClipboard` in production, `InMemoryClipboard` in tests.
pub(crate) trait LocalClipboard: Send + Sync + 'static {
    fn read_item(&self) -> BoxFuture<'_, Result<Option<ClipboardItem>>>;
    fn read_text(&self) -> BoxFuture<'_, Result<Option<String>>>;
    fn write_text(&self, text: String) -> BoxFuture<'_, Result<()>>;
    fn write_image(&self, image: CanonicalImage) -> BoxFuture<'_, Result<()>>;
}

pub(crate) struct WaylandClipboard {
    config: ClipboardConfig,
}

impl WaylandClipboard {
    pub fn shared(config: ClipboardConfig) -> Arc<dyn LocalClipboard> {
        Arc::new(Self { config })
    }
}

impl LocalClipboard for WaylandClipboard {
    fn read_item(&self) -> BoxFuture<'_, Result<Option<ClipboardItem>>> {
        Box::pin(async move { Ok(read_clipboard_item(&self.config).await?) })
    }

    fn read_text(&self) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async move { Ok(read_clipboard_text(&self.config).await?) })
    }

    fn write_text(&self, text: String) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { Ok(write_clipboard_text(&self.config, &text).await?) })
    }

    fn write_image(&self, image: CanonicalImage) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { Ok(write_clipboard_image(&self.config, &image).await?) })
    }
}

#[derive(Clone)]
pub(crate) enum ClipboardPolicy {
    Pc {
        withhold_phone: Option<PhoneOrigin>,
    },
    Phone {
        origin: PhoneOrigin,
        auto_push: bool,
    },
}

impl ClipboardPolicy {
    pub fn for_pc(config: &AppConfig, changes: Option<&ClipboardChanges>) -> Self {
        Self::Pc {
            withhold_phone: (!config.phone.forward_clipboard_to_pcs)
                .then(|| changes.map(ClipboardChanges::phone_origin))
                .flatten(),
        }
    }

    pub fn for_phone(config: &AppConfig, origin: PhoneOrigin) -> Self {
        Self::Phone {
            origin,
            auto_push: config.phone.send_clipboard_to_phones,
        }
    }

    fn auto_push(&self) -> bool {
        match self {
            Self::Pc { .. } => true,
            Self::Phone { auto_push, .. } => *auto_push,
        }
    }

    fn phone_origin_to_record(&self) -> Option<&PhoneOrigin> {
        match self {
            Self::Phone { origin, .. } => Some(origin),
            Self::Pc { .. } => None,
        }
    }

    fn phone_origin_to_withhold(&self) -> Option<&PhoneOrigin> {
        match self {
            Self::Pc { withhold_phone } => withhold_phone.as_ref(),
            Self::Phone { .. } => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct ClipboardOutcome {
    pub frames: Vec<Frame>,
    pub activity: bool,
    pub warning: Option<String>,
}

/// Reads the local clipboard off the session loop so `wl-paste` never stalls
/// input, heartbeats, or media/file traffic.
#[derive(Default)]
struct BackgroundClipboardRead {
    task: Option<(u64, JoinHandle<Result<Option<ClipboardItem>>>)>,
    rerun: bool,
}

impl BackgroundClipboardRead {
    fn request(&mut self, clipboard: &Arc<dyn LocalClipboard>, generation: u64) {
        if self.task.is_some() {
            self.rerun = true;
            return;
        }
        let clipboard = Arc::clone(clipboard);
        self.task = Some((
            generation,
            tokio::spawn(async move { clipboard.read_item().await }),
        ));
    }

    /// Cancellation-safe completion wait; stays pending while idle.
    async fn finished(&mut self) -> (u64, Result<Option<ClipboardItem>>) {
        let Some((_, task)) = self.task.as_mut() else {
            return std::future::pending().await;
        };
        let joined = task.await;
        let (generation, _) = self
            .task
            .take()
            .expect("background clipboard read disappeared");
        let result = match joined {
            Ok(result) => result,
            Err(error) => Err(anyhow::anyhow!("clipboard read task failed: {error}")),
        };
        (generation, result)
    }

    fn accept(
        &mut self,
        clipboard: &Arc<dyn LocalClipboard>,
        current_generation: u64,
        read_generation: u64,
        result: Result<Option<ClipboardItem>>,
    ) -> Option<Result<Option<ClipboardItem>>> {
        let stale = read_generation != current_generation;
        if std::mem::take(&mut self.rerun) || stale {
            self.request(clipboard, current_generation);
        }
        (!stale).then_some(result)
    }
}

impl Drop for BackgroundClipboardRead {
    fn drop(&mut self) {
        if let Some((_, task)) = self.task.take() {
            task.abort();
        }
    }
}

pub(crate) struct ClipboardSession {
    clipboard: Arc<dyn LocalClipboard>,
    changes: Option<ClipboardChanges>,
    bg_read: BackgroundClipboardRead,
    pace: time::Interval,
    expiry: time::Interval,
    tracker: ClipboardChangeTracker,
    outgoing: Option<OutgoingClipboardTransfer>,
    incoming: IncomingClipboardTransfer,
    next_transfer_id: u64,
    peer: ClipboardPeerFeatures,
    policy: ClipboardPolicy,
    limits: TransferLimits,
    images_enabled: bool,
    apply_generation: u64,
}

impl ClipboardSession {
    pub async fn start_wayland(
        config: &AppConfig,
        changes: Option<ClipboardChanges>,
        peer: ClipboardPeerFeatures,
        policy: ClipboardPolicy,
    ) -> Result<Self> {
        let limits = TransferLimits {
            max_image_bytes: config.clipboard.max_image_bytes,
            max_text_bytes: config.clipboard.max_bytes,
        };
        Self::start(
            WaylandClipboard::shared(config.clipboard.clone()),
            changes,
            peer,
            policy,
            limits,
            config.clipboard.images_enabled,
        )
        .await
    }

    pub async fn start(
        clipboard: Arc<dyn LocalClipboard>,
        changes: Option<ClipboardChanges>,
        peer: ClipboardPeerFeatures,
        policy: ClipboardPolicy,
        limits: TransferLimits,
        images_enabled: bool,
    ) -> Result<Self> {
        let last_observed = match clipboard.read_item().await {
            Ok(item) => item.as_ref().map(ClipboardItem::id),
            Err(error) => {
                tracing::debug!(%error, "skipped initial Linux clipboard observation");
                None
            }
        };
        let mut pace = time::interval(CHUNK_PACE);
        pace.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut expiry = time::interval_at(time::Instant::now() + EXPIRY_POLL, EXPIRY_POLL);
        expiry.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        Ok(Self {
            clipboard,
            changes,
            bg_read: BackgroundClipboardRead::default(),
            pace,
            expiry,
            tracker: ClipboardChangeTracker::new(last_observed),
            outgoing: None,
            incoming: IncomingClipboardTransfer::default(),
            next_transfer_id: 0,
            peer,
            policy,
            limits,
            images_enabled,
            apply_generation: 0,
        })
    }

    /// Pre-`select!` starvation bypass for PC loops when `writer.bulk_is_due()`.
    pub fn next_due_chunk(&mut self, paused: bool) -> Option<Frame> {
        if paused {
            return None;
        }
        self.take_next_outgoing_frame()
    }

    /// Clears the active outgoing transfer after a transport write failure.
    pub fn clear_outgoing(&mut self) {
        self.outgoing = None;
    }

    /// Cancellation-safe `select!` driver handling local change notifications,
    /// off-loop read completion, 2 ms chunk pacing, and 1 s transfer expiry.
    pub async fn next_action(&mut self, can_send_chunk: bool, paused: bool) -> ClipboardOutcome {
        let has_outgoing = self.outgoing.is_some();
        tokio::select! {
            changed = next_change(&mut self.changes) => {
                match changed {
                    Some(true) => {
                        if !paused && self.policy.auto_push() {
                            self.bg_read.request(&self.clipboard, self.apply_generation);
                        }
                    }
                    Some(false) => {
                        self.changes = None;
                    }
                    None => {}
                }
                ClipboardOutcome::default()
            }
            (read_gen, result) = self.bg_read.finished() => {
                let Some(result) = self.bg_read.accept(
                    &self.clipboard,
                    self.apply_generation,
                    read_gen,
                    result,
                ) else {
                    return ClipboardOutcome::default();
                };
                if paused || !self.policy.auto_push() {
                    return ClipboardOutcome::default();
                }
                match result {
                    Ok(current) => self.offer_item(current, false),
                    Err(error) => ClipboardOutcome {
                        warning: Some(format!("failed to read clipboard: {error:#}")),
                        ..ClipboardOutcome::default()
                    },
                }
            }
            _ = self.pace.tick(), if can_send_chunk && !paused && has_outgoing => {
                match self.take_next_outgoing_frame() {
                    Some(frame) => ClipboardOutcome {
                        frames: vec![frame],
                        activity: false,
                        warning: None,
                    },
                    None => ClipboardOutcome::default(),
                }
            }
            _ = self.expiry.tick() => {
                if let Some(transfer_id) = self.incoming.expire_transfer_id_at(time::Instant::now().into_std()) {
                    ClipboardOutcome {
                        frames: vec![Frame::Clipboard(ClipboardEvent::ImageCancel {
                            transfer_id,
                            reason: ClipboardCancelReason::TimedOut,
                        })],
                        activity: false,
                        warning: None,
                    }
                } else {
                    ClipboardOutcome::default()
                }
            }
        }
    }

    /// Handles an inbound `ClipboardEvent`, returning any frames to send back
    /// and any non-fatal warning.
    pub async fn handle_incoming(
        &mut self,
        event: ClipboardEvent,
        paused: bool,
    ) -> ClipboardOutcome {
        if paused {
            return ClipboardOutcome::default();
        }
        match self.try_handle_incoming(event).await {
            Ok(outcome) => outcome,
            Err(error) => ClipboardOutcome {
                warning: Some(format!("{error:#}")),
                ..ClipboardOutcome::default()
            },
        }
    }

    /// Forced local offer for `PhoneCommand::SendClipboard`.
    pub async fn push_now(&mut self) -> Result<(bool, Vec<Frame>)> {
        let current = self.clipboard.read_item().await?;
        let outcome = self.offer_item(current, true);
        Ok((outcome.activity, outcome.frames))
    }

    async fn try_handle_incoming(&mut self, event: ClipboardEvent) -> Result<ClipboardOutcome> {
        match event {
            ClipboardEvent::TextOffer { text, .. } => self.handle_text_offer(text).await,
            ClipboardEvent::TextRequest => self.send_local_text_offer().await,
            ClipboardEvent::ContentRequest => {
                let current = self.clipboard.read_item().await?;
                Ok(self.offer_item(current, true))
            }
            event @ (ClipboardEvent::ImageStart { .. }
            | ClipboardEvent::ImageChunk { .. }
            | ClipboardEvent::ImageEnd { .. }
            | ClipboardEvent::ImageCancel { .. }
            | ClipboardEvent::TextStart { .. }
            | ClipboardEvent::TextChunk { .. }
            | ClipboardEvent::TextEnd { .. }) => self.handle_transfer_event(event).await,
        }
    }

    async fn handle_transfer_event(&mut self, event: ClipboardEvent) -> Result<ClipboardOutcome> {
        let transfer_id = event.transfer_id();
        let is_cancel = matches!(&event, ClipboardEvent::ImageCancel { .. });
        if is_cancel
            && self
                .outgoing
                .as_ref()
                .is_some_and(|active| Some(active.transfer_id()) == transfer_id)
        {
            self.outgoing = None;
            tracing::info!("peer cancelled Linux clipboard transfer");
            return Ok(ClipboardOutcome::default());
        }
        let supported = if is_cancel {
            true
        } else if event.is_text_transfer() {
            self.peer.text_chunks
        } else {
            self.peer.images && self.images_enabled
        };
        if !supported {
            let mut frames = Vec::new();
            if let Some(transfer_id) = transfer_id {
                frames.push(Frame::Clipboard(ClipboardEvent::ImageCancel {
                    transfer_id,
                    reason: ClipboardCancelReason::Rejected,
                }));
            }
            return Ok(ClipboardOutcome {
                frames,
                activity: false,
                warning: None,
            });
        }
        match self.incoming.handle(event, self.limits) {
            Ok(Some(ClipboardItem::Image(image))) => {
                let remote_id = ClipboardContentId::Image(image.content_sha256);
                let current = self.clipboard.read_item().await?;
                let current_id = current.as_ref().map(ClipboardItem::id);
                if current_id == Some(remote_id) {
                    self.tracker.mark_observed(current_id);
                    return Ok(ClipboardOutcome::default());
                }
                if self.local_copy_wins(&current_id) {
                    let mut outcome = self.offer_item(current, false);
                    outcome.activity = false;
                    return Ok(outcome);
                }
                let (width, height, bytes) = (image.width, image.height, image.png.len());
                // Protect the incoming ID before writing to the system clipboard
                // while keeping any previously applied phone content protected
                // until this write succeeds.
                let pending = self
                    .policy
                    .phone_origin_to_record()
                    .map(|origin| origin.begin_write(remote_id));
                self.clipboard.write_image(image).await?;
                if let Some(pending) = pending {
                    pending.commit();
                }
                self.apply_generation = self.apply_generation.wrapping_add(1);
                self.tracker.mark_observed(Some(remote_id));
                tracing::info!(
                    width,
                    height,
                    bytes,
                    "updated Linux image clipboard from peer"
                );
                Ok(ClipboardOutcome {
                    frames: Vec::new(),
                    activity: true,
                    warning: None,
                })
            }
            Ok(Some(ClipboardItem::Text(text))) => {
                tracing::info!(bytes = text.len(), "received chunked clipboard text");
                self.handle_text_offer(text).await
            }
            Ok(None) => Ok(ClipboardOutcome::default()),
            Err(error) => {
                self.incoming.clear();
                let mut frames = Vec::new();
                if let Some(transfer_id) = transfer_id.filter(|_| !is_cancel) {
                    let reason = match &error {
                        ClipboardError::EncodedTooLarge { .. }
                        | ClipboardError::TooManyPixels { .. }
                        | ClipboardError::InvalidDimensions => ClipboardCancelReason::Rejected,
                        _ => ClipboardCancelReason::Invalid,
                    };
                    frames.push(Frame::Clipboard(ClipboardEvent::ImageCancel {
                        transfer_id,
                        reason,
                    }));
                }
                tracing::warn!(%error, "rejected peer clipboard transfer");
                Ok(ClipboardOutcome {
                    frames,
                    activity: false,
                    warning: None,
                })
            }
        }
    }

    fn local_copy_wins(&self, current_id: &Option<ClipboardContentId>) -> bool {
        if !self.policy.auto_push() {
            return false;
        }
        current_id.is_some() && !self.tracker.is_observed(current_id)
    }

    async fn handle_text_offer(&mut self, remote_text: String) -> Result<ClipboardOutcome> {
        let remote_item = ClipboardItem::Text(remote_text.clone());
        let remote_id = remote_item.id();
        let current = self.clipboard.read_item().await?;
        let current_id = current.as_ref().map(ClipboardItem::id);
        if current_id == Some(remote_id) {
            self.tracker.mark_observed(current_id);
            return Ok(ClipboardOutcome {
                frames: Vec::new(),
                activity: true,
                warning: None,
            });
        }
        if self.local_copy_wins(&current_id) {
            let mut outcome = self.offer_item(current, false);
            outcome.activity = true;
            return Ok(outcome);
        }
        // Protect the incoming ID before writing to the system clipboard while
        // keeping any previously applied phone content protected until this
        // write succeeds.
        let pending = self
            .policy
            .phone_origin_to_record()
            .map(|origin| origin.begin_write(remote_id));
        self.clipboard.write_text(remote_text).await?;
        if let Some(pending) = pending {
            pending.commit();
        }
        self.apply_generation = self.apply_generation.wrapping_add(1);
        self.tracker.mark_observed(Some(remote_id));
        tracing::info!("updated Linux clipboard from peer");
        Ok(ClipboardOutcome {
            frames: Vec::new(),
            activity: true,
            warning: None,
        })
    }

    async fn send_local_text_offer(&mut self) -> Result<ClipboardOutcome> {
        let Some(text) = self.clipboard.read_text().await? else {
            return Ok(ClipboardOutcome::default());
        };
        let id = ClipboardItem::Text(text.clone()).id();
        if self
            .policy
            .phone_origin_to_withhold()
            .is_some_and(|origin| origin.is_from_phone(&id))
        {
            self.tracker.mark_observed(Some(id));
            return Ok(ClipboardOutcome::default());
        }
        let Some(sequence) = self.tracker.offer_current(Some(id)) else {
            return Ok(ClipboardOutcome::default());
        };
        Ok(self.prepare_text(sequence, text))
    }

    fn offer_item(&mut self, current: Option<ClipboardItem>, force: bool) -> ClipboardOutcome {
        let current_id = current.as_ref().map(ClipboardItem::id);
        if let (Some(origin), Some(id)) = (self.policy.phone_origin_to_withhold(), &current_id)
            && origin.is_from_phone(id)
        {
            self.tracker.mark_observed(current_id);
            return ClipboardOutcome::default();
        }
        let sequence = if force {
            self.tracker.offer_current(current_id)
        } else {
            self.tracker.offer_if_changed(current_id)
        };
        let Some(sequence) = sequence else {
            return ClipboardOutcome::default();
        };
        match current {
            Some(ClipboardItem::Text(text)) => self.prepare_text(sequence, text),
            Some(ClipboardItem::Image(image)) if self.peer.images && self.images_enabled => {
                let mut frames = Vec::new();
                if let Some(cancel) = self.take_replace_cancel() {
                    frames.push(cancel);
                }
                self.outgoing = Some(OutgoingClipboardTransfer::image(
                    self.next_transfer_id(),
                    sequence,
                    image,
                ));
                ClipboardOutcome {
                    frames,
                    activity: true,
                    warning: None,
                }
            }
            _ => ClipboardOutcome::default(),
        }
    }

    fn prepare_text(&mut self, sequence: u64, text: String) -> ClipboardOutcome {
        let mut frames = Vec::new();
        if let Some(cancel) = self.take_replace_cancel() {
            frames.push(cancel);
        }
        let frame = Frame::Clipboard(ClipboardEvent::TextOffer { sequence, text });
        if fits_secure_frame(&frame) {
            frames.push(frame);
            return ClipboardOutcome {
                frames,
                activity: true,
                warning: None,
            };
        }
        let Frame::Clipboard(ClipboardEvent::TextOffer { text, .. }) = frame else {
            unreachable!("frame was constructed as a text offer");
        };
        if !self.peer.text_chunks {
            tracing::warn!(
                bytes = text.len(),
                "clipboard text is too large for one frame and the peer cannot receive chunked text; not sent"
            );
            return ClipboardOutcome {
                frames,
                activity: false,
                warning: None,
            };
        }
        tracing::info!(
            bytes = text.len(),
            "sending clipboard text as a chunked transfer"
        );
        self.outgoing = Some(OutgoingClipboardTransfer::text(
            self.next_transfer_id(),
            sequence,
            text,
        ));
        ClipboardOutcome {
            frames,
            activity: true,
            warning: None,
        }
    }

    fn take_replace_cancel(&mut self) -> Option<Frame> {
        self.outgoing
            .take()
            .map(|active| Frame::Clipboard(active.cancel_event(ClipboardCancelReason::Replaced)))
    }

    fn next_transfer_id(&mut self) -> u64 {
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1).max(1);
        self.next_transfer_id
    }

    fn take_next_outgoing_frame(&mut self) -> Option<Frame> {
        let transfer = self.outgoing.as_mut()?;
        let Some(event) = transfer.next_event() else {
            self.outgoing = None;
            return None;
        };
        let completed = matches!(
            event,
            ClipboardEvent::ImageEnd { .. } | ClipboardEvent::TextEnd { .. }
        );
        if completed {
            self.outgoing = None;
        }
        Some(Frame::Clipboard(event))
    }
}

async fn next_change(changes: &mut Option<ClipboardChanges>) -> Option<bool> {
    match changes {
        Some(changes) => Some(changes.changed().await),
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use edge_clipboard::{CanonicalImage, IMAGE_TRANSFER_TIMEOUT};
    use tokio::sync::Notify;

    use super::*;
    use crate::clipboard_hub::ClipboardHub;

    #[derive(Default)]
    struct InMemoryClipboard {
        item: Mutex<Option<ClipboardItem>>,
        read_gate: Mutex<Option<Arc<Notify>>>,
        read_started: Notify,
    }

    impl InMemoryClipboard {
        fn new(item: Option<ClipboardItem>) -> Arc<Self> {
            Arc::new(Self {
                item: Mutex::new(item),
                read_gate: Mutex::new(None),
                read_started: Notify::new(),
            })
        }

        fn set(&self, item: Option<ClipboardItem>) {
            *self.item.lock().unwrap() = item;
        }

        fn get(&self) -> Option<ClipboardItem> {
            self.item.lock().unwrap().clone()
        }

        fn block_next_read(&self) -> Arc<Notify> {
            let gate = Arc::new(Notify::new());
            *self.read_gate.lock().unwrap() = Some(Arc::clone(&gate));
            gate
        }
    }

    impl LocalClipboard for InMemoryClipboard {
        fn read_item(&self) -> BoxFuture<'_, Result<Option<ClipboardItem>>> {
            Box::pin(async move {
                let gate = self.read_gate.lock().unwrap().take();
                if let Some(gate) = gate {
                    self.read_started.notify_one();
                    gate.notified().await;
                }
                Ok(self.item.lock().unwrap().clone())
            })
        }

        fn read_text(&self) -> BoxFuture<'_, Result<Option<String>>> {
            Box::pin(async move {
                Ok(match self.item.lock().unwrap().clone() {
                    Some(ClipboardItem::Text(text)) => Some(text),
                    _ => None,
                })
            })
        }

        fn write_text(&self, text: String) -> BoxFuture<'_, Result<()>> {
            Box::pin(async move {
                *self.item.lock().unwrap() = Some(ClipboardItem::Text(text));
                Ok(())
            })
        }

        fn write_image(&self, image: CanonicalImage) -> BoxFuture<'_, Result<()>> {
            Box::pin(async move {
                *self.item.lock().unwrap() = Some(ClipboardItem::Image(image));
                Ok(())
            })
        }
    }

    fn sample_image(seed: u8, side: u32) -> CanonicalImage {
        let mut rgba = Vec::with_capacity((side * side * 4) as usize);
        let mut state = u32::from(seed).wrapping_mul(2654435761).wrapping_add(1);
        for _ in 0..(side * side) {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            rgba.extend_from_slice(&[
                (state & 0xff) as u8,
                ((state >> 8) & 0xff) as u8,
                ((state >> 16) & 0xff) as u8,
                255,
            ]);
        }
        CanonicalImage::from_rgba(side, side, rgba, 16 * 1024 * 1024).unwrap()
    }

    fn test_limits() -> TransferLimits {
        TransferLimits {
            max_image_bytes: 16 * 1024 * 1024,
            max_text_bytes: 4 * 1024 * 1024,
        }
    }

    fn all_features() -> ClipboardPeerFeatures {
        ClipboardPeerFeatures {
            images: true,
            text_chunks: true,
        }
    }

    #[tokio::test]
    async fn transfer_replacement_ignores_leftover_frames_from_superseded_transfer() {
        let (hub, notify) = ClipboardHub::manual();
        let sender_clip = InMemoryClipboard::new(None);
        let mut sender = ClipboardSession::start(
            sender_clip.clone(),
            Some(hub.subscribe()),
            all_features(),
            ClipboardPolicy::Pc {
                withhold_phone: None,
            },
            test_limits(),
            true,
        )
        .await
        .unwrap();

        let receiver_clip = InMemoryClipboard::new(None);
        let mut receiver = ClipboardSession::start(
            receiver_clip.clone(),
            None,
            all_features(),
            ClipboardPolicy::Pc {
                withhold_phone: None,
            },
            test_limits(),
            true,
        )
        .await
        .unwrap();

        // Start image #1 (multi-chunk noisy image), emit Start + first chunk.
        let img1 = sample_image(0x11, 200);
        sender_clip.set(Some(ClipboardItem::Image(img1)));
        let (pushed, _) = sender.push_now().await.unwrap();
        assert!(pushed);
        let start1 = sender.next_due_chunk(false).unwrap();
        let leftover_chunk1 = sender.next_due_chunk(false).unwrap();

        let Frame::Clipboard(ev) = start1 else { panic!() };
        receiver.handle_incoming(ev, false).await;

        // Replace with image #2 via change notification.
        let img2 = sample_image(0x22, 160);
        sender_clip.set(Some(ClipboardItem::Image(img2.clone())));
        notify.send_modify(|g| *g += 1);
        // Disable chunk pacing while pumping the change notification and
        // background read so chunk_pace cannot race ahead of the replacement.
        sender.next_action(false, false).await;
        let replaced = sender.next_action(false, false).await;
        assert!(matches!(
            replaced.frames.as_slice(),
            [Frame::Clipboard(ClipboardEvent::ImageCancel {
                reason: ClipboardCancelReason::Replaced,
                ..
            })]
        ));

        // Deliver Cancel(Replaced), Start #2, THEN the leftover Chunk #1, then Chunk #2 + End #2.
        for frame in replaced.frames {
            let Frame::Clipboard(ev) = frame else { panic!() };
            receiver.handle_incoming(ev, false).await;
        }
        let start2 = sender.next_due_chunk(false).unwrap();
        let Frame::Clipboard(ev) = start2 else { panic!() };
        receiver.handle_incoming(ev, false).await;

        // Leftover chunk from transfer #1 is silently dropped without cancelling #2.
        let Frame::Clipboard(ev) = leftover_chunk1 else { panic!() };
        let leftover_out = receiver.handle_incoming(ev, false).await;
        assert!(leftover_out.frames.is_empty());

        while let Some(Frame::Clipboard(ev)) = sender.next_due_chunk(false) {
            receiver.handle_incoming(ev, false).await;
        }
        assert_eq!(receiver_clip.get(), Some(ClipboardItem::Image(img2)));
    }

    #[tokio::test(start_paused = true)]
    async fn incoming_transfer_expires_and_emits_timed_out_cancel() {
        let clip = InMemoryClipboard::new(None);
        let mut session = ClipboardSession::start(
            clip,
            None,
            all_features(),
            ClipboardPolicy::Pc {
                withhold_phone: None,
            },
            test_limits(),
            true,
        )
        .await
        .unwrap();

        let img = sample_image(0x33, 16);
        session
            .handle_incoming(
                ClipboardEvent::ImageStart {
                    transfer_id: 7,
                    sequence: 1,
                    width: img.width,
                    height: img.height,
                    total_bytes: img.png.len() as u32,
                    content_sha256: img.content_sha256,
                },
                false,
            )
            .await;

        time::advance(IMAGE_TRANSFER_TIMEOUT + Duration::from_secs(2)).await;
        let outcome = session.next_action(true, false).await;
        assert_eq!(
            outcome.frames,
            vec![Frame::Clipboard(ClipboardEvent::ImageCancel {
                transfer_id: 7,
                reason: ClipboardCancelReason::TimedOut,
            })]
        );
    }

    #[tokio::test]
    async fn stale_background_read_is_discarded_and_rerun() {
        let (hub, notify) = ClipboardHub::manual();
        let clip = InMemoryClipboard::new(Some(ClipboardItem::Text("initial".into())));
        let mut session = ClipboardSession::start(
            clip.clone(),
            Some(hub.subscribe()),
            all_features(),
            ClipboardPolicy::Pc {
                withhold_phone: None,
            },
            test_limits(),
            true,
        )
        .await
        .unwrap();

        // Park the first background read on a barrier while clipboard still holds observed "initial".
        let gate = clip.block_next_read();
        notify.send_modify(|g| *g += 1);
        session.next_action(true, false).await;
        clip.read_started.notified().await;

        // Remote text arrives while background read is in flight, overwriting "initial" and bumping apply_generation.
        session
            .handle_incoming(
                ClipboardEvent::TextOffer {
                    sequence: 1,
                    text: "from-remote".into(),
                },
                false,
            )
            .await;
        assert_eq!(clip.get(), Some(ClipboardItem::Text("from-remote".into())));

        // Release the parked read; it must NOT offer anything stale, and its rerun observes "from-remote" (0 frames).
        gate.notify_one();
        let first = session.next_action(true, false).await;
        assert!(first.frames.is_empty());
        let rerun = session.next_action(true, false).await;
        assert!(rerun.frames.is_empty());
    }

    #[tokio::test]
    async fn phone_origin_withholds_text_images_and_text_requests_from_pcs() {
        let (hub, notify) = ClipboardHub::manual();
        let clip = InMemoryClipboard::new(None);
        let phone_changes = hub.subscribe();
        let pc_changes = hub.subscribe();

        let mut phone = ClipboardSession::start(
            clip.clone(),
            Some(phone_changes),
            ClipboardPeerFeatures {
                images: true,
                text_chunks: false,
            },
            ClipboardPolicy::Phone {
                origin: hub.subscribe().phone_origin(),
                auto_push: false,
            },
            test_limits(),
            true,
        )
        .await
        .unwrap();

        let mut pc = ClipboardSession::start(
            clip.clone(),
            Some(pc_changes),
            all_features(),
            ClipboardPolicy::Pc {
                withhold_phone: Some(hub.subscribe().phone_origin()),
            },
            test_limits(),
            true,
        )
        .await
        .unwrap();

        // Phone writes text -> PC must withhold both change push and TextRequest.
        phone
            .handle_incoming(
                ClipboardEvent::TextOffer {
                    sequence: 1,
                    text: "secret-from-phone".into(),
                },
                false,
            )
            .await;
        notify.send_modify(|g| *g += 1);
        pc.next_action(true, false).await;
        let pc_out = pc.next_action(true, false).await;
        assert!(pc_out.frames.is_empty());
        let req_out = pc.handle_incoming(ClipboardEvent::TextRequest, false).await;
        assert!(req_out.frames.is_empty());

        // Phone writes image -> PhoneOrigin records image too, so PC withholds it.
        let img = sample_image(0x55, 16);
        let mut xfer = OutgoingClipboardTransfer::image(1, 2, img.clone());
        while let Some(ev) = xfer.next_event() {
            phone.handle_incoming(ev, false).await;
        }
        assert_eq!(clip.get(), Some(ClipboardItem::Image(img)));
        notify.send_modify(|g| *g += 1);
        pc.next_action(true, false).await;
        let pc_img_out = pc.next_action(true, false).await;
        assert!(pc_img_out.frames.is_empty());
    }

    #[tokio::test]
    async fn phone_without_auto_push_lets_phone_win_and_allows_manual_push() {
        let (hub, notify) = ClipboardHub::manual();
        let clip = InMemoryClipboard::new(Some(ClipboardItem::Text("initial".into())));
        let mut phone = ClipboardSession::start(
            clip.clone(),
            Some(hub.subscribe()),
            ClipboardPeerFeatures {
                images: true,
                text_chunks: false,
            },
            ClipboardPolicy::Phone {
                origin: hub.subscribe().phone_origin(),
                auto_push: false,
            },
            test_limits(),
            true,
        )
        .await
        .unwrap();

        // Local copy happens, but auto_push=false -> not pushed and phone offer wins.
        clip.set(Some(ClipboardItem::Text("unseen-local".into())));
        notify.send_modify(|g| *g += 1);
        let out = phone.next_action(true, false).await;
        assert!(out.frames.is_empty());

        let incoming = phone
            .handle_incoming(
                ClipboardEvent::TextOffer {
                    sequence: 1,
                    text: "from-phone".into(),
                },
                false,
            )
            .await;
        assert!(incoming.frames.is_empty());
        assert_eq!(clip.get(), Some(ClipboardItem::Text("from-phone".into())));

        // Manual push_now still sends current clipboard.
        let (sent, frames) = phone.push_now().await.unwrap();
        assert!(sent);
        assert!(matches!(
            frames.as_slice(),
            [Frame::Clipboard(ClipboardEvent::TextOffer { text, .. })] if text == "from-phone"
        ));
    }

    #[tokio::test]
    async fn pc_echo_suppression_and_local_copy_wins() {
        let (hub, notify) = ClipboardHub::manual();
        let clip = InMemoryClipboard::new(None);
        let mut pc = ClipboardSession::start(
            clip.clone(),
            Some(hub.subscribe()),
            all_features(),
            ClipboardPolicy::Pc {
                withhold_phone: None,
            },
            test_limits(),
            true,
        )
        .await
        .unwrap();

        // Remote apply -> local change notification of same content is suppressed.
        pc.handle_incoming(
            ClipboardEvent::TextOffer {
                sequence: 1,
                text: "synced".into(),
            },
            false,
        )
        .await;
        notify.send_modify(|g| *g += 1);
        pc.next_action(true, false).await;
        let echo = pc.next_action(true, false).await;
        assert!(echo.frames.is_empty());

        // Simultaneous unseen local copy beats incoming offer and offers local back.
        clip.set(Some(ClipboardItem::Text("local-wins".into())));
        let conflict = pc
            .handle_incoming(
                ClipboardEvent::TextOffer {
                    sequence: 2,
                    text: "remote-loses".into(),
                },
                false,
            )
            .await;
        assert_eq!(clip.get(), Some(ClipboardItem::Text("local-wins".into())));
        assert!(matches!(
            conflict.frames.as_slice(),
            [Frame::Clipboard(ClipboardEvent::TextOffer { text, .. })] if text == "local-wins"
        ));
    }
}
