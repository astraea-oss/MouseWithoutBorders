# edge-kvm

Portable two-computer software KVM prototype for Windows and Linux.

The current supported two-computer directions are:

- Windows to Linux in either input direction, switchable from either tray.
- Linux to Linux in either input direction through the InputCapture portal.
- Protocol frames are length-prefixed MessagePack.
- Pairing uses persistent device identities and pinned peer fingerprints.
- Portable by default: configs and state live beside the running executable.
- Linux input uses a kernel `uinput` device on Niri so compositor shortcuts work,
  otherwise trying the optional `libei-1.0` backend before Hyprland's virtual
  input protocols. `backend = "auto"` exits if no real input path initializes.

## Build

```bash
cargo test --workspace
```

## Linux node

For development:

```bash
cargo run -p edge-receiver-linux
```

For portable use, build and copy the binary to a folder you control:

```bash
cargo build -p edge-receiver-linux --release
mkdir -p ./portable-linux
cp target/release/edge-receiver-linux ./portable-linux/
cd ./portable-linux
./edge-receiver-linux
```

On first run it creates:

```text
receiver.toml
state/
```

To run it in the background as a systemd user service instead:

```bash
cargo build -p edge-receiver-linux --release
scripts/install-linux-receiver.sh
```

This installs the binary to `~/.local/bin`, the config to
`~/.config/edge-kvm/receiver.toml` and the state (identity, pins, logs) to
`~/.local/state/edge-kvm`, then enables and starts
`edge-kvm-receiver.service`. The first run copies an existing portable
`receiver.toml` and `state/` from `target/release` (or the folder you pass) so
pairings carry over. Run it again after each build to update.

The default config listens as a receiver. For the Linux computer that should
initiate the connection and control its peer, use:

```toml
preferred_role = "controller"
transport = "connect"

[peer]
name = "Other Linux PC"
host = "192.168.0.11"
port = 42420

[layout]
listener_position = "left"
```

Keep `transport = "listen"` and `preferred_role = "receiver"` on the other
Linux computer. Pair from both tray menus. Audio can then be routed in either
direction, independently of which computer currently controls input.

Once connected, right-click either tray and select which named computer should
control the other. The connector serializes the handover, releases held input,
and changes direction without reconnecting. Only a completed selection is saved
to portable `state/role.toml`; `preferred_role` remains the fresh-pair default
and is never rewritten. `Disconnect` pauses input and clipboard on both Linux
nodes while retaining the encrypted control channel, and `Reconnect` resumes it
from either tray.

The executable is still named `edge-receiver-linux` as a compatibility entry
point. A role-neutral package name will follow a deprecation window; retaining
the current name keeps existing scripts and portable layouts stable meanwhile.

Linux audio capture uses the PipeWire-Pulse command-line tools `pactl` and
`parec`. On Arch/CachyOS these are normally provided by `libpulse` alongside
`pipewire-pulse`. Verify capture routing without a peer:

```bash
./edge-receiver-linux --test-audio-route
```

The diagnostic temporarily creates the `edge_kvm_remote` sink and restores the
previous default before exiting.

Linux audio playback opens a PipeWire stream directly and follows the default
output. The audio device's clock paces playback, and the playback rate is
trimmed by up to 0.5% to keep a 60 ms queue. Network bursts and gaps are
absorbed, and clock drift between the two computers cannot build up into
dropouts. If PipeWire is unavailable it falls back to ALSA. Set
`EDGE_KVM_AUDIO_HOST=ALSA` or `EDGE_KVM_AUDIO_HOST=PipeWire` to force a backend.
Check playback without a peer:

```bash
./edge-receiver-linux --test-audio-playback
```

Every ten seconds while audio is playing, the Linux log records a
`Linux audio playback status` line with underrun and dropped-frame counts.

Building the Linux node needs the PipeWire, SPA, and ALSA development headers
and libclang. On Arch/CachyOS these come from `pipewire`, `alsa-lib`, and
`clang`. On Debian/Ubuntu install `libpipewire-0.3-dev`, `libspa-0.2-dev`,
`libasound2-dev`, and `libclang-dev`.

