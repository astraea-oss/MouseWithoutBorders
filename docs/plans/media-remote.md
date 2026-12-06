# Media remote: now playing across devices

Status: M1 (backend), M2 (HyprMobile, pending the rev bump), M3 (network
artwork) and M4 (the phone's media on the computer) implemented 2026-12-05;
see [Implementation notes](#implementation-notes). M0 still needs the real
phone and an API 29–32 emulator, and M4 a real phone with real players. Branch: `feature/media-remote-and-file-transfer`.
Related: [live grants](live-grants.md) (prerequisite),
[file transfer](file-transfer.md).

## Outcome

The phone shows what is playing on the paired Linux computer: title, artist,
album, artwork, position and the player's name. It can play, pause, skip, go
back and seek, toggle shuffle and repeat, and set volume where the player
supports it. It can also choose which player to control.

The controls appear on the Android lock screen, the notification shade and the
Quick Settings media carousel, and on a **Media** page in HyprMobile.

This is a remote control, not an audio route. It works whether audio plays on
the computer or streams to the phone, like KDE Connect's media control plugin.

### Scope

| In v1 | Later |
| --- | --- |
| Linux-hosted phone sessions (`edge-receiver-linux`) | Windows as a media source: Windows has no phone endpoint today (see below) |
| The phone's one active pairing (`HyprNative.start` uses the saved pairing) | Several computers at once |
| Local artwork (`file://`, embedded data) | Network (`https`) artwork, opt-in, milestone M3 |
| Computer → phone | Phone → computer (M4) |

The Windows executable speaks only the computer protocol. Its handshake
exchanges computer-role `Hello`s (`apps/edge-controller-win/src/main.rs:920`),
and it has no phone authentication, grants or dispatch. An SMTC source is useful
only after a Windows phone endpoint exists, which is a separate plan.

## Starting point (verified)

- Phone sessions use `Frame::Phone(PhoneEvent::…)` with string extensions in
  `Hello` (`crates/edge-protocol/src/lib.rs`). Old peers never get unfamiliar
  events.
- The Linux phone session loop is one `tokio::select!` that awaits each secure
  write inline (`apps/edge-receiver-linux/src/phone.rs:972` onward). Media
  frames are small, apart from artwork. Artwork uses the existing "one chunk
  between other frames" pattern (`phone.rs:1018`), and the clipboard scheduler
  constant `MAX_HIGH_PRIORITY_FRAMES_BEFORE_IMAGE_CHUNK`
  (`crates/edge-clipboard/src/lib.rs:18`) is the precedent.
- Chunk precedent: remote view uses 56 KiB chunks
  (`crates/edge-protocol/src/lib.rs:45`) under `MAX_SECURE_FRAME_BYTES` =
  65,519 (`lib.rs:18`).
- `edge-receiver-linux` already depends on `zbus` 5 with tokio.
- HyprMobile: `HyprService` (a `connectedDevice` foreground service) owns the
  session. `PhonePlayer.kt` plays PC audio and takes audio focus, and has no
  `MediaSession`. `NotificationMirrorService` is declared in the manifest, but
  the user must grant notification access separately. The home screen reserves
  a **Media / Soon** tile (`app/src/routes/+page.svelte:304`). The minimum SDK
  is 29 (`app/build.gradle.kts:33`).
- HyprMobile pins five edge crates at `b3ca899…`
  (`crates/hypr-core/Cargo.toml:12`). Every protocol milestone ends with a
  coordinated bump (see Delivery).

## Desktop source: MPRIS (Linux)

New crate `crates/edge-media`: state types, reducer, wire conversion, limits and
artwork thumbnailing. It is platform-neutral, so a future Windows SMTC source
can implement the same `MediaSource` trait.

- **Discovery, without a race** (implemented and tested in M0; see the
  [spike record](../testing/media-mpris-spike.md)).
  1. Install the match rules first: `NameOwnerChanged` for the MPRIS
     namespace, and every signal on `/org/mpris/MediaPlayer2` (this covers
     `PropertiesChanged` and `Seeked` from all players, in one ordered
     stream).
  2. Call `ListNames`, then `GetNameOwner` for each `org.mpris.MediaPlayer2.*`
     name.
  3. Replay every queued `NameOwnerChanged`, in order. Each is absolute and
     applied idempotently, so events the list already reflects change
     nothing. (They can't be skipped by serial number: dbus-broker stamps
     every message it sends with serial 0xFFFFFFFF.)

  Key players by the **unique owner** (`:1.42`). A name that changes owner is
  a new player. Ignore names we publish ourselves (M4). **One process, one
  player:** VLC owns `vlc` and `vlc.instance<pid>` on two connections. Only the
  first connection per process (`GetConnectionUnixProcessID`) is used; the
  others are held in reserve and take over if it closes.

  Each new player is read with `GetAll`. Its signals are already subscribed
  (step 1). The reply is applied first, then **every** signal from that
  player in arrival order, including signals older than the reply. (M1
  changed this from dropping older signals by serial number: a player can
  build its reply, send a change signal from another thread, then send the
  reply, so the older serial carries the newer state. Every later change
  produces a later signal, so re-applying an old one is harmless. A test
  reproduces the race.) A `Seeked` older than the last `Position` read is
  applied and followed by a fresh read. A `PropertiesChanged` with
  `invalidated_properties` triggers a fresh `GetAll`.
- **Position.** MPRIS does not signal ordinary playback progress. Read
  `Position` on every state change and on `Seeked`. While the phone reports the
  page visible (`Foreground`, below), re-read it every 2 s to correct drift.
- **IDs.** Each receiving session gets an opaque `player_id`, a counter scoped
  to that session. IDs are never reused within the session, and D-Bus names
  never leave the computer. Each player also has a `track_token` that changes
  whenever `mpris:trackid` or the metadata identity changes.
- **Capabilities.** Send `CanPlay`, `CanPause`, `CanGoNext`, `CanGoPrevious`,
  `CanSeek` and `CanControl`, plus whether `Shuffle`, `LoopStatus` and `Volume`
  are present and writable. The phone only shows supported controls.
- **Commands** map 1:1: `Play`, `Pause`, `Next`, `Previous`,
  `SetPosition(trackid, µs)`, and setting the `Shuffle`, `LoopStatus` and
  `Volume` properties. Relative seeking (`Seek`) is not offered in v1. The UI sends an explicit Play or Pause,
  never a toggle, so a delayed Android callback cannot invert the state.
- **Default player.** The phone's manual choice wins while that player exists.
  Otherwise the computer suggests one: the most recently started player that
  is `Playing`, then the most recent `Paused` one. Another player starting does
  not override a manual choice. The phone shows it as a chip instead.

## Artwork

- **Order.** Metadata is sent first and never waits for artwork.
- **Sources (v1).** `file://` art URLs, and art embedded as `data:` URIs.
  - The file must be a regular file of at most 8 MiB, opened without following
    symlinks.
  - A `data:` URI is checked against the same 8 MiB limit on its encoded
    length, before base64 decoding.
  - Decoding uses the `image` crate with limits: at most 16 MP decoded, the
    same as `edge-clipboard`'s `MAX_IMAGE_PIXELS`. It runs on a blocking
    thread, one decode at a time, and an obsolete decode is cancelled when the
    track changes.
  - Output is a JPEG of at most 512 px on the longest edge and at most 96 KiB.
- **Trust decision: no root-directory allowlist.** A player on the session
  bus may nominate **any image file the receiver can read**, and a thumbnail of
  it goes to the granted phone. That is an explicit choice:
  - Art files live anywhere: `/tmp`, `~/.cache`, album folders and Flatpak
    runtime directories.
  - Only a successfully decoded and re-encoded thumbnail ever leaves the
    computer, and never the path or any other file bytes.
  - The thumbnail goes only to the user's own phone, which holds the `media`
    grant.

  The residual risk: a sandboxed player could, via its art URL, make the
  receiver read an image the sandbox itself cannot read, for example a
  screenshot. That image would appear as a small thumbnail on the user's own
  phone. This is accepted for v1. If that changes, the mitigation is a
  `[media] artwork_roots` allowlist.
- **Wire and cache.** Artwork is identified by the SHA-256 of the thumbnail.
  `MediaArtwork` chunks are at most 56 KiB, sent one between other frames.
  Each session remembers which hashes it delivered. The phone can send
  `MediaArtworkRequest { hash }` after a reconnect or cache loss. The
  computer's cache is an LRU of 32 entries or 8 MiB.
- **Network artwork (M3, opt-in, default off).** `[media]
  fetch_remote_artwork = false`. When enabled:
  - `https` only, with no cookies or credentials.
  - The resolved address is checked when connecting and again on every
    redirect (at most 3): reject loopback, private, link-local, unique-local
    and multicast addresses.
  - At most 2 MiB downloaded, a 5 s timeout and two fetches at once.
  - The same decode limits as local artwork.

## Protocol: `media-remote-v1`

New `PhoneEvent` variants, sent only when both sides advertise the extension.
Units on the wire are microseconds, MPRIS's own unit, and the phone converts to
milliseconds for Android. Every message has a test confirming that its largest
encoding fits in one secure frame.

| Message | Direction | Content |
| --- | --- | --- |
| `MediaSubscribe { mode }` | phone → PC | `Off`, `Background` (state changes only) or `Foreground` (page visible: periodic position correction) |
| `MediaSnapshot { epoch, players, suggested }` | PC → phone | Full list after each subscribe, and whenever the set of players changes |
| `MediaState { epoch, player_id, track_token, status, metadata, position_us, rate, art_hash, shuffle, loop, volume }` | PC → phone | One player's state, sent on change |
| `MediaArtwork { hash, offset, total_bytes, bytes }` | PC → phone | Thumbnail chunks |
| `MediaArtworkRequest { hash }` | phone → PC | Resend a missing image |
| `MediaCommand { request_id, player_id, command }` | phone → PC | `Play`, `Pause`, `Next`, `Previous`, `SeekTo { track_token, position_us }`, `SetShuffle(bool)`, `SetLoop(None/Track/Playlist)`, `SetVolume(0.0–1.0)` |
| `MediaCommandResult { request_id, error }` | PC → phone | `None`, or one of: `UnknownPlayer`, `NotSupported`, `TrackChanged`, `PermissionDenied`, `RateLimited`, `Failed(text)` |

Rules:

- **Seek safety.** The phone records `(player_id, track_token)` when a scrub
  **starts**: when the finger touches down on the in-app bar, or when Android
  delivers `onSeekTo` (one instant on the lock screen). It sends that captured
  token on release. If the track changes during the gesture, the token is
  already outdated, and the computer returns `TrackChanged`. A seek can never
  land in the next song, whether the token went stale before sending or
  during the gesture.
- **Clocks.** `position_us` is the position at the moment the frame is sent.
  The phone anchors it to `SystemClock.elapsedRealtime()` at receipt (that
  clock advances during sleep, unlike the monotonic clock noted in HyprMobile's
  phase 2 results) and extrapolates using `rate`. No wall-clock comparison is
  made, so clock skew between the devices does not matter.
- **Limits.**
  - At most 8 players per snapshot.
  - Text fields are UTF-8, truncated at character boundaries: titles to 256
    bytes, artist and album to 256, the app name to 64.
  - At most 20 commands per second, beyond which `RateLimited` is returned.
- **Permission.** Requires `PhoneFeature::Media` (see [live grants](live-grants.md)).
  On revocation the computer stops sending and drops its state for that
  session, and the phone removes its card.
- **Stale state.** When the connection drops, the phone marks the state
  stale. The next `MediaSnapshot`, with a new `epoch`, replaces everything.
  Anything carrying an old `epoch` is ignored.

## Phone: subscription lifecycle

- **Preference.** A persisted preference, "Show computer media on this phone",
  defaults to on once the computer grants Media. It is stored with the existing
  HyprMobile settings.
- **Service-owned subscription.** The service sends the subscription on every
  connect and reconnect:
  - `Background` while the preference is on, so the lock screen works with the
    UI closed;
  - `Foreground` while the Media page is visible;
  - `Off` when the preference is off.

  The service owns this, not the UI, so a locked phone keeps receiving updates.
- **Screen off.** The phone suppresses its own heartbeats with the screen off
  (`crates/hypr-core/src/keepalive.rs:1132`). Media traffic is computer → phone
  and computer-driven, so it keeps arriving and waking the phone, as the
  phase 2 results showed for pings.

## Phone: system controls (`service/RemoteMediaSession.kt`)

- **The session.**
  - There is one `MediaSession`, owned by `HyprService` and created on the
    first non-empty snapshot.
  - `PlaybackState` carries the actions from the player's capabilities, the
    state, the position, the speed, and an update time of `elapsedRealtime` at
    receipt.
  - `MediaMetadata` carries the title, artist, album, duration and artwork
    bitmap.
  - `setPlaybackToRemote` is used only when `Volume` is writable, so the
    hardware volume keys change the computer's volume.
- **Notification.**
  - A `MediaStyle` notification on its own channel and notification ID,
    separate from the service's ongoing "connected" notification.
  - On Android 13 and later, controls come from the session.
  - On API 29–32 the notification carries explicit previous, play/pause and
    next actions, because those versions build controls from notification
    actions.
  - The card can be dismissed while paused.
- **API choice: the framework `android.media.session.MediaSession`.** This
  adds no new dependency. Its `MediaSession.Callback` has no shuffle or repeat
  callbacks, because those exist only in `MediaSessionCompat`, so in v1
  **shuffle and repeat are in-app controls only**. The lock screen gets
  previous, play/pause, next, seek and remote volume. M0 confirms this
  surface. Migrating to `androidx.media3` (`SimpleBasePlayer`) would add
  shuffle and repeat to the system controls, and is a later option, not v1.
- **Callbacks.** `onPlay`, `onPause`, `onSkipToNext`, `onSkipToPrevious`,
  `onSeekTo` and the `VolumeProvider` call into Rust through new `HyprNative`
  functions. Kotlin holds no protocol logic. For `onSeekTo`, Rust attaches the
  token that was current when the callback arrived (see Seek safety).
- **No audio focus.** The session takes no audio focus and plays no silence.
  If `PhonePlayer` is streaming PC audio, it attaches to this same session (one
  card) instead of creating its own.
- **Removal.**
  - A **revoked grant** clears the card, the metadata and the artwork
    immediately, with no grace period.
  - **No players, or a lost connection,** sets the session to stopped and
    removes the card after 30 s, so a brief reconnect does not flicker it.

## Phone: Media page (Svelte)

- **Tile.** The reserved tile becomes live: the current title and a
  play/pause glyph. It shows "Off" when not granted.
- **Page.**
  - Artwork over a blurred backdrop, with title, artist and album.
  - A scrub bar with elapsed and remaining time. It sends one `SeekTo` on
    release.
  - Previous, play/pause and next. Shuffle and repeat appear only when
    supported.
  - Player chips; the chip of a player the computer suggests, but which
    differs from the manual choice, shows a small "playing" dot.
  - A volume slider when supported.
  - The result of the last command, as a brief inline message: "Spotify
    doesn't support seeking", "Track changed".
- **States.**
  - Empty: "Nothing playing on Tera".
  - Not granted: how to enable it (`edge-receiver-linux phone-grant <phone>
    media on`, or the tray's checkbox).
  - Disconnected: the last state, greyed out.
- **Data flow.** The page reads state from Rust through Tauri events. It only
  interpolates position for display.

## Delivery across repositories

Each protocol change follows the same steps:

1. Merge the edge-kvm commit to `main`.
2. In HyprMobile, bump **all five** `edge-*` `rev`s in
   `crates/hypr-core/Cargo.toml` to that commit together.
3. Commit the updated `Cargo.lock`.

HyprMobile milestones name the edge-kvm commit they require.

## Milestones

**M0 — feasibility (no protocol).**

- [ ] MPRIS spike using Spotify, Firefox, mpv and a VLC instance. Record the
  metadata, artwork URL kinds, `Can*` values, `Seeked` behaviour and the
  multi-instance names each provides. **VLC and Chromium done** with
  `edge-receiver-linux --test-media`
  ([record](../testing/media-mpris-spike.md)); Spotify, Firefox and mpv
  pending.
- [ ] Android, on the CMF Phone 2 Pro (Android 16) and an API 29–32 emulator.
  **API 36 emulator done** with the M2 build
  ([record](../testing/media-android-emulator.md)); the phone and API 29–32
  are pending:
  a remote-only framework `MediaSession` card under the current
  `connectedDevice` service, with no `mediaPlayback` type. Confirm which
  controls each surface shows.
  - Lock screen, shade and Quick Settings.
  - Seek and remote volume.
  - Dismissal and removal.
  - Coexistence with `PhonePlayer` audio.

**M1 — backend (edge-kvm).** Depends on [live grants](live-grants.md).

- [x] `edge-media` crate, the MPRIS source, local artwork and the
  `media-remote-v1` messages.
- [x] Wiring into the phone session, with artwork interleaved one chunk at a
  time.
- [x] Tests (watcher tests run a private `dbus-daemon` with a scripted fake
  player; they skip when `dbus-daemon` is missing):
  - maximum encoded sizes;
  - player churn and multiple instances;
  - an outdated `track_token`;
  - a player that starts during startup discovery;
  - a player that pauses during its initial property read and sends no further
    signals, which must still show as paused in Background mode;
  - an owner change on an existing name;
  - unknown players;
  - rate limits;
  - revocation mid-artwork;
  - a hostile art path (a non-image, a symlink, an oversized file, an image
    that decodes too large).

**M2 — HyprMobile.** Requires the M1 commit and the coordinated `rev` bump.

- [x] hypr-core handling, the service-owned subscription,
  `RemoteMediaSession.kt`, the tile and page. Built on HyprMobile
  `feature/media-remote` and run on an emulator
  ([record](../testing/media-android-emulator.md)). `PhonePlayer` has no
  `MediaSession` of its own, so there is only ever one card. **Pending:** the
  coordinated `rev` bump once this branch is on edge-kvm `main`. The page
  polls `media_status` every 500 ms, like the rest of the app, rather than
  using Tauri events.

**M3 — network artwork (opt-in).**

- [x] The fetcher with the destination checks above, plus tests against a local
  redirect-to-loopback server (`media_art_fetch.rs`). Names resolve through a
  resolver that hands the connector only public addresses, so the check
  covers the address actually connected to, after redirects too. URLs that
  name an address directly are checked before the request and on each
  redirect. Also refused: shared (CGNAT), documentation, reserved,
  IPv4-mapped and NAT64 forms of private addresses. Proxies are disabled.

**M4 — phone media on the computer.**

- [x] Notification access: check that listener access is actually granted, not
  merely declared. Handle `SecurityException` and revocation, and show "grant
  notification access" on the phone when it is missing.
- [x] Read `MediaSessionManager.getActiveSessions` through the listener
  component, excluding HyprMobile's own session.
- [x] Linux publishes each phone player as
  `org.mpris.MediaPlayer2.hyprkvm.phone_<n>`, so Quickshell, `playerctl` and the
  keyboard media keys work. The M1 source ignores these names.
- [x] Reuse the same messages with directions swapped, under
  `media-remote-reverse-v1`.
- [ ] On the CMF phone, with real players (Spotify, YouTube Music, a podcast
  app, Chrome): metadata, artwork, controls, and media keys on the computer.
  Emulator run: [record](../testing/media-android-emulator.md#m4-the-phones-media-on-the-computer).

## Acceptance (Linux computer, CMF phone)

- With Spotify already running before the receiver starts, it appears after
  connection. No restart is needed.
- With the phone locked, metadata appears within 1 s of a track change, and
  local artwork within 2 s. Pause, next, previous and seek work from the lock
  screen.
- After 5 minutes of playback with a 10-minute wall-clock skew deliberately set
  on the phone, the displayed position is within 1 s of the computer's.
- A track change **during** a scrub, and a seek sent with an already-stale
  token, both report "Track changed". Neither seeks the new track.
- With two players open, the manually chosen one stays selected when the other
  starts playing.
- Revoking Media while connected removes the card and stops all media frames
  within 1 s. Commands then return `PermissionDenied`.
- Disconnecting greys the page, and the card disappears after 30 s.
  Reconnecting restores the card once, with no duplicates.
- Streaming PC audio to the phone at the same time still shows one card.
- Over 10 minutes of track changes, heartbeat round trip, remote view frame
  rate and audio underrun counts match the media-off baseline within 10%.

## References

- [MPRIS Player interface](https://specifications.freedesktop.org/mpris/latest/Player_Interface.html)
- [Android media controls](https://developer.android.com/media/implement/surfaces/mobile)
- [`MediaSessionManager.getActiveSessions`](https://developer.android.com/reference/android/media/session/MediaSessionManager#getActiveSessions(android.content.ComponentName))
- [Windows `GlobalSystemMediaTransportControlsSession`](https://learn.microsoft.com/en-us/uwp/api/windows.media.control.globalsystemmediatransportcontrolssession) (for the future Windows source; it has no general session volume setter)

## Implementation notes

M1 as built (2026-12-05):

- **Wire units are integers.** `PhoneEvent` derives `Eq`, so floats are out:
  `rate_permille` (1000 = normal), `volume_permille` and `SetVolume(0–1000)`.
  Positions and lengths are microseconds, as planned.
- **Capabilities travel in `MediaState`,** not only the snapshot, because
  they change with state (VLC drops `CanPlay` while playing).
  `MediaSnapshot.players` carries the id and app name.
- **Epochs.** A new epoch, unique for the receiver's run, starts with each
  `MediaSubscribe`. A change in the player list or the suggestion re-sends
  the snapshot under the same epoch, and the phone replaces its player list
  on every snapshot.
- **Manual choice lives on the phone.** The computer only sends
  `suggested`, so the "manual choice wins" rule needs no state on the
  computer.
- **When state is sent.** A `MediaState` goes out when anything besides the
  position changes. In `Foreground`, every fresh position reading is sent
  too, which is the 2 s drift correction. In `Background`, a position is
  sent only if it is more than 1 s from where the phone would have
  extrapolated it (a seek).
- **Shared versus per-session.** One watcher and one thumbnail cache per
  receiver (`media_hub.rs`). The watcher runs in Foreground mode while any
  session's page is visible. Player ids, delivered-art hashes, the rate
  limit and in-flight commands are per session (`phone_media.rs`).
- **Artwork key.** Thumbnails are cached per player, per track token and art
  URL, so a player that reuses one file for every cover still sends each
  track's image. Pending decodes for a player's older track are dropped when
  a newer one is queued. Files are opened with `O_NOFOLLOW | O_NONBLOCK`
  (a FIFO can't stall the decoder), and the format comes from the content.
  WebP is decoded too.
- **More than 8 players.** Playing players are preferred, then paused ones.
- **Revocation.** The session stops media (aborting and awaiting in-flight
  commands, dropping queued artwork) before it acknowledges. The phone hears
  `GrantsChanged` only after that, so nothing media-related follows it. A
  subscription made while not granted is remembered, and starts when the
  grant arrives.

M4 as built (2026-12-05):

- **Direction decides the feature.** `media-remote-reverse-v1` reuses the
  `Media*` messages unchanged. The computer sends `MediaSubscribe`,
  `MediaCommand` and `MediaArtworkRequest`; the phone sends `MediaSnapshot`,
  `MediaState`, `MediaArtwork` and `MediaCommandResult`. Each message has one
  sender per direction, so no field says which way it belongs.
- **Two consents.** The computer subscribes (`Background`) only while the
  phone has the `media` grant, and unpublishes everything before it
  acknowledges a revocation. The phone shares only while the user turns on
  **This phone on …** (off by default, saved as `media-share-enabled`) and
  notification access is granted. Turning sharing off sends an empty
  snapshot.
- **Phone side.** `PhoneMediaSource.kt` follows the active sessions through
  the listener component and reports plain fields over JNI to a
  `LocalMediaStore` (`hypr-core/src/local_media.rs`); artwork is scaled to
  512 px and encoded as JPEG of at most 96 KiB in Kotlin and hashed in Rust.
  The per-connection `Publisher` assigns player ids and track tokens (a new
  token when title, artist, album or length change), sends a state on any
  change other than progress, and a position only when it drifts more than
  1 s from the computer's extrapolation. Commands are checked in Rust
  (permission, 20 per second, unknown player, capability, stale seek token)
  before Kotlin carries them out. Shuffle and repeat aren't offered: the
  framework `MediaController` has no API for them.
- **Computer side.** `phone_players.rs` serves `org.mpris.MediaPlayer2` and
  `…Player` on one bus connection per player. `Position` is extrapolated on
  read; `Seeked` is emitted when a reported position jumps more than 1 s on
  the same track. `PlayPause` becomes an explicit Play or Pause, `Stop` is
  Pause, `Seek` past the end is Next, and `SetPosition` for another track id
  is ignored, as MPRIS says. Volume, shuffle and loop setters send commands;
  the property changes only when the phone reports it.
- **Artwork.** Chunks are checked against the hash and re-encoded through
  `edge_media::artwork::thumbnail`, so desktop image decoders never see the
  phone's bytes, then written (0600) to
  `$XDG_RUNTIME_DIR/edge-kvm/phone-media/<pid>-<n>/` (0700) and named in
  `mpris:artUrl`. The directory is deleted with the session; the first
  session after a restart clears older ones.
