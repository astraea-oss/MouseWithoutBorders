//! Internal `InputExecutor` port for Touch Control actions, plus the
//! Hyprland/Wayland production adapter.

use std::{future::Future, path::Path, pin::Pin, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use edge_common::ClipboardConfig;
use edge_protocol::{FocusRect, FocusedWindow, RemoteAction, RemoteKey};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::Instant,
};

use super::target::{focused, same_target};

pub(super) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(super) struct SentFrame {
    pub id: u64,
    pub window: FocusedWindow,
    pub crop: FocusRect,
    pub interactive: bool,
    pub sent: Instant,
}

/// Internal seam for executing validated Touch Control actions.
/// Production uses `HyprlandInputExecutor`; session tests use a recording stub.
pub(super) trait InputExecutor: Send {
    fn execute<'a>(&'a mut self, frame: &'a SentFrame, action: RemoteAction) -> BoxFuture<'a, Result<()>>;
    fn release_held(&mut self) -> BoxFuture<'_, ()>;
}

pub(super) struct HyprlandInputExecutor {
    clipboard: Option<(ClipboardConfig, crate::clipboard_hub::PhoneOrigin)>,
    pointer: Option<edge_linux_input::HyprlandVirtualInputBackend>,
    held: HeldButton,
}

impl HyprlandInputExecutor {
    pub fn new(clipboard: Option<(ClipboardConfig, crate::clipboard_hub::PhoneOrigin)>) -> Self {
        Self {
            clipboard,
            pointer: None,
            held: HeldButton::default(),
        }
    }
}

impl InputExecutor for HyprlandInputExecutor {
    fn execute<'a>(&'a mut self, frame: &'a SentFrame, action: RemoteAction) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let current = match focused().await {
                Ok(current) => current,
                Err(error) => {
                    self.held.release().await;
                    return Err(error);
                }
            };
            if !same_target(&frame.window, &current) {
                self.held.release().await;
                bail!("Selected window changed; wait for a fresh frame");
            }
            if let Some(result) =
                apply_gesture(frame, &action, &mut self.pointer, &mut self.held).await
            {
                return result;
            }
            if let RemoteAction::Type { backspaces, text } = &action {
                if self.pointer.is_none() {
                    self.pointer = Some(edge_linux_input::HyprlandVirtualInputBackend::connect()?);
                }
                return type_text(
                    self.pointer.as_ref().unwrap(),
                    *backspaces,
                    text,
                    self.clipboard.as_ref(),
                )
                .await;
            }
            if let RemoteAction::Tap { x, y, right } = &action {
                let (x, y) = point(&frame.crop, *x, *y)?;
                let desktop = crate::phone_window_focus::desktop_bounds().await?;
                let dx = u32::try_from(x - i64::from(desktop.x))?;
                let dy = u32::try_from(y - i64::from(desktop.y))?;
                if self.pointer.is_none() {
                    self.pointer = Some(edge_linux_input::HyprlandVirtualInputBackend::connect()?);
                }
                let backend = self.pointer.as_ref().unwrap();
                backend
                    .move_absolute(dx, dy, desktop.width, desktop.height)
                    .await?;
                ensure!(
                    frame.sent.elapsed() < Duration::from_secs(2)
                        && same_target(&frame.window, &focused().await?),
                    "Window changed; wait for a fresh image"
                );
                let button = if *right {
                    edge_protocol::MouseButton::Right
                } else {
                    edge_protocol::MouseButton::Left
                };
                let down = backend
                    .inject(edge_protocol::InputEvent::PointerButton { button, down: true })
                    .await;
                let up = backend
                    .inject(edge_protocol::InputEvent::PointerButton {
                        button,
                        down: false,
                    })
                    .await;
                down?;
                up?;
                return Ok(());
            }
            if let RemoteAction::Key { key } = &action
                && let Some(arrow) = key.super_arrow()
            {
                if self.pointer.is_none() {
                    self.pointer = Some(edge_linux_input::HyprlandVirtualInputBackend::connect()?);
                }
                return press_super_arrow(self.pointer.as_ref().unwrap(), arrow).await;
            }
            if let RemoteAction::Paste { text, .. } = &action {
                ensure!(
                    !text.is_empty() && text.len() <= 2048,
                    "Paste at most 2048 UTF-8 bytes at once"
                );
                let clipboard = self
                    .clipboard
                    .as_ref()
                    .context("This phone does not have clipboard permission")?;
                write_phone_clipboard_text(clipboard, text).await?;
            }
            let script = guarded_lua(&frame.window, &action)?;
            eval(
                &crate::phone_window_focus::socket_path()
                    .context("Hyprland session unavailable")?,
                &script,
            )
            .await
        })
    }

    fn release_held(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.held.release().await;
        })
    }
}

