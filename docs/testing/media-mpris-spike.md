# Media remote M0: MPRIS spike

Date: 2026-12-03. Machine: Tera (CachyOS, Hyprland, dbus-broker session bus).
Branch `feature/media-remote-and-file-transfer`. Plan:
[media remote](../plans/media-remote.md), milestone M0.

## What was built

- `crates/edge-media`: platform-neutral player state, track tokens, position
  extrapolation, player selection, text limits and art URL classification.
- `apps/edge-receiver-linux/src/media_mpris.rs`: the MPRIS watcher (discovery,
  live updates, commands).
- `edge-receiver-linux --test-media`: watch and control players from a
  terminal. Type `help` for commands; `info` prints what a player provides.

## How it was tested

- Unit tests: `cargo test -p edge-media` (9) and the `media` tests in
  `edge-receiver-linux` (4); the full receiver suite passes (123).
- Live run against a silent VLC instance (`cvlc --aout dummy --control dbus`)
  playing two generated WAV tones, started **after** the watcher. Commands
  were sent only to VLC. The browser player was only read.

| Check | Result |
| --- | --- |
| Player that starts after the watcher is discovered | Pass |
| Player present before the watcher starts | Pass (browser) |
| One player per process (VLC's two connections) | Pass after fix (see below) |
| Pause, play, next, previous | Pass |
| Absolute seek (`seek 1:30`) | Pass, lands at 1:30 |
| Relative seek (`seek -30`, computed to absolute with the track token) | Pass |
| Seek while paused | Pass |
| Shuffle, loop | Pass (VLC accepts both) |
| Closing the player removes it; selection falls back | Pass |
| Unknown player refused (`select 999`) | Pass |

## What each player provides

| | VLC 3 | Helium (Chromium) |
| --- | --- | --- |
| Bus names | `vlc` **and** `vlc.instance<pid>`, on two connections | `chromium.instance<pid>` |
| `DesktopEntry` | `vlc` | none |
| Track id | `/org/videolan/vlc/playlist/<n>` | `/org/chromium/MediaPlayer2/TrackList/Track<hash>` |
| Artwork | none (generated audio) | `file:///tmp/.org.chromium.Chromium.<random>`, no file extension |
| Metadata keys | `mpris:length mpris:trackid vlc:* xesam:album xesam:artist xesam:title xesam:url` | `mpris:artUrl mpris:length mpris:trackid xesam:album xesam:artist xesam:title` |
| Capabilities | all; `CanPlay` is **false while playing** | play, pause, seek, control, volume; no next/prev for this media |
| Shuffle / loop | present | absent |
| Rate | 1 | **0 while paused** |

## Findings and what changed

1. **The bus daemon doesn't number its messages.** dbus-broker stamps every
   message it sends with serial 0xFFFFFFFF, so `NameOwnerChanged` can't be
   ordered against `ListNames` by serial. The first version dropped every
   owner change, and no new player was ever found. Discovery now replays all
   queued owner changes on top of `ListNames`. Each change is absolute and
   applied idempotently, so the replay converges on the true state. Player
   connections do number their messages (VLC: 10, 11, 12…). The spike used
   that to drop a player's signals older than our `GetAll` reply; M1 found
   that unsafe and now applies every signal after the reply (see the plan's
   Discovery section).
2. **One process, several connections.** VLC owns two MPRIS names on two
   connections, which showed up as two identical players. The watcher now
   looks up each connection's process (`GetConnectionUnixProcessID`), keeps
   the first one per process, and holds the others in reserve to take over if
   it closes.
3. **Capabilities depend on state.** VLC drops `CanPlay` while playing. The
   phone must derive play/pause buttons from the current capabilities and
   status, not assume both stay available.
4. **Artwork file names say nothing about the format.** Chromium's art is an
   extensionless temp file, so M1's thumbnailer must detect the format from
   the content (the `image` crate can).
5. **Chromium reports rate 0 while paused.** Position only advances while
   playing with a positive rate, which already handles it.
6. **Apparent seek jumps came from the test file, not the watcher.** VLC could
   not seek in a generated Ogg file without a seek index and restarted near
   0:00 (`Seeked 90000000` then `Seeked 933380`). With WAV files, seeks are
   accurate to within playback time.

## Not yet verified

- Spotify, Firefox and mpv (with `mpv-mpris`): run `--test-media`, then
  `info` for each, and add a column above.
- Volume: VLC reads 0% under the dummy audio output, even after a successful
  `vol 40`. Check with a real output when audible playback is acceptable.
- Android lock-screen card: the other half of M0, in HyprMobile.
