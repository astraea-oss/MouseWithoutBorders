//! What phone sessions share for the media remote: one MPRIS watcher and one
//! artwork cache per receiver. Each session keeps its own player ids,
//! subscription and delivery state (`phone_media`).

use std::{
    collections::{HashSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use edge_media::artwork::{self, ArtCache, Thumbnail};
use tokio::sync::{Notify, watch};

use crate::{
    media_art_fetch::ArtFetcher,
    media_mpris::{self, Mode, MprisHandle, PlayerId},
    phone_players::Publishing,
};

/// A failed bus connection is retried after this long.
const RETRY_AFTER: Duration = Duration::from_secs(30);
const ART_CACHE_ENTRIES: usize = 32;
const ART_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// A player's art for one track. A new track is a new key, so a player that
/// reuses one file for every cover still gets each track's image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArtKey {
    pub player: PlayerId,
    pub track_token: u64,
    pub url: String,
}

pub(crate) enum Art {
    Ready(Arc<Thumbnail>),
    /// Being made; [`MediaHub::art_ready`] changes when it's done.
    Pending,
    /// No usable art.
    None,
}

#[derive(Clone)]
pub(crate) struct MediaHub {
    inner: Arc<Inner>,
}

enum Source {
    SessionBus,
    /// Tests: this watcher, or none.
    #[cfg_attr(not(test), allow(dead_code))]
    Fixed,
}

struct Inner {
    source: Source,
    watcher: tokio::sync::Mutex<(Option<MprisHandle>, Option<Instant>)>,
    /// Sessions whose media page is visible.
    foreground: Mutex<HashSet<u64>>,
    next_token: AtomicU64,
    epochs: AtomicU64,
    art: Mutex<ArtCache<ArtKey>>,
    /// Waiting to be made, oldest first; at most one per player.
    pending: Mutex<VecDeque<ArtKey>>,
    /// Being fetched or decoded now.
    in_flight: Mutex<HashSet<String>>,
    /// Decodes run one at a time.
    decoding: tokio::sync::Mutex<()>,
    /// Set when `[media] fetch_remote_artwork` is on.
    fetcher: Option<ArtFetcher>,
    /// Where phones' own players are published (`None`: nowhere).
    publishing: Option<Publishing>,
    wake: Arc<Notify>,
    ready: watch::Sender<u64>,
}

impl MediaHub {
    /// Watches the session bus once a phone first subscribes. `fetcher`
    /// enables network artwork.
    pub fn new(fetcher: Option<ArtFetcher>) -> Self {
        Self::build(Source::SessionBus, None, fetcher, Publishing::session())
    }

    /// Uses this watcher (or none, as if no bus were available).
    #[cfg(test)]
    pub fn with_watcher(watcher: Option<MprisHandle>) -> Self {
        Self::build(Source::Fixed, watcher, None, None)
    }

    /// Like [`Self::with_watcher`], publishing phones' players here.
    #[cfg(test)]
    pub fn with_publishing(watcher: Option<MprisHandle>, publishing: Publishing) -> Self {
        Self::build(Source::Fixed, watcher, None, Some(publishing))
    }

    fn build(
        source: Source,
        watcher: Option<MprisHandle>,
        fetcher: Option<ArtFetcher>,
        publishing: Option<Publishing>,
    ) -> Self {
        let (ready, _) = watch::channel(0);
        let hub = Self {
            inner: Arc::new(Inner {
                source,
                watcher: tokio::sync::Mutex::new((watcher, None)),
                foreground: Mutex::default(),
                next_token: AtomicU64::new(1),
                epochs: AtomicU64::new(1),
                art: Mutex::new(ArtCache::new(ART_CACHE_ENTRIES, ART_CACHE_BYTES)),
                pending: Mutex::default(),
                in_flight: Mutex::default(),
                decoding: tokio::sync::Mutex::new(()),
                fetcher,
                publishing,
                wake: Arc::new(Notify::new()),
                ready,
            }),
        };
        tokio::spawn(make_thumbnails(
            Arc::downgrade(&hub.inner),
            Arc::clone(&hub.inner.wake),
        ));
        hub
    }

    /// The watcher, starting it if needed. `None` without a session bus.
    pub async fn watcher(&self) -> Option<MprisHandle> {
        let mut slot = self.inner.watcher.lock().await;
        if slot.0.is_none()
            && matches!(self.inner.source, Source::SessionBus)
            && slot.1.is_none_or(|tried| tried.elapsed() >= RETRY_AFTER)
        {
            slot.1 = Some(Instant::now());
            match media_mpris::spawn(self.mode()).await {
                Ok(handle) => slot.0 = Some(handle),
                Err(error) => tracing::warn!(%error, "media players unavailable"),
            }
        }
        slot.0.clone()
    }

    /// Where a phone's own players go, if anywhere.
    pub fn publishing(&self) -> Option<Publishing> {
        self.inner.publishing.clone()
    }

    /// A fresh epoch, unique within this run of the receiver.
    pub fn next_epoch(&self) -> u64 {
        self.inner.epochs.fetch_add(1, Ordering::Relaxed)
    }

    /// Marks a session's media page visible until the guard drops. While any
    /// is, the watcher re-reads positions every two seconds.
    pub fn foreground(&self, watcher: Option<MprisHandle>) -> ForegroundGuard {
        let token = self.inner.next_token.fetch_add(1, Ordering::Relaxed);
        self.inner
            .foreground
            .lock()
            .expect("foreground set")
            .insert(token);
        if let Some(watcher) = &watcher {
            watcher.try_set_mode(Mode::Foreground);
        }
        ForegroundGuard {
            hub: self.clone(),
            token,
            watcher,
        }
    }

    fn mode(&self) -> Mode {
        if self
            .inner
            .foreground
            .lock()
            .expect("foreground set")
            .is_empty()
        {
            Mode::Background
        } else {
            Mode::Foreground
        }
    }

    /// The thumbnail for this track, queueing it if it isn't made yet.
    pub fn art(&self, key: ArtKey) -> Art {
        if let Some(cached) = self.inner.art.lock().expect("art cache").get(&key) {
            return cached.map_or(Art::None, Art::Ready);
        }
        let fetchable = match edge_media::ArtSource::classify(&key.url) {
            edge_media::ArtSource::File(_) | edge_media::ArtSource::Data => true,
            // Network art is opt-in.
            edge_media::ArtSource::Https => self.inner.fetcher.is_some(),
            _ => false,
        };
        if !fetchable {
            return Art::None;
        }
        if self
            .inner
            .in_flight
            .lock()
            .expect("art in flight")
            .contains(&in_flight_key(&key))
        {
            return Art::Pending;
        }
        let mut pending = self.inner.pending.lock().expect("art queue");
        if !pending.contains(&key) {
            // Only the newest track per player is worth making.
            pending.retain(|queued| queued.player != key.player);
            pending.push_back(key);
            self.inner.wake.notify_one();
        }
        Art::Pending
    }

    pub fn art_by_hash(&self, hash: &[u8; 32]) -> Option<Arc<Thumbnail>> {
        self.inner.art.lock().expect("art cache").by_hash(hash)
    }

    /// Changes whenever a thumbnail is finished (or fails).
    pub fn art_ready(&self) -> watch::Receiver<u64> {
        self.inner.ready.subscribe()
    }
}

/// See [`MediaHub::foreground`].
pub(crate) struct ForegroundGuard {
    hub: MediaHub,
    token: u64,
    watcher: Option<MprisHandle>,
}

impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        self.hub
            .inner
            .foreground
            .lock()
            .expect("foreground set")
            .remove(&self.token);
        if let Some(watcher) = &self.watcher {
            watcher.try_set_mode(self.hub.mode());
        }
    }
}