fn point(crop: &FocusRect, x: u16, y: u16) -> Result<(i64, i64)> {
    ensure!(
        x <= 10000 && y <= 10000 && crop.width > 0 && crop.height > 0,
        "Tap is outside the displayed image"
    );
    Ok((
        i64::from(crop.x) + i64::from(x) * i64::from(crop.width - 1) / 10000,
        i64::from(crop.y) + i64::from(y) * i64::from(crop.height - 1) / 10000,
    ))
}

fn shortcut(key: RemoteKey) -> (&'static str, &'static str) {
    match key {
        RemoteKey::Escape => ("", "Escape"),
        RemoteKey::Tab => ("", "Tab"),
        RemoteKey::Enter => ("", "Return"),
        RemoteKey::Backspace => ("", "BackSpace"),
        RemoteKey::Delete => ("", "Delete"),
        RemoteKey::Left => ("", "Left"),
        RemoteKey::Right => ("", "Right"),
        RemoteKey::Up => ("", "Up"),
        RemoteKey::Down => ("", "Down"),
        RemoteKey::SelectAll => ("CTRL", "a"),
        RemoteKey::Copy => ("CTRL", "c"),
        RemoteKey::Paste => ("CTRL", "v"),
        RemoteKey::AddressBar => ("CTRL", "l"),
        RemoteKey::SuperLeft
        | RemoteKey::SuperRight
        | RemoteKey::SuperUp
        | RemoteKey::SuperDown => ("SUPER", ""),
    }
}

const KEY_LEFTMETA: u16 = 125;

async fn press_super_arrow(
    backend: &edge_linux_input::HyprlandVirtualInputBackend,
    arrow: u16,
) -> Result<()> {
    use edge_protocol::InputEvent::Key;
    let meta_down = backend
        .inject(Key {
            evdev_code: KEY_LEFTMETA,
            down: true,
        })
        .await;
    let arrow_down = backend
        .inject(Key {
            evdev_code: arrow,
            down: true,
        })
        .await;
    let arrow_up = backend
        .inject(Key {
            evdev_code: arrow,
            down: false,
        })
        .await;
    let meta_up = backend
        .inject(Key {
            evdev_code: KEY_LEFTMETA,
            down: false,
        })
        .await;
    meta_down?;
    arrow_down?;
    arrow_up?;
    meta_up?;
    Ok(())
}

fn window_guard(window: &FocusedWindow) -> Result<String> {
    ensure!(
        window.address.starts_with("0x")
            && window.address.len() <= 32
            && window.address[2..].chars().all(|c| c.is_ascii_hexdigit()),
        "Invalid window identity"
    );
    let bounds = &window.bounds;
    Ok(format!(
        "local w=hl.get_active_window(); assert(w and w.address=='{}' and w.visible and w.accepts_input, 'Selected window changed'); local p,s=w.at,w.size; assert(p.x=={} and p.y=={} and s.x=={} and s.y=={}, 'Window moved'); ",
        window.address, bounds.x, bounds.y, bounds.width, bounds.height
    ))
}

