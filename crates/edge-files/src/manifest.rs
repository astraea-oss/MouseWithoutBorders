//! Offers: checking a received manifest, and splitting manifests and replay
//! states into pages that fit one frame.

use edge_protocol::{
    FILE_MIME_MAX_BYTES, FILE_NAME_MAX_BYTES, FILE_PAGE_BYTES, Frame, ManifestEntry, PhoneEvent,
    ReplayEntry, encode_frame, manifest_bytes,
};
use sha2::{Digest, Sha256};

pub fn manifest_sha256(entries: &[ManifestEntry]) -> [u8; 32] {
    Sha256::digest(manifest_bytes(entries)).into()
}

/// The receiver's limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_file_bytes: u64,
    pub max_batch_files: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_bytes: 4 * 1024 * 1024 * 1024,
            max_batch_files: 500,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    #[error("the manifest's indices aren't 0..file_count in order")]
    Indices,
    #[error("the sizes don't add up to the offered total")]
    Total,
    #[error("the manifest doesn't match its hash")]
    Hash,
    #[error("a name or MIME type is too long")]
    TooLong,
    #[error("too many files")]
    TooManyFiles,
    #[error("a file is too large")]
    TooLarge,
}

/// Checks a complete offer against its header and the receiver's limits.
pub fn check(
    entries: &[ManifestEntry],
    file_count: u32,
    total_bytes: u64,
    manifest_sha256: &[u8; 32],
    limits: Limits,
) -> Result<(), ManifestError> {
    if file_count > limits.max_batch_files {
        return Err(ManifestError::TooManyFiles);
    }
    if entries.len() != file_count as usize
        || entries
            .iter()
            .enumerate()
            .any(|(position, entry)| entry.index as usize != position)
    {
        return Err(ManifestError::Indices);
    }
    if entries.iter().any(|entry| {
        entry.name.len() > FILE_NAME_MAX_BYTES || entry.mime.len() > FILE_MIME_MAX_BYTES
    }) {
        return Err(ManifestError::TooLong);
    }
    if entries
        .iter()
        .any(|entry| entry.size > limits.max_file_bytes)
    {
        return Err(ManifestError::TooLarge);
    }
    let sum = entries
        .iter()
        .try_fold(0_u64, |sum, entry| sum.checked_add(entry.size));
    if sum != Some(total_bytes) {
        return Err(ManifestError::Total);
    }
    if &self::manifest_sha256(entries) != manifest_sha256 {
        return Err(ManifestError::Hash);
    }
    Ok(())
}

/// Splits items into pages whose frames stay near [`FILE_PAGE_BYTES`].
fn paginate<T: Clone>(items: &[T], frame: impl Fn(Vec<T>) -> Frame) -> Vec<Frame> {
    let mut pages = Vec::new();
    let mut page: Vec<T> = Vec::new();
    for item in items {
        page.push(item.clone());
        let size = encode_frame(&frame(page.clone())).map_or(usize::MAX, |bytes| bytes.len());
        if size > FILE_PAGE_BYTES && page.len() > 1 {
            let last = page.pop().expect("just pushed");
            pages.push(frame(std::mem::take(&mut page)));
            page.push(last);
        }
    }
    if !page.is_empty() || pages.is_empty() {
        pages.push(frame(page));
    }
    pages
}

/// The `FileOfferPage`s for a manifest.
pub fn offer_pages(transfer_id: [u8; 16], entries: &[ManifestEntry]) -> Vec<Frame> {
    paginate(entries, |entries| {
        Frame::Phone(PhoneEvent::FileOfferPage {
            transfer_id,
            entries,
        })
    })
}

/// The `FileReplayPage`s for a re-offered transfer.
pub fn replay_pages(transfer_id: [u8; 16], results: &[ReplayEntry]) -> Vec<Frame> {
    paginate(results, |results| {
        Frame::Phone(PhoneEvent::FileReplayPage {
            transfer_id,
            results,
        })
    })
}

#[cfg(test)]
mod tests {
    use edge_protocol::{
        FILE_CHUNK_BYTES, FileCancelReason, FileDecisionOutcome, FileOutcome, FileRejection,
        FilesMode, MAX_SECURE_FRAME_BYTES, ReplayState, fits_secure_frame,
    };

    use super::*;

    fn entry(index: u32, name: &str, size: u64) -> ManifestEntry {
        ManifestEntry {
            index,
            name: name.into(),
            size,
            mime: "image/jpeg".into(),
            modified_ms: 1_700_000_000_000,
        }
    }

    /// The longest name the limit allows, in four-byte characters.
    fn longest_name() -> String {
        "𝄞".repeat(FILE_NAME_MAX_BYTES / 4)
    }

    #[test]
    fn the_manifest_encoding_is_frozen() {
        let bytes = manifest_bytes(&[entry(0, "a.jpg", 3)]);
        // [[0, "a.jpg", 3, "image/jpeg", 1700000000000]]
        assert_eq!(
            hex::encode(&bytes),
            "919500a5612e6a706703aa696d6167652f6a706567cf0000018bcfe56800"
        );
    }

