//! Durable transfer records: what the receiver has published for each
//! (peer, transfer), so a repeated offer never duplicates a file.
//!
//! One record per transfer, each replaced atomically through [`Storage`].
//! Records are evicted only whole, and never within [`PROTECTED_MS`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::storage::{FileId, Storage};

/// Every record is kept this long: well past the sender's 24 h retry window.
pub const PROTECTED_MS: u64 = 7 * 24 * 3600 * 1000;
/// The most transfers remembered per receiver.
pub const MAX_RECORDS: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryRecord {
    /// A partial exists; started then.
    Partial { started_ms: u64 },
    /// About to be renamed to `name` (publication step 2).
    Publishing {
        name: String,
        file_id: FileId,
        sha256: String,
        size: u64,
    },
    Committed {
        display_name: String,
        size: u64,
        sha256: String,
        committed_ms: u64,
        /// Recovery found it gone: published, then moved by the user.
        moved: bool,
        /// Identical to a file that was already there, which was kept
        /// instead (`display_name`); nothing new was saved.
        #[serde(default)]
        duplicate: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferRecord {
    pub peer: String,
    pub transfer_id: String,
    pub manifest_sha256: String,
    pub created_ms: u64,
    pub entries: BTreeMap<u32, EntryRecord>,
}

impl TransferRecord {
    pub fn new(peer: &str, transfer_id: [u8; 16], manifest: [u8; 32], now_ms: u64) -> Self {
        Self {
            peer: peer.into(),
            transfer_id: hex::encode(transfer_id),
            manifest_sha256: hex::encode(manifest),
            created_ms: now_ms,
            entries: BTreeMap::new(),
        }
    }

    pub fn file_name(&self) -> String {
        record_name(&self.peer, &self.transfer_id)
    }
}

/// `<peer>-<transfer>.json`, with the peer's fingerprint reduced to hex.
pub fn record_name(peer: &str, transfer_id_hex: &str) -> String {
    let peer: String = peer.chars().filter(char::is_ascii_hexdigit).collect();
    format!("{peer}-{transfer_id_hex}.json")
}

/// All records, in memory, written through on every change.
#[derive(Debug, Default)]
pub struct Receipts {
    records: BTreeMap<String, TransferRecord>,
}

impl Receipts {
    pub fn load(storage: &mut dyn Storage) -> std::io::Result<Self> {
        let mut records = BTreeMap::new();
        for (name, bytes) in storage.read_records()? {
            if let Ok(record) = serde_json::from_slice::<TransferRecord>(&bytes) {
                records.insert(name, record);
            }
        }
        Ok(Self { records })
    }

    pub fn get(&self, peer: &str, transfer_id: [u8; 16]) -> Option<&TransferRecord> {
        self.records
            .get(&record_name(peer, &hex::encode(transfer_id)))
    }

    pub fn all(&self) -> impl Iterator<Item = &TransferRecord> {
        self.records.values()
    }

    /// Saves a record durably; only then is it in memory.
    pub fn save(
        &mut self,
        storage: &mut dyn Storage,
        record: TransferRecord,
    ) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(&record).expect("records encode");
        storage.write_record(&record.file_name(), &bytes)?;
        self.records.insert(record.file_name(), record);
        Ok(())
    }

    /// Room for one more record: evicts the oldest unprotected ones when at
    /// the cap. False when every record is still protected.
    pub fn make_room(&mut self, storage: &mut dyn Storage, now_ms: u64) -> std::io::Result<bool> {
        while self.records.len() >= MAX_RECORDS {
            let oldest = self
                .records
                .iter()
                .filter(|(_, record)| now_ms.saturating_sub(record.created_ms) >= PROTECTED_MS)
                .min_by_key(|(_, record)| record.created_ms)
                .map(|(name, _)| name.clone());
            let Some(name) = oldest else {
                return Ok(false);
            };
            storage.remove_record(&name)?;
            self.records.remove(&name);
        }
        Ok(true)
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}
