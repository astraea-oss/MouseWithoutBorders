//! Platform-neutral "now playing" state for the media remote.
//!
//! A platform source (MPRIS on Linux) turns native player properties into
//! [`PlayerState`]s. This crate owns the rules that must not differ between
//! sources: when a track changes ([`PlayerState::set_metadata`]), how position
//! is extrapolated, which player is suggested, the text limits, and how an art
//! URL is classified. See `docs/plans/media-remote.md`.

use std::time::{Duration, Instant};

pub mod artwork;
pub mod wire;

/// Most players offered to a phone at once.
pub const MAX_PLAYERS: usize = 8;
pub const MAX_TITLE_BYTES: usize = 256;
pub const MAX_ARTIST_BYTES: usize = 256;
pub const MAX_ALBUM_BYTES: usize = 256;
pub const MAX_APP_NAME_BYTES: usize = 64;
/// Most artists kept per track; their text shares [`MAX_ARTIST_BYTES`].
pub const MAX_ARTISTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackStatus {
    Playing,
    Paused,
    #[default]
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopMode {
    None,
    Track,
    Playlist,
}

/// What the player says it can do. Controls the phone shows are derived from
/// this; a command for a missing capability is refused before reaching the
/// player.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities {
    pub can_play: bool,
    pub can_pause: bool,
    pub can_go_next: bool,
    pub can_go_previous: bool,
    pub can_seek: bool,
    pub can_control: bool,
    /// `Shuffle` exists and `can_control` allows writing it.
    pub shuffle: bool,
    /// `LoopStatus` exists and `can_control` allows writing it.
    pub loop_mode: bool,
    /// `Volume` exists and `can_control` allows writing it.
    pub volume: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Metadata {
    /// The player's own track identifier (`mpris:trackid`), if any.
    pub track_id: Option<String>,
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    pub length: Option<Duration>,
    /// Where the player says the artwork is. Never sent to a phone.
    pub art_url: Option<String>,
}

impl Metadata {
    /// What identifies "the same track" when a player has no `track_id`.
    fn identity(&self) -> (&str, &[String], &str, Option<Duration>) {
        (&self.title, &self.artists, &self.album, self.length)
    }

    fn same_track(&self, other: &Self) -> bool {
        match (&self.track_id, &other.track_id) {
            (Some(a), Some(b)) => a == b && self.identity() == other.identity(),
            _ => self.identity() == other.identity(),
        }
    }

    /// Applies the wire text limits in place.
    pub fn truncate_to_limits(&mut self) {
        truncate_utf8(&mut self.title, MAX_TITLE_BYTES);
        truncate_utf8(&mut self.album, MAX_ALBUM_BYTES);
        let mut budget = MAX_ARTIST_BYTES;
        let mut kept = Vec::new();
        for mut artist in std::mem::take(&mut self.artists) {
            if budget == 0 || kept.len() == MAX_ARTISTS {
                break;
            }
            truncate_utf8(&mut artist, budget);
            budget -= artist.len();
            kept.push(artist);
        }
        self.artists = kept;
    }
}

/// A position sample and how to extrapolate it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Position {
    pub at: Duration,
    /// Playback rate; 1.0 is normal speed.
    pub rate: f64,
    pub sampled: Instant,
}

impl Position {
    pub fn new(at: Duration, rate: f64, sampled: Instant) -> Self {
        Self { at, rate, sampled }
    }

