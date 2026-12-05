//! Conversion between [`crate::PlayerState`] and the `media-remote-v1` wire
//! messages, and the per-session command rate limit.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use edge_protocol::{
    MediaCapabilities, MediaCommandError, MediaCommandKind, MediaLoop, MediaPlaybackStatus,
    MediaPlayerState,
};

use crate::{Command, CommandError, LoopMode, PlaybackStatus, PlayerState, truncate_utf8};

/// Commands a phone may send per second.
pub const MAX_COMMANDS_PER_SECOND: usize = 20;
/// Longest error text in a command result.
pub const MAX_ERROR_BYTES: usize = 256;

/// The wire state of a player, with its position as of `now`.
pub fn player_state(
    player_id: u64,
    state: &PlayerState,
    art_hash: Option<[u8; 32]>,
    now: Instant,
) -> MediaPlayerState {
    let caps = &state.capabilities;
    MediaPlayerState {
        player_id,
        track_token: state.track_token,
        status: match state.status {
            PlaybackStatus::Playing => MediaPlaybackStatus::Playing,
            PlaybackStatus::Paused => MediaPlaybackStatus::Paused,
            PlaybackStatus::Stopped => MediaPlaybackStatus::Stopped,
        },
        title: state.metadata.title.clone(),
        artists: state.metadata.artists.clone(),
        album: state.metadata.album.clone(),
        length_us: state.metadata.length.map(micros),
        position_us: micros(state.estimated_position(now)),
        rate_permille: rate_permille(state.position.rate),
        art_hash,
        shuffle: state.shuffle,
        loop_mode: state.loop_mode.map(|mode| match mode {
            LoopMode::None => MediaLoop::None,
            LoopMode::Track => MediaLoop::Track,
            LoopMode::Playlist => MediaLoop::Playlist,
        }),
        volume_permille: state
            .volume
            .filter(|volume| volume.is_finite())
            .map(|volume| (volume.clamp(0.0, 1.0) * 1000.0).round() as u16),
        capabilities: MediaCapabilities {
            play: caps.can_play,
            pause: caps.can_pause,
            next: caps.can_go_next,
            previous: caps.can_go_previous,
            seek: caps.can_seek,
            shuffle: caps.shuffle,
            loop_mode: caps.loop_mode,
            volume: caps.volume,
        },
    }
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

fn rate_permille(rate: f64) -> u32 {
    if rate.is_finite() && rate > 0.0 {
        (rate * 1000.0).round().min(f64::from(u32::MAX)) as u32
    } else {
        0
    }
}

/// The source command for a wire command.
pub fn command(kind: MediaCommandKind) -> Command {
    match kind {
        MediaCommandKind::Play => Command::Play,
        MediaCommandKind::Pause => Command::Pause,
        MediaCommandKind::Next => Command::Next,
        MediaCommandKind::Previous => Command::Previous,
        MediaCommandKind::SeekTo {
            track_token,
            position_us,
        } => Command::SeekTo {
            track_token,
            position: Duration::from_micros(position_us),
        },
        MediaCommandKind::SetShuffle(on) => Command::SetShuffle(on),
        MediaCommandKind::SetLoop(mode) => Command::SetLoop(match mode {
            MediaLoop::None => LoopMode::None,
            MediaLoop::Track => LoopMode::Track,
            MediaLoop::Playlist => LoopMode::Playlist,
        }),
        MediaCommandKind::SetVolume(permille) => {
            Command::SetVolume(f64::from(permille.min(1000)) / 1000.0)
        }
    }
}

pub fn command_error(error: CommandError) -> MediaCommandError {
    match error {
        CommandError::UnknownPlayer => MediaCommandError::UnknownPlayer,
        CommandError::NotSupported => MediaCommandError::NotSupported,
        CommandError::TrackChanged => MediaCommandError::TrackChanged,
        CommandError::PermissionDenied => MediaCommandError::PermissionDenied,
        CommandError::RateLimited => MediaCommandError::RateLimited,
        CommandError::Failed(mut text) => {
            truncate_utf8(&mut text, MAX_ERROR_BYTES);
            MediaCommandError::Failed(text)
        }
    }
}

/// At most [`MAX_COMMANDS_PER_SECOND`] in any one-second window.
#[derive(Debug, Default)]
pub struct RateLimiter {
    recent: VecDeque<Instant>,
}

impl RateLimiter {
    /// Records a command at `now`; false if it's over the limit.
    pub fn allow(&mut self, now: Instant) -> bool {
        while self
            .recent
            .front()
            .is_some_and(|sent| now.saturating_duration_since(*sent) >= Duration::from_secs(1))
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= MAX_COMMANDS_PER_SECOND {
            return false;
        }
        self.recent.push_back(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use edge_protocol::{Frame, MediaPlayer, MediaSubscription, PhoneEvent, fits_secure_frame};

    use super::*;
    use crate::{
        MAX_APP_NAME_BYTES, MAX_ARTISTS, MAX_PLAYERS, Metadata, Position,
        artwork::MAX_THUMBNAIL_BYTES,
    };

    /// Four-byte characters, so byte limits are reached with the most
    /// characters a cut can leave.
    fn text(bytes: usize) -> String {
        "𝄞".repeat(bytes / 4 + 1)
    }

    fn largest_state() -> MediaPlayerState {
        let mut state = PlayerState::new(text(MAX_APP_NAME_BYTES * 2), Instant::now());
        state.set_metadata(Metadata {
            track_id: Some(text(4096)),
            title: text(4096),
            // Many short artists: the most per-string overhead.
            artists: (0..1000).map(|_| "a".to_string()).collect(),
            album: text(4096),
            length: Some(Duration::MAX),
            art_url: Some(text(4096)),
        });
        state.shuffle = Some(true);
        state.loop_mode = Some(LoopMode::Playlist);
        state.volume = Some(1.0);
        state.position = Position::new(Duration::MAX, f64::MAX, Instant::now());
        player_state(u64::MAX, &state, Some([0xff; 32]), Instant::now())
    }

    #[test]
    fn every_media_message_fits_in_one_secure_frame() {
        let state = largest_state();
        assert!(state.artists.len() <= MAX_ARTISTS);
        let frames = [
            PhoneEvent::MediaSubscribe {
                mode: MediaSubscription::Foreground,
            },
            PhoneEvent::MediaSnapshot {
                epoch: u64::MAX,
                players: (0..MAX_PLAYERS)
                    .map(|_| {
                        let mut app_name = text(1000);
                        truncate_utf8(&mut app_name, MAX_APP_NAME_BYTES);
                        MediaPlayer {
                            player_id: u64::MAX,
                            app_name,
                        }
                    })
                    .collect(),
                suggested: Some(u64::MAX),
            },
            PhoneEvent::MediaState {
                epoch: u64::MAX,
                state,
            },
            PhoneEvent::MediaArtwork {
                hash: [0xff; 32],
                offset: u32::MAX,
                total_bytes: u32::MAX,
                bytes: vec![0xff; edge_protocol::MEDIA_ARTWORK_CHUNK_BYTES],
            },
            PhoneEvent::MediaArtworkRequest { hash: [0xff; 32] },
            PhoneEvent::MediaCommand {
                request_id: u64::MAX,
                player_id: u64::MAX,
                command: MediaCommandKind::SeekTo {
                    track_token: u64::MAX,
                    position_us: u64::MAX,
                },
            },
            PhoneEvent::MediaCommandResult {
                request_id: u64::MAX,
                error: Some(command_error(CommandError::Failed(text(100_000)))),
            },
        ];
        for event in frames {
            let frame = Frame::Phone(event);
            assert!(fits_secure_frame(&frame), "{frame:?} is too large");
        }
        const { assert!(MAX_THUMBNAIL_BYTES > edge_protocol::MEDIA_ARTWORK_CHUNK_BYTES) };
    }

    #[test]
    fn wire_units_are_microseconds_and_thousandths() {
        let now = Instant::now();
        let mut state = PlayerState::new("VLC".into(), now);
        state.status = PlaybackStatus::Paused;
        state.position = Position::new(Duration::from_millis(1500), 1.25, now);
        state.volume = Some(0.4);
        let wire = player_state(3, &state, None, now);
        assert_eq!(wire.position_us, 1_500_000);
        assert_eq!(wire.rate_permille, 1250);
        assert_eq!(wire.volume_permille, Some(400));
        assert_eq!(
            command(MediaCommandKind::SetVolume(5000)),
            Command::SetVolume(1.0)
        );
    }

    #[test]
    fn commands_are_limited_per_second() {
        let start = Instant::now();
        let mut limiter = RateLimiter::default();
        for _ in 0..MAX_COMMANDS_PER_SECOND {
            assert!(limiter.allow(start));
        }
        assert!(!limiter.allow(start + Duration::from_millis(500)));
        assert!(limiter.allow(start + Duration::from_secs(1)));
    }
}
