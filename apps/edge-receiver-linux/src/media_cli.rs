//! `--test-media`: watch MPRIS players and control them from the terminal,
//! without a phone. Also the M0 feasibility record: `info` shows what each
//! player actually provides.

use std::{
    collections::HashMap,
    io::{IsTerminal, Write},
    time::{Duration, Instant},
};

use anyhow::Result;
use edge_media::{ArtSource, Command, LoopMode, PlaybackStatus};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::media_mpris::{self, Mode, PlayerId, PlayerView, Snapshot};

const HELP: &str = "\
Commands (act on the selected player, marked *):
  list                  all players
  info [n]              what a player provides (metadata keys, art, capabilities)
  select <n> | auto     choose a player, or follow the computer's suggestion
  play | pause | next | prev
  seek <m:ss|secs|+secs|-secs>
  shuffle on|off        loop none|track|playlist        vol <0-100>
  help | quit
Markers: * your choice, *~ followed automatically.";

/// A position jump bigger than this (versus extrapolation) is a seek.
const SEEK_REPORT_THRESHOLD: Duration = Duration::from_millis(1500);

pub(crate) async fn run() -> Result<()> {
    let media = media_mpris::spawn(Mode::Foreground).await?;
    let mut snapshots = media.snapshot();
    let mut shown = snapshots.borrow_and_update().clone();
    // A prompt (and overwriting it) only makes sense in a terminal.
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    println!("Watching MPRIS players. Type `help` for commands.");
    print_list(&shown);
    prompt(interactive);

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdin_open = true;
    loop {
        tokio::select! {
            changed = snapshots.changed() => {
                if changed.is_err() {
                    anyhow::bail!("the MPRIS watcher stopped");
                }
                let next = snapshots.borrow_and_update().clone();
                if report_changes(&shown, &next, interactive) {
                    prompt(interactive);
                }
                shown = next;
            }
            line = lines.next_line(), if stdin_open => match line? {
                Some(line) => {
                    if !handle_line(&media, &shown, line.trim()).await {
                        return Ok(());
                    }
                    prompt(interactive);
                }
                // Not interactive: keep watching until interrupted.
                None => stdin_open = false,
            },
            _ = tokio::signal::ctrl_c() => return Ok(()),
        }
    }
}

fn prompt(interactive: bool) {
    if interactive {
        print!("> ");
        std::io::stdout().flush().ok();
    }
}

/// False to quit.
async fn handle_line(media: &media_mpris::MprisHandle, snapshot: &Snapshot, line: &str) -> bool {
    let mut words = line.split_whitespace();
    let Some(verb) = words.next() else {
        return true;
    };
    let arg = words.next();
    let selected = snapshot
        .selected
        .and_then(|id| snapshot.players.iter().find(|player| player.id == id));

    let command = match (verb, arg) {
        ("quit" | "q" | "exit", _) => return false,
        ("help" | "h" | "?", _) => {
            println!("{HELP}");
            return true;
        }
        ("list" | "ls", _) => {
            print_list(snapshot);
            return true;
        }
        ("info", arg) => {
            let player = match arg {
                Some(n) => n
                    .parse()
                    .ok()
                    .and_then(|id: PlayerId| snapshot.players.iter().find(|p| p.id == id)),
                None => selected,
            };
            match player {
                Some(player) => print_info(player),
                None => println!("no such player"),
            }
            return true;
        }
        ("select", Some("auto")) | ("auto", _) => {
            media.choose(None).await;
            println!("following the suggested player");
            return true;
        }
        ("select", Some(n)) => {
            let chosen = match n.parse() {
                Ok(id) => media.choose(Some(id)).await,
                Err(_) => false,
            };
            println!("{}", if chosen { "selected" } else { "no such player" });
            return true;
        }
        ("play", _) => Command::Play,
        ("pause", _) => Command::Pause,
        ("next" | "n", _) => Command::Next,
        ("prev" | "previous" | "b", _) => Command::Previous,
        ("seek", Some(arg)) => {
            let Some(player) = selected else {
                println!("no player selected");
                return true;
            };
            match seek_target(arg, player) {
                Some(position) => Command::SeekTo {
                    // The token of the track on screen now: if it changes
                    // before this arrives, the seek is refused.
                    track_token: player.state.track_token,
                    position,
                },
                None => {
                    println!("seek takes m:ss, seconds, +seconds or -seconds");
                    return true;
                }
            }
        }
        ("shuffle", Some("on")) => Command::SetShuffle(true),
        ("shuffle", Some("off")) => Command::SetShuffle(false),
        ("loop", Some("none")) => Command::SetLoop(LoopMode::None),
        ("loop", Some("track")) => Command::SetLoop(LoopMode::Track),
        ("loop", Some("playlist")) => Command::SetLoop(LoopMode::Playlist),
        ("vol" | "volume", Some(arg)) => match arg.parse::<f64>() {
            Ok(percent) if percent.is_finite() => Command::SetVolume(percent / 100.0),
            _ => {
                println!("vol takes 0-100");
                return true;
            }
        },
        _ => {
            println!("unknown command; type `help`");
            return true;
        }
    };
    let Some(player) = selected else {
        println!("no player selected");
        return true;
    };
    match media.command(player.id, command).await {
        Ok(()) => println!("ok"),
        Err(error) => println!("refused: {error}"),
    }
    true
}