    /// Where playback is at `now`, clamped to `length` when known. Only a
    /// playing player advances.
    pub fn estimate(
        &self,
        status: PlaybackStatus,
        length: Option<Duration>,
        now: Instant,
    ) -> Duration {
        let mut at = self.at;
        if status == PlaybackStatus::Playing && self.rate.is_finite() && self.rate > 0.0 {
            at += now
                .saturating_duration_since(self.sampled)
                .mul_f64(self.rate);
        }
        match length {
            Some(length) if !length.is_zero() => at.min(length),
            _ => at,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlayerState {
    /// Display name of the application (`Identity`).
    pub app_name: String,
    pub status: PlaybackStatus,
    pub metadata: Metadata,
    pub position: Position,
    pub shuffle: Option<bool>,
    pub loop_mode: Option<LoopMode>,
    /// 0.0–1.0 when the player has a volume.
    pub volume: Option<f64>,
    pub capabilities: Capabilities,
    /// Changes whenever the track changes; a seek carries the token of the
    /// track it was aimed at, so it can never land in the next one.
    pub track_token: u64,
}

impl PlayerState {
    pub fn new(app_name: String, now: Instant) -> Self {
        let mut app_name = app_name;
        truncate_utf8(&mut app_name, MAX_APP_NAME_BYTES);
        Self {
            app_name,
            status: PlaybackStatus::Stopped,
            metadata: Metadata::default(),
            position: Position::new(Duration::ZERO, 1.0, now),
            shuffle: None,
            loop_mode: None,
            volume: None,
            capabilities: Capabilities::default(),
            track_token: 1,
        }
    }

    /// Replaces the metadata; returns whether this is a new track (and the
    /// token changed).
    pub fn set_metadata(&mut self, mut metadata: Metadata) -> bool {
        metadata.truncate_to_limits();
        let changed = !self.metadata.same_track(&metadata);
        if changed {
            self.track_token = self.track_token.wrapping_add(1).max(1);
        }
        self.metadata = metadata;
        changed
    }

    pub fn estimated_position(&self, now: Instant) -> Duration {
        self.position
            .estimate(self.status, self.metadata.length, now)
    }

    /// Checks a command against capabilities and, for a seek, the track.
    pub fn check(&self, command: &Command) -> Result<(), CommandError> {
        let caps = &self.capabilities;
        let supported = match command {
            Command::Play => caps.can_play,
            Command::Pause => caps.can_pause,
            Command::Next => caps.can_go_next,
            Command::Previous => caps.can_go_previous,
            Command::SeekTo { .. } => caps.can_seek,
            Command::SetShuffle(_) => caps.shuffle,
            Command::SetLoop(_) => caps.loop_mode,
            Command::SetVolume(_) => caps.volume,
        };
        if !supported {
            return Err(CommandError::NotSupported);
        }
        match command {
            Command::SeekTo { track_token, .. } if *track_token != self.track_token => {
                Err(CommandError::TrackChanged)
            }
            Command::SetVolume(volume) if !volume.is_finite() => {
                Err(CommandError::Failed("volume must be a number".into()))
            }
            _ => Ok(()),
        }
    }
}

/// Explicit commands only: a toggle can invert the state when a callback is
/// delayed, so Play and Pause are separate.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Play,
    Pause,
    Next,
    Previous,
    SeekTo {
        track_token: u64,
        position: Duration,
    },
    SetShuffle(bool),
    SetLoop(LoopMode),
    /// 0.0–1.0; clamped by the source.
    SetVolume(f64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    UnknownPlayer,
    NotSupported,
    TrackChanged,
    PermissionDenied,
    RateLimited,
    Failed(String),
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownPlayer => f.write_str("that player is gone"),
            Self::NotSupported => f.write_str("the player doesn't support that"),
            Self::TrackChanged => f.write_str("the track changed"),
            Self::PermissionDenied => f.write_str("media control isn't allowed"),
            Self::RateLimited => f.write_str("too many commands"),
            Self::Failed(reason) => write!(f, "failed: {reason}"),
        }
    }
}

impl std::error::Error for CommandError {}

/// Picks the player to control: the user's choice while it exists, otherwise
/// the one that most recently started playing, then the most recently paused.
#[derive(Debug, Default)]
pub struct Selection<Id> {
    manual: Option<Id>,
    clock: u64,
    /// Player → (status, when it last changed status).
    seen: Vec<(Id, PlaybackStatus, u64)>,
}

impl<Id: Clone + PartialEq> Selection<Id> {
    pub fn new() -> Self {
        Self {
            manual: None,
            clock: 0,
            seen: Vec::new(),
        }
    }