fn guarded_lua(window: &FocusedWindow, action: &RemoteAction) -> Result<String> {
    let guard = window_guard(window)?;
    let (mods, key, target) = match action {
        RemoteAction::Tap { .. }
        | RemoteAction::Scroll { .. }
        | RemoteAction::DragStart { .. }
        | RemoteAction::DragMove { .. }
        | RemoteAction::DragEnd { .. }
        | RemoteAction::Type { .. } => {
            bail!("Pointer and typing actions use the Wayland input backend")
        }
        RemoteAction::Key { key } if key.super_arrow().is_some() => {
            bail!("Super+arrow uses the Wayland input backend")
        }
        RemoteAction::Key { key } => {
            let (mods, key) = shortcut(*key);
            (mods, key, ",window=w")
        }
        RemoteAction::Paste { terminal, .. } => (
            if *terminal { "CTRL SHIFT" } else { "CTRL" },
            "v",
            ",window=w",
        ),
    };
    Ok(format!(
        "{guard}hl.dispatch(hl.dsp.send_key_state({{mods='{mods}',key='{key}',state='down'{target}}})); hl.dispatch(hl.dsp.send_key_state({{mods='{mods}',key='{key}',state='up'{target}}}))"
    ))
}

async fn eval(path: &Path, script: &str) -> Result<()> {
    tokio::time::timeout(Duration::from_millis(700), async {
        let mut socket = UnixStream::connect(path).await?;
        socket
            .write_all(format!("eval {script}").as_bytes())
            .await?;
        let mut response = Vec::new();
        socket.take(8192).read_to_end(&mut response).await?;
        ensure!(
            String::from_utf8_lossy(&response).trim() == "ok",
            "Window changed or action was rejected by Hyprland"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("Hyprland action timed out")?
}

async fn move_pointer(
    frame: &SentFrame,
    x: u16,
    y: u16,
    pointer: &mut Option<edge_linux_input::HyprlandVirtualInputBackend>,
) -> Result<()> {
    let (x, y) = point(&frame.crop, x, y)?;
    let desktop = crate::phone_window_focus::desktop_bounds().await?;
    let dx = u32::try_from(x - i64::from(desktop.x))?;
    let dy = u32::try_from(y - i64::from(desktop.y))?;
    if pointer.is_none() {
        *pointer = Some(edge_linux_input::HyprlandVirtualInputBackend::connect()?);
    }
    pointer
        .as_ref()
        .unwrap()
        .move_absolute(dx, dy, desktop.width, desktop.height)
        .await?;
    Ok(())
}

async fn left_button(
    pointer: &Option<edge_linux_input::HyprlandVirtualInputBackend>,
    down: bool,
) -> Result<()> {
    let backend = pointer.as_ref().context("No pointer")?;
    backend
        .inject(edge_protocol::InputEvent::PointerButton {
            button: edge_protocol::MouseButton::Left,
            down,
        })
        .await?;
    Ok(())
}

/// The left button a drag holds. Also released on drop: stopping a view aborts
/// its task mid-loop, and the computer must never be left with it pressed.
#[derive(Default)]
struct HeldButton(Option<edge_linux_input::HyprlandVirtualInputBackend>);

impl HeldButton {
    fn is_held(&self) -> bool {
        self.0.is_some()
    }

    async fn release(&mut self) {
        if let Some(backend) = self.0.take() {
            let _ = backend.inject(left_up()).await;
        }
    }
}

impl Drop for HeldButton {
    fn drop(&mut self) {
        if let Some(backend) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                let _ = backend.inject(left_up()).await;
            });
        }
    }
}

fn left_up() -> edge_protocol::InputEvent {
    edge_protocol::InputEvent::PointerButton {
        button: edge_protocol::MouseButton::Left,
        down: false,
    }
}

const KEY_LEFTSHIFT: u16 = 42;
const KEY_LEFTCTRL: u16 = 29;
const KEY_BACKSPACE: u16 = 14;
const KEY_V: u16 = 47;

