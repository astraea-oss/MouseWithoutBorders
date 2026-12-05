# Media remote M0/M2: Android emulator run

Date: 2026-12-05. Plan: [media remote](../plans/media-remote.md).

## Setup

- Emulator: Pixel 6 AVD, Android 16 (API 36) x86_64 system image, headless.
- HyprMobile `feature/media-remote` (`d0e6250`), debug x86_64 APK, built
  against this branch's edge crates through a local Cargo patch.
- A second, isolated `edge-receiver-linux` from this branch: its own config,
  state and runtime directories, port 42431, `input.inject.backend = "log"`
  and clipboard off. The everyday receiver kept running untouched.
- A silent VLC (`cvlc --aout dummy --control dbus`) playing two WAV tones.
  Commands were sent only to VLC; the browser's players were listed but never
  controlled.
- Paired by pasting the `pair-phone` link into the app. New pairings got
  `media` and `files`.

## Results

| Check | Result |
| --- | --- |
| Media tile shows the playing track (▶, "Test Tone") | Pass |
| Media page: title, app, live position, scrub bar, controls, chips for all three players | Pass |
| Shuffle and repeat appear (VLC has both); volume slider appears | Pass |
| In-app Pause reaches VLC; Android session shows PAUSED with metadata | Pass |
| Card in the notification shade (Quick Settings media carousel) | Pass |
| Card on the lock screen with previous, play/pause, next and seek bar | Pass |
| "Other device" chip (remote playback, since VLC exposes volume) | Shown |
| Lock-screen Play, then Next, reach VLC; card shows the new track at 0:00 | Pass |
| Lock-screen seek drag: VLC moves from 0:08 to 2:38 | Pass |
| `phone-grant … media off`: card and session gone at once | Pass |
| `phone-grant … media on`: card back without reconnecting | Pass |
| Receiver stopped: card removed within 35 s (30 s grace) | Pass |

## Not covered

- The CMF Phone 2 Pro itself, and an API 29–32 emulator (no image installed):
  the explicit notification actions used on Android 12 and older are
  untested.
- Hardware volume keys driving the computer's volume: VLC's dummy output
  reports 0% volume, so the remote volume path shows but isn't meaningful.
- Coexistence with `PhonePlayer` audio streaming.
- Artwork on the device: the test tones have none. Thumbnails are covered by
  the receiver's tests.