    /// Records a player's current status; call on every change (and when a
    /// player appears).
    pub fn observe(&mut self, id: &Id, status: PlaybackStatus) {
        match self.seen.iter_mut().find(|(seen, _, _)| seen == id) {
            Some(entry) if entry.1 == status => {}
            Some(entry) => {
                self.clock += 1;
                *entry = (id.clone(), status, self.clock);
            }
            None => {
                self.clock += 1;
                self.seen.push((id.clone(), status, self.clock));
            }
        }
    }

    pub fn remove(&mut self, id: &Id) {
        self.seen.retain(|(seen, _, _)| seen != id);
        if self.manual.as_ref() == Some(id) {
            self.manual = None;
        }
    }

    /// The user picked this player; it stays selected until it disappears.
    pub fn choose(&mut self, id: Id) -> bool {
        if self.seen.iter().any(|(seen, _, _)| *seen == id) {
            self.manual = Some(id);
            true
        } else {
            false
        }
    }

    /// Back to following the computer's suggestion.
    pub fn clear_choice(&mut self) {
        self.manual = None;
    }

    pub fn manual(&self) -> Option<&Id> {
        self.manual.as_ref()
    }

    /// The computer's suggestion, ignoring any manual choice.
    pub fn suggested(&self) -> Option<&Id> {
        let latest = |wanted| {
            self.seen
                .iter()
                .filter(|(_, status, _)| *status == wanted)
                .max_by_key(|(_, _, when)| *when)
                .map(|(id, _, _)| id)
        };
        latest(PlaybackStatus::Playing).or_else(|| latest(PlaybackStatus::Paused))
    }

    pub fn selected(&self) -> Option<&Id> {
        self.manual.as_ref().or_else(|| self.suggested())
    }
}

/// Where a player's artwork comes from. Only `File` and `Data` are read in v1;
/// network art is opt-in later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtSource {
    File(String),
    Data,
    Https,
    Http,
    Other,
}

impl ArtSource {
    pub fn classify(url: &str) -> Self {
        let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
        if let Some(path) = url.strip_prefix("file://") {
            Self::File(percent_decode(path))
        } else if lower.starts_with("data:") {
            Self::Data
        } else if lower.starts_with("https://") {
            Self::Https
        } else if lower.starts_with("http://") {
            Self::Http
        } else {
            Self::Other
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::File(_) => "file",
            Self::Data => "data",
            Self::Https => "https",
            Self::Http => "http",
            Self::Other => "other",
        }
    }
}

/// Decodes `%XX` escapes; invalid escapes are kept as written.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = bytes.get(i + 1..i + 3)
            && let Ok(hex) = std::str::from_utf8(hex)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Shortens `text` to at most `max_bytes`, on a character boundary.