    #[test]
    fn offers_are_checked_against_header_hash_and_limits() {
        let entries = vec![entry(0, "a.jpg", 3), entry(1, "b.jpg", 0)];
        let hash = manifest_sha256(&entries);
        let limits = Limits::default();
        assert_eq!(check(&entries, 2, 3, &hash, limits), Ok(()));
        assert_eq!(
            check(&entries, 2, 4, &hash, limits),
            Err(ManifestError::Total)
        );
        assert_eq!(
            check(&entries, 2, 3, &[0; 32], limits),
            Err(ManifestError::Hash)
        );
        assert_eq!(
            check(&entries, 3, 3, &hash, limits),
            Err(ManifestError::Indices)
        );
        let swapped = vec![entry(1, "b.jpg", 0), entry(0, "a.jpg", 3)];
        assert_eq!(
            check(&swapped, 2, 3, &manifest_sha256(&swapped), limits),
            Err(ManifestError::Indices)
        );
        let big = vec![entry(0, "a", u64::MAX), entry(1, "b", 2)];
        let wide = Limits {
            max_file_bytes: u64::MAX,
            max_batch_files: 10,
        };
        assert_eq!(
            check(&big, 2, 1, &manifest_sha256(&big), wide),
            Err(ManifestError::Total),
            "overflow is caught"
        );
        assert_eq!(
            check(
                &entries,
                2,
                3,
                &hash,
                Limits {
                    max_file_bytes: 2,
                    max_batch_files: 10
                }
            ),
            Err(ManifestError::TooLarge)
        );
        assert_eq!(
            check(
                &entries,
                2,
                3,
                &hash,
                Limits {
                    max_file_bytes: 9,
                    max_batch_files: 1
                }
            ),
            Err(ManifestError::TooManyFiles)
        );
        let long = vec![entry(0, &"x".repeat(256), 1)];
        assert_eq!(
            check(&long, 1, 1, &manifest_sha256(&long), limits),
            Err(ManifestError::TooLong)
        );
    }

    #[test]
    fn five_hundred_long_names_page_into_frames_that_fit() {
        let entries: Vec<ManifestEntry> = (0..500)
            .map(|index| ManifestEntry {
                index,
                name: longest_name(),
                size: u64::MAX,
                mime: "x".repeat(FILE_MIME_MAX_BYTES),
                modified_ms: u64::MAX,
            })
            .collect();
        let pages = offer_pages([0xff; 16], &entries);
        assert!(pages.len() > 1);
        let mut seen = Vec::new();
        for page in &pages {
            assert!(fits_secure_frame(page));
            let Frame::Phone(PhoneEvent::FileOfferPage { entries, .. }) = page else {
                unreachable!()
            };
            seen.extend(entries.iter().map(|entry| entry.index));
        }
        assert_eq!(seen, (0..500).collect::<Vec<_>>());

        let replay: Vec<ReplayEntry> = (0..500)
            .map(|index| ReplayEntry {
                index,
                state: ReplayState::Committed {
                    display_name: longest_name(),
                },
            })
            .collect();
        let pages = replay_pages([0xff; 16], &replay);
        assert!(pages.len() > 1 && pages.iter().all(fits_secure_frame));
        assert_eq!(
            replay_pages([0; 16], &[]).len(),
            1,
            "an empty replay is one page"
        );
    }

    #[test]
    fn every_file_message_fits_in_one_secure_frame() {
        let id = [0xff; 16];
        let frames = [
            PhoneEvent::FilesInfo {
                destination_label: longest_name(),
                max_file_bytes: u64::MAX,
                max_batch_files: u32::MAX,
                mode: FilesMode::AutoAccept,
            },
            PhoneEvent::FileOfferStart {
                transfer_id: id,
                file_count: u32::MAX,
                total_bytes: u64::MAX,
                manifest_sha256: [0xff; 32],
            },
            PhoneEvent::FileOfferEnd { transfer_id: id },
            PhoneEvent::FileDecision {
                transfer_id: id,
                outcome: FileDecisionOutcome::Rejected(FileRejection::BadManifest),
            },
            PhoneEvent::FileReplayEnd { transfer_id: id },
            PhoneEvent::FileCredit {
                transfer_id: id,
                bytes: u64::MAX,
            },
            PhoneEvent::FileChunk {
                transfer_id: id,
                index: u32::MAX,
                offset: u64::MAX,
                bytes: vec![0xff; FILE_CHUNK_BYTES],
            },
            PhoneEvent::FileDone {
                transfer_id: id,
                index: u32::MAX,
                sha256: [0xff; 32],
            },
            PhoneEvent::FileResult {
                transfer_id: id,
                index: u32::MAX,
                outcome: FileOutcome::Committed {
                    display_name: longest_name(),
                },
            },
            PhoneEvent::FileCancel {
                transfer_id: id,
                reason: FileCancelReason::SourceUnavailable,
            },
            PhoneEvent::FileProbe { nonce: u64::MAX },
            PhoneEvent::FileProbeAck { nonce: u64::MAX },
        ];
        for event in frames {
            let frame = Frame::Phone(event);
            let size = encode_frame(&frame).unwrap().len();
            assert!(size <= MAX_SECURE_FRAME_BYTES, "{size}: {frame:?}");
        }
    }
}
