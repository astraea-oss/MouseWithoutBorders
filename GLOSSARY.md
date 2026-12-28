# MouseWithoutBorders (hyprKvm)

Cross-device input, clipboard, audio, media, remote-view, and file-transfer sharing between paired computers and phones on a local network.

## Language

### Node & Control

**Node**:
A running computer instance that hosts or joins computer links, manages paired phones, and exposes a **Control Endpoint**.
_Avoid_: Daemon, server, backend process

**Control Endpoint**:
The local, user-private channel through which a UI or CLI inspects and directs the running **Node** on the same machine.
_Avoid_: Control socket, IPC pipe

**Live Snapshot**:
The authoritative, revisioned view of a **Node**'s computer link state, active controller, audio route, **Paired Phone** and **Connected Phone** inventory, capabilities, and diagnostics.
_Avoid_: Tray status, UI status

**Armed Pairing**:
An explicit, temporary state permitting a new computer or phone to complete trust establishment with the **Node**.
_Avoid_: Pairing mode

**Remote Input Busy**:
The condition requiring phone **Touch Control** to yield to the computer link—true only when a computer link is connected and either KVM input is actively engaged or a controller role switch is in progress.
_Avoid_: Input locked, KVM busy

**Audio Route Exclusivity**:
The rule that at most one audio stream (to or from the computer peer, or to or from a single **Connected Phone**) may be active at a time; selecting a new route stops any conflicting stream first.
_Avoid_: Audio mutex, single audio

**Autostart**:
Whether the operating system's user service manager starts the **Node** automatically at login.
_Avoid_: Login item, boot service

**Settings Draft**:
An editable, unvalidated representation of a **Node**'s user-configurable settings, kept separate from persisted configuration until validated and saved.
_Avoid_: Pending config, form state

**Base Draft**:
The **Settings Draft** captured when editing began; a save succeeds only if persisted configuration still matches the **Base Draft**, preventing stale edits from overwriting newer changes.
_Avoid_: Original config, ETag

**Offline Settings Editing**:
Loading, validating, and saving a **Node**'s configuration while the **Node** is not running, taking effect on the next start rather than triggering a live restart.
_Avoid_: Local config fallback

**Connector-Only Node**:
A **Node** that can only dial a peer and cannot listen for incoming computer connections, therefore requiring a configured peer address.
_Avoid_: Client-only mode

### Phones & Grants

**Paired Phone**:
A phone with a persisted trust pin on the **Node**; it may be offline or currently connected.
_Avoid_: Known phone, saved device

**Connected Phone**:
A **Paired Phone** with an active **Phone Session** carrying live round-trip time, **Grant** state, audio, **Remote View**, and now-playing information.
_Avoid_: Active phone, online device

**Phone Session**:
An authenticated, liveness-monitored connection from a single **Paired Phone** (or a phone completing **Armed Pairing**), isolated from computer-to-computer KVM sessions.
_Avoid_: Mobile connection, phone worker

**Phone Admission**:
The decision to accept a **Paired Phone**, admit an unpinned phone into an active **Armed Pairing** window, or reject the connection.
_Avoid_: Phone auth

**Grant**:
A per-device permission governing access to an optional capability, split into session-static grants (changes require reconnect) and live grants (enabled or revoked mid-session).
_Avoid_: Permission flag, feature toggle

**Fail-Closed Revocation**:
The guarantee that revoking a **Grant** stops the capability, discards all queued work and finishes any in-flight work for it, and notifies the phone before the revocation is acknowledged and persisted.
_Avoid_: Soft disable, async revoke

**Pin Guard**:
Verification that a device's identity key has not changed between inspecting its **Grant**s and modifying them, preventing a change from applying to a re-paired device.
_Avoid_: Fingerprint check

**Capability Negotiation**:
Mutual advertisement of extensions during handshake; using an unnegotiated capability is a protocol error that closes the **Phone Session**, whereas using a negotiated but ungranted capability yields an in-band refusal.
_Avoid_: Feature detection

**Bulk Lane**:
A priority-isolated outbound traffic class (video, artwork, files, clipboard) paced independently so bulk data cannot starve control or liveness traffic.
_Avoid_: Data channel, background queue

**Media Remote**:
Control of the computer's desktop media players from a **Connected Phone**.
_Avoid_: MPRIS bridge

**Reverse Media Remote**:
Observation and control of a **Connected Phone**'s media players from the computer.
_Avoid_: Phone players

**Host-Mediated File Selection**:
File transfer initiation where the local desktop shell selects files on the user's behalf so the user-facing view never handles arbitrary filesystem paths.
_Avoid_: Native file picker pass-through

**File Transfer View**:
The observable record of an incoming or outgoing file transfer (files, sizes, progress, duplicate count, disposition) retained in recent transfer history.
_Avoid_: Transfer row, transfer job

### Remote View

**Remote View**:
A **Connected Phone**'s live visual mirror of the computer's currently focused window, optionally paired with **Touch Control**.
_Avoid_: Screen share, live view

**Touch Control**:
Permission-gated, single-owner ability for a **Connected Phone** to send pointer, gesture, typing, and shortcut actions to a **Settled Frame**, suspended whenever **Remote Input Busy** is true.
_Avoid_: Remote input

**Settled Frame**:
A displayed **Remote View** frame whose target window has remained unchanged past the stability period and is recent enough to safely receive **Touch Control** actions.
_Avoid_: Valid frame, current image

**View Mode**:
The user-selectable trade-off between sharp still-frame clarity at low frame rate (`Text`) and smooth motion with bounded bitrate (`Media`).
_Avoid_: Quality preset

**Display Acknowledgement**:
Confirmation from the phone that a **Remote View** frame has been displayed, used to bound in-flight frames and detect a stalled display.
_Avoid_: Frame ack

**Video Transport Upgrade**:
Opportunistic promotion of **Remote View** video delivery from the control connection to an encrypted datagram path at a keyframe, with automatic fallback to the control connection if the datagram path goes silent.
_Avoid_: UDP mode

**Keyframe Recovery**:
Restarting the **Remote View** video stream with a self-contained frame when the phone's decoder chain breaks, the transport switches, or the **View Mode** changes.
_Avoid_: Encoder reset

### Clipboard

**Clipboard Offer**:
Presenting the current local clipboard item (inline text or a chunked transfer) to a peer to synchronize its clipboard.
_Avoid_: Clipboard push

**Echo Suppression**:
Recording the content identity of an item received from a peer so writing it locally does not trigger a redundant **Clipboard Offer** back.
_Avoid_: Loop prevention

**Phone-Origin Withholding**:
Preventing clipboard content received from a **Connected Phone** from being forwarded onward to paired computers unless forwarding is explicitly enabled.
_Avoid_: Phone clipboard filter

**Transfer Replacement**:
Cancelling an in-flight chunked clipboard transfer in favor of a newer, higher-numbered transfer while ignoring any in-flight leftover frames from the superseded transfer.
_Avoid_: Transfer preemption

**Local-Copy-Wins**:
Conflict resolution where an unseen local copy takes precedence over a simultaneous incoming **Clipboard Offer** from a peer, except for peers that only receive manual pushes.
_Avoid_: Local priority
