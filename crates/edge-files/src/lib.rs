//! File transfer between paired devices (`file-transfer-v1`): the parts that
//! are the same on every platform. See `docs/plans/file-transfer.md`.
//!
//! - [`sender::Sender`] and [`receiver::Receiver`] are state machines: feed
//!   them the peer's frames and a clock, send what they return.
//! - [`storage::Storage`] is every filesystem call the receiver makes, so
//!   power loss can be simulated ([`storage::MemStorage`]).
//! - [`records`] are the durable receipts that make repeated offers safe.

pub mod manifest;
pub mod names;
pub mod receiver;
pub mod records;
pub mod sender;
pub mod storage;

#[cfg(test)]
mod tests;

/// A fresh random transfer id.
pub fn new_transfer_id() -> [u8; 16] {
    let mut id = [0; 16];
    fill_random(&mut id);
    id
}

#[cfg(unix)]
fn fill_random(bytes: &mut [u8]) {
    use std::io::Read;
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(bytes))
        .is_ok()
    {
        return;
    }
    fallback_random(bytes);
}

#[cfg(not(unix))]
fn fill_random(bytes: &mut [u8]) {
    fallback_random(bytes);
}

/// Unique enough for an id when no OS generator answers: time, process and
/// a counter, hashed.
fn fallback_random(bytes: &mut [u8]) {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seed = format!(
        "{:?}{}{}",
        std::time::SystemTime::now(),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let digest = Sha256::digest(seed.as_bytes());
    let len = bytes.len().min(digest.len());
    bytes[..len].copy_from_slice(&digest[..len]);
}