fn us_key(c: char) -> Option<(u16, bool)> {
    const LETTERS: [u16; 26] = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17,
        45, 21, 44,
    ];
    const DIGITS: [u16; 10] = [11, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    Some(match c {
        'a'..='z' => (LETTERS[c as usize - 'a' as usize], false),
        'A'..='Z' => (LETTERS[c as usize - 'A' as usize], true),
        '0'..='9' => (DIGITS[c as usize - '0' as usize], false),
        ' ' => (57, false),
        '\n' => (28, false),
        '\t' => (15, false),
        '-' => (12, false),
        '_' => (12, true),
        '=' => (13, false),
        '+' => (13, true),
        '[' => (26, false),
        '{' => (26, true),
        ']' => (27, false),
        '}' => (27, true),
        ';' => (39, false),
        ':' => (39, true),
        '\'' => (40, false),
        '"' => (40, true),
        '`' => (41, false),
        '~' => (41, true),
        '\\' => (43, false),
        '|' => (43, true),
        ',' => (51, false),
        '<' => (51, true),
        '.' => (52, false),
        '>' => (52, true),
        '/' => (53, false),
        '?' => (53, true),
        '!' => (2, true),
        '@' => (3, true),
        '#' => (4, true),
        '$' => (5, true),
        '%' => (6, true),
        '^' => (7, true),
        '&' => (8, true),
        '*' => (9, true),
        '(' => (10, true),
        ')' => (11, true),
        _ => return None,
    })
}

async fn press_key(
    backend: &edge_linux_input::HyprlandVirtualInputBackend,
    modifiers: &[u16],
    code: u16,
) -> Result<()> {
    use edge_protocol::InputEvent::Key;
    let mut results = Vec::new();
    for &modifier in modifiers {
        results.push(
            backend
                .inject(Key {
                    evdev_code: modifier,
                    down: true,
                })
                .await,
        );
    }
    results.push(
        backend
            .inject(Key {
                evdev_code: code,
                down: true,
            })
            .await,
    );
    results.push(
        backend
            .inject(Key {
                evdev_code: code,
                down: false,
            })
            .await,
    );
    for &modifier in modifiers.iter().rev() {
        results.push(
            backend
                .inject(Key {
                    evdev_code: modifier,
                    down: false,
                })
                .await,
        );
    }
    for result in results {
        result?;
    }
    Ok(())
}

async fn write_phone_clipboard_text(
    (config, origin): &(ClipboardConfig, crate::clipboard_hub::PhoneOrigin),
    text: &str,
) -> Result<()> {
    let id = edge_clipboard::ClipboardItem::Text(text.to_string()).id();
    let pending = origin.begin_write(id);
    edge_linux_input::write_clipboard_text(config, text).await?;
    pending.commit();
    Ok(())
}

async fn type_text(
    backend: &edge_linux_input::HyprlandVirtualInputBackend,
    backspaces: u8,
    text: &str,
    clipboard: Option<&(ClipboardConfig, crate::clipboard_hub::PhoneOrigin)>,
) -> Result<()> {
    ensure!(text.len() <= 256, "Type at most 256 UTF-8 bytes at once");
    for _ in 0..backspaces {
        press_key(backend, &[], KEY_BACKSPACE).await?;
    }
    let mut pasted = String::new();
    let flush = async |pasted: &mut String| -> Result<()> {
        if pasted.is_empty() {
            return Ok(());
        }
        let clipboard = clipboard.context("Typing this character needs the clipboard permission")?;
        write_phone_clipboard_text(clipboard, pasted).await?;
        pasted.clear();
        press_key(backend, &[KEY_LEFTCTRL], KEY_V).await
    };
    for c in text.chars() {
        match us_key(c) {
            Some((code, shift)) => {
                flush(&mut pasted).await?;
                let modifiers: &[u16] = if shift { &[KEY_LEFTSHIFT] } else { &[] };
                press_key(backend, modifiers, code).await?;
            }
            None => pasted.push(c),
        }
    }
    flush(&mut pasted).await
}

