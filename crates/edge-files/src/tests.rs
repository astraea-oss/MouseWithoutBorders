//! A sender and a receiver back to back, over simulated storage.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use edge_protocol::{
    FileCancelReason, FileDecisionOutcome, FileRejection, FilesMode, Frame, ManifestEntry,
    PhoneEvent,
};

use crate::{
    manifest::Limits,
    receiver::{self, Config, Receiver},
    sender::{self, OutgoingFile, Sender, Source},
    storage::{MemStorage, Storage},
};

const PEER: &str = "aa:bb:cc:dd";

/// An in-memory source whose bytes a test can change mid-transfer.
#[derive(Clone)]
struct MemSource(Arc<Mutex<Vec<u8>>>, Arc<Mutex<bool>>);

impl Source for MemSource {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let data = self.0.lock().unwrap();
        let start = (offset as usize).min(data.len());
        let n = (data.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&data[start..start + n]);
        Ok(n)
    }

    fn unchanged(&mut self) -> std::io::Result<bool> {
        Ok(!*self.1.lock().unwrap())
    }
}

fn content(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn outgoing(files: &[(&str, Vec<u8>)]) -> (Vec<OutgoingFile>, Vec<MemSource>) {
    let sources: Vec<MemSource> = files
        .iter()
        .map(|(_, data)| MemSource(Arc::new(Mutex::new(data.clone())), Arc::default()))
        .collect();
    let files = files
        .iter()
        .zip(&sources)
        .map(|((name, data), source)| OutgoingFile {
            entry: ManifestEntry {
                index: 0,
                name: name.to_string(),
                size: data.len() as u64,
                mime: "application/octet-stream".into(),
                modified_ms: 1,
            },
            source: Box::new(source.clone()),
        })
        .collect();
    (files, sources)
}

fn config(mode: FilesMode) -> Config {
    Config {
        limits: Limits::default(),
        mode,
    }
}

/// Everything that crossed between the two, for assertions.
#[derive(Default)]
struct Log {
    to_receiver: Vec<PhoneEvent>,
    to_sender: Vec<PhoneEvent>,
    receiver_updates: Vec<receiver::Update>,
    sender_updates: Vec<sender::Update>,
}

impl Log {
    fn chunks(&self) -> usize {
        self.to_receiver
            .iter()
            .filter(|event| matches!(event, PhoneEvent::FileChunk { .. }))
            .count()
    }
}

fn phone(frame: Frame) -> PhoneEvent {
    match frame {
        Frame::Phone(event) => event,
        other => panic!("not a phone frame: {other:?}"),
    }
}

/// Runs until neither side has anything to say, or `max_chunks` chunks were
/// delivered (a dropped connection).
fn run(
    sender: &mut Sender,
    receiver: &mut Receiver<MemStorage>,
    now: &mut u64,
    max_chunks: Option<usize>,
) -> Log {
    let mut log = Log::default();
    let mut to_receiver: VecDeque<PhoneEvent> = sender.offer(*now).into_iter().map(phone).collect();
    let mut to_sender: VecDeque<PhoneEvent> = VecDeque::new();
    for _ in 0..100_000 {
        let mut moved = false;
        while let Some(event) = to_receiver.pop_front() {
            moved = true;
            if matches!(event, PhoneEvent::FileChunk { .. })
                && max_chunks.is_some_and(|max| log.chunks() >= max)
            {
                return log;
            }
            log.to_receiver.push(event.clone());
            for out in receiver.handle(event, *now) {
                match out {
                    receiver::Out::Send(frame) => to_sender.push_back(phone(frame)),
                    receiver::Out::Update(update) => log.receiver_updates.push(update),
                }
            }
        }
        while let Some(event) = to_sender.pop_front() {
            moved = true;
            log.to_sender.push(event.clone());
            for out in sender.handle(event, *now) {
                match out {
                    sender::Out::Send(frame) => to_receiver.push_back(phone(frame)),
                    sender::Out::Update(update) => log.sender_updates.push(update),
                }
            }
        }
        *now += 1_100;
        for out in sender.tick(*now) {
            moved = true;
            match out {
                sender::Out::Send(frame) => to_receiver.push_back(phone(frame)),
                sender::Out::Update(update) => log.sender_updates.push(update),
            }
        }
        while let Some(out) = sender.next_chunk(*now) {
            moved = true;
            match out {
                sender::Out::Send(frame) => to_receiver.push_back(phone(frame)),
                sender::Out::Update(update) => log.sender_updates.push(update),
            }
        }
        if !moved {
            return log;
        }
    }
    panic!("the transfer never settled");
}

fn finished(log: &Log) -> bool {
    log.sender_updates
        .iter()
        .any(|update| matches!(update, sender::Update::Finished { .. }))
}

fn receiver_with(storage: MemStorage, mode: FilesMode) -> Receiver<MemStorage> {
    Receiver::new(storage, PEER, config(mode), 0).unwrap()
}

#[test]
fn files_arrive_whole_with_safe_names_including_empty_ones() {
    let files = [
        ("holiday.jpg", content(1, 300_000)),
        ("../../secret", content(2, 10)),
        ("empty.txt", Vec::new()),
    ];
    let (outgoing, _) = outgoing(&files);
    let mut sender = Sender::new([1; 16], outgoing, 0);
    let mut receiver = receiver_with(MemStorage::new(), FilesMode::AutoAccept);
    let mut now = 0;
    let log = run(&mut sender, &mut receiver, &mut now, None);
    assert!(finished(&log), "{:?}", log.sender_updates);
    let published = receiver.storage().published_files();
    assert_eq!(published["holiday.jpg"], files[0].1);
    assert_eq!(published["_...secret"], files[1].1);
    assert_eq!(published["empty.txt"], Vec::<u8>::new());
    assert!(receiver.storage().partial_names().is_empty());
    // Credit came back as the receiver wrote.
    assert!(
        log.to_sender
            .iter()
            .filter(|e| matches!(e, PhoneEvent::FileCredit { .. }))
            .count()
            > 1
    );
}

#[test]
fn identical_files_are_kept_once_and_same_names_with_new_bytes_are_numbered() {
    let photo = content(7, 120_000);
    let other = content(8, 120_000);
    let mut receiver = receiver_with(MemStorage::new(), FilesMode::AutoAccept);
    receiver.set_dedupe(true, true);
    let mut now = 0;

    let (first, _) = outgoing(&[("26.jpg", photo.clone())]);
    let log = run(
        &mut Sender::new([1; 16], first, 0),
        &mut receiver,
        &mut now,
        None,
    );
    assert!(finished(&log));

    // The same photo again under another name, a new photo under a taken
    // name, and the same photo twice in one batch.
    let (again, _) = outgoing(&[
        ("IMG_1.jpg", photo.clone()),
        ("26.jpg", other.clone()),
        ("IMG_1 copy.jpg", photo.clone()),
    ]);
    let log = run(
        &mut Sender::new([2; 16], again, now),
        &mut receiver,
        &mut now,
        None,
    );
    assert!(finished(&log), "{:?}", log.sender_updates);

    let published = receiver.storage().published_files();
    assert_eq!(published.len(), 2, "{:?}", published.keys());
    assert_eq!(published["26.jpg"], photo);
    assert_eq!(published["26 (1).jpg"], other);
    let saved: Vec<(String, bool)> = log
        .sender_updates
        .iter()
        .filter_map(|update| match update {
            sender::Update::Saved {
                name, duplicate, ..
            } => Some((name.clone(), *duplicate)),
            _ => None,
        })
        .collect();
    assert_eq!(
        saved,
        [
            ("26.jpg".into(), true),
            ("26 (1).jpg".into(), false),
            ("26.jpg".into(), true)
        ]
    );
    assert!(receiver.storage().partial_names().is_empty());
}

#[test]
fn a_sender_without_the_extension_hears_committed_for_a_duplicate() {
    let photo = content(9, 50_000);
    let mut receiver = receiver_with(MemStorage::new(), FilesMode::AutoAccept);
    receiver.set_dedupe(true, false);
    let mut now = 0;
    for (id, name) in [([1; 16], "a.jpg"), ([2; 16], "b.jpg")] {
        let (files, _) = outgoing(&[(name, photo.clone())]);
        let log = run(
            &mut Sender::new(id, files, now),
            &mut receiver,
            &mut now,
            None,
        );
        assert!(finished(&log));
        assert!(!log.to_sender.iter().any(|event| matches!(
            event,
            PhoneEvent::FileResult {
                outcome: edge_protocol::FileOutcome::Duplicate { .. },
                ..
            }
        )));
    }
    assert_eq!(receiver.storage().published_files().len(), 1);
}

#[test]
fn without_dedupe_every_copy_is_kept() {
    let photo = content(10, 50_000);
    let mut receiver = receiver_with(MemStorage::new(), FilesMode::AutoAccept);
    let mut now = 0;
    for id in [[1; 16], [2; 16]] {
        let (files, _) = outgoing(&[("a.jpg", photo.clone())]);
        run(
            &mut Sender::new(id, files, now),
            &mut receiver,
            &mut now,
            None,
        );
    }
    assert_eq!(receiver.storage().published_files().len(), 2);
}

#[test]
fn a_repeated_offer_never_duplicates_and_resumes_partials() {
    let files = [
        ("a.bin", content(3, 400_000)),
        ("b.bin", content(4, 400_000)),
    ];
    let (outgoing_files, _) = outgoing(&files);
    let mut sender = Sender::new([2; 16], outgoing_files, 0);
    let mut receiver = receiver_with(MemStorage::new(), FilesMode::AutoAccept);
    let mut now = 0;
    // The connection drops after 10 chunks: a.bin is done, b.bin partial.
    let first = run(&mut sender, &mut receiver, &mut now, Some(10));
    assert!(!finished(&first));
    // The sender retries with the same id.
    let second = run(&mut sender, &mut receiver, &mut now, None);
    assert!(finished(&second), "{:?}", second.sender_updates);
    assert!(
        second.chunks() < 8,
        "resumed rather than restarted: {}",
        second.chunks()
    );
    assert!(
        second
            .to_sender
            .iter()
            .any(|event| matches!(event, PhoneEvent::FileReplayPage { .. }))
    );
    // And once more after it finished (a lost final result).
    let (again, _) = outgoing(&files);
    let mut retry = Sender::new([2; 16], again, now);
    let third = run(&mut retry, &mut receiver, &mut now, None);
    assert!(finished(&third));
    assert_eq!(third.chunks(), 0);
    let published = receiver.storage().published_files();
    assert_eq!(published.len(), 2, "{:?}", published.keys());
    assert_eq!(published["a.bin"], files[0].1);
    assert_eq!(published["b.bin"], files[1].1);
}

#[test]
fn the_same_id_with_another_manifest_is_rejected() {
    let (files, _) = outgoing(&[("a", content(1, 10))]);
    let mut sender = Sender::new([3; 16], files, 0);
    let mut receiver = receiver_with(MemStorage::new(), FilesMode::AutoAccept);
    let mut now = 0;
    assert!(finished(&run(&mut sender, &mut receiver, &mut now, None)));
    let (other, _) = outgoing(&[("a", content(9, 11))]);
    let mut impostor = Sender::new([3; 16], other, now);
    let log = run(&mut impostor, &mut receiver, &mut now, None);
    assert!(log.to_sender.contains(&PhoneEvent::FileDecision {
        transfer_id: [3; 16],
        outcome: FileDecisionOutcome::Rejected(FileRejection::BadManifest),
    }));
}

#[test]
fn a_file_that_changes_mid_send_is_retried_once_then_cancelled() {
    let (files, sources) = outgoing(&[("doc.txt", content(5, 200_000))]);
    let mut sender = Sender::new([4; 16], files, 0);
    let mut receiver = receiver_with(MemStorage::new(), FilesMode::AutoAccept);
    let mut now = 0;
    // Change the bytes after the first chunks were read: the hash won't
    // match, the file is sent again, now consistently.
    let first = run(&mut sender, &mut receiver, &mut now, Some(2));
    sources[0].0.lock().unwrap()[100_000] ^= 0xff;
    let rest = run(&mut sender, &mut receiver, &mut now, None);
    let _ = first;
    assert!(
        rest.to_sender.iter().any(|e| matches!(
            e,
            PhoneEvent::FileResult {
                outcome: edge_protocol::FileOutcome::Committed { .. },
                ..
            }
        )) || rest
            .sender_updates
            .iter()
            .any(|u| matches!(u, sender::Update::Failed { .. }))
    );
    // A source that changed between offers is refused on resume.
    let (files, sources) = outgoing(&[("doc2.txt", content(6, 200_000))]);
    let mut sender = Sender::new([5; 16], files, now);
    run(&mut sender, &mut receiver, &mut now, Some(1));
    *sources[0].1.lock().unwrap() = true;
    let log = run(&mut sender, &mut receiver, &mut now, None);
    assert!(log.to_receiver.contains(&PhoneEvent::FileCancel {
        transfer_id: [5; 16],
        reason: FileCancelReason::SourceChanged,
    }));
}

#[test]
fn chunks_beyond_credit_out_of_order_or_unknown_cancel_only_the_transfer() {
    let (files, _) = outgoing(&[("a", content(1, 10)), ("b", content(2, 10))]);
    let mut sender = Sender::new([6; 16], files, 0);
    let mut receiver = receiver_with(MemStorage::new(), FilesMode::AutoAccept);
    for frame in sender.offer(0) {
        receiver.handle(phone(frame), 0);
    }
    let cancelled = |out: Vec<receiver::Out>| {
        out.iter().any(|out| {
            matches!(
                out,
                receiver::Out::Send(Frame::Phone(PhoneEvent::FileCancel {
                    reason: FileCancelReason::ProtocolError,
                    ..
                }))
            )
        })
    };
    let chunk = |index: u32, offset: u64, len: usize| PhoneEvent::FileChunk {
        transfer_id: [6; 16],
        index,
        offset,
        bytes: vec![0; len],
    };
    assert!(
        cancelled(receiver.handle(chunk(7, 0, 1), 0)),
        "unknown index"
    );
    // Offer again (the cancel ended it).
    for frame in sender.offer(0) {
        receiver.handle(phone(frame), 0);
    }
    assert!(
        cancelled(receiver.handle(chunk(0, 5, 1), 0)),
        "out of order"
    );
    for frame in sender.offer(0) {
        receiver.handle(phone(frame), 0);
    }
    assert!(!cancelled(receiver.handle(chunk(1, 0, 10), 0)));
    assert!(
        cancelled(receiver.handle(chunk(0, 0, 1), 0)),
        "an earlier file after a later one"
    );
    for frame in sender.offer(0) {
        receiver.handle(phone(frame), 0);
    }
    let big = PhoneEvent::FileChunk {
        transfer_id: [6; 16],
        index: 0,
        offset: 0,
        bytes: vec![0; (receiver::CREDIT_WINDOW + 1) as usize],
    };
    assert!(cancelled(receiver.handle(big, 0)), "over credit");
}

#[test]
fn asking_waits_for_an_answer_and_times_out() {
    let (files, _) = outgoing(&[("a", content(1, 10))]);
    let mut sender = Sender::new([7; 16], files, 0);
    let mut receiver = receiver_with(MemStorage::new(), FilesMode::Ask);
    let mut out = Vec::new();
    for frame in sender.offer(0) {
        out.extend(receiver.handle(phone(frame), 0));
    }
    assert!(
        matches!(&out[..], [receiver::Out::Update(receiver::Update::Offered { files, .. })] if files[0].0 == "a")
    );
    assert!(receiver.tick(60_000).is_empty());
    let timed_out = receiver.tick(receiver::ASK_TIMEOUT_MS);
    assert!(timed_out.iter().any(|out| matches!(
        out,
        receiver::Out::Send(Frame::Phone(PhoneEvent::FileDecision {
            outcome: FileDecisionOutcome::Rejected(FileRejection::TimedOut),
            ..
        }))
    )));

    let (files, _) = outgoing(&[("b", content(1, 10))]);
    let mut sender = Sender::new([8; 16], files, 0);
    for frame in sender.offer(0) {
        receiver.handle(phone(frame), 0);
    }
    let accepted = receiver.decide([8; 16], true, 0);
    assert!(accepted.iter().any(|out| matches!(
        out,
        receiver::Out::Send(Frame::Phone(PhoneEvent::FileDecision {
            outcome: FileDecisionOutcome::Accepted,
            ..
        }))
    )));
}

#[test]
fn a_stalled_transfer_is_cancelled_and_offers_queue_behind_it() {
    let (files, _) = outgoing(&[("a", content(1, 300_000))]);
    let mut sender = Sender::new([9; 16], files, 0);
    let mut receiver = receiver_with(MemStorage::new(), FilesMode::AutoAccept);
    let mut now = 0;
    run(&mut sender, &mut receiver, &mut now, Some(1));
    // A second offer waits behind the first.
    let (files, _) = outgoing(&[("b", content(2, 10))]);
    let mut second = Sender::new([10; 16], files, now);
    let mut answers = Vec::new();
    for frame in second.offer(now) {
        answers.extend(receiver.handle(phone(frame), now));
    }
    assert!(answers.is_empty(), "queued, not answered");
    let stalled = receiver.tick(now + receiver::STALL_MS);
    assert!(stalled.iter().any(|out| matches!(
        out,
        receiver::Out::Send(Frame::Phone(PhoneEvent::FileCancel {
            reason: FileCancelReason::Stalled,
            ..
        }))
    )));
    assert!(
        stalled.iter().any(
            |out| matches!(out, receiver::Out::Send(Frame::Phone(PhoneEvent::FileDecision {
        transfer_id, outcome: FileDecisionOutcome::Accepted
    })) if *transfer_id == [10; 16])
        ),
        "the queued offer goes next"
    );
}

#[test]
fn running_out_of_space_cancels_and_deletes_the_partial() {
    let (files, _) = outgoing(&[("big", content(1, 500_000))]);
    let mut sender = Sender::new([11; 16], files, 0);
    let mut storage = MemStorage::new();
    storage.free = 100_000;
    let mut receiver = receiver_with(storage, FilesMode::AutoAccept);
    let mut now = 0;
    let log = run(&mut sender, &mut receiver, &mut now, None);
    assert!(log.to_sender.contains(&PhoneEvent::FileDecision {
        transfer_id: [11; 16],
        outcome: FileDecisionOutcome::Rejected(FileRejection::NoSpace),
    }));
    // Space that runs out mid-transfer.
    let (files, _) = outgoing(&[("big", content(1, 500_000))]);
    let mut sender = Sender::new([12; 16], files, 0);
    let mut storage = MemStorage::new();
    storage.free = u64::MAX / 2;
    let mut receiver = receiver_with(storage, FilesMode::AutoAccept);
    run(&mut sender, &mut receiver, &mut now, Some(2));
    let mut storage = receiver.into_storage();
    storage.free = 0;
    let mut receiver = receiver_with(storage, FilesMode::AutoAccept);
    let log = run(&mut sender, &mut receiver, &mut now, None);
    assert!(log.to_sender.contains(&PhoneEvent::FileCancel {
        transfer_id: [12; 16],
        reason: FileCancelReason::NoSpace,
    }));
    assert!(receiver.storage().partial_names().is_empty());
}

#[test]
fn old_partials_expire_and_revocation_deletes_the_active_one() {
    let (files, _) = outgoing(&[("a", content(1, 300_000))]);
    let mut sender = Sender::new([13; 16], files, 0);
    let mut receiver = receiver_with(MemStorage::new(), FilesMode::AutoAccept);
    let mut now = 0;
    run(&mut sender, &mut receiver, &mut now, Some(2));
    assert_eq!(receiver.storage().partial_names().len(), 1);
    let storage = receiver.into_storage();
    let mut receiver = Receiver::new(
        storage,
        PEER,
        config(FilesMode::AutoAccept),
        now + receiver::PARTIAL_MAX_AGE_MS,
    )
    .unwrap();
    assert!(
        receiver.storage().partial_names().is_empty(),
        "expired after a day"
    );

    let (files, _) = outgoing(&[("b", content(2, 300_000))]);
    let mut sender = Sender::new([14; 16], files, now);
    run(&mut sender, &mut receiver, &mut now, Some(2));
    assert_eq!(receiver.storage().partial_names().len(), 1);
    receiver.revoke(now);
    assert!(receiver.storage().partial_names().is_empty());
    assert!(receiver.active().is_none());
}

#[test]
fn a_retry_after_many_newer_transfers_is_still_recognised() {
    let mut receiver = receiver_with(MemStorage::new(), FilesMode::AutoAccept);
    let mut now = 0;
    let files = [("keep.txt", content(1, 50))];
    let (first, _) = outgoing(&files);
    let mut sender = Sender::new([0xee; 16], first, 0);
    assert!(finished(&run(&mut sender, &mut receiver, &mut now, None)));
    for n in 0..1000_u32 {
        let mut id = [0; 16];
        id[..4].copy_from_slice(&n.to_le_bytes());
        let (files, _) = outgoing(&[("x", Vec::new())]);
        let mut other = Sender::new(id, files, now);
        run(&mut other, &mut receiver, &mut now, None);
    }
    let (again, _) = outgoing(&files);
    let mut retry = Sender::new([0xee; 16], again, now);
    let log = run(&mut retry, &mut receiver, &mut now, None);
    assert!(finished(&log));
    assert_eq!(log.chunks(), 0);
    assert_eq!(
        receiver
            .storage()
            .published_files()
            .keys()
            .filter(|name| name.starts_with("keep"))
            .count(),
        1
    );
}

/// Kills the receiver after every possible number of storage operations,
/// loses whatever wasn't fsynced, restarts and retries: exactly one copy of
/// each file, with the right bytes, and an unrelated file is never claimed.
#[test]
fn a_crash_at_any_point_leaves_exactly_one_correct_copy() {
    let files = [
        ("photo.jpg", content(7, 150_000)),
        ("notes.txt", content(8, 3)),
    ];
    let unrelated = b"someone else's photo".to_vec();
    let mut completed_without_crash = false;
    let mut budget = 0;
    while !completed_without_crash {
        let mut storage = MemStorage::new();
        storage.add_unrelated("photo.jpg", &unrelated);
        storage.budget = Some(budget);
        let mut now = 0;
        let (first, _) = outgoing(&files);
        let mut sender = Sender::new([0x42; 16], first, 0);
        let storage = match Receiver::new(storage, PEER, config(FilesMode::AutoAccept), 0) {
            Ok(mut receiver) => {
                let log = run(&mut sender, &mut receiver, &mut now, None);
                let mut storage = receiver.into_storage();
                completed_without_crash =
                    storage.budget.is_some_and(|left| left > 0) && finished(&log);
                storage.power_loss();
                storage
            }
            Err(_) => {
                // Crashed while starting; a fresh store.
                let mut storage = MemStorage::new();
                storage.add_unrelated("photo.jpg", &unrelated);
                storage
            }
        };
        // Restart and retry the same transfer.
        let mut receiver =
            Receiver::new(storage, PEER, config(FilesMode::AutoAccept), now).unwrap();
        let (again, _) = outgoing(&files);
        let mut retry = Sender::new([0x42; 16], again, now);
        let log = run(&mut retry, &mut receiver, &mut now, None);
        assert!(
            finished(&log),
            "budget {budget}: {:?}\n{:?}",
            log.sender_updates,
            log.to_sender
                .iter()
                .chain(
                    log.to_receiver
                        .iter()
                        .filter(|e| !matches!(e, PhoneEvent::FileChunk { .. }))
                )
                .collect::<Vec<_>>()
        );
        let published = receiver.storage().published_files();
        assert_eq!(
            published["photo.jpg"], unrelated,
            "budget {budget}: the unrelated file is untouched"
        );
        let ours: BTreeMap<&String, &Vec<u8>> = published
            .iter()
            .filter(|(name, _)| *name != "photo.jpg")
            .collect();
        assert_eq!(
            ours.len(),
            2,
            "budget {budget}: exactly one copy each: {:?}",
            ours.keys()
        );
        assert_eq!(published["photo (1).jpg"], files[0].1, "budget {budget}");
        assert_eq!(published["notes.txt"], files[1].1, "budget {budget}");
        budget += 1;
        assert!(budget < 2_000, "never completed");
    }
}

/// The first transfer into a download directory that doesn't exist yet:
/// recovery never reports "moved" for a file that wasn't published.
#[test]
fn a_crash_while_creating_the_download_directory_is_recovered() {
    for budget in 0..12 {
        let mut storage = MemStorage::new();
        storage.budget = Some(budget);
        let files = [("first.txt", content(1, 5))];
        let (first, _) = outgoing(&files);
        let mut sender = Sender::new([0x77; 16], first, 0);
        let mut now = 0;
        let storage = match Receiver::new(storage, PEER, config(FilesMode::AutoAccept), 0) {
            Ok(mut receiver) => {
                run(&mut sender, &mut receiver, &mut now, None);
                let mut storage = receiver.into_storage();
                storage.power_loss();
                storage
            }
            Err(_) => MemStorage::new(),
        };
        let mut receiver =
            Receiver::new(storage, PEER, config(FilesMode::AutoAccept), now).unwrap();
        let (again, _) = outgoing(&files);
        let mut retry = Sender::new([0x77; 16], again, now);
        assert!(finished(&run(&mut retry, &mut receiver, &mut now, None)));
        assert_eq!(
            receiver.storage().published_files()["first.txt"],
            files[0].1,
            "budget {budget}"
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod real {
    use super::*;
    use crate::storage::RealStorage;

    #[test]
    fn real_storage_never_overwrites_and_refuses_a_symlinked_partial_dir() {
        let dir = tempfile::tempdir().unwrap();
        let download = dir.path().join("Downloads/hyprKvm");
        let records = dir.path().join("state/files");
        let mut storage = RealStorage::new(&download, &records);
        storage.prepare().unwrap();
        std::fs::write(download.join("a.txt"), b"theirs").unwrap();
        storage.create_partial("k1").unwrap();
        storage.write_partial("k1", 0, b"ours").unwrap();
        storage.sync_partial("k1").unwrap();
        assert!(!storage.publish("k1", "a.txt").unwrap());
        assert!(storage.publish("k1", "a (1).txt").unwrap());
        storage.sync_download_dir().unwrap();
        assert_eq!(std::fs::read(download.join("a.txt")).unwrap(), b"theirs");
        assert_eq!(std::fs::read(download.join("a (1).txt")).unwrap(), b"ours");
        assert!(
            storage.create_partial("k1").is_ok(),
            "the name is free again"
        );
        assert!(storage.create_partial("k1").is_err(), "O_EXCL");

        let evil = dir.path().join("evil");
        std::fs::create_dir(&evil).unwrap();
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&evil, other.join(".hyprkvm-partial")).unwrap();
        let mut storage = RealStorage::new(&other, &records);
        assert!(storage.prepare().is_err());
    }

    #[test]
    fn a_transfer_through_real_storage() {
        let dir = tempfile::tempdir().unwrap();
        let storage = RealStorage::new(dir.path().join("dl"), dir.path().join("records"));
        let files = [("x.bin", content(1, 200_000))];
        let (outgoing_files, _) = outgoing(&files);
        let mut sender = Sender::new([1; 16], outgoing_files, 0);
        let mut receiver = Receiver::new(storage, PEER, config(FilesMode::AutoAccept), 0).unwrap();
        let mut now = 0;
        let mut log = Log::default();
        let mut to_receiver: VecDeque<PhoneEvent> =
            sender.offer(now).into_iter().map(phone).collect();
        let mut to_sender = VecDeque::new();
        for _ in 0..10_000 {
            while let Some(event) = to_receiver.pop_front() {
                for out in receiver.handle(event, now) {
                    if let receiver::Out::Send(frame) = out {
                        to_sender.push_back(phone(frame));
                    }
                }
            }
            while let Some(event) = to_sender.pop_front() {
                for out in sender.handle(event, now) {
                    match out {
                        sender::Out::Send(frame) => to_receiver.push_back(phone(frame)),
                        sender::Out::Update(update) => log.sender_updates.push(update),
                    }
                }
            }
            now += 1_100;
            for out in sender
                .tick(now)
                .into_iter()
                .chain(std::iter::from_fn(|| sender.next_chunk(now)))
            {
                if let sender::Out::Send(frame) = out {
                    to_receiver.push_back(phone(frame));
                }
            }
            if to_receiver.is_empty() && to_sender.is_empty() {
                break;
            }
        }
        assert!(finished(&log), "{:?}", log.sender_updates);
        assert_eq!(
            std::fs::read(dir.path().join("dl/x.bin")).unwrap(),
            files[0].1
        );
    }

    #[test]
    fn real_storage_finds_same_size_files_and_reads_them_without_links() {
        let dir = tempfile::tempdir().unwrap();
        let dl = dir.path().join("dl");
        let mut storage = RealStorage::new(&dl, dir.path().join("records"));
        storage.prepare().unwrap();
        std::fs::write(dl.join("a.jpg"), b"12345").unwrap();
        std::fs::write(dl.join("b.jpg"), b"123").unwrap();
        std::fs::write(dl.join(".hidden"), b"12345").unwrap();
        std::os::unix::fs::symlink(dl.join("a.jpg"), dl.join("link.jpg")).unwrap();
        assert_eq!(storage.published_with_size(5).unwrap(), ["a.jpg"]);
        let mut buf = [0; 8];
        assert_eq!(storage.read_published("a.jpg", 1, &mut buf).unwrap(), 4);
        assert_eq!(&buf[..4], b"2345");
        assert!(storage.read_published("link.jpg", 0, &mut buf).is_err());
    }
}
