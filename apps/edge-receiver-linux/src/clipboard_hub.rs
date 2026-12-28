//! One Wayland clipboard watcher shared by every session.
//!
//! Sessions keep their own per-peer clipboard state (sequence numbers, image
//! transfers, and the record of what that peer has already seen, which stops
//! echoes) and subscribe here for change notifications. The watcher outlives
//! sessions, so peers connecting and disconnecting don't restart it.
//!
//! The hub also remembers what a phone last put on the clipboard, so PC
//! sessions can hold it back when phone content mustn't reach other PCs.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use edge_clipboard::ClipboardContentId;
use tokio::sync::watch;

use crate::AbortOnDropTask;

/// Number of recently applied phone clipboard IDs kept protected so
/// overlapping writes that finish out of order cannot unmask each other.
const RECENT_PHONE_ORIGINS: usize = 4;

#[derive(Default)]
struct PhoneOriginState {
    recent: VecDeque<ClipboardContentId>,
    pending: Vec<ClipboardContentId>,
}

/// The content a phone most recently wrote (or is currently writing) to the
/// local clipboard, so PC sessions withhold it even across overlapping or
/// failed writes.
#[derive(Clone, Default)]
pub(crate) struct PhoneOrigin(Arc<Mutex<PhoneOriginState>>);

/// RAII guard for an in-flight phone clipboard write.
///
/// Calling [`PendingPhoneWrite::commit`] records the content in `recent`
/// after the Wayland write succeeds. Dropping always removes the pending
/// entry while keeping previously committed phone content protected.
pub(crate) struct PendingPhoneWrite {
    origin: PhoneOrigin,
    id: ClipboardContentId,
}

impl PendingPhoneWrite {
    pub fn commit(self) {
        let mut state = self.origin.0.lock().unwrap_or_else(|p| p.into_inner());
        state.recent.retain(|entry| entry != &self.id);
        state.recent.push_back(self.id);
        while state.recent.len() > RECENT_PHONE_ORIGINS {
            state.recent.pop_front();
        }
        // `Drop` removes `self.id` from `pending`.
    }
}

impl Drop for PendingPhoneWrite {
    fn drop(&mut self) {
        let mut state = self.origin.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = state.pending.iter().position(|entry| entry == &self.id) {
            state.pending.swap_remove(pos);
        }
    }
}

impl PhoneOrigin {
    /// Marks `id` as pending before writing to the system clipboard.
    pub fn begin_write(&self, id: ClipboardContentId) -> PendingPhoneWrite {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state.pending.push(id);
        PendingPhoneWrite {
            origin: self.clone(),
            id,
        }
    }

    pub fn is_from_phone(&self, id: &ClipboardContentId) -> bool {
        let state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state.recent.contains(id) || state.pending.contains(id)
    }
}

pub(crate) struct ClipboardHub {
    changes: watch::Receiver<u64>,
    origin: PhoneOrigin,
    _task: AbortOnDropTask,
}

impl ClipboardHub {
    pub fn spawn() -> Self {
        let (sender, changes) = watch::channel(0_u64);
        let task = tokio::spawn(async move {
            // The watcher restarts `wl-paste` itself; it only ends if its task
            // dies, in which case start a fresh one.
            loop {
                let mut watcher = edge_linux_input::spawn_clipboard_change_watcher();
                while watcher.recv().await.is_some() {
                    sender.send_modify(|generation| *generation = generation.wrapping_add(1));
                }
                tracing::warn!("Wayland clipboard watcher stopped; restarting");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });
        Self {
            changes,
            origin: PhoneOrigin::default(),
            _task: AbortOnDropTask(task),
        }
    }

    /// Changes after this call. Bursts between two reads arrive as one
    /// notification, as they did with a per-session watcher.
    pub fn subscribe(&self) -> ClipboardChanges {
        let mut changes = self.changes.clone();
        changes.mark_unchanged();
        ClipboardChanges {
            changes,
            origin: self.origin.clone(),
        }
    }
}

pub(crate) struct ClipboardChanges {
    changes: watch::Receiver<u64>,
    origin: PhoneOrigin,
}

impl ClipboardChanges {
    /// Waits for the next clipboard change. `false` means the hub is gone.
    pub async fn changed(&mut self) -> bool {
        self.changes.changed().await.is_ok()
    }

