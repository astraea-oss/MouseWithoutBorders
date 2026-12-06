# File transfer between paired devices

Status: M1 implemented on both sides 2026-12-05 (see
[Implementation notes](#implementation-notes) and the
[test record](../testing/file-transfer-m1.md)); the M0 measurements and the
M1 gate need the CMF phone. M2 (the phone experience) is implemented and
tested on the emulator 2026-12-06; its device checks need the CMF phone. M3–M6
are not started. Branch: `feature/media-remote-and-file-transfer`.
Related: [live grants](live-grants.md) (prerequisite),
[media remote](media-remote.md).

## Outcome

Send photos, videos and any other file between the phone and its paired
computer, in both directions, over the existing encrypted connection.

- **Phone → computer:** pick photos or files in HyprMobile, or choose "Send
  file to computer" in any app's share sheet. Files land in a folder chosen on
  the computer (default `~/Downloads/hyprKvm`) with their original names.
- **Computer → phone:** send from the tray, the CLI or a file-manager entry
  (later, hyprKvm drag-and-drop). Photos and videos go to the gallery and other
  files to `Download/HyprMobile`.
- Both sides show progress, cancel, and a history of recent transfers.

### Scope

| In v1 | Later |
| --- | --- |
| Phones hosted by `edge-receiver-linux` | Windows ↔ phone: Windows has no phone endpoint (computer-role `Hello` only, `apps/edge-controller-win/src/main.rs:920`) |
| The phone's one active pairing (`HyprNative.start` uses the saved pairing) | Several computers at once |
| One active transfer per direction per session | Parallel transfers |
| | Computer ↔ computer, including Windows (M5, separate data connection) |

## Starting point (verified)

- **Clipboard rule.** `README.md:159`: arbitrary files and paths are
  intentionally not sent through the **clipboard**. That stays true. File
  transfer is a separate, explicit, per-device feature that never sends source
  paths. The README is updated in M1 so the two are not confused.
- **Share sheet.** `ShareToPcActivity.kt` accepts `ACTION_SEND` for
  `text/plain` and `image/*` (`AndroidManifest.xml:72`) and routes images into
  the clipboard path. It is unchanged. "Send file" is a separate activity.
- **Frame limits.** `MAX_SECURE_FRAME_BYTES` = 65,519 serialized bytes
  (`crates/edge-protocol/src/lib.rs:18`). Clipboard chunks are **16 KiB**
  (`crates/edge-clipboard/src/lib.rs:15`) and remote view chunks are **56 KiB**
  (`edge-protocol/src/lib.rs:45`).
- **Linux write path.** The Linux phone session is one `select!` loop that
  awaits each secure write inline. That loop also sends pings and remote view
  frames, handles inbound events, and runs the 95 s silence timer
  (`apps/edge-receiver-linux/src/phone.rs:69-77`, `:960-1018`). Clipboard
  images are interleaved one chunk at a time. `edge-clipboard` already has a
  priority rule: `MAX_HIGH_PRIORITY_FRAMES_BEFORE_IMAGE_CHUNK`
  (`crates/edge-clipboard/src/lib.rs:18`).
- **Socket options.** Phone sockets use a 30 s socket timeout (`phone.rs:61`).
  Computer sessions use a 5 s stall timeout and `TCP_USER_TIMEOUT`
  (`main.rs:78`, `:3231`).
- **Phone write path.** HyprMobile's keepalive loop also writes inline. It
  suppresses phone-originated heartbeats with the screen off and relies on the
  computer's pings (`crates/hypr-core/src/keepalive.rs:1132`).
- **Phone platform.** HyprMobile pins five edge crates at `b3ca899…`
  (`crates/hypr-core/Cargo.toml:12`). Its minimum SDK is 29
  (`app/build.gradle.kts:33`).
- **Desktop notifications.** They are posted with freedesktop `Notify`
  (`notifications.rs:319`). There is no `ActionInvoked` listener yet.

## Protocol: `file-transfer-v1`

All messages are `PhoneEvent` variants in v1. The same structs are reused for
computers in M5. Byte payloads use `serde_bytes`. Every message has a test
confirming that its worst-case encoding, with maximum IDs and multibyte names,
fits in `MAX_SECURE_FRAME_BYTES`.

**Receiver announcement.** `FilesInfo { destination_label, max_file_bytes,
max_batch_files, mode }` is sent after negotiation, and again when it changes.

- `destination_label` is display text only, chosen by the receiver, for
  example "Downloads/hyprKvm on Tera".
- `mode` is `Ask` or `AutoAccept`.

**Offer, paged.**

| Message | Content |
| --- | --- |
| `FileOfferStart { transfer_id, file_count, total_bytes, manifest_sha256 }` | `transfer_id` is a random 128-bit value |
| `FileOfferPage { transfer_id, entries: [{ index, name, size, mime, modified_ms }] }` | Each page is filled until its encoded size reaches about 48 KiB |
| `FileOfferEnd { transfer_id }` | The receiver now verifies the manifest and decides |

**Canonical manifest.** The manifest is the `Vec<ManifestEntry>` in index
order, encoded with `rmp_serde::to_vec`. That encodes structs as arrays, so
field order is fixed, and the field order itself is frozen by a golden-vector
test. `manifest_sha256` is the SHA-256 of those bytes. The receiver re-encodes
the received entries to check it, and stores the hash with the transfer record
for replay.

The receiver rejects the offer if any of these is true:

- the indices are not exactly `0..file_count`, in order;
- the sizes do not add up to `total_bytes` (using checked arithmetic);
- the hash of the canonical manifest encoding does not match `manifest_sha256`;
- a name is over 255 UTF-8 bytes or a MIME type over 127 bytes;
- `file_count` exceeds `max_batch_files`, or a size exceeds `max_file_bytes`.

Zero-length files are valid.

**Decision and data.**

| Message | Direction | Content |
| --- | --- | --- |
| `FileDecision { transfer_id, outcome }` | receiver → sender | `Accepted` or `Rejected(reason)`. Reasons: `NotPermitted`, `Declined`, `TimedOut`, `TooLarge`, `NoSpace`, `Busy`, `BadManifest`, `CannotAsk` |
| `FileReplayPage { transfer_id, results: [{ index, state }] }` | receiver → sender | Paged like the offer, at most about 48 KiB each. `state` is `Committed { display_name }`, `ResumeAt { offset }` or `Start`. Only sent for a re-offered transfer |
| `FileReplayEnd { transfer_id }` | receiver → sender | All states sent. Credit is granted only after this |
| `FileCredit { transfer_id, bytes }` | receiver → sender | Permission to send more bytes |
| `FileChunk { transfer_id, index, offset, bytes }` | sender → receiver | At most 56 KiB, strictly in order |
| `FileDone { transfer_id, index, sha256 }` | sender → receiver | Ends one file |
| `FileResult { transfer_id, index, outcome }` | receiver → sender | `Committed { display_name }`, `HashMismatch`, `WriteFailed`, `Cancelled` |
| `FileCancel { transfer_id, reason }` | either | Ends the transfer |

**Credit.**

- The receiver grants up to a 4 MiB window. It returns credit only after
  writing the bytes to the destination file descriptor, batched per 1 MiB.
- A chunk beyond the granted credit, out of order, or for an unknown index is a
  protocol error. It cancels **that transfer**, not the session.
- Credit is not a liveness signal: it never resets the session's silence
  timer.

**Limits.**

- `max_file_bytes` defaults to 4 GiB.
- `max_batch_files` defaults to 500.
- Each session has one active transfer per direction, plus up to 8 queued
  offers.
- Retained partial files: at most 8 GiB in total and 24 h old. The oldest are
  removed first.

## Durable receipts and resume

The aim is that retries never create duplicates or lose data.

**Receipt store.** The receiver keeps a durable store of **transfer records**,
written atomically under the state directory.

- Key: (authenticated peer fingerprint, `transfer_id`).
- Each record holds the `manifest_sha256` and, per index, its state: pending,
  publishing (see below), or committed with its display name, size, SHA-256
  and commit time.
- Eviction removes **whole transfers**, never single entries, so a committed
  batch can never look partly new.
- **Retention.** Every record is protected for 7 days, which covers the
  sender's 24 h automatic retry window with margin. Count pressure never
  evicts a protected record. The hard cap is 10,000 transfers per receiver. At
  the cap, with every record still protected, new offers get `Rejected(Busy)`
  rather than evicting a record.
- **Durability.** Every record update uses the existing `write_atomic`
  barrier: write a temporary file, fsync it, rename it, then fsync the
  directory (`crates/edge-crypto/src/lib.rs:527`). Records are moved into
  `edge-common` so `edge-files` can reuse them. An update is durable before
  the protocol message that depends on it is sent.
- The committed state is saved **before** `FileResult::Committed` is sent.

**Sender retry window.** The sender retries an unfinished transfer
automatically for at most **24 h** from the first offer, which is well inside
the 7-day deduplication guarantee. After that the transfer shows as failed. A
manual **Send again** creates a new `transfer_id`, and the UI warns that files
already received will be duplicated.

**Repeated offer.** When the same peer offers the same `transfer_id` again:

- With the same `manifest_sha256`, the receiver answers `Accepted`, then sends
  the replay pages:
  - `Committed` for files already published;
  - `ResumeAt` for files with a valid partial;
  - `Start` for the rest.

  The sender skips committed files. A lost `FileResult` therefore never
  produces `photo (1).jpg`.
- With a different manifest, the offer is `Rejected(BadManifest)`.
- From another peer, the ID is unknown. Receipts are per peer.

**Partial files.**

- Each partial is bound to its peer, `transfer_id`, `index` and manifest entry
  in a small sidecar.
- The receiver fsyncs the partial before advertising any resume offset.
- On resume it **rehashes the existing partial** rather than persisting hash
  state (`sha2` cannot serialize state). That takes seconds for a few GB, and
  only on resume.

**Source changes.**

- The sender records each file's size and modification time, and for desktop
  files its file identity (device and inode, or the Windows file ID).
- On resume, a mismatch cancels that file with `SourceChanged`. It does not
  silently send a different file.
- The receiver's final SHA-256 check is the backstop. On `HashMismatch`, that
  one file is retried from offset 0 once, then fails.

**Publication transaction.** This closes the crash window between
publishing a file and recording it.

1. Verify the hash, then fsync the partial file **and the
   `.hyprkvm-partial/` directory**, so the partial's directory entry is
   durable before any record refers to it. (The directory is also fsynced
   once when each partial is created.) When `.hyprkvm-partial/` is first
   created, `download_dir` itself is fsynced as well, so the staging
   directory's own entry is durable before any partial is recorded. The same
   rule applies to every newly created directory in the receipt store's
   path.
2. Save the index as **publishing** in the transfer record, with the intended
   name and the partial's stable identity: device and inode on Linux, the file
   ID on Windows, the content URI on Android.
3. Publish (rename, or clear `IS_PENDING`).
4. On Linux, fsync the destination directory.
5. Save the index as **committed**, then send `FileResult`.

On restart, each **publishing** entry is reconciled:

- The partial is still at its partial path: publication never happened.
  Before redoing step 3, check that the partial's identity matches the record
  and rehash its content against the verified SHA-256. If either check fails,
  discard the partial and mark that index `Start`.
- A file under the intended name or one of its `(n)` variants has the recorded
  identity: it is ours (a rename keeps the inode), so mark it committed under
  that name. A file with a **different** identity is an unrelated file that won
  the name, and is never claimed.
- Android: the URI exists with `IS_PENDING=1`, so clear the flag. With
  `IS_PENDING=0` it is already published, so mark it committed.
- Neither is found. Because of the barriers in steps 1 and 4, this can only
  mean the file was published and then moved or deleted by the user. Mark it
  committed and record "moved".

**Crash tests.** Kill the receiver at each of these points, then restart and
re-offer:

- before the fsync;
- after the fsync but before **publishing** is saved;
- after **publishing** but before the rename;
- after the rename but before the directory fsync;
- after publication but before **committed** is saved;
- after **committed** but before `FileResult`.

Each must leave exactly one published file with the correct content, and must
never claim an unrelated colliding file.

Killing the process leaves the kernel's page cache intact, so it cannot test
lost directory entries. `edge-files` therefore performs all filesystem calls
through a small `Fs` trait. A fault-injecting implementation discards any
operation not yet covered by an fsync at each crash point, which simulates
power loss. One manual power-loss run (in a VM with `dm-flakey` or a hard
reset) confirms that the real implementation behaves the same.

If the receiver creates `download_dir` itself, for example the default
`Downloads/hyprKvm` on first use, the parent `Downloads` is fsynced too.

**First-transfer test.** Starting with `download_dir` absent, the fault layer
drops
the unsynced creation of `download_dir` or `.hyprkvm-partial/` while keeping
the `publishing` record. This cannot occur once the barrier above is in place, and the test
proves it: recovery never reports "moved" for a file that was never
published.

**Retention test.** A lost result, then 1,000 newer transfers, then the retry.
The retry is still recognised and nothing is duplicated.

## Desktop storage (Linux v1; Windows in M5)

**Directory-anchored operations.**

- Open `download_dir` once as a directory handle. Use `rustix` `openat`
  family calls, or `cap-std`; choose in M1.
- Create `.hyprkvm-partial/` inside it with `mkdirat`, mode 0700. Verify that
  it is a real directory, never a symlink. Every partial and final file is
  created relative to that handle, with `O_NOFOLLOW`.
- The `download_dir` path itself may be a symlink, since it is the user's
  choice. Nothing beneath it is followed.

**Write and publish.**

- Partial files are created with `O_CREAT | O_EXCL`.
- Publication uses `renameat2(RENAME_NOREPLACE)`. On `EEXIST`, it tries the
  next name: `name (1).ext`, `name (2).ext`, and so on, up to 1,000 attempts.
  Nothing is ever overwritten, even if a file appears between the check and
  the rename.
- Windows (M5) uses `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`, the
  equivalent no-replace move.
- Partial files live inside `download_dir`, so publishing never crosses
  filesystems.

**Name sanitising** happens in `edge-files` and is applied on every platform,
so names are portable. It removes:

- path separators, NUL and control characters, and the Windows-invalid
  characters `<>:"|?*` (which also blocks alternate data streams);
- a leading `.` or `-` (renamed, not dropped);
- trailing dots and spaces;
- Windows device names, with or without an extension (`CON`, `CON.txt`, `COM1`
  to `COM9`, `LPT1` to `LPT9`, `NUL`, `AUX`, `PRN`).

Names are normalised to NFC and limited to 255 bytes **after** any collision
suffix. The stem is truncated at a character boundary and the extension kept.
An empty result becomes `file`.

**Free space.** Before accepting, check free space with `statvfs` on the
directory handle. It must cover `total_bytes` plus 1 GiB or 5% of the disk,
whichever is smaller. Running out mid-transfer cancels that file and deletes
its partial.

## Android storage and sources

**Receive.** Gallery media goes to `MediaStore.Images` or `MediaStore.Video`
under `Pictures/HyprMobile` and `Movies/HyprMobile`. Everything else goes to
`MediaStore.Downloads` under `Download/HyprMobile`. Each file goes to exactly
one place, never both.

- **Writing.** Insert a row with `IS_PENDING=1` and write through
  `openFileDescriptor(uri, "rw")`. MediaStore entries are real files, so they
  can be reopened and seeked to resume. The pending URI is stored in the
  partial's sidecar.
- **Commit.** After the hash check: clear `IS_PENDING`, write the receipt, then
  send `FileResult`. MediaStore picks a unique display name itself, so nothing
  is overwritten.
- **Abandon and recovery.** A cancelled or expired partial deletes its pending
  URI. At service start, the app queries its own pending entries
  (`OWNER_PACKAGE_NAME`, `IS_PENDING=1`, our relative paths) and deletes any
  with no sidecar. Android also removes pending items after 7 days.
- **Optional custom folder.** The user can choose a folder with
  `ACTION_OPEN_DOCUMENT_TREE` (with a persisted permission). A document
  provider might not support seeking, atomic renames or free-space queries.
  So, for this option:
  - files are staged in app-private storage and resumed there;
  - after verification, they are copied to the provider, then the staged copy
    is deleted;
  - if the copy fails, the staged file is kept, the user gets "Couldn't save to
    <folder>" with **Save to Downloads instead**, and the transfer stays
    `Committed` (the file exists on the phone).
  - Free space for staging is checked with `StorageManager.getAllocatableBytes`.

**Send.**

- **Picker sources.** The Photo Picker (`PickMultipleVisualMedia`) and
  `ACTION_OPEN_DOCUMENT` (multiple) are used. The app calls
  `takePersistableUriPermission` where the provider allows it, then reads in
  place, so these files can be resumed after the process dies.
- **Seekability.** When a source is acquired, its descriptor is checked with
  `fstat` (it must be a regular file) and a test `lseek`. Pipe-backed or
  socket-backed sources (some cloud and virtual providers) are **staged before
  the offer**, even when their size is known and access is persistable. A
  resume therefore always seeks a real file.
- **Share sheet.** A new exported `SendFileActivity` handles `*/*` for
  `ACTION_SEND` and `ACTION_SEND_MULTIPLE`. Share-sheet grants are temporary,
  so these items are **copied to app-private staging before the offer**. The
  copy is bounded by the staging quota (4 GiB, after a free-space check). The
  same applies to any URI whose size is unknown (`OpenableColumns.SIZE` null)
  or whose provider will not persist access.
- **Lost access.** A source that becomes unreadable fails that file with
  `SourceUnavailable`. It is not resumable, and the reason is shown.
- **Descriptor ownership.** Kotlin opens a `ParcelFileDescriptor` and passes
  `detachFd()` to Rust through `HyprNative`. Rust owns and closes it.
  Protocol, hashing and the state machine all live in hypr-core.
- **Photo Picker on API 29–32.** These versions use the AndroidX contract,
  which falls back to the document picker when the system picker is missing.

**Consent on the phone.**

- **Offer notification.** An incoming offer posts a high-priority notification
  with **Accept** and **Decline** actions. It works locked and with the UI
  closed. The page's sheet is a second way to answer.
- **No notification permission.** If notification permission is denied
  (Android 13+), offers are answered `Rejected(CannotAsk)`, unless the user
  has set auto-accept for this computer. The computer shows "Phone can't ask
  for permission: open HyprMobile".
- **Timeout.** Two minutes without an answer means `Rejected(TimedOut)`.

## Transport and fairness

**Who shares a connection with what.** Keyboard and mouse are on the computer
↔ computer session. A phone transfer competes with:

- remote view (input, frames, acknowledgements);
- media frames;
- clipboard;
- pings.

It never competes with forwarded KVM input. Input cannot meaningfully slow a
transfer.

**Why ordering alone is not enough.** On one TCP connection:

1. data already in the kernel send buffer delays later frames;
2. one lost segment holds back everything behind it (head-of-line blocking);
3. a long inline write in the current loops delays pings and inbound handling.

Queueing in the Wi-Fi access point affects every connection equally, so
pacing is needed in any design.

**Phone ↔ computer: the existing session (M1).** The same scheduler and writer
are used on both ends: `edge-kvm` and, through the pinned crates, hypr-core.

- **Scheduler module.** A `FrameScheduler` module in `edge-protocol`, which
  hypr-core already depends on, so there is no new git dependency. It
  generalises the `edge-clipboard` rule. Each session loop queues frames
  instead of writing inline, and **a dedicated writer task** owns the secure
  writer. There are two lanes:
  - control: bounded at 256 frames, always first;
  - bulk: holds one chunk, and is pulled only when the control lane is empty
    and credit is available.

  Each frame write has a 10 s timeout. A stuck write closes the session,
  instead of silently stalling it.
- **Enqueueing never waits.** The session loop uses `try_send` and never
  awaits the writer. For each traffic class:
  - **Control frames** (pings, acknowledgements, input results, commands,
    decisions, credit): a control lane that stays full means the peer is not
    reading. Its 256 slots are a stuck-session signal, so the session closes.
  - **Latest-value state** (`WindowFocusUpdate`, `MediaState` per player,
    transfer progress): one slot per key. A newer value replaces the queued
    one.
  - **Bulk streams** each have their own source and only offer a chunk when
    their flow control allows it:
    - remote view or video frames (the existing acknowledgement and in-flight
      limits);
    - clipboard image chunks (one transfer at a time, as today);
    - media artwork chunks;
    - file chunks, the only stream governed by `FileCredit`.
- **Turns for bulk despite control traffic.** Control frames go first, but
  the writer counts control frames sent while any bulk chunk is waiting. After
  **12** in a row, the next write is a bulk chunk, even if control is
  non-empty. A control frame therefore waits behind at most one bulk chunk.
- **Choosing which bulk chunk: weighted round robin.** The cycle is
  `V C V A V C V F`: video 4 turns, clipboard 2, artwork 1, files 1. A source
  with nothing eligible is skipped, and the next eligible slot is used, so an
  idle class's turns go to the others. When all four classes are always
  eligible and control traffic never stops, the worst cases are:
  - **Files** get 1 turn in every 8 bulk turns.
  - **Artwork** gets 1 turn in every 8.
  - **A clipboard image chunk** waits at most 3 bulk turns between its turns
    (the longest gap in the cycle). Each of those turns can follow 12 control
    frames, so at most 3 × (12 + 1) + 12 = 51 other frames pass between
    clipboard chunks. That keeps the existing guarantee of one image chunk
    within `MAX_HIGH_PRIORITY_FRAMES_BEFORE_IMAGE_CHUNK` (64) other frames.
  - **Video** keeps half of the bulk turns.
- **The clipboard's due override.** The existing `ImageTransferSchedule`
  counts **both** sent and received non-clipboard frames
  (`crates/edge-clipboard/src/lib.rs:40`, used by `SecureFrameWriter` in
  `crates/edge-runtime/src/lib.rs:109`). So inbound input can make a clipboard
  chunk due before its weighted turn comes. The scheduler reuses that type
  unchanged:
  - When `image_chunk_is_due()` is true and a clipboard chunk is eligible, the
    **next** write is that chunk. It goes ahead of both control frames and the
    weighted cycle.
  - That write counts as clipboard's next turn: the cycle pointer moves past
    the next `C` slot, so the clipboard does not also get a second turn
    straight away.

  The existing bound (one chunk within 64 other frames, either direction) is
  preserved exactly, and the weighted cycle only governs order when nothing
  is due.
- **Revocation.** Queued frames carry the grant generation they were created
  under. The writer drops frames whose generation was revoked
  ([live grants](live-grants.md)).
- **`TCP_NOTSENT_LOWAT`.** Set to 128 KiB on both ends. It bounds the
  **unsent** data a new frame can sit behind. It is not an end-to-end latency
  bound, because data already in flight still depends on the congestion
  window. That is measured, not assumed. If the option is rejected, set
  `SO_SNDBUF` to 256 KiB and log the fallback.
- **Pacing.**
  - **Probe.** Existing ping round trips are not available on both ends: the
    phone stops sending heartbeats with the screen off, and they are its only
    RTT sample (`keepalive.rs:1132`, `:1173`). So **the sender of a transfer
    sends its own probe**: `FileProbe { nonce }` on the control lane every
    second while sending. The receiver answers `FileProbeAck { nonce }` on its
    own control lane. This measures control-lane round-trip time under load,
    from either end, screen on or off.
  - **Baseline.** Three probes are sent before the first chunk, and their
    median is the idle baseline.
  - **Rate.** Start at 80% of the rate measured over the first 4 MiB. Halve it
    when probe round-trip time exceeds the idle baseline, taken before the
    transfer starts, by 50 ms. Otherwise raise it 10% per second.
  - **Stale samples.** With no probe answer for 3 s, drop to 50% and stop
    increasing until answers resume.
- **Liveness and progress are separate.** The session's ping and silence
  timers are unchanged (95 s for phones). A transfer has its own deadline:
  30 s with no credit or no chunk cancels **that transfer** with `Stalled` and
  keeps the session.
- **Screen off.** The phone keeps sending while its foreground service runs.
  If Doze suspends the network, the transfer stalls and later resumes.

**M1 gate: the decision to keep phones on one connection.** Run on Tera and
the CMF phone over Wi-Fi with PIA on, and record it in `docs/testing/`.

- **Baseline.** Measure unloaded link capacity with `iperf3`. Measure idle
  control round-trip time with the ping/pong timestamps the receiver already
  takes.
- **Clean-link run.** A 2 GB transfer each way, then both ways at once.
  - Throughput must reach at least 25 MB/s, or 60% of the `iperf3` capacity,
    whichever is lower.
  - Control round-trip time p95 may rise by at most 30 ms over idle.
  - Remote view Text mode must keep at least 80% of its idle frame rate.
  - Audio must show zero new underruns over 10 minutes.
- **Loss run.** `tc netem loss 1%` on the computer. Only latency and liveness
  are judged here: control round-trip time p95 may rise by at most 100 ms, and
  there must be no session drops.
- **Screen-off run.** The phone locked for 10 minutes mid-transfer. The
  transfer must finish or resume correctly.
- **If a criterion fails,** phone bulk data moves to the data connection (M5
  mechanism) before M2. A second connection cannot add Wi-Fi capacity, so a
  throughput shortfall alone, with good latency, is a tuning issue, not a
  reason to switch.

**Computer ↔ computer: a separate data connection (M5).** Lagging forwarded
input, or a dropped KVM session, costs too much to risk.

- **Token.** The parent session issues a fresh random 128-bit
  `data_channel_token` per session, over the encrypted control session.
- **Admission.** The data connection dials the same port and runs the same
  Noise handshake with the same pinned identity. Its first frame is
  `DataChannelHello { token }` instead of `Hello`. The acceptor
  (`apps/edge-receiver-linux/src/acceptor.rs:147`) routes it **before** PC
  session admission. It accepts the connection only if all of these hold:
  - the token matches a live parent session;
  - the authenticated identity equals that session's peer;
  - the peer holds the `Files` grant;
  - no data channel already exists for that session.
- **No takeover.** A data connection can never become or replace a KVM
  session.
- **Lifetime.** When the parent session ends, its data channel closes. In
  `transport = connect` mode, the dialling side opens both connections.
- **Compatibility.** Used only when both peers advertise
  `file-data-channel-v1`.

## Computer side: config, UI, IPC

```toml
[files]
enabled = true
download_dir = "~/Downloads/hyprKvm"   # default: XDG Downloads/hyprKvm
max_file_bytes = 4294967296
auto_accept_phones = false              # ask (hyprKvm's Files popup); changed 2026-12-06
```

- **Location.** Received files go where the user points. Configuration and
  state stay portable as before.
- **Local control commands.** These extend `control.rs` and are later carried
  by hyprKvm's `edge-control`:
  - `send-files <phone> <paths…>`
  - `transfers` (list, or `--follow` to stream events)
  - `transfer-accept <id>`, `transfer-decline <id>`, `transfer-cancel <id>`
- **Linux UI before hyprKvm.**
  - Tray: **Send files to <phone>…** opens the XDG portal FileChooser with
    multiple selection, and **Open received files**.
  - Desktop notification for an incoming offer, with Accept and Decline
    actions, when the phone is set to ask.
  - Completion notification with **Open** and **Show in folder**.

  This needs a new `ActionInvoked` listener and an in-memory map from
  notification ID to the locally committed path. The path is never sent.
- **File managers.** Dolphin service menu and Nautilus script under
  `integrations/files/`, calling `edge-receiver-linux send-files`.
- **Settings.** The egui settings window gains only the save folder and the
  auto-accept switch. A large egui transfer UI is not built.
- **hyprKvm (M6).** A Files card (drop zone, save folder, recent transfers), a
  Transfers view and an offer popup. This depends on hyprKvm M1 (control
  service), M2 (Home) and **M3** (popups and live grants).

## Phone UI (HyprMobile)

- **Files tile** on the home screen: shows an active count or "Send". It
  replaces nothing; the Media tile is separate.
- **Files page:**
  - Header: "Saves to <destination_label>", taken from `FilesInfo`.
  - **Send photos** and **Send files** buttons.
  - **Active** list: thumbnail (local files only), name, size, progress, speed,
    time left, Cancel. Batches collapse to "12 photos · 48 MB".
  - **Incoming offer** sheet: sender, file names and sizes (the first 20, then
    "+N more"), total, Accept/Decline. There are no thumbnails, because none
    are on the wire.
  - **History** of the last 50 transfers, stored locally as metadata only.
    Received files keep their content URI, so tapping opens them. A sent item
    whose source access has lapsed shows "source no longer available" instead
    of Open. Clearing history never deletes files.
  - **Settings:** save location (default or a chosen folder), "Ask before
    accepting from <computer>".
- **Notifications:** progress per batch with Cancel, a completion notification
  with Open/Share, and the offer notification described under Consent.
- **Mockup first.** `docs/mockups/file-transfer.html`, matching
  `hyprkvm-ui.html` and the HyprMobile theme, is the first M2 task.

## Delivery across repositories

Every protocol change follows the same steps:

1. Merge the edge-kvm commit to `main`.
2. Bump **all five** `edge-*` `rev`s in HyprMobile's
   `crates/hypr-core/Cargo.toml` together.
3. Commit `Cargo.lock`.

Each HyprMobile milestone names the edge-kvm commit it requires.

## Milestones

**M0 — feasibility (no protocol).**

- [ ] **Raw throughput.** One Noise session with 56 KiB chunks, Tera ↔ CMF
  phone, PIA on. Run with and without `TCP_NOTSENT_LOWAT`, and record
  `iperf3` capacity.
- [ ] **Android checks:**
  - a resumable `IS_PENDING` write of 1 GB from the foreground service;
  - Photo Picker and share-sheet `ACTION_SEND_MULTIPLE` on Nothing OS and an
    API 29 emulator;
  - whether persisted access is allowed on picker URIs;
  - a second TCP connection to the same port under PIA, for the fallback.

**M1 — engine and a two-ended slice.** Depends on [live grants](live-grants.md).

- [x] **edge-kvm:**
  - the `edge-files` crate (state machine, sanitising, receipts, partial files
    and resume, quotas);
  - `FrameScheduler` and the writer task in the Linux phone session;
  - `file-transfer-v1`;
  - Linux storage and the minimal tray and CLI send;
  - the README clarification.
- [x] **HyprMobile**, at the M1 commit with the coordinated bump (built on
  HyprMobile `feature/media-remote`; the rev bump waits for edge-kvm `main`;
  received files are staged and imported into MediaStore, see the record):
  - the same scheduler and writer task in hypr-core;
  - a minimal sender (document picker) and MediaStore receiver;
  - temporary Diagnostics-page buttons. There is no final UI yet.
- [x] **Tests** ([record](../testing/file-transfer-m1.md)), except the
  probe-staleness and full-duplex runs on a device:
  - largest encodings;
  - paging and manifest-hash mismatches;
  - over-credit, out-of-order and zero-length files;
  - hostile names, and simultaneous creation of the same name;
  - a symlinked `.hyprkvm-partial`;
  - disk full;
  - crash points with lost-result replay;
  - `SourceChanged`;
  - revocation during an offer and during a write;
  - a stuck write;
  - a full control lane;
  - a control lane that stays **non-empty without overflowing**, with video,
    clipboard, artwork and files **all eligible at once**: each class meets
    its bound above, and no clipboard chunk waits behind more than 64 other
    frames;
  - the same, plus a stream of **inbound** frames (forwarded input, remote view
    acknowledgements) that drives the clipboard budget to 64 between two `C`
    slots. The due override sends the clipboard chunk on the next write, and
    the cycle does not then give clipboard a second turn;
  - a remote-view stream, a transfer and a revocation at once, with fairness
    and nothing sent after the revocation;
  - probes going stale;
  - a pipe-backed source that has a known size and persistable access;
  - a fully committed 500-file replay at the maximum name length, which must
    page correctly;
  - the golden manifest encoding;
  - a stalled transfer that must not drop the session;
  - full duplex.
- [ ] **Run the M1 gate** and decide the phone transport.

**M2 — phone experience.** The mockup ([`docs/mockups/file-transfer.html`](../mockups/file-transfer.html), round 1 drafted 2026-12-06; picked: Pick D Grid, Send A Ledger, Phone asks B Takeover, Computer asks A Popup), the Files tile and page,
`SendFileActivity`, Photo Picker, staging, the offer notification, history and
the custom-folder option. Implemented 2026-12-06; see the M2 notes below.

**M3 — computer → phone polish.** The portal picker, offer and completion
notification actions, file-manager integrations, and the egui save-folder
field.

**M4 — hardening.** Quotas under pressure, 24 h partial expiry, start-up
recovery of pending MediaStore entries on both sides, and process-death tests
on Android.

**M5 — computer ↔ computer.** The `PeerFeature::Files` grant, the data
connection, and the Windows storage backend and Explorer "Send to" entry.
Repeat the gate for forwarded mouse latency with 1% loss: no KVM session drops,
and p95 input latency within 10 ms of idle.

**M6 — hyprKvm UI.** After hyprKvm M1–M3.

### Future: an in-app photo picker past 100

Android's Photo Picker returns at most 100 items per pick
(`MediaStore.getPickImagesMaxLimit()`); picking again adds to the selection,
up to the protocol's 500 files per send. For sends of hundreds or thousands
of photos (a month of photos at once), HyprMobile gets its own picker:

- **Full library access.** `READ_MEDIA_IMAGES` and `READ_MEDIA_VIDEO` with
  "Allow all" (`READ_MEDIA_VISUAL_USER_SELECTED` alone keeps today's
  limits). The picker queries MediaStore directly, so:
  - there's no per-pick cap;
  - real file names come through (no `IMG_<date>` renaming);
  - nothing depends on persisted URI grants, which Android caps at about
    512 per app; a resume reopens each item by its MediaStore ID.
- **The grid.** Albums and dates to browse, multi-select with drag, and a
  virtualised grid: only the tiles on screen (plus a margin either side) are
  rendered, with thumbnails loaded and dropped as you scroll, so thousands of
  items cost no more than a screenful.
- **Selection by ID.** The selection holds MediaStore IDs, not open
  descriptors; each file is opened when its turn to send comes.
- **Sends past 500.** Send splits the selection into consecutive transfers
  within the protocol limit, shown as one progress view, so a cancel or a
  changed file only redoes one part. Raising `max_batch_files` instead would
  need both sides updated together.
- **The computer's duplicate check** indexes the save folder once per
  transfer rather than listing it per file.
- The system Photo Picker stays as the fallback when full access isn't
  granted. Play Store policy restricts full library access to apps built
  around media, which doesn't matter while HyprMobile is sideloaded.

## Acceptance (Tera and CMF phone unless stated)

- **Photos to the computer.** Ten photos chosen in the Photo Picker arrive in
  `~/Downloads/hyprKvm` with their original names and matching SHA-256
  hashes. Open and Show in folder work.
- **Lost result.** The computer drops the connection after committing a file
  but before `FileResult`. The phone re-offers, and that file is not
  duplicated.
- **Interrupted transfer.** Switching Wi-Fi off halfway through a 2 GB video,
  then on again, resumes from the durable offset. The file is byte-identical.
- **M1 gate.** Every gate criterion holds, and the run is recorded in
  `docs/testing/`.
- **Hostile names.** `../../.bashrc`, `CON.txt`, `a:b`, a 300-byte name and
  an existing name all produce safe, unique names inside the folder.
  Concurrent offers of the same name never overwrite each other.
- **Refusals.** Without the `files` grant, or after a decline, timeout or
  revocation, no bytes are written, and any partial file is removed.
- **Disk space.** A full disk is rejected up front. Running out mid-transfer
  cancels cleanly and removes the partial.
- **Computer to phone, locked.** A computer → phone offer to a locked phone
  shows Accept and Decline on the lock screen. After acceptance, photos appear
  in the gallery and documents in Downloads.
- **Phone killed mid-transfer.** A transfer from a picked document resumes
  after the phone process is killed. One from the share sheet resumes from
  staging.
- **No paths leak.** No source paths appear in protocol frames, logs or
  history, only display names.

## Decisions made (were open questions)

1. **Computer → phone asks by default.** The offer notification includes
   "Always accept from this computer".
2. **Files are byte-exact, including EXIF and location.** It is the user's own
   device. A "strip location from photos I send" toggle may come later.
3. **Received files are stored flat**, not in a folder per device. The device
   appears in history.

## Implementation notes

M1, edge-kvm half (2026-12-05):

- **Scheduler.** `edge-protocol::scheduler::FrameScheduler` implements the
  lanes, the `V C V A V C V F` cycle, bulk after 12 control frames and the
  clipboard's due override. `ImageTransferSchedule` moved into
  `edge-protocol` unchanged (re-exported by `edge-clipboard`). Tests check
  the bounds under full load, with and without inbound traffic.
  `edge-protocol::outbox::Outbox` is the writer task (10 s write timeout,
  a full control lane closes the session), generic over a `FrameWrite`
  trait so hypr-core can reuse it with its own Noise writer.
- **Revocation** purges queued frames by feature tag (`"media"`, `"files"`)
  and waits out an in-flight write of that tag, rather than comparing grant
  generations. It gives the same guarantee: nothing of the feature is written
  after the session acknowledges.
- **Phone session.** Every frame goes through the outbox. Remote view frames
  take the video bulk class, clipboard chunks the clipboard class, artwork
  the artwork class, and file chunks plus `FileDone` (which must follow the
  last chunk) the files class. `WindowFocusUpdate` and `MediaState` are
  latest-value slots. Clipboard code is generic over a `FrameSink`, so PC
  sessions still write inline.
- **Sidecars** are the transfer record. The record holds each partial's state
  (`Partial { started_ms }`), and the partial's file name encodes peer,
  transfer and index. The record is saved before the partial is created, and
  orphaned partials are deleted at start-up.
- **Atomic record writes** live in `edge-files`' `RealStorage` (same barrier
  as `write_atomic`: temp, fsync, rename, fsync directory) rather than moving
  `write_atomic` into `edge-common`.