pub fn truncate_utf8(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(title: &str, id: Option<&str>) -> Metadata {
        Metadata {
            track_id: id.map(str::to_owned),
            title: title.into(),
            artists: vec!["Artist".into()],
            album: "Album".into(),
            length: Some(Duration::from_secs(200)),
            art_url: None,
        }
    }

    #[test]
    fn track_token_changes_only_for_a_new_track() {
        let mut state = PlayerState::new("Player".into(), Instant::now());
        assert!(state.set_metadata(track("One", Some("/t/1"))));
        let token = state.track_token;

        let mut same = track("One", Some("/t/1"));
        same.art_url = Some("file:///art.png".into());
        assert!(!state.set_metadata(same), "art alone is not a new track");
        assert_eq!(state.track_token, token);

        assert!(state.set_metadata(track("Two", Some("/t/1"))));
        assert_ne!(
            state.track_token, token,
            "a reused track id with new metadata"
        );
    }

    #[test]
    fn track_token_without_track_ids_uses_metadata() {
        let mut state = PlayerState::new("Player".into(), Instant::now());
        state.set_metadata(track("One", None));
        let token = state.track_token;
        assert!(!state.set_metadata(track("One", None)));
        assert!(state.set_metadata(track("Two", None)));
        assert_ne!(state.track_token, token);
    }

    #[test]
    fn seeks_carry_the_track_they_were_aimed_at() {
        let mut state = PlayerState::new("Player".into(), Instant::now());
        state.capabilities.can_seek = true;
        state.set_metadata(track("One", Some("/t/1")));
        let aimed = state.track_token;
        let seek = Command::SeekTo {
            track_token: aimed,
            position: Duration::from_secs(30),
        };
        assert_eq!(state.check(&seek), Ok(()));
        state.set_metadata(track("Two", Some("/t/2")));
        assert_eq!(state.check(&seek), Err(CommandError::TrackChanged));
    }

    #[test]
    fn commands_need_capabilities() {
        let state = PlayerState::new("Player".into(), Instant::now());
        assert_eq!(state.check(&Command::Play), Err(CommandError::NotSupported));
        assert_eq!(
            state.check(&Command::SetVolume(0.5)),
            Err(CommandError::NotSupported)
        );
    }

    #[test]
    fn position_advances_only_while_playing_and_stops_at_the_end() {
        let start = Instant::now();
        let sample = Position::new(Duration::from_secs(10), 2.0, start);
        let later = start + Duration::from_secs(3);
        let length = Some(Duration::from_secs(14));
        assert_eq!(
            sample.estimate(PlaybackStatus::Paused, length, later),
            Duration::from_secs(10)
        );
        assert_eq!(
            sample.estimate(PlaybackStatus::Playing, None, later),
            Duration::from_secs(16)
        );
        assert_eq!(
            sample.estimate(PlaybackStatus::Playing, length, later),
            Duration::from_secs(14)
        );
    }

    #[test]
    fn selection_prefers_the_latest_player_to_start() {
        let mut selection = Selection::new();
        selection.observe(&"a", PlaybackStatus::Playing);
        selection.observe(&"b", PlaybackStatus::Paused);
        assert_eq!(selection.selected(), Some(&"a"));
        selection.observe(&"b", PlaybackStatus::Playing);
        assert_eq!(selection.selected(), Some(&"b"));
        selection.observe(&"b", PlaybackStatus::Stopped);
        selection.observe(&"a", PlaybackStatus::Paused);
        assert_eq!(selection.selected(), Some(&"a"));
    }

    #[test]
    fn a_manual_choice_survives_another_player_starting() {
        let mut selection = Selection::new();
        selection.observe(&"a", PlaybackStatus::Paused);
        selection.observe(&"b", PlaybackStatus::Paused);
        assert!(selection.choose("a"));
        selection.observe(&"b", PlaybackStatus::Playing);
        assert_eq!(selection.selected(), Some(&"a"));
        assert_eq!(selection.suggested(), Some(&"b"));
        selection.remove(&"a");
        assert_eq!(selection.selected(), Some(&"b"));
        assert!(!selection.choose("gone"));
    }

    #[test]
    fn text_is_truncated_on_character_boundaries() {
        let mut text = "é".repeat(200);
        truncate_utf8(&mut text, 255);
        assert_eq!(text.len(), 254);

        let mut metadata = Metadata {
            artists: vec!["x".repeat(200), "y".repeat(200), "z".into()],
            ..Metadata::default()
        };
        metadata.truncate_to_limits();
        let total: usize = metadata.artists.iter().map(String::len).sum();
        assert_eq!(total, MAX_ARTIST_BYTES);
        assert_eq!(metadata.artists.len(), 2);
    }

    #[test]
    fn art_urls_are_classified() {
        assert_eq!(
            ArtSource::classify("file:///tmp/a%20b.png"),
            ArtSource::File("/tmp/a b.png".into())
        );
        assert_eq!(
            ArtSource::classify("data:image/png;base64,AA"),
            ArtSource::Data
        );
        assert_eq!(ArtSource::classify("HTTPS://i.scdn.co/x"), ArtSource::Https);
        assert_eq!(ArtSource::classify("http://x"), ArtSource::Http);
        assert_eq!(ArtSource::classify("/no/scheme"), ArtSource::Other);
        assert_eq!(
            ArtSource::classify("file:///bad%zz"),
            ArtSource::File("/bad%zz".into())
        );
    }
}