Useful checks:

```bash
cargo run -p edge-receiver-linux -- --test-clipboard
cargo run -p edge-receiver-linux -- --test-input pointer
cargo run -p edge-receiver-linux -- --test-capture left
cargo run -p edge-receiver-linux -- --test-media
```

The capture check uses the desktop InputCapture portal and reports event counts
without printing key codes or typed text. Cross the selected edge to activate
it; `Ctrl+Alt+Pause` releases capture locally even without a peer.

The media check lists the MPRIS players on the session bus (Spotify, browsers,
VLC, mpv with `mpv-mpris`) and follows them live. Type `help` for commands:
play, pause, next, previous, seek, shuffle, loop and volume go to the selected
player, and `info` shows what a player provides. No peer is needed.

With `[clipboard].enabled = true`, connected devices automatically synchronize
text clipboard changes in both directions. With `images_enabled = true`, static
clipboard images are normalized to PNG and synchronized too. Linux uses
`wl-paste --watch` and `wl-copy`; Windows uses the native clipboard through
`arboard`. Image payloads are capped by `max_image_bytes` (4 MiB by default),
chunked on the encrypted session, and never written to an app-owned file.
When Windows Explorer contains exactly one copied PNG, JPEG, or BMP file, the
controller reads that bounded local file and sends only its decoded pixels as a
clipboard image. It never sends the source path.

```toml
[clipboard]
enabled = true
images_enabled = true
max_bytes = 1048576
max_image_bytes = 4194304
```

Text that does not fit in one encrypted frame, roughly 64 KB, is sent in
chunks up to `max_bytes` when both computers run this version. An older peer
cannot receive chunked text. Oversized text is then skipped with a warning
instead of dropping the connection.

Multiple copied files, arbitrary files, and file paths themselves are
intentionally not transferred **through the clipboard**. Sending files to a
phone is a separate, explicit feature (below); it never sends paths either.

### Files and media with a phone

A paired phone with the `files` grant can send photos and files to this
computer, and receive them:

```bash
edge-receiver-linux send-files "CMF Phone 2 Pro" ~/Pictures/holiday.jpg
edge-receiver-linux transfers
edge-receiver-linux transfer-cancel <id>
```