- **Fault injection.** `MemStorage` models durable versus volatile data and
  directory entries; `power_loss()` keeps only what an fsync covered. The
  crash test kills the receiver after *every* storage operation of a
  transfer, including the first transfer into a missing download directory,
  restarts, retries, and checks for exactly one correct copy, with an
  unrelated colliding file never claimed. This covers the six named crash
  points and every point between them. The manual power-loss run (dm-flakey)
  is still to do.
- **A source changing between offers** cancels the whole transfer with
  `SourceChanged` (the protocol has no per-file cancel). A file whose hash
  fails is retried from 0 once, then cancels with `SourceChanged`.
- **Retry across reconnects** is in memory (the hub keeps an unfinished send
  for the phone for 24 h). Persisting sends across a receiver restart is M4.
- **Desktop notifications** on offer (ask mode) and completion are plain;
  Accept/Decline/Open actions (an `ActionInvoked` listener) are M3. Ask mode
  is answered with `transfer-accept` / `transfer-decline`.
- **Not yet measured:** `TCP_NOTSENT_LOWAT` is not set yet; it belongs with
  the M1 gate measurements on the real phone.
- **Phone receiving (M1).** The engine publishes into app-private staging;
  Kotlin then imports each file into MediaStore as an `IS_PENDING` entry,
  publishes it and deletes the staged copy (the plan's custom-folder pattern).
  A crash after the MediaStore commit but before the delete would import the
  file again at the next start; writing straight into pending MediaStore
  entries (the plan's design) is M4. The phone auto-accepts from its own
  paired computer until M2's offer notification.

M2, the phone experience (HyprMobile, 2026-12-06):

- **edge-files.** The receiver's `Update::Accepted` now carries the offered
  `(name, size)` list (files arrive in that order, so the phone derives
  per-file progress from sizes and the byte count), and `Receiver::refuse`
  answers a waiting offer with any rejection (`CannotAsk`).
- **Picking.** The Files page (Pick D, Grid) keeps the selection in hypr-core
  as descriptors Rust owns, with 240 px JPEG thumbnails, until Send. The
  Photo Picker hides real names on Android 14+ (`26.jpg`), so those items are
  named like a camera does from their date taken (`IMG_20261206_125432.jpg`);
  the document picker keeps real names.
- **Share sheet.** `SendFileActivity` ("Send file to computer") stages every
  item into app-private storage (4 GiB cap, 256 MiB reserve) and sends at
  once. It stays open (invisibly) until the copies are made, since the share
  grant can end with it.
- **Asking.** Computer → phone asks by default: the Takeover (03 B) over any
  page while the app is open, and a high-priority notification with Decline,
  Accept and Always accept (lock screen visible). If notifications are off and
  auto-accept isn't set, the offer is refused with `CannotAsk`. "Always
  accept" is stored as `file-auto-accept` in the app's data directory.
- **Progress.** The Ledger (02 A) shows the total, speed, time left and a bar
  per file. A low-priority notification shows the batch's progress with
  Cancel, then a completion notification (tap opens a single received file).
- **History** keeps the last 50 finished transfers (metadata only) in
  `file-history.toml`; a received file opens by the name it was saved under
  (Kotlin remembers its content URI). Clearing never deletes files.
- **Custom folder.** `ACTION_OPEN_DOCUMENT_TREE`, persisted; received files
  are copied in after verification. Deviation: if that copy fails, the file
  goes to the default place with a toast, rather than staying staged behind a
  "Save to Downloads instead" prompt.
- **Emulator checks (2026-12-06):** Photo Picker and document picker
  selection with thumbnails and take-out; phone → computer (4 photos;
  SHA-256 equal); cancel of a mixed batch mid-transfer ("Stopped · 1 of 3
  arrived"); computer → phone via the Takeover and via the notification with
  the app in the background (40 MB video, PDF, photo; SHA-256 equal, landing
  in Movies, Download and Pictures/HyprMobile); decline; Always accept (the
  queued offer and the next one went without asking); multi-file share from
  the Files app; custom folder; history across a restart.
- **Still to check on the CMF phone:** the lock-screen offer, Nothing OS's
  Photo Picker and share sheet, the gesture-navigation inset (the dock clears
  48 px for a 3-button bar), and a large transfer resuming after the phone
  process is killed.
- **Noted, not changed:** a cancelled send leaves the computer's partial in
  `.hyprkvm-partial` for a resume until it expires (engine behaviour from M1).

Computer side in hyprKvm (2026-12-06, ahead of M3/M6 at the user's request):

- **Protocol.** `edge-control` adds `Transfers`, `SendFilesToPhone`,
  `TransferAction`, `SetFilesAutoAccept`, an `Event::Transfers` push (the
  receiver polls its hub every 400 ms for subscribed clients and sends the
  list when it changes), `PhoneState.files`, and `files_download_dir` /
  `files_ask` in the settings draft.
- **Settings → Files from phones.** Save folder (Browse… opens the portal's
  folder chooser from Rust; the page never handles paths) and Ask first.
  Saving restarts the backend, like any settings change.
- **Send files** on a phone card (the portal's file chooser), with the
  transfer's progress, Cancel and the outcome under the card.
- **The Files popup** (design 04 A) opens by itself when a phone's offer waits
  in ask mode (`hyprkvm --route files`, via the receiver's `on_ask` hook):
  Accept, Decline, "Don't ask again" (applied live without a restart), the
  2-minute countdown, then per-file progress and Open / Show in folder. It
  floats and doesn't take focus. The egui save-folder field from M3 is no
  longer needed.

Duplicates (2026-12-06):

- **Receiver keeps one copy.** Before publishing, the receiver looks for a
  visible file of the same size in the download folder and compares SHA-256
  (the incoming hash is already known). An identical file is kept instead:
  the partial is deleted and the record says `Committed { duplicate: true }`
  with the existing name, written before the partial goes. A same name with
  different bytes is still numbered. On for the computer; the phone's engine
  publishes into staging, so its check is in the MediaStore import instead
  (against files the app saved and the chosen folder).
- **`file-transfer-duplicates-v1`.** A peer that advertises it is told
  `FileOutcome::Duplicate`; others hear `Committed` (frames are positional
  MessagePack, so a new variant can't go to an older peer).
- **Selection.** The phone leaves out a file picked twice (same inode, or the
  same name, size and time).
- Both UIs show "N already here / on this phone / on <computer>".
- **Not done:** skipping before the bytes are sent (needs per-file hashes in
  the offer).
