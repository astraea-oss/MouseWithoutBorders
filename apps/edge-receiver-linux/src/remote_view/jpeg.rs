//! JPEG frame source adapter (`grim` subprocess, paced at 2 fps).

use std::{io::Cursor, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use edge_protocol::{
    FocusRect, FocusedWindow, REMOTE_VIEW_MAX_CHUNKED_EDGE, REMOTE_VIEW_MAX_CHUNKED_JPEG,
    REMOTE_VIEW_MAX_EDGE, REMOTE_VIEW_MAX_JPEG,
};
use tokio::{io::AsyncReadExt, process::Command, time::Instant};

use super::{
    FramePayload, FrameSource, ProducedFrame,
    input::BoxFuture,
    target::{focused, same_target},
};

/// What one capture may produce. Without chunks: the original single-message
/// budget. With chunks: up to the phone's on-screen size, never upscaled past
/// the window's native pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct CaptureLimits {
    pub max_jpeg: usize,
    pub max_edge: u16,
    /// The phone's frame in device pixels, when it has said.
    pub target: Option<(u16, u16)>,
}

impl CaptureLimits {
    pub fn new(chunked: bool, target: Option<(u16, u16)>) -> Self {
        if chunked {
            Self {
                max_jpeg: REMOTE_VIEW_MAX_CHUNKED_JPEG,
                max_edge: REMOTE_VIEW_MAX_CHUNKED_EDGE,
                target: target.filter(|(w, h)| *w > 0 && *h > 0),
            }
        } else {
            Self {
                max_jpeg: REMOTE_VIEW_MAX_JPEG,
                max_edge: REMOTE_VIEW_MAX_EDGE,
                target: None,
            }
        }
    }

    fn scale(&self, crop: &FocusRect, native: f64) -> f64 {
        let (width, height) = (f64::from(crop.width), f64::from(crop.height));
        let fit_edge = f64::from(self.max_edge) / width.max(height);
        let wanted = match self.target {
            Some((w, h)) => (f64::from(w) / width).max(f64::from(h) / height),
            None => fit_edge,
        };
        wanted.min(fit_edge).min(native.max(1.0))
    }
}

pub(super) struct GrimJpegSource {
    chunked: bool,
    limits: CaptureLimits,
    pace: tokio::time::Interval,
    in_flight: Option<tokio::task::JoinHandle<Result<ProducedFrame>>>,
}

impl GrimJpegSource {
    pub fn new(chunked: bool, initial_size: Option<(u16, u16)>) -> Self {
        let mut pace = tokio::time::interval(Duration::from_millis(500));
        pace.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        Self {
            chunked,
            limits: CaptureLimits::new(chunked, initial_size),
            pace,
            in_flight: None,
        }
    }
}

impl Drop for GrimJpegSource {
    fn drop(&mut self) {
        if let Some(handle) = self.in_flight.take() {
            handle.abort();
        }
    }
}

impl FrameSource for GrimJpegSource {
    fn is_video(&self) -> bool {
        false
    }

    fn max_in_flight(&self) -> usize {
        1
    }

    fn history_cap(&self) -> usize {
        4
    }

    fn next_frame(&mut self) -> BoxFuture<'_, Option<Result<ProducedFrame>>> {
        Box::pin(async move {
            if self.in_flight.is_none() {
                self.pace.tick().await;
                let limits = self.limits;
                self.in_flight = Some(tokio::spawn(async move {
                    let started = Instant::now();
                    capture(limits).await.map(|(window, crop, jpeg, width, height)| {
                        ProducedFrame {
                            window,
                            crop,
                            data: jpeg,
                            width,
                            height,
                            payload: FramePayload::Jpeg,
                            capture: started.elapsed(),
                            encode: Duration::ZERO,
                        }
                    })
                }));
            }
            let outcome = self
                .in_flight
                .as_mut()
                .expect("in_flight spawned above")
                .await;
            self.in_flight = None;
            match outcome {
                Ok(result) => Some(result),
                Err(error) => Some(Err(anyhow::anyhow!("JPEG capture task failed: {error}"))),
            }
        })
    }

    fn resize(&mut self, width: u16, height: u16) {
        self.limits = CaptureLimits::new(self.chunked, Some((width, height)));
    }
}