fn seek_target(arg: &str, player: &PlayerView) -> Option<Duration> {
    let now = player.state.estimated_position(Instant::now());
    let relative = |text: &str| text.parse::<f64>().ok().filter(|s| s.is_finite());
    if let Some(ahead) = arg.strip_prefix('+') {
        return Some(now + Duration::from_secs_f64(relative(ahead)?.max(0.0)));
    }
    if let Some(back) = arg.strip_prefix('-') {
        return Some(now.saturating_sub(Duration::from_secs_f64(relative(back)?.max(0.0))));
    }
    parse_time(arg)
}

/// `m:ss`, `h:mm:ss` or plain seconds.
fn parse_time(text: &str) -> Option<Duration> {
    let mut seconds = 0.0;
    for part in text.split(':') {
        let value: f64 = part
            .parse()
            .ok()
            .filter(|v: &f64| v.is_finite() && *v >= 0.0)?;
        seconds = seconds * 60.0 + value;
    }
    Some(Duration::from_secs_f64(seconds))
}

fn print_list(snapshot: &Snapshot) {
    if snapshot.players.is_empty() {
        println!("No MPRIS players. Start one (Spotify, Firefox, mpv with mpv-mpris, VLC).");
        return;
    }
    for player in &snapshot.players {
        println!("{}", line(snapshot, player));
    }
}

fn line(snapshot: &Snapshot, player: &PlayerView) -> String {
    let state = &player.state;
    let marker = match (
        snapshot.selected == Some(player.id),
        snapshot.manual == Some(player.id),
    ) {
        (true, true) => "*",
        (true, false) => "*~",
        _ => "",
    };
    let suggested = if snapshot.suggested == Some(player.id)
        && snapshot.manual.is_some()
        && snapshot.manual != Some(player.id)
    {
        "  (playing elsewhere: suggested)"
    } else {
        ""
    };
    let status = match state.status {
        PlaybackStatus::Playing => "▶",
        PlaybackStatus::Paused => "⏸",
        PlaybackStatus::Stopped => "■",
    };
    let metadata = &state.metadata;
    let mut track = if metadata.title.is_empty() {
        "(no title)".to_owned()
    } else {
        format!("\"{}\"", metadata.title)
    };
    if !metadata.artists.is_empty() {
        track.push_str(&format!(" — {}", metadata.artists.join(", ")));
    }
    if !metadata.album.is_empty() {
        track.push_str(&format!(" · {}", metadata.album));
    }
    let position = clock(state.estimated_position(Instant::now()));
    let length = metadata.length.map(clock).unwrap_or_else(|| "?".into());
    format!(
        "{marker:>2}[{}] {} {status} {track}  {position}/{length}{suggested}",
        player.id, state.app_name
    )
}

