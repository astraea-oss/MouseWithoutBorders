//! One phone session's media remote (`media-remote-v1`): which players it
//! was told about and under which ids, what state it last got, which artwork
//! it has, and its command rate limit. Owned by the session, so dropping it
//! (on unsubscribe, revocation or disconnect) stops everything for it.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Instant,
};

use edge_media::{
    CommandError, MAX_PLAYERS, PlaybackStatus,
    artwork::Thumbnail,
    wire::{self, RateLimiter},
};
use edge_protocol::{
    Frame, MEDIA_ARTWORK_CHUNK_BYTES, MediaCommandKind, MediaPlayer, MediaPlayerState,
    MediaSubscription, PhoneEvent,
};
use tokio::{sync::watch, task::JoinSet};

use crate::{
    media_hub::{Art, ArtKey, ForegroundGuard, MediaHub},
    media_mpris::{MprisHandle, PlayerId, PlayerView, Snapshot},
};

/// In the background, a position that moved this far from where the phone
/// would have extrapolated it (a seek) is sent; smaller drift isn't.
const BACKGROUND_JUMP_US: u64 = 1_000_000;

struct Sent {
    state: MediaPlayerState,
    /// The position sample it was computed from.
    sampled: Instant,
    at: Instant,
}

struct Outgoing {
    thumbnail: Arc<Thumbnail>,
    offset: usize,
}

pub(crate) struct PhoneMedia {
    hub: MediaHub,
    watcher: Option<MprisHandle>,
    snapshot: Option<watch::Receiver<Arc<Snapshot>>>,
    art_ready: watch::Receiver<u64>,
    epoch: u64,
    foreground: Option<ForegroundGuard>,
    /// Watcher id → this session's id, and back. Never reused.
    ids: HashMap<PlayerId, u64>,
    players: HashMap<u64, PlayerId>,
    next_id: u64,
    /// Watcher ids in the last snapshot sent, in order.
    listed: Vec<PlayerId>,
    /// The suggestion in the last snapshot sent.
    sent_suggestion: Option<u64>,
    sent: HashMap<PlayerId, Sent>,
    outgoing: VecDeque<Outgoing>,
    delivered: HashSet<[u8; 32]>,
    limiter: RateLimiter,
    commands: JoinSet<(u64, Result<(), CommandError>)>,
}

impl PhoneMedia {
    /// Starts for a `Background` or `Foreground` subscription and returns
    /// the first snapshot.
    pub async fn start(hub: MediaHub, mode: MediaSubscription) -> (Self, Vec<Frame>) {
        let watcher = hub.watcher().await;
        let art_ready = hub.art_ready();
        let mut media = Self {
            snapshot: watcher.as_ref().map(MprisHandle::snapshot),
            watcher,
            art_ready,
            epoch: 0,
            foreground: None,
            ids: HashMap::new(),
            players: HashMap::new(),
            next_id: 1,
            listed: Vec::new(),
            sent_suggestion: None,
            sent: HashMap::new(),
            outgoing: VecDeque::new(),
            delivered: HashSet::new(),
            limiter: RateLimiter::default(),
            commands: JoinSet::new(),
            hub,
        };
        let frames = media.subscribe(mode);
        (media, frames)
    }

    /// A new subscription: a fresh epoch and a full snapshot.
    pub fn subscribe(&mut self, mode: MediaSubscription) -> Vec<Frame> {
        self.foreground = match mode {
            MediaSubscription::Foreground => Some(
                self.foreground
                    .take()
                    .unwrap_or_else(|| self.hub.foreground(self.watcher.clone())),
            ),
            _ => None,
        };
        self.epoch = self.hub.next_epoch();
        self.snapshot_frames(Instant::now())
    }