async fn apply_gesture(
    frame: &SentFrame,
    action: &RemoteAction,
    pointer: &mut Option<edge_linux_input::HyprlandVirtualInputBackend>,
    held: &mut HeldButton,
) -> Option<Result<()>> {
    let result = match *action {
        RemoteAction::Scroll { x, y, dx, dy } => {
            async {
                ensure!(
                    (dx != 0 || dy != 0) && dx.abs() <= 10 && dy.abs() <= 10,
                    "Scroll at most 10 steps at a time"
                );
                move_pointer(frame, x, y, pointer).await?;
                pointer
                    .as_ref()
                    .unwrap()
                    .inject(edge_protocol::InputEvent::PointerWheel {
                        x: f64::from(dx),
                        y: -f64::from(dy),
                    })
                    .await?;
                Ok(())
            }
            .await
        }
        RemoteAction::DragStart { x, y } => {
            async {
                held.release().await;
                move_pointer(frame, x, y, pointer).await?;
                ensure!(
                    same_target(&frame.window, &focused().await?),
                    "Window changed; wait for a fresh image"
                );
                left_button(pointer, true).await?;
                held.0 = pointer.clone();
                Ok(())
            }
            .await
        }
        RemoteAction::DragMove { x, y } => {
            async {
                ensure!(held.is_held(), "No drag in progress");
                move_pointer(frame, x, y, pointer).await
            }
            .await
        }
        RemoteAction::DragEnd { x, y } => {
            async {
                ensure!(held.is_held(), "No drag in progress");
                let moved = move_pointer(frame, x, y, pointer).await;
                held.release().await;
                moved
            }
            .await
        }
        _ => return None,
    };
    if result.is_err() {
        held.release().await;
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_view::tests::fixture;

    #[test]
    fn generated_actions_are_targeted_and_never_interpolate_phone_text() {
        let mut window = fixture();
        let action = RemoteAction::Paste {
            text: "'); os.execute('bad'); --".into(),
            terminal: false,
        };
        let script = guarded_lua(&window, &action).unwrap();
        assert!(!script.contains("os.execute"));
        assert!(script.contains("window=w") && script.contains("w.address=='0x123'"));
        window.address = "0x123';bad()".into();
        assert!(guarded_lua(&window, &action).is_err());
        let mut moved = fixture();
        moved.bounds.x += 1;
        assert!(!same_target(&fixture(), &moved));
    }

    #[test]
    fn us_layout_covers_printable_ascii_and_nothing_else() {
        for c in (' '..='~').chain(['\n', '\t']) {
            assert!(us_key(c).is_some(), "{c:?}");
        }
        assert_eq!(us_key('a'), Some((30, false)));
        assert_eq!(us_key('Q'), Some((16, true)));
        assert_eq!(us_key('0'), Some((11, false)));
        assert_eq!(us_key('?'), Some((53, true)));
        assert_eq!(us_key('é'), None);
        assert_eq!(us_key('😀'), None);
        assert!(
            guarded_lua(
                &fixture(),
                &RemoteAction::Type {
                    backspaces: 1,
                    text: "x".into()
                }
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn pointer_gestures_never_become_window_targeted_shortcuts() {
        let window = fixture();
        for action in [
            RemoteAction::Scroll {
                x: 1,
                y: 1,
                dx: 0,
                dy: 3,
            },
            RemoteAction::DragStart { x: 1, y: 1 },
            RemoteAction::DragMove { x: 2, y: 2 },
            RemoteAction::DragEnd { x: 3, y: 3 },
        ] {
            assert!(guarded_lua(&window, &action).is_err(), "{action:?}");
        }
        let mut held = HeldButton::default();
        assert!(!held.is_held());
        held.release().await;
        drop(held);
    }

    #[test]
    fn super_arrows_never_become_window_targeted_shortcuts() {
        let window = fixture();
        for (key, code) in [
            (RemoteKey::SuperLeft, 105),
            (RemoteKey::SuperRight, 106),
            (RemoteKey::SuperUp, 103),
            (RemoteKey::SuperDown, 108),
        ] {
            assert_eq!(key.super_arrow(), Some(code));
            assert!(guarded_lua(&window, &RemoteAction::Key { key }).is_err());
        }
        assert_eq!(RemoteKey::Left.super_arrow(), None);
        assert!(
            guarded_lua(
                &window,
                &RemoteAction::Key {
                    key: RemoteKey::Left
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn maps_edges_and_negative_origins_without_leaving_crop() {
        let crop = FocusRect {
            x: -960,
            y: 10,
            width: 960,
            height: 1707,
        };
        assert_eq!(point(&crop, 0, 0).unwrap(), (-960, 10));
        assert_eq!(point(&crop, 10000, 10000).unwrap(), (-1, 1716));
        assert!(point(&crop, 10001, 0).is_err());
    }
}