async fn capture(limits: CaptureLimits) -> Result<(FocusedWindow, FocusRect, Vec<u8>, u16, u16)> {
    let before = focused().await?;
    let crop = before
        .visible_bounds
        .clone()
        .context("Selected window is outside the visible monitor")?;
    let mut scale = limits.scale(&crop, f64::from(before.monitor.scale_milli) / 1000.0);
    for _ in 0..3 {
        let mut command = Command::new("grim");
        command
            .args([
                "-t",
                "jpeg",
                "-q",
                "50",
                "-s",
                &format!("{scale:.6}"),
                "-g",
                &format!("{},{} {}x{}", crop.x, crop.y, crop.width, crop.height),
                "-",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            let mut child = command
                .spawn()
                .context("Install grim on the computer to enable Remote View")?;
            let mut jpeg = Vec::new();
            child
                .stdout
                .take()
                .unwrap()
                .take(limits.max_jpeg as u64 + 1)
                .read_to_end(&mut jpeg)
                .await?;
            if jpeg.len() > limits.max_jpeg {
                child.kill().await?;
                return Ok(None);
            }
            ensure!(child.wait().await?.success(), "Screen capture unavailable");
            Ok::<_, anyhow::Error>(Some(jpeg))
        })
        .await
        .context("Screen capture timed out")??;
        let Some(jpeg) = result else {
            scale *= 0.7;
            continue;
        };
        let (width, height) = image::ImageReader::new(Cursor::new(&jpeg))
            .with_guessed_format()?
            .into_dimensions()?;
        ensure!(
            width > 0 && height > 0 && width.max(height) <= u32::from(limits.max_edge),
            "Invalid captured dimensions"
        );
        let after = focused().await?;
        ensure!(
            same_target(&before, &after),
            "Window moved; waiting for a stable image"
        );
        return Ok((after, crop, jpeg, width as u16, height as u16));
    }
    bail!("Captured image is too large; reduce the window size")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_scale_covers_the_phone_frame_without_upscaling_the_desktop() {
        let crop = |width, height| FocusRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let old = CaptureLimits::new(false, Some((1080, 1830)));
        assert_eq!(old.target, None);
        assert!((old.scale(&crop(1920, 1080), 1.0) - 0.5).abs() < 1e-9);
        assert_eq!(old.scale(&crop(400, 300), 1.0), 1.0);
        let phone = CaptureLimits::new(true, Some((1080, 1830)));
        assert_eq!(phone.scale(&crop(875, 1428), 1.0), 1.0);
        assert_eq!(phone.scale(&crop(875, 1428), 2.0), 1830.0 / 1428.0);
        assert!((phone.scale(&crop(3440, 4000), 1.0) - 1830.0 / 4000.0).abs() < 1e-9);
        let wide = CaptureLimits::new(true, Some((4000, 4000)));
        assert!(wide.scale(&crop(8000, 1000), 4.0) * 8000.0 <= 4096.0 + 1e-6);
    }

    #[tokio::test]
    #[ignore = "requires a running Hyprland session and grim"]
    async fn live_cropped_capture() {
        let (_, crop, jpeg, width, height) =
            capture(CaptureLimits::new(false, None)).await.unwrap();
        assert!(jpeg.len() <= REMOTE_VIEW_MAX_JPEG);
        assert!(width.max(height) <= REMOTE_VIEW_MAX_EDGE);
        println!(
            "Captured {}x{} JPEG ({} bytes), crop {}x{}",
            width,
            height,
            jpeg.len(),
            crop.width,
            crop.height
        );
    }
}
