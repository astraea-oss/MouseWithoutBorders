# Live device grants (shared prerequisite)

Status: implemented (2026-12-04) on `feature/media-remote-and-file-transfer`;
see [Implementation notes](#implementation-notes). Media and files cleanup
hooks arrive with those features.
Required by [media remote](media-remote.md) M1 and
[file transfer](file-transfer.md) M1.

This is the backend part of [hyprKvm](hyprkvm-migration.md) M3 ("live
permissions"), delivered early. It follows M3's contract: commands are keyed
by pinned fingerprint, pin writes are serialized, a revocation completes before
success is reported, and failure fails closed. When hyprKvm M3 arrives, it adds
UI and the View/Control/Focus PC grants on top of this, without redefining it.

## Problem

- New phone pairings get `PhoneFeature::all()`
  (`apps/edge-receiver-linux/src/phone.rs:723`).
- Pins without `allowed_features` load as `PhoneFeature::legacy()`
  (`crates/edge-crypto/src/lib.rs:123`).
- A running session caches its grants at start, as session state for focus,
  clipboard and audio (`phone.rs:895` onward).
- The control socket offers only `PairPhone`, `UnpairPhone` and `ListPhones`
  (`apps/edge-receiver-linux/src/control.rs:44`).
- `PinnedPeer` (PC pins) holds only a fingerprint (`edge-crypto/src/lib.rs:116`).

## Pin schema and downgrade contract

`allowed_features` is a set of a **closed** enum. If an old binary meets a new
variant such as `media` in that field, it fails to load the entire pin store.
Pin structs do not use `deny_unknown_fields`, so unknown *fields* are ignored.
So:

- `allowed_features` keeps only the existing variants. New grants never go
  there.
- New phone grants go in a new field, `PinnedPhone.extra_features:
  BTreeSet<String>`, with `#[serde(default, skip_serializing_if = "is_empty")]`.
  The first values are `"media"` and `"files"`.
- New PC grants go in `PinnedPeer.features: BTreeSet<String>`, same
  attributes, starting with `"files"`. hyprKvm M3 later adds `"view"`,
  `"control"` and `"focus"`.
- Strings, rather than an enum, make the field forward-compatible. The new
  binary keeps unknown values when it rewrites the file and grants nothing for
  them.
- **Downgrade.** An old binary can load the file. If it rewrites the pin store,
  for example on a new pairing, it drops these fields, so the new grants are
  lost. That fails closed: features are re-enabled through the command below.
  This is documented in the release notes.
- New pairings get `extra_features = {"media", "files"}`. Existing pins get
  nothing until opted in.
- **Fixture test.** It uses the pin read/write code from the last release, run
  as a git dependency at that tag in a test-only crate. It loads a new-format
  file, rewrites it, and the new binary then reloads the result.

## Grant authority

There is one `GrantAuthority` task per receiver. It owns the in-memory
`PinStore` and is the only code that writes pin files: pairing and unpairing
also go through it, so all pin writes are serialized.

- **Addressing.** Commands name a device by fingerprint. The CLI accepts a
  name, but resolves it to its fingerprint and shows it. A change made through
  the CLI or UI carries the fingerprint it expected, so a pin that was
  replaced in the meantime is rejected rather than edited.
- **Session start: one atomic step.** Admission is a single authority
  operation, `register(fingerprint, session_id)`. It records the session's
  command sender and returns the effective grants and the current
  `generation`, all under the authority's lock. A revocation therefore either
  happens before registration, so the snapshot already lacks the feature, or
  after it, so the session receives the command. There is no gap between
  taking the snapshot and subscribing. Deregistration happens when the session
  task ends.
- **Granting** (off → on):
  1. Persist the pin.
  2. On success, publish the new generation to that device's sessions.
  3. If the write fails, report the error and change nothing.
- **Revoking** (on → off), failing closed:
  1. Remove the grant from the live effective set immediately, before the
     write is attempted.
  2. Send each affected session `Revoke { feature, generation, done:
     oneshot }` over a bounded **command channel**. This is not a `watch`
     channel, so a quick off-then-on cannot be coalesced away.
  3. The session stops the feature, discards any queued work for it, and
     completes its feature cleanup. Then it acknowledges on `done`.
  4. A single 5 s deadline per session covers both **delivering** the command
     (the channel may be full) and receiving the acknowledgement. On timeout,
     the authority cancels the session through its `CancellationToken` and
     **awaits the session task's exit**, for up to 5 s more. Each session owns
     its feature workers in a `JoinSet`, which is joined on exit, so once the
     session has exited nothing for it can still be sending or writing.
     Cleanup is reported only after that exit. A session that still has not
     exited is logged as a bug, and the command returns `error`.
  5. It then persists the change. If the write fails, the feature **stays
     revoked for the running process**, and the command reports "revoked now;
     the saved setting could not be updated".
  6. Success is reported only after cleanup has finished and the change is
     saved.
- **Two kinds of save failure.** The authority's atomic write reports which
  one happened:
  - **NotReplaced:** a failure before the rename. The file still holds its
    previous contents, and the rules above apply.
  - **ReplacedUnsynced:** the rename succeeded, but the following directory
    fsync failed (`crates/edge-crypto/src/lib.rs:563`). The file now holds the
    **new** contents, and they will probably load on restart. The live state
    follows the file, so the process never disagrees with what it would load:
    - a **revocation** is already revoked live, and reports `ok` with a
      "durability unconfirmed" warning;
    - a **grant** is applied live, and reports `ok` with the same warning,
      rather than failing while the file says "enabled".
- **Every request is checked** against the current effective set, not only at
  session start. Work that was queued before a revocation is dropped because
  its generation is older.

Each feature plan defines its cleanup:

- media: stop all frames and drop that session's media state;
- files: cancel transfers and pending offers, then delete partial files and
  pending MediaStore entries.

## Telling the phone

- Phones that advertise `phone-grants-v1` receive `PhoneEvent::GrantsChanged {
  features, generation }` after each change. They also receive it once at
  admission.
- Older phones are closed on any change, so they reconnect and renegotiate.

## Commands and interim UI

- **Linux control socket and CLI.**
  - `phone-grants <name|fingerprint>`
  - `phone-grant <name|fingerprint> <media|files> on|off`
  - `peer-grant <name|fingerprint> files on|off`

  Results are typed: `ok`, `revoked-not-saved`, `not-found`, `pin-changed`,
  `error`.
- **Interim UI.** Grant checkboxes in each phone's tray submenu, until hyprKvm
  M3 adds its UI.
- **Computer pairs.** A computer pair needs `files` granted on **both**
  computers. Each side only shows and edits its own grant.

## Tests

- A legacy pin is opted into media while connected. Media starts without
  re-pairing.
- Revocation during an artwork transfer, a pending file offer, an active write
  and a queued remote-view frame. In each case, nothing for that feature is
  sent or written after the command reports success.
- Off, then on, within 1 ms. The session still performs cleanup for the
  revoke.
- A session that does not acknowledge within 5 s is cancelled. The command
  returns only after the session's writer and workers have stopped.
- A revocation that races with admission. Run concurrently in a loop, it never
  yields a session with the feature enabled.
- A revocation while the session's command channel is full and a worker is
  writing.
- A save failure (read-only state directory): granting reports an error and
  changes nothing; revoking still revokes live and reports
  `revoked-not-saved`.
- A fault injected **after** the rename but before the directory fsync, for
  both a grant and a revocation. The live state, the reported result and the
  pin file reloaded after a simulated restart all agree.
- A command whose expected fingerprint no longer matches the pin returns
  `pin-changed`.
- The downgrade fixture described above.

## Implementation notes

Built as planned, with these choices:

- **The authority is the receiver loop.** It already owns the `PinStore` and
  handles every pairing, unpairing and admission one request at a time
  (`PhoneSessions::handle_request`), so grant changes join that queue rather
  than adding a second owner. Admission and revocation are therefore
  serialized without a separate lock. Waiting for a session's acknowledgement
  runs on a spawned task, which reports back with an internal
  `RevocationSettled` request, so a slow phone never blocks the loop.
- **Revocation order.** The in-memory pin loses the grant first, so any
  session admitted from then on starts without it. The running session gets
  `PhoneCommand::Grants` and acknowledges after its cleanup. Then the pins
  are saved. If another save (a pairing, say) happens in between, it writes
  the revocation early, which is still fail-closed.
- **Command channel.** Session commands use the existing unbounded channel:
  it can't be full, so delivery never waits, and commands stay in order, so an
  off-then-on is never coalesced. The single 5 s deadline covers the
  acknowledgement.
- **Session exit.** Each session task holds a `watch` sender that closes
  when the task ends or is aborted. A session that misses the deadline is
  aborted, and the command waits (up to 5 s more) for that close. Session
  workers are owned by the session future, so they stop with it.
- **Enum grants.** A change to the old `allowed_features` set (not possible
  through these commands, but handled) closes the session, because those are
  cached for the session's lifetime.
- **Downgrade fixture.** The test embeds the last release's pin structs
  instead of building that release as a git dependency. It checks the same
  thing: the old structs load a new file, their rewrite drops the string
  grants, and the new binary reloads the result.
- **CLI.** `edge-receiver-linux phone-grants <device>`,
  `phone-grant <device> <media|files> <on|off>` and
  `peer-grant <device> files <on|off>`. The CLI first resolves and prints the
  device and fingerprint, then sends the change with that fingerprint as the
  expected key. On the socket the device name comes last, because names can
  contain spaces.
- **Tray.** Each connected phone's row is a submenu with **Media controls**
  and **File transfer** checkboxes.