    /// Waits for a player or artwork change, or a finished command, and
    /// returns what to send.
    pub async fn next(&mut self) -> Vec<Frame> {
        enum Woke {
            Changed,
            WatcherStopped,
            Finished(Result<(u64, Result<(), CommandError>), tokio::task::JoinError>),
        }
        let woke = {
            let snapshot = self.snapshot.as_mut();
            let art_ready = &mut self.art_ready;
            let commands = &mut self.commands;
            tokio::select! {
                woke = async {
                    match snapshot {
                        Some(snapshot) => tokio::select! {
                            changed = snapshot.changed() => match changed {
                                Ok(()) => Woke::Changed,
                                Err(_) => Woke::WatcherStopped,
                            },
                            Ok(()) = art_ready.changed() => Woke::Changed,
                        },
                        None => std::future::pending().await,
                    }
                } => woke,
                // An empty set yields `None`, which disables this branch.
                Some(joined) = commands.join_next() => Woke::Finished(joined),
            }
        };
        match woke {
            Woke::Changed => self.update_frames(Instant::now()),
            Woke::WatcherStopped => {
                self.snapshot = None;
                Vec::new()
            }
            Woke::Finished(Ok((request_id, result))) => vec![result_frame(request_id, result)],
            // Commands are only cancelled by `stop`, which awaits them itself.
            Woke::Finished(Err(error)) => {
                tracing::warn!(%error, "media command task failed");
                Vec::new()
            }
        }
    }

    fn current(&self) -> Arc<Snapshot> {
        self.snapshot
            .as_ref()
            .map(|snapshot| Arc::clone(&snapshot.borrow()))
            .unwrap_or_default()
    }

    /// The players offered: up to [`MAX_PLAYERS`], preferring ones that are
    /// playing, then paused, in the watcher's order otherwise.
    fn offered(snapshot: &Snapshot) -> Vec<&PlayerView> {
        let mut players: Vec<&PlayerView> = snapshot.players.iter().collect();
        players.sort_by_key(|player| match player.state.status {
            PlaybackStatus::Playing => 0,
            PlaybackStatus::Paused => 1,
            PlaybackStatus::Stopped => 2,
        });
        players.truncate(MAX_PLAYERS);
        players.sort_by_key(|player| player.id);
        players
    }

    fn snapshot_frames(&mut self, now: Instant) -> Vec<Frame> {
        let snapshot = self.current();
        let offered = Self::offered(&snapshot);
        self.listed = offered.iter().map(|player| player.id).collect();
        self.sent.clear();
        let players = offered
            .iter()
            .map(|player| MediaPlayer {
                player_id: self.id_for(player.id),
                app_name: player.state.app_name.clone(),
            })
            .collect();
        let suggested = snapshot
            .suggested
            .filter(|id| self.listed.contains(id))
            .map(|id| self.id_for(id));
        self.sent_suggestion = suggested;
        let mut frames = vec![Frame::Phone(PhoneEvent::MediaSnapshot {
            epoch: self.epoch,
            players,
            suggested,
        })];
        for player in offered {
            let (state, sampled) = self.wire_state(player, now);
            frames.push(self.state_frame(player.id, state, sampled, now));
        }
        frames
    }

    fn update_frames(&mut self, now: Instant) -> Vec<Frame> {
        let snapshot = self.current();
        let offered = Self::offered(&snapshot);
        let listed: Vec<PlayerId> = offered.iter().map(|player| player.id).collect();
        // A player came or went, or the suggestion moved: a new list, under
        // the same epoch, with every state.
        let suggested = snapshot
            .suggested
            .filter(|id| listed.contains(id))
            .and_then(|id| self.ids.get(&id).copied());
        if listed != self.listed || suggested != self.sent_suggestion {
            return self.snapshot_frames(now);
        }
        let mut frames = Vec::new();
        for player in offered {
            let (state, sampled) = self.wire_state(player, now);
            if self.should_send(player.id, &state, sampled, now) {
                frames.push(self.state_frame(player.id, state, sampled, now));
            }
        }
        frames
    }