The tray's phone menu has **Send files to …** (the desktop's file chooser)
and **Open received files**. Received files go to `[files] download_dir`
(default: your Downloads folder's `hyprKvm`), never overwriting anything. Each
offer waits for an answer in hyprKvm's Files popup (or `transfer-accept`); set
`auto_accept_phones = true` to save them straight away.
Interrupted transfers resume without duplicating files.

With the `media` grant, the phone shows and controls what's playing here
(MPRIS), including on its lock screen. `[media] fetch_remote_artwork = true`
also fetches `https` album art (public addresses only). The other way round,
when the phone turns on **This phone on …** in its Media page (and has
notification access), its players appear here as MPRIS players named
`hyprkvm.phone_<n>`, so `playerctl`, your shell's media widget and the media
keys control them.

Grants are per phone and can change while it's connected:
`edge-receiver-linux phone-grants <phone>` and
`edge-receiver-linux phone-grant <phone> media|files on|off`, or the
checkboxes in the tray's phone menu.

With `input.inject.backend = "auto"`, `--test-input` uses `uinput` in a Niri session so
synthetic keys pass through Niri's normal compositor-shortcut path. On Hyprland
this is normally the Wayland virtual input backend. Set the backend to `uinput`
to require `/dev/uinput`, or to `log` when testing only the encrypted protocol
without injecting local input.

## Windows node

For development:

```powershell
cargo run -p edge-controller-win
```

For portable use on Windows:

```powershell
cargo build -p edge-controller-win --release
mkdir portable-windows
copy target\release\edge-controller-win.exe portable-windows\
cd portable-windows
.\edge-controller-win.exe
```

On first run it creates:

```text
controller.toml
state\
```

Edit `controller.toml` in that same folder and set `[peer].host` to the Linux
computer's IP. Nothing is written to `%APPDATA%` unless you explicitly set
`EDGE_KVM_CONFIG` or `EDGE_KVM_STATE_DIR` there yourself.

The tray icon opens Settings with a left-click and shows its menu with a
right-click. `input.capture.game_compatibility` controls edge switching while a game is
focused: `always-enabled` (default), `borderless`, or `compatible`. Active
remote mouse movement uses Windows Raw Input so games cannot distort the
forwarded relative motion. Uncheck `Forward mouse and keyboard` in either tray
to pause input without stopping Linux audio or clipboard synchronization;
either side can turn forwarding back on.

When both peers advertise role switching, the right-click menu shows two radio
choices using their device names. Selecting either computer makes it the active
controller without reconnecting. Windows receives Linux mouse and keyboard
input through `SendInput`; normal desktop applications are supported, but
Windows integrity boundaries are not bypassed. Input into an elevated process
may be rejected by UIPI, and the UAC secure desktop is explicitly unsupported.
Run both nodes at the same privilege level for normal use.

The executable remains `edge-controller-win.exe` as a compatibility entry point
for existing scripts and portable layouts; its role is no longer fixed.

### Pairing and changed keys

Normal reconnects use the saved identity keys automatically. On a first
connection, pairing starts automatically: compare the six-digit code shown on
both computers and select `Pair` on both only when the codes match.

After intentionally resetting either computer's `state` folder, choose
`Pair or replace peer...` from both tray menus before reconnecting. This
explicit step is required because the new identity replaces a previously
trusted one.

Neither saved key is replaced until both computers approve. A changed key is
shown with an additional warning. For scripted startup, `--pair` arms the same
one-shot confirmation flow; it no longer trusts the next key automatically.

On non-Windows hosts, use `--dry-run` to validate config and the initial protocol hello.

The protocol-v2 upgrade is a deliberate two-computer update. On first startup,
an old config is rewritten to the role-neutral schema after an exact adjacent
`*.v1.bak` copy is created. A mixed v1/v2 pair reports `Upgrade the other
computer`; it does not retry in a tight reconnect loop.

To verify Windows playback without Linux, run:

```powershell
.\edge-controller-win.exe --test-audio
```

Peer-to-Windows system-audio streaming is the default for new Windows node
configs. Legacy `enabled = true/false` values are migrated as a fallback; new
configs store `route = "local-to-peer"`, `"peer-to-local"`, or `"disabled"`.
The tray exposes the same three choices using the paired device names and saves
the committed source in portable `state/audio.toml`. Windows capture uses WASAPI
loopback and Linux playback uses PipeWire-Pulse. The initial format is encrypted
48 kHz stereo PCM over UDP, requiring roughly 1.54 Mbps.

## End-to-end test

Start the Linux node:

```bash
./edge-receiver-linux
```

From Windows, send test events:

```powershell
.\edge-controller-win.exe --dry-run
.\edge-controller-win.exe --test-input pointer
.\edge-controller-win.exe --test-input click
.\edge-controller-win.exe --test-input key
.\edge-controller-win.exe --test-clipboard-text "hello from Windows"
```

Expected result with `backend = "auto"`: pointer, click, and key events are
injected into the Linux desktop. Then use either tray's named role choice to
switch direction and verify Linux input reaches the Windows desktop. If no real
Linux input backend can initialize, the node exits with an error instead of
appearing healthy in log-only mode.

## Shared notifications (initial Linux support)

Opt-in shared desktop notifications use the existing Quickshell notification
centres, with one configured coordinator and synchronized dismissals. See the
[Quickshell setup and current limits](integrations/quickshell/README.md) and
[implementation plan](docs/plans/shared-notifications.md). Both PCs need the
updated binary and shell bridge. Paired phone notifications join that same history;
dismissal on either PC removes them from both PC centres. The current phone
protocol cannot dismiss the original Android notification from a PC.