fn print_info(player: &PlayerView) {
    let state = &player.state;
    let caps = &state.capabilities;
    println!("[{}] {}", player.id, state.app_name);
    println!(
        "  bus name:      {} ({}, pid {})",
        player.bus_name,
        player.owner,
        player.pid.map_or_else(|| "?".into(), |pid| pid.to_string())
    );
    println!(
        "  desktop entry: {}",
        player.desktop_entry.as_deref().unwrap_or("-")
    );
    println!(
        "  track id:      {}  (token {})",
        state.metadata.track_id.as_deref().unwrap_or("-"),
        state.track_token
    );
    match &state.metadata.art_url {
        Some(url) => {
            let source = ArtSource::classify(url);
            let shown = match &source {
                ArtSource::File(path) => path.clone(),
                ArtSource::Data => format!("{} bytes", url.len()),
                _ => url.clone(),
            };
            println!("  artwork:       {} {shown}", source.kind());
        }
        None => println!("  artwork:       -"),
    }
    println!("  metadata keys: {}", player.metadata_keys.join(" "));
    let flags = [
        ("play", caps.can_play),
        ("pause", caps.can_pause),
        ("next", caps.can_go_next),
        ("prev", caps.can_go_previous),
        ("seek", caps.can_seek),
        ("control", caps.can_control),
        ("shuffle", caps.shuffle),
        ("loop", caps.loop_mode),
        ("volume", caps.volume),
    ];
    let can: Vec<_> = flags
        .iter()
        .filter(|(_, on)| *on)
        .map(|(n, _)| *n)
        .collect();
    let cannot: Vec<_> = flags
        .iter()
        .filter(|(_, on)| !*on)
        .map(|(n, _)| *n)
        .collect();
    println!("  can:           {}", can.join(" "));
    println!("  cannot:        {}", cannot.join(" "));
    println!(
        "  shuffle {:?}  loop {:?}  volume {}  rate {}",
        state.shuffle,
        state.loop_mode,
        state
            .volume
            .map(|v| format!("{:.0}%", v * 100.0))
            .unwrap_or_else(|| "-".into()),
        state.position.rate
    );
}

/// Prints what changed: players appearing or leaving, track, status,
/// selection, and seeks (position jumps beyond extrapolation). Returns whether
/// anything was printed.
fn report_changes(before: &Snapshot, after: &Snapshot, interactive: bool) -> bool {
    // Overwrites the prompt in a terminal.
    let cr = if interactive { "\r" } else { "" };
    let now = Instant::now();
    let old: HashMap<_, _> = before.players.iter().map(|p| (p.id, p)).collect();
    let mut printed = false;
    for player in &after.players {
        let Some(previous) = old.get(&player.id) else {
            println!("{cr}+ {}", line(after, player));
            printed = true;
            continue;
        };
        let (a, b) = (&previous.state, &player.state);
        let seeked = {
            let expected = a.estimated_position(now);
            let actual = b.estimated_position(now);
            expected.abs_diff(actual) > SEEK_REPORT_THRESHOLD && a.track_token == b.track_token
        };
        let changed = a.status != b.status
            || a.track_token != b.track_token
            || a.metadata != b.metadata
            || a.shuffle != b.shuffle
            || a.loop_mode != b.loop_mode
            || a.volume != b.volume
            || a.capabilities != b.capabilities
            || a.app_name != b.app_name;
        if changed || seeked {
            let why = if seeked && !changed { "  (seeked)" } else { "" };
            println!("{cr}~ {}{why}", line(after, player));
            printed = true;
        }
    }
    for player in &before.players {
        if !after.players.iter().any(|p| p.id == player.id) {
            println!("{cr}- [{}] {} closed", player.id, player.state.app_name);
            printed = true;
        }
    }
    if before.selected != after.selected
        && !printed
        && let Some(player) = after
            .selected
            .and_then(|id| after.players.iter().find(|p| p.id == id))
    {
        println!("{cr}* {}", line(after, player));
        printed = true;
    }
    printed
}

fn clock(at: Duration) -> String {
    let seconds = at.as_secs();
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_parse() {
        assert_eq!(parse_time("90"), Some(Duration::from_secs(90)));
        assert_eq!(parse_time("1:30"), Some(Duration::from_secs(90)));
        assert_eq!(parse_time("1:00:05"), Some(Duration::from_secs(3605)));
        assert_eq!(parse_time("1:x"), None);
        assert_eq!(parse_time("-3"), None);
        assert_eq!(clock(Duration::from_secs(3605)), "1:00:05");
        assert_eq!(clock(Duration::from_secs(65)), "1:05");
    }
}
