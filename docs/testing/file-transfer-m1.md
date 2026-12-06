# File transfer M1: test record

Date: 2026-12-05. Plan: [file transfer](../plans/file-transfer.md), M1.

## Automated

- `edge-files` (22 tests): names, the frozen manifest encoding, paging of
  500 maximum-length names, every message's largest encoding, credit,
  out-of-order and unknown chunks, zero-length files, hash retry,
  `SourceChanged`, ask timeout, stall, queued offers, disk full, partial
  expiry, revocation, 1,000 newer transfers before a retry, Linux storage
  (no overwrite, `O_EXCL`, a symlinked `.hyprkvm-partial` refused), and the
  crash test: the receiver is killed after **every** storage operation of a
  transfer (and of a first transfer into a missing download directory),
  unsynced data is dropped, it restarts and the sender retries; exactly one
  correct copy results and an unrelated colliding file is never claimed.
- `edge-protocol` scheduler and outbox: class shares and bounds under full
  load, the clipboard's 64-frame bound with inbound traffic, the due
  override not granting a second turn, a stuck write and a full control
  lane closing the session, purge waiting out an in-flight frame.
- `edge-receiver-linux` sessions: a phone sends a file into the download
  folder; offers without the grant are `NotPermitted`; `send-files` reaches a
  phone running the shared engine; revoking files mid-send leaves no file
  frame after `GrantsChanged`.
- hypr-core: picked files (a real descriptor) reach a fake computer running
  the shared engine, and the transfer reports `sent`.

## Emulator (API 36, HyprMobile `fc4dc06`, isolated test receiver)

| Check | Result |
| --- | --- |
| `send-files` a WAV and a PNG to the phone | Both arrive; SHA-256 matches |
| PNG lands in `Pictures/HyprMobile` (gallery), WAV in `Download/HyprMobile` | Pass |
| `transfers` shows the send as `sent`; Diagnostics shows it `received` | Pass |
| `send-files` to an unknown phone; `transfer-cancel` a queued send | Refused; cancelled |
| Phone → computer through the document picker | **Not run**: the emulator shut down mid-test (covered by the hypr-core end-to-end test, not on a device) |

## Still to do

- The M0 measurements and the M1 gate on the CMF phone (`iperf3`, 2 GB each
  way, `tc netem` loss, screen off), and `TCP_NOTSENT_LOWAT`.
- The manual power-loss run (dm-flakey).
- Phone → computer through the real picker, on a device.