fn in_flight_key(key: &ArtKey) -> String {
    format!("{}\0{}\0{}", key.player, key.track_token, key.url)
}

/// Makes queued thumbnails: local art one at a time, network art up to the
/// fetcher's limit at once, with every decode still one at a time. Stops when
/// the hub is dropped.
async fn make_thumbnails(inner: std::sync::Weak<Inner>, wake: Arc<Notify>) {
    loop {
        let Some(hub) = inner.upgrade() else { return };
        let next = hub.pending.lock().expect("art queue").pop_front();
        let Some(key) = next else {
            drop(hub);
            let wake = wake.notified();
            // Re-check the hub now and then, so a dropped hub ends the task.
            let _ = tokio::time::timeout(Duration::from_secs(60), wake).await;
            continue;
        };
        if hub.art.lock().expect("art cache").get(&key).is_some() {
            continue;
        }
        hub.in_flight
            .lock()
            .expect("art in flight")
            .insert(in_flight_key(&key));
        let remote = matches!(
            edge_media::ArtSource::classify(&key.url),
            edge_media::ArtSource::Https
        );
        if remote {
            tokio::spawn(make_one(hub, key));
        } else {
            make_one(hub, key).await;
        }
    }
}

async fn make_one(hub: Arc<Inner>, key: ArtKey) {
    let url = key.url.clone();
    let bytes = match &hub.fetcher {
        Some(fetcher)
            if matches!(
                edge_media::ArtSource::classify(&url),
                edge_media::ArtSource::Https
            ) =>
        {
            fetcher
                .fetch(&url)
                .await
                .map_err(|error| format!("{error:#}"))
        }
        _ => Ok(Vec::new()),
    };
    let made = match bytes {
        Err(error) => Err(error),
        Ok(fetched) => {
            let _decoding = hub.decoding.lock().await;
            tokio::task::spawn_blocking(move || {
                let bytes = if fetched.is_empty() {
                    artwork::load(&url)?
                } else {
                    fetched
                };
                artwork::thumbnail(&bytes)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|made| made.map_err(|error| error.to_string()))
        }
    };
    let thumbnail = match made {
        Ok(thumbnail) => Some(Arc::new(thumbnail)),
        Err(error) => {
            tracing::debug!(%error, "no artwork for this track");
            None
        }
    };
    hub.in_flight
        .lock()
        .expect("art in flight")
        .remove(&in_flight_key(&key));
    hub.art.lock().expect("art cache").insert(key, thumbnail);
    hub.ready.send_modify(|count| *count += 1);
}