    fn id_for(&mut self, player: PlayerId) -> u64 {
        if let Some(id) = self.ids.get(&player) {
            return *id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.ids.insert(player, id);
        self.players.insert(id, player);
        id
    }

    fn wire_state(&mut self, player: &PlayerView, now: Instant) -> (MediaPlayerState, Instant) {
        let art_hash = player.state.metadata.art_url.clone().and_then(|url| {
            match self.hub.art(ArtKey {
                player: player.id,
                track_token: player.state.track_token,
                url,
            }) {
                Art::Ready(thumbnail) => {
                    let hash = thumbnail.hash;
                    self.queue_art(thumbnail);
                    Some(hash)
                }
                Art::Pending | Art::None => None,
            }
        });
        let id = self.id_for(player.id);
        (
            wire::player_state(id, &player.state, art_hash, now),
            player.state.position.sampled,
        )
    }

    fn should_send(
        &self,
        player: PlayerId,
        state: &MediaPlayerState,
        sampled: Instant,
        now: Instant,
    ) -> bool {
        let Some(sent) = self.sent.get(&player) else {
            return true;
        };
        let without_position = |state: &MediaPlayerState| MediaPlayerState {
            position_us: 0,
            ..state.clone()
        };
        if without_position(&sent.state) != without_position(state) {
            return true;
        }
        if sampled == sent.sampled {
            return false;
        }
        if self.foreground.is_some() {
            // The page is visible: every fresh reading corrects drift.
            return true;
        }
        let expected = if sent.state.status == edge_protocol::MediaPlaybackStatus::Playing {
            let elapsed = now.saturating_duration_since(sent.at).as_micros() as u64;
            sent.state.position_us + elapsed * u64::from(sent.state.rate_permille) / 1000
        } else {
            sent.state.position_us
        };
        state.position_us.abs_diff(expected) > BACKGROUND_JUMP_US
    }

    fn state_frame(
        &mut self,
        player: PlayerId,
        state: MediaPlayerState,
        sampled: Instant,
        now: Instant,
    ) -> Frame {
        self.sent.insert(
            player,
            Sent {
                state: state.clone(),
                sampled,
                at: now,
            },
        );
        Frame::Phone(PhoneEvent::MediaState {
            epoch: self.epoch,
            state,
        })
    }

    fn queue_art(&mut self, thumbnail: Arc<Thumbnail>) {
        let queued = self
            .outgoing
            .iter()
            .any(|outgoing| outgoing.thumbnail.hash == thumbnail.hash);
        if !queued && !self.delivered.contains(&thumbnail.hash) {
            self.outgoing.push_back(Outgoing {
                thumbnail,
                offset: 0,
            });
        }
    }

    /// The phone lost a thumbnail: send it again if it's still cached.
    pub fn resend_art(&mut self, hash: &[u8; 32]) {
        if let Some(thumbnail) = self.hub.art_by_hash(hash) {
            self.delivered.remove(hash);
            self.queue_art(thumbnail);
        }
    }

    pub fn has_art_to_send(&self) -> bool {
        !self.outgoing.is_empty()
    }

    /// The next artwork chunk; sent one between other frames.
    pub fn next_art_chunk(&mut self) -> Option<Frame> {
        let outgoing = self.outgoing.front_mut()?;
        let jpeg = &outgoing.thumbnail.jpeg;
        let end = (outgoing.offset + MEDIA_ARTWORK_CHUNK_BYTES).min(jpeg.len());
        let frame = Frame::Phone(PhoneEvent::MediaArtwork {
            hash: outgoing.thumbnail.hash,
            offset: outgoing.offset as u32,
            total_bytes: jpeg.len() as u32,
            bytes: jpeg[outgoing.offset..end].to_vec(),
        });
        outgoing.offset = end;
        if end == jpeg.len() {
            let done = self.outgoing.pop_front().expect("front exists");
            self.delivered.insert(done.thumbnail.hash);
        }
        Some(frame)
    }

    /// Starts a command. Returns a result frame right away if it's refused
    /// before reaching the player.
    pub fn command(
        &mut self,
        request_id: u64,
        player_id: u64,
        command: MediaCommandKind,
        now: Instant,
    ) -> Option<Frame> {
        if !self.limiter.allow(now) {
            return Some(result_frame(request_id, Err(CommandError::RateLimited)));
        }
        let (Some(watcher), Some(&player)) = (&self.watcher, self.players.get(&player_id)) else {
            return Some(result_frame(request_id, Err(CommandError::UnknownPlayer)));
        };
        let watcher = watcher.clone();
        self.commands.spawn(async move {
            let result = watcher.command(player, wire::command(command)).await;
            (request_id, result)
        });
        None
    }

    /// Stops everything for this session: no command task is still running
    /// when this returns, and queued artwork is gone with `self`.
    pub async fn stop(mut self) {
        self.commands.abort_all();
        while self.commands.join_next().await.is_some() {}
    }
}

pub(crate) fn result_frame(request_id: u64, result: Result<(), CommandError>) -> Frame {
    Frame::Phone(PhoneEvent::MediaCommandResult {
        request_id,
        error: result.err().map(wire::command_error),
    })
}
