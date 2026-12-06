//! The receiving side of one peer's transfers: checks offers, writes chunks
//! to partial files within credit, verifies and publishes each file, and
//! keeps the durable records that make a repeated offer safe.
//!
//! Publication (plan, "Publication transaction"): fsync the partial and its
//! directory; save **publishing** with the intended name and the partial's
//! identity; rename without replacing; fsync the download directory; save
//! **committed**; only then report `FileResult`. [`Receiver::new`] reconciles
//! any publication a crash interrupted.

use std::collections::VecDeque;

use edge_protocol::{
    FileCancelReason, FileDecisionOutcome, FileOutcome, FileRejection, FilesMode, Frame,
    ManifestEntry, PhoneEvent, ReplayEntry, ReplayState,
};
use sha2::{Digest, Sha256};

use crate::{
    manifest::{self, Limits, ManifestError},
    names,
    records::{EntryRecord, Receipts, TransferRecord},
    storage::Storage,
};

/// The most credit outstanding, and how much is returned at a time.
pub const CREDIT_WINDOW: u64 = 4 * 1024 * 1024;
pub const CREDIT_BATCH: u64 = 1024 * 1024;
/// Offers waiting behind the active transfer.
pub const MAX_QUEUED_OFFERS: usize = 8;
/// An unanswered offer is declined after this.
pub const ASK_TIMEOUT_MS: u64 = 120_000;
/// No chunk for this long cancels the transfer (not the session).
pub const STALL_MS: u64 = 30_000;
/// Partial files are kept this long, and at most this much in total.
pub const PARTIAL_MAX_AGE_MS: u64 = 24 * 3600 * 1000;
pub const PARTIAL_MAX_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Names tried when the intended one is taken.
const MAX_NAME_ATTEMPTS: u32 = 1000;