    /// Another subscription to the same hub, starting from now.
    pub fn resubscribe(&self) -> Self {
        let mut changes = self.changes.clone();
        changes.mark_unchanged();
        Self {
            changes,
            origin: self.origin.clone(),
        }
    }

    pub fn phone_origin(&self) -> PhoneOrigin {
        self.origin.clone()
    }
}

#[cfg(test)]
impl ClipboardHub {
    /// A hub driven by the test instead of `wl-paste`.
    pub(crate) fn manual() -> (Self, watch::Sender<u64>) {
        let (sender, changes) = watch::channel(0_u64);
        let hub = Self {
            changes,
            origin: PhoneOrigin::default(),
            _task: AbortOnDropTask(tokio::spawn(std::future::pending())),
        };
        (hub, sender)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time;

    use super::*;

    async fn notified(changes: &mut ClipboardChanges) -> bool {
        time::timeout(Duration::from_millis(200), changes.changed())
            .await
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn every_subscriber_sees_a_change() {
        let (hub, sender) = ClipboardHub::manual();
        let mut first = hub.subscribe();
        let mut second = hub.subscribe();

        sender.send_modify(|generation| *generation += 1);

        assert!(notified(&mut first).await);
        assert!(notified(&mut second).await);
    }

    #[tokio::test]
    async fn new_subscribers_ignore_earlier_changes() {
        let (hub, sender) = ClipboardHub::manual();
        sender.send_modify(|generation| *generation += 1);

        let mut late = hub.subscribe();

        assert!(!notified(&mut late).await);
    }

    #[tokio::test]
    async fn a_burst_of_changes_is_one_notification() {
        let (hub, sender) = ClipboardHub::manual();
        let mut changes = hub.subscribe();
        for _ in 0..5 {
            sender.send_modify(|generation| *generation += 1);
        }

        assert!(notified(&mut changes).await);
        assert!(!notified(&mut changes).await);
    }

    #[tokio::test]
    async fn subscribers_learn_when_the_hub_is_gone() {
        let (hub, sender) = ClipboardHub::manual();
        let mut changes = hub.subscribe();
        drop(sender);

        assert!(!changes.changed().await);
    }

    #[test]
    fn subscribers_share_the_phone_origin() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let (hub, _sender) = ClipboardHub::manual();
        let phone = hub.subscribe();
        let pc = hub.subscribe().resubscribe();
        let copied = ClipboardContentId::Text([7; 32]);

        phone.phone_origin().begin_write(copied).commit();

        assert!(pc.phone_origin().is_from_phone(&copied));
        assert!(
            !pc.phone_origin()
                .is_from_phone(&ClipboardContentId::Text([8; 32]))
        );
    }

    #[test]
    fn pending_write_protects_both_previous_and_incoming_and_survives_failure() {
        let origin = PhoneOrigin::default();
        let first = ClipboardContentId::Text([1; 32]);
        let second = ClipboardContentId::Text([2; 32]);

        origin.begin_write(first).commit();
        assert!(origin.is_from_phone(&first));

        // While a second write is in flight, both the previous and pending IDs
        // are protected from concurrent PC reads.
        let pending = origin.begin_write(second);
        assert!(origin.is_from_phone(&first));
        assert!(origin.is_from_phone(&second));

        // Dropping the pending guard (e.g., failed Wayland write) removes
        // `second` while keeping `first` protected.
        drop(pending);
        assert!(origin.is_from_phone(&first));
        assert!(!origin.is_from_phone(&second));

        // Overlapping successful commits that finish out of order keep both protected.
        let pending_a = origin.begin_write(first);
        let pending_b = origin.begin_write(second);
        pending_b.commit();
        pending_a.commit();
        assert!(origin.is_from_phone(&first));
        assert!(origin.is_from_phone(&second));
    }
}
