//! Leaf window-target helpers shared by JPEG capture, NVENC video capture, and
//! touch-control input validation (breaks the old view ↔ video cycle).

use anyhow::{Context, Result, bail, ensure};
use edge_protocol::{FocusedWindow, WindowFocusState};

pub(super) fn same_target(a: &FocusedWindow, b: &FocusedWindow) -> bool {
    a.address == b.address
        && a.bounds == b.bounds
        && a.visible_bounds == b.visible_bounds
        && a.workspace_id == b.workspace_id
        && a.monitor == b.monitor
}

/// Refuses a locked desktop, or one whose lock state is unknown.
pub(super) async fn ensure_unlocked() -> Result<()> {
    let path = crate::phone_window_focus::socket_path().context("Hyprland session unavailable")?;
    let lock = crate::phone_window_focus::request(&path, b"j/locked").await?;
    ensure!(
        lock.get("locked").and_then(|v| v.as_bool()) == Some(false),
        "Desktop is locked or its lock state is unavailable"
    );
    Ok(())
}

/// The selected window, without the lock check.
pub(super) async fn sample_window() -> Result<FocusedWindow> {
    let path = crate::phone_window_focus::socket_path().context("Hyprland session unavailable")?;
    match crate::phone_window_focus::sample(&path).await? {
        WindowFocusState::Focused { window } => Ok(window),
        _ => bail!("Select a visible window on the computer"),
    }
}

pub(super) async fn focused() -> Result<FocusedWindow> {
    ensure_unlocked().await?;
    sample_window().await
}