/// What the UI hears about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    /// Waiting for a person to accept or decline.
    Offered {
        transfer_id: [u8; 16],
        files: Vec<(String, u64)>,
        total_bytes: u64,
    },
    Accepted {
        transfer_id: [u8; 16],
        /// (name, size) as offered, in order: files arrive in this order.
        files: Vec<(String, u64)>,
        total_bytes: u64,
    },
    Progress {
        transfer_id: [u8; 16],
        received: u64,
        total_bytes: u64,
    },
    /// A file was published under `name`.
    Saved {
        transfer_id: [u8; 16],
        index: u32,
        name: String,
        /// As the sender described it.
        mime: String,
        /// An identical file was already there (named `name`); it was kept
        /// and nothing new was saved.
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

#[derive(Debug, Clone)]
pub struct Config {
    pub limits: Limits,
    pub mode: FilesMode,
}

#[derive(Debug, Clone)]
struct Offer {
    transfer_id: [u8; 16],
    file_count: u32,
    total_bytes: u64,
    manifest: [u8; 32],
    entries: Vec<ManifestEntry>,
    /// When a person was asked.
    asked_ms: u64,
}

struct Current {
    index: u32,
    offset: u64,
    hasher: Sha256,
}

struct Active {
    offer: Offer,
    current: Option<Current>,
    /// Credit granted and bytes received, over the whole transfer.
    granted: u64,
    received: u64,
    /// Written since credit was last returned.
    unreturned: u64,
    /// Last file index started, so files go in order.
    last_index: Option<u32>,
    last_activity_ms: u64,
}

pub struct Receiver<S: Storage> {
    storage: S,
    peer: String,
    config: Config,
    receipts: Receipts,
    assembling: Option<Offer>,
    asking: Option<Offer>,
    queue: VecDeque<Offer>,
    active: Option<Active>,
    /// Keep an existing identical file instead of saving another copy.
    dedupe: bool,
    /// The sender understands `FileOutcome::Duplicate`.
    report_duplicates: bool,
}

fn peer_hex(peer: &str) -> String {
    peer.chars().filter(char::is_ascii_hexdigit).collect()
}

fn partial_key(peer: &str, transfer_id: [u8; 16], index: u32) -> String {
    format!("{}-{}-{index}", peer_hex(peer), hex::encode(transfer_id))
}

/// (peer hex, transfer hex, index) from a partial's name.
fn parse_key(key: &str) -> Option<(&str, &str, u32)> {
    let (rest, index) = key.rsplit_once('-')?;
    let (peer, transfer) = rest.rsplit_once('-')?;
    Some((peer, transfer, index.parse().ok()?))
}

impl<S: Storage> Receiver<S> {
    /// Loads the records, finishes any interrupted publication, and expires
    /// old partials.
    pub fn new(mut storage: S, peer: &str, config: Config, now_ms: u64) -> std::io::Result<Self> {
        let receipts = Receipts::load(&mut storage)?;
        let mut receiver = Self {
            storage,
            peer: peer.into(),
            config,
            receipts,
            assembling: None,
            asking: None,
            queue: VecDeque::new(),
            active: None,
            dedupe: false,
            report_duplicates: false,
        };
        receiver.recover()?;
        receiver.expire_partials(now_ms)?;
        Ok(receiver)
    }

    pub fn storage(&self) -> &S {
        &self.storage
    }

    pub fn into_storage(self) -> S {
        self.storage
    }

    /// Keeps an identical file that's already in the download directory
    /// instead of saving another copy; `report` when the sender understands
    /// `FileOutcome::Duplicate` (otherwise it hears `Committed`).
    pub fn set_dedupe(&mut self, dedupe: bool, report: bool) {
        self.dedupe = dedupe;
        self.report_duplicates = report;
    }

    pub fn set_config(&mut self, config: Config) {
        self.config = config;
    }

    /// The transfer being received, if any.
    pub fn active(&self) -> Option<[u8; 16]> {
        self.active.as_ref().map(|active| active.offer.transfer_id)
    }

    /// Reconciles every entry left **publishing** by a crash.
    fn recover(&mut self) -> std::io::Result<()> {
        let records: Vec<TransferRecord> = self.receipts.all().cloned().collect();
        for mut record in records {
            let mut changed = false;
            let transfer_id: [u8; 16] = match hex::decode(&record.transfer_id)
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
            {
                Some(id) => id,
                None => continue,
            };
            let entries: Vec<(u32, EntryRecord)> = record
                .entries
                .iter()
                .map(|(i, e)| (*i, e.clone()))
                .collect();
            for (index, entry) in entries {
                let EntryRecord::Publishing {
                    name,
                    file_id,
                    sha256,
                    size,
                } = entry
                else {
                    continue;
                };
                let key = partial_key(&record.peer, transfer_id, index);
                // Ours if a candidate name holds the recorded identity; an
                // unrelated file that took a name is never claimed.
                let mut found = None;
                for n in 0..MAX_NAME_ATTEMPTS {
                    let candidate = names::numbered(&name, n);
                    if self.storage.published(&candidate)?.as_deref() == Some(file_id.as_str()) {
                        found = Some(candidate);
                        break;
                    }
                }
                let committed = |display_name: String, moved: bool| EntryRecord::Committed {
                    display_name,
                    size,
                    sha256: sha256.clone(),
                    committed_ms: record.created_ms,
                    moved,
                    duplicate: false,
                };
                if let Some(display_name) = found {
                    // The partial name may still link the same file.
                    self.storage.remove_partial(&key)?;
                    record.entries.insert(index, committed(display_name, false));
                } else if let Some((_, partial_id)) = self.storage.partial(&key)? {
                    let intact = partial_id == file_id
                        && hex::encode(self.hash_partial(&key, size)?) == sha256;
                    if intact {
                        let display_name = self.publish_partial(&key, &name)?;
                        record.entries.insert(index, committed(display_name, false));
                    } else {
                        self.storage.remove_partial(&key)?;
                        record.entries.remove(&index);
                    }
                } else {
                    // The barriers make this mean: published, then moved or
                    // deleted by the user.
                    record.entries.insert(index, committed(name.clone(), true));
                }
                changed = true;
            }
            if changed {
                self.receipts.save(&mut self.storage, record)?;
            }
        }
        Ok(())
    }

    /// Removes partials with no record, older than a day, or beyond the
    /// total size limit (oldest first).
    pub fn expire_partials(&mut self, now_ms: u64) -> std::io::Result<()> {
        let active_key = self.active.as_ref().and_then(|active| {
            active
                .current
                .as_ref()
                .map(|current| partial_key(&self.peer, active.offer.transfer_id, current.index))
        });
        let mut live = Vec::new();
        for key in self.storage.list_partials()? {
            if Some(&key) == active_key.as_ref() {
                continue;
            }
            let started = self.partial_started(&key);
            match started {
                Some(started) if now_ms.saturating_sub(started) < PARTIAL_MAX_AGE_MS => {
                    let size = self.storage.partial(&key)?.map_or(0, |(size, _)| size);
                    live.push((started, key, size));
                }
                _ => self.drop_partial(&key)?,
            }
        }
        live.sort();
        let mut total: u64 = live.iter().map(|(_, _, size)| size).sum();
        for (_, key, size) in live {
            if total <= PARTIAL_MAX_BYTES {
                break;
            }
            self.drop_partial(&key)?;
            total -= size;
        }
        Ok(())
    }

    /// When the partial named `key` was started, from its record.
    fn partial_started(&self, key: &str) -> Option<u64> {
        let (peer, transfer, index) = parse_key(key)?;
        self.receipts
            .all()
            .find(|record| record.transfer_id == transfer && peer_hex(&record.peer) == peer)
            .and_then(|record| match record.entries.get(&index) {
                Some(EntryRecord::Partial { started_ms }) => Some(*started_ms),
                _ => None,
            })
    }

    fn drop_partial(&mut self, key: &str) -> std::io::Result<()> {
        self.storage.remove_partial(key)?;
        let Some((peer, transfer, index)) = parse_key(key) else {
            return Ok(());
        };
        let record = self
            .receipts
            .all()
            .find(|record| record.transfer_id == transfer && peer_hex(&record.peer) == peer)
            .cloned();
        if let Some(mut record) = record
            && matches!(
                record.entries.get(&index),
                Some(EntryRecord::Partial { .. })
            )
        {
            record.entries.remove(&index);
            self.receipts.save(&mut self.storage, record)?;
        }
        Ok(())
    }

    fn hash_partial(&mut self, key: &str, len: u64) -> std::io::Result<[u8; 32]> {
        let mut hasher = Sha256::new();
        let mut buf = vec![0; 256 * 1024];
        let mut offset = 0;
        while offset < len {
            let want = ((len - offset) as usize).min(buf.len());
            let read = self.storage.read_partial(key, offset, &mut buf[..want])?;
            if read == 0 {
                break;
            }
            hasher.update(&buf[..read]);
            offset += read as u64;
        }
        Ok(hasher.finalize().into())
    }

    /// Renames the partial to the first free variant of `name` and makes it
    /// durable. Returns the name used.
    fn publish_partial(&mut self, key: &str, name: &str) -> std::io::Result<String> {
        for n in 0..MAX_NAME_ATTEMPTS {
            let candidate = names::numbered(name, n);
            if self.storage.publish(key, &candidate)? {
                self.storage.sync_download_dir()?;
                return Ok(candidate);
            }
        }
        Err(std::io::Error::other("no free name"))
    }

    /// Handles a frame from the sender.
    pub fn handle(&mut self, event: PhoneEvent, now_ms: u64) -> Vec<Out> {
        match event {
            PhoneEvent::FileOfferStart {
                transfer_id,
                file_count,
                total_bytes,
                manifest_sha256,
            } => {
                self.assembling = Some(Offer {
                    transfer_id,
                    file_count,
                    total_bytes,
                    manifest: manifest_sha256,
                    entries: Vec::new(),
                    asked_ms: now_ms,
                });
                Vec::new()
            }
            PhoneEvent::FileOfferPage {
                transfer_id,
                entries,
            } => {
                if let Some(offer) = self
                    .assembling
                    .as_mut()
                    .filter(|offer| offer.transfer_id == transfer_id)
                {
                    // Never hold more than the offer claims (or the limit).
                    let cap = offer.file_count.min(self.config.limits.max_batch_files) as usize + 1;
                    offer.entries.extend(entries);
                    offer.entries.truncate(cap);
                }
                Vec::new()
            }
            PhoneEvent::FileOfferEnd { transfer_id } => match self.assembling.take() {
                Some(offer) if offer.transfer_id == transfer_id => self.offered(offer, now_ms),
                _ => vec![reject(transfer_id, FileRejection::BadManifest)],
            },
            PhoneEvent::FileChunk {
                transfer_id,
                index,
                offset,
                bytes,
            } => self.chunk(transfer_id, index, offset, &bytes, now_ms),
            PhoneEvent::FileDone {
                transfer_id,
                index,
                sha256,
            } => self.done(transfer_id, index, sha256, now_ms),
            PhoneEvent::FileCancel {
                transfer_id,
                reason,
            } => {
                self.forget(transfer_id);
                vec![Out::Update(Update::Failed {
                    transfer_id,
                    reason: format!("cancelled by the sender ({reason:?})"),
                })]
                .into_iter()
                .chain(self.next_offer(now_ms))
                .collect()
            }
            PhoneEvent::FileProbe { nonce } => {
                vec![Out::Send(Frame::Phone(PhoneEvent::FileProbeAck { nonce }))]
            }
            _ => Vec::new(),
        }
    }

    /// Drops a transfer everywhere it may be waiting; its partials stay for a
    /// resume.
    fn forget(&mut self, transfer_id: [u8; 16]) {
        if self
            .active
            .as_ref()
            .is_some_and(|a| a.offer.transfer_id == transfer_id)
        {
            self.active = None;
        }
        if self
            .asking
            .as_ref()
            .is_some_and(|o| o.transfer_id == transfer_id)
        {
            self.asking = None;
        }
        self.queue.retain(|offer| offer.transfer_id != transfer_id);
    }

    fn offered(&mut self, offer: Offer, now_ms: u64) -> Vec<Out> {
        let id = offer.transfer_id;
        if let Err(error) = manifest::check(
            &offer.entries,
            offer.file_count,
            offer.total_bytes,
            &offer.manifest,
            self.config.limits,
        ) {
            let reason = match error {
                ManifestError::TooLarge | ManifestError::TooManyFiles => FileRejection::TooLarge,
                _ => FileRejection::BadManifest,
            };
            return vec![reject(id, reason)];
        }
        // A repeated offer: resume with the same manifest, never another.
        if let Some(record) = self.receipts.get(&self.peer, id) {
            if record.manifest_sha256 != hex::encode(offer.manifest) {
                return vec![reject(id, FileRejection::BadManifest)];
            }
            if self
                .active
                .as_ref()
                .is_some_and(|a| a.offer.transfer_id == id)
            {
                self.active = None;
            }
        }
        if self.active.is_some() || self.asking.is_some() {
            if self.queue.len() >= MAX_QUEUED_OFFERS {
                return vec![reject(id, FileRejection::Busy)];
            }
            self.queue.push_back(offer);
            return Vec::new();
        }
        self.consider(offer, now_ms)
    }

    /// Decides an offer now that nothing else is running.
    fn consider(&mut self, mut offer: Offer, now_ms: u64) -> Vec<Out> {
        let id = offer.transfer_id;
        let repeated = self.receipts.get(&self.peer, id).is_some();
        if !repeated {
            match self.receipts.make_room(&mut self.storage, now_ms) {
                Ok(true) => {}
                Ok(false) => return vec![reject(id, FileRejection::Busy)],
                Err(_) => return vec![reject(id, FileRejection::Busy)],
            }
            match self.storage.prepare().and_then(|()| self.storage.space()) {
                Ok((free, disk)) => {
                    let reserve = (1024 * 1024 * 1024_u64).min(disk / 20);
                    if offer.total_bytes.saturating_add(reserve) > free {
                        return vec![reject(id, FileRejection::NoSpace)];
                    }
                }
                Err(_) => return vec![reject(id, FileRejection::NoSpace)],
            }
        }
        if repeated || self.config.mode == FilesMode::AutoAccept {
            return self.accept(offer, now_ms);
        }
        offer.asked_ms = now_ms;
        let update = Update::Offered {
            transfer_id: id,
            files: offer
                .entries
                .iter()
                .map(|e| (e.name.clone(), e.size))
                .collect(),
            total_bytes: offer.total_bytes,
        };
        self.asking = Some(offer);
        vec![Out::Update(update)]
    }

    /// A person's answer to an offer.
    pub fn decide(&mut self, transfer_id: [u8; 16], accept: bool, now_ms: u64) -> Vec<Out> {
        let Some(offer) = self
            .asking
            .take_if(|offer| offer.transfer_id == transfer_id)
        else {
            return Vec::new();
        };
        if accept {
            self.accept(offer, now_ms)
        } else {
            self.refused(transfer_id, FileRejection::Declined, now_ms)
        }
    }

    /// Answers the offer waiting for a person without one: `CannotAsk` when
    /// there's no way to ask (notifications are off on the phone).
    pub fn refuse(
        &mut self,
        transfer_id: [u8; 16],
        reason: FileRejection,
        now_ms: u64,
    ) -> Vec<Out> {
        if self
            .asking
            .take_if(|offer| offer.transfer_id == transfer_id)
            .is_none()
        {
            return Vec::new();
        }
        self.refused(transfer_id, reason, now_ms)
    }

    fn refused(&mut self, transfer_id: [u8; 16], reason: FileRejection, now_ms: u64) -> Vec<Out> {
        let mut out = vec![reject(transfer_id, reason)];
        out.extend(self.next_offer(now_ms));
        out
    }

    fn accept(&mut self, offer: Offer, now_ms: u64) -> Vec<Out> {
        let id = offer.transfer_id;
        let existing = self.receipts.get(&self.peer, id).cloned();
        let mut out = Vec::new();
        let mut replay = Vec::new();
        match existing {
            Some(record) => {
                for entry in &offer.entries {
                    let key = partial_key(&self.peer, id, entry.index);
                    let state = match record.entries.get(&entry.index) {
                        Some(EntryRecord::Committed { display_name, .. }) => {
                            ReplayState::Committed {
                                display_name: display_name.clone(),
                            }
                        }
                        Some(EntryRecord::Partial { .. }) => {
                            // Durable before it's advertised.
                            match self.storage.partial(&key) {
                                Ok(Some((len, _)))
                                    if len <= entry.size
                                        && self.storage.sync_partial(&key).is_ok() =>
                                {
                                    ReplayState::ResumeAt { offset: len }
                                }
                                _ => ReplayState::Start,
                            }
                        }
                        _ => ReplayState::Start,
                    };
                    replay.push(ReplayEntry {
                        index: entry.index,
                        state,
                    });
                }
            }
            None => {
                let record = TransferRecord::new(&self.peer, id, offer.manifest, now_ms);
                if self.receipts.save(&mut self.storage, record).is_err() {
                    return vec![reject(id, FileRejection::NoSpace)];
                }
            }
        }
        out.push(Out::Send(Frame::Phone(PhoneEvent::FileDecision {
            transfer_id: id,
            outcome: FileDecisionOutcome::Accepted,
        })));
        if !replay.is_empty() {
            out.extend(
                manifest::replay_pages(id, &replay)
                    .into_iter()
                    .map(Out::Send),
            );
        }
        out.push(Out::Send(Frame::Phone(PhoneEvent::FileReplayEnd {
            transfer_id: id,
        })));
        out.push(Out::Send(Frame::Phone(PhoneEvent::FileCredit {
            transfer_id: id,
            bytes: CREDIT_WINDOW,
        })));
        out.push(Out::Update(Update::Accepted {
            transfer_id: id,
            files: offer
                .entries
                .iter()
                .map(|e| (e.name.clone(), e.size))
                .collect(),
            total_bytes: offer.total_bytes,
        }));
        let all_committed = replay
            .iter()
            .all(|entry| matches!(entry.state, ReplayState::Committed { .. }))
            && !offer.entries.is_empty()
            && replay.len() == offer.entries.len();
        self.active = Some(Active {
            offer,
            current: None,
            granted: CREDIT_WINDOW,
            received: 0,
            unreturned: 0,
            last_index: None,
            last_activity_ms: now_ms,
        });
        if all_committed {
            out.extend(self.finish(id, now_ms));
        }
        out
    }

    fn chunk(
        &mut self,
        id: [u8; 16],
        index: u32,
        offset: u64,
        bytes: &[u8],
        now_ms: u64,
    ) -> Vec<Out> {
        match self.write_chunk(id, index, offset, bytes, now_ms) {
            Ok(out) => out,
            Err(reason) => self.abort(id, reason, now_ms),
        }
    }

    /// Writes one chunk. Errors cancel the transfer.
    fn write_chunk(
        &mut self,
        id: [u8; 16],
        index: u32,
        offset: u64,
        bytes: &[u8],
        now_ms: u64,
    ) -> Result<Vec<Out>, FileCancelReason> {
        let peer = self.peer.clone();
        let Some(active) = self.active.as_mut().filter(|a| a.offer.transfer_id == id) else {
            return Ok(Vec::new());
        };
        let entry = active
            .offer
            .entries
            .get(index as usize)
            .cloned()
            .ok_or(FileCancelReason::ProtocolError)?;
        if active.received + bytes.len() as u64 > active.granted {
            return Err(FileCancelReason::ProtocolError);
        }
        let key = partial_key(&peer, id, index);
        let starting = active
            .current
            .as_ref()
            .is_none_or(|current| current.index != index);
        if starting {
            if active.current.is_some() || active.last_index.is_some_and(|last| index <= last) {
                return Err(FileCancelReason::ProtocolError);
            }
            let current = self.open_file(id, &entry, offset, now_ms)?;
            let active = self.active.as_mut().expect("checked");
            active.current = Some(current);
            active.last_index = Some(index);
        }
        let active = self.active.as_mut().expect("checked");
        let current = active.current.as_mut().expect("set above");
        if offset != current.offset || offset + bytes.len() as u64 > entry.size {
            return Err(FileCancelReason::ProtocolError);
        }
        if let Err(error) = self.storage.write_partial(&key, offset, bytes) {
            let _ = self.storage.remove_partial(&key);
            return Err(if error.raw_os_error() == Some(28) {
                FileCancelReason::NoSpace
            } else {
                FileCancelReason::WriteFailed
            });
        }
        let active = self.active.as_mut().expect("checked");
        let current = active.current.as_mut().expect("set above");
        current.hasher.update(bytes);
        current.offset += bytes.len() as u64;
        active.received += bytes.len() as u64;
        active.unreturned += bytes.len() as u64;
        active.last_activity_ms = now_ms;
        let mut out = vec![Out::Update(Update::Progress {
            transfer_id: id,
            received: active.received,
            total_bytes: active.offer.total_bytes,
        })];
        if active.unreturned >= CREDIT_BATCH {
            out.push(self.return_credit());
        }
        Ok(out)
    }

    fn return_credit(&mut self) -> Out {
        let active = self.active.as_mut().expect("active");
        let bytes = std::mem::take(&mut active.unreturned);
        active.granted += bytes;
        Out::Send(Frame::Phone(PhoneEvent::FileCredit {
            transfer_id: active.offer.transfer_id,
            bytes,
        }))
    }

    /// Starts writing a file at `offset`: a fresh partial at 0, or an
    /// existing one of exactly that length, rehashed.
    fn open_file(
        &mut self,
        id: [u8; 16],
        entry: &ManifestEntry,
        offset: u64,
        now_ms: u64,
    ) -> Result<Current, FileCancelReason> {
        let key = partial_key(&self.peer, id, entry.index);
        let existing = self
            .storage
            .partial(&key)
            .map_err(|_| FileCancelReason::WriteFailed)?;
        let mut hasher = Sha256::new();
        match (&existing, offset) {
            (Some((len, _)), offset) if offset > 0 && *len >= offset => {
                // Resume: drop anything past the advertised point, rehash.
                self.storage
                    .truncate_partial(&key, offset)
                    .map_err(|_| FileCancelReason::WriteFailed)?;
                let hash = self
                    .hash_prefix(&key, offset, &mut hasher)
                    .map_err(|_| FileCancelReason::WriteFailed);
                hash?;
            }
            (_, 0) => {
                if existing.is_some() {
                    self.storage
                        .remove_partial(&key)
                        .map_err(|_| FileCancelReason::WriteFailed)?;
                }
                self.storage
                    .prepare()
                    .map_err(|_| FileCancelReason::WriteFailed)?;
                let mut record = self
                    .receipts
                    .get(&self.peer, id)
                    .cloned()
                    .ok_or(FileCancelReason::WriteFailed)?;
                record
                    .entries
                    .insert(entry.index, EntryRecord::Partial { started_ms: now_ms });
                self.receipts
                    .save(&mut self.storage, record)
                    .map_err(|_| FileCancelReason::WriteFailed)?;
                self.storage
                    .create_partial(&key)
                    .map_err(|_| FileCancelReason::WriteFailed)?;
            }
            _ => return Err(FileCancelReason::ProtocolError),
        }
        Ok(Current {
            index: entry.index,
            offset,
            hasher,
        })
    }

    fn hash_prefix(&mut self, key: &str, len: u64, hasher: &mut Sha256) -> std::io::Result<()> {
        let mut buf = vec![0; 256 * 1024];
        let mut offset = 0;
        while offset < len {
            let want = ((len - offset) as usize).min(buf.len());
            let read = self.storage.read_partial(key, offset, &mut buf[..want])?;
            if read == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            hasher.update(&buf[..read]);
            offset += read as u64;
        }
        Ok(())
    }

    fn done(&mut self, id: [u8; 16], index: u32, sha256: [u8; 32], now_ms: u64) -> Vec<Out> {
        match self.complete_file(id, index, sha256, now_ms) {
            Ok(out) => out,
            Err(reason) => self.abort(id, reason, now_ms),
        }
    }

    fn complete_file(
        &mut self,
        id: [u8; 16],
        index: u32,
        sha256: [u8; 32],
        now_ms: u64,
    ) -> Result<Vec<Out>, FileCancelReason> {
        let Some(active) = self.active.as_ref().filter(|a| a.offer.transfer_id == id) else {
            return Ok(Vec::new());
        };
        let entry = active
            .offer
            .entries
            .get(index as usize)
            .cloned()
            .ok_or(FileCancelReason::ProtocolError)?;
        // No chunks started it: a zero-length file, or a partial that was
        // already complete when the transfer resumed at its end.
        if active
            .current
            .as_ref()
            .is_none_or(|current| current.index != index)
        {
            if active.current.is_some() || active.last_index.is_some_and(|last| index <= last) {
                return Err(FileCancelReason::ProtocolError);
            }
            let key = partial_key(&self.peer, id, index);
            let offset = match self.storage.partial(&key) {
                Ok(Some((len, _))) if entry.size > 0 && len == entry.size => len,
                _ if entry.size == 0 => 0,
                _ => return Err(FileCancelReason::ProtocolError),
            };
            let current = self.open_file(id, &entry, offset, now_ms)?;
            let active = self.active.as_mut().expect("checked");
            active.current = Some(current);
            active.last_index = Some(index);
        }
        let active = self.active.as_mut().expect("checked");
        let current = active
            .current
            .take_if(|current| current.index == index)
            .ok_or(FileCancelReason::ProtocolError)?;
        active.last_activity_ms = now_ms;
        let mut out = Vec::new();
        if active.unreturned > 0 {
            out.push(self.return_credit());
        }
        let key = partial_key(&self.peer, id, index);
        let hash: [u8; 32] = current.hasher.finalize().into();
        if current.offset != entry.size || hash != sha256 {
            let _ = self.storage.remove_partial(&key);
            let _ = self.set_entry(id, index, None);
            out.push(result(id, index, FileOutcome::HashMismatch));
            return Ok(out);
        }
        let (display_name, duplicate) = self
            .publish(id, index, &entry, &key, hash, now_ms)
            .map_err(|_| FileCancelReason::WriteFailed)?;
        out.push(result(
            id,
            index,
            if duplicate && self.report_duplicates {
                FileOutcome::Duplicate {
                    display_name: display_name.clone(),
                }
            } else {
                FileOutcome::Committed {
                    display_name: display_name.clone(),
                }
            },
        ));
        out.push(Out::Update(Update::Saved {
            transfer_id: id,
            index,
            name: display_name,
            mime: entry.mime.clone(),
            duplicate,
        }));
        let record = self.receipts.get(&self.peer, id);
        let all_committed = record.is_some_and(|record| {
            (0..self.active.as_ref().expect("active").offer.file_count)
                .all(|i| matches!(record.entries.get(&i), Some(EntryRecord::Committed { .. })))
        });
        if all_committed {
            out.extend(self.finish(id, now_ms));
        }
        Ok(out)
    }

    /// An already published file with these exact bytes, if any.
    fn find_duplicate(&mut self, size: u64, hash: [u8; 32]) -> Option<String> {
        let candidates = self.storage.published_with_size(size).ok()?;
        let mut buf = vec![0; 256 * 1024];
        'candidates: for name in candidates {
            let mut hasher = Sha256::new();
            let mut offset = 0;
            while offset < size {
                let want = ((size - offset) as usize).min(buf.len());
                match self.storage.read_published(&name, offset, &mut buf[..want]) {
                    Ok(0) | Err(_) => continue 'candidates,
                    Ok(read) => {
                        hasher.update(&buf[..read]);
                        offset += read as u64;
                    }
                }
            }
            if <[u8; 32]>::from(hasher.finalize()) == hash {
                return Some(name);
            }
        }
        None
    }

    /// The publication transaction; returns the name it was published under,
    /// and whether that's an identical file that was already there.
    fn publish(
        &mut self,
        id: [u8; 16],
        index: u32,
        entry: &ManifestEntry,
        key: &str,
        hash: [u8; 32],
        now_ms: u64,
    ) -> std::io::Result<(String, bool)> {
        if self.dedupe
            && let Some(existing) = self.find_duplicate(entry.size, hash)
        {
            // Recorded first: a crash before the partial goes leaves an
            // orphan that start-up removes, never a second copy.
            self.set_entry(
                id,
                index,
                Some(EntryRecord::Committed {
                    display_name: existing.clone(),
                    size: entry.size,
                    sha256: hex::encode(hash),
                    committed_ms: now_ms,
                    moved: false,
                    duplicate: true,
                }),
            )?;
            let _ = self.storage.remove_partial(key);
            return Ok((existing, true));
        }
        // 1. Partial data and its directory entry are durable.
        self.storage.sync_partial(key)?;
        let (_, file_id) = self
            .storage
            .partial(key)?
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        let name = names::sanitize(&entry.name);
        // 2. Publishing, with the identity recovery will look for.
        self.set_entry(
            id,
            index,
            Some(EntryRecord::Publishing {
                name: name.clone(),
                file_id,
                sha256: hex::encode(hash),
                size: entry.size,
            }),
        )?;
        // 3 and 4. Rename without replacing; fsync the directory.
        let display_name = self.publish_partial(key, &name)?;
        // 5. Committed, before anyone is told.
        self.set_entry(
            id,
            index,
            Some(EntryRecord::Committed {
                display_name: display_name.clone(),
                size: entry.size,
                sha256: hex::encode(hash),
                committed_ms: now_ms,
                moved: false,
                duplicate: false,
            }),
        )?;
        Ok((display_name, false))
    }

    fn set_entry(
        &mut self,
        id: [u8; 16],
        index: u32,
        entry: Option<EntryRecord>,
    ) -> std::io::Result<()> {
        let mut record = self
            .receipts
            .get(&self.peer, id)
            .cloned()
            .ok_or_else(|| std::io::Error::other("no record for this transfer"))?;
        match entry {
            Some(entry) => record.entries.insert(index, entry),
            None => record.entries.remove(&index),
        };
        self.receipts.save(&mut self.storage, record)
    }

    fn finish(&mut self, id: [u8; 16], now_ms: u64) -> Vec<Out> {
        self.active = None;
        let mut out = vec![Out::Update(Update::Finished { transfer_id: id })];
        out.extend(self.next_offer(now_ms));
        out
    }

    fn next_offer(&mut self, now_ms: u64) -> Vec<Out> {
        if self.active.is_some() || self.asking.is_some() {
            return Vec::new();
        }
        match self.queue.pop_front() {
            Some(offer) => self.consider(offer, now_ms),
            None => Vec::new(),
        }
    }

    /// Ends the active transfer with `reason`, keeping its partials (except
    /// a failed write's) for a resume.
    fn abort(&mut self, id: [u8; 16], reason: FileCancelReason, now_ms: u64) -> Vec<Out> {
        self.forget(id);
        let mut out = vec![
            Out::Send(Frame::Phone(PhoneEvent::FileCancel {
                transfer_id: id,
                reason,
            })),
            Out::Update(Update::Failed {
                transfer_id: id,
                reason: format!("{reason:?}"),
            }),
        ];
        out.extend(self.next_offer(now_ms));
        out
    }

    /// A person cancelled.
    pub fn cancel(&mut self, transfer_id: [u8; 16], now_ms: u64) -> Vec<Out> {
        self.abort(transfer_id, FileCancelReason::Cancelled, now_ms)
    }

    /// Timeouts: an unanswered offer, a stalled transfer.
    pub fn tick(&mut self, now_ms: u64) -> Vec<Out> {
        if let Some(offer) = self
            .asking
            .take_if(|offer| now_ms.saturating_sub(offer.asked_ms) >= ASK_TIMEOUT_MS)
        {
            let mut out = vec![
                reject(offer.transfer_id, FileRejection::TimedOut),
                Out::Update(Update::Failed {
                    transfer_id: offer.transfer_id,
                    reason: "no answer in time".into(),
                }),
            ];
            out.extend(self.next_offer(now_ms));
            return out;
        }
        if let Some(active) = &self.active
            && now_ms.saturating_sub(active.last_activity_ms) >= STALL_MS
        {
            let id = active.offer.transfer_id;
            return self.abort(id, FileCancelReason::Stalled, now_ms);
        }
        Vec::new()
    }

    /// The files grant was revoked: end everything and delete the active
    /// partial. Nothing more is written once this returns.
    pub fn revoke(&mut self, now_ms: u64) -> Vec<Out> {
        let _ = now_ms;
        let mut out = Vec::new();
        if let Some(active) = self.active.take() {
            let id = active.offer.transfer_id;
            if let Some(current) = active.current {
                let _ = self
                    .storage
                    .remove_partial(&partial_key(&self.peer, id, current.index));
            }
            out.push(Out::Update(Update::Failed {
                transfer_id: id,
                reason: "file transfer was turned off".into(),
            }));
        }
        let waiting: Vec<[u8; 16]> = self
            .asking
            .take()
            .into_iter()
            .chain(self.queue.drain(..))
            .map(|offer| offer.transfer_id)
            .collect();
        for id in waiting {
            out.push(Out::Update(Update::Failed {
                transfer_id: id,
                reason: "file transfer was turned off".into(),
            }));
        }
        self.assembling = None;
        out
    }

    /// The offer waiting for a person, if any.
    pub fn asking(&self) -> Option<[u8; 16]> {
        self.asking.as_ref().map(|offer| offer.transfer_id)
    }
}

fn reject(transfer_id: [u8; 16], reason: FileRejection) -> Out {
    Out::Send(Frame::Phone(PhoneEvent::FileDecision {
        transfer_id,
        outcome: FileDecisionOutcome::Rejected(reason),
    }))
}

fn result(transfer_id: [u8; 16], index: u32, outcome: FileOutcome) -> Out {
    Out::Send(Frame::Phone(PhoneEvent::FileResult {
        transfer_id,
        index,
        outcome,
    }))
}
