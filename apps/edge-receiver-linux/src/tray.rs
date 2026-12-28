//! Optional D-Bus StatusNotifierItem tray adapter over [`ReceiverHub`].
//!
//! Holds no authoritative state: renders icons and menus from the latest
//! [`Snapshot`] pushed by the hub and forwards menu activations back into the
//! hub's command seam.

use std::time::Duration;

use edge_control::protocol::{AudioTarget, Controller, LinkState, PhoneState, Snapshot};
use ksni::TrayMethods;
use tokio::time;

use crate::{
    phone::PhoneRequest,
    receiver_hub::{ControllerChoice, ReceiverCommand, ReceiverHub, format_round_trip},
};

const TRAY_UPDATE_TIMEOUT: Duration = Duration::from_millis(500);

/// Where audio goes in the tray's radio group.
#[derive(Debug, Clone, PartialEq, Eq)]
enum MenuAudioTarget {
    ToPeer,
    FromPeer,
    ToPhone(String),
    FromPhone(String),
    Off,
}

/// Running optional tray adapter. Dropping or awaiting shutdown ends the D-Bus
/// service cleanly.
pub(crate) struct TrayAdapter {
    handle: ksni::Handle<ReceiverTray>,
}

impl TrayAdapter {
    pub async fn spawn(hub: ReceiverHub) -> Result<Self, ksni::Error> {
        let mut watch = hub.subscribe();
        let tray = ReceiverTray::new(hub);
        let handle = tray.assume_sni_available(true).spawn().await?;
        let sync_handle = handle.clone();
        tokio::spawn(async move {
            loop {
                if watch.changed().await.is_err() {
                    sync_handle.shutdown().await;
                    break;
                }
                let next = watch.borrow_and_update().clone();
                let updated = sync_handle.update(move |tray| {
                    tray.snapshot = next;
                });
                let _ = time::timeout(TRAY_UPDATE_TIMEOUT, updated).await;
            }
        });
        Ok(Self { handle })
    }

    pub async fn shutdown(&self) {
        self.handle.shutdown().await;
    }
}

pub(crate) struct ReceiverTray {
    hub: ReceiverHub,
    snapshot: Snapshot,
}

impl ReceiverTray {
    fn new(hub: ReceiverHub) -> Self {
        let snapshot = hub.snapshot();
        Self { hub, snapshot }
    }

    fn connected_phones(&self) -> impl Iterator<Item = &PhoneState> {
        self.snapshot.phones.iter().filter(|phone| phone.connected)
    }

    fn peer_name(&self) -> &str {
        self.snapshot
            .peer_name
            .as_deref()
            .unwrap_or("the other computer")
    }

    fn icon_color(&self) -> IconColor {
        match self.snapshot.state {
            LinkState::Connected => IconColor::Connected,
            LinkState::Starting | LinkState::Listening => IconColor::Connecting,
            LinkState::Paused | LinkState::Error => IconColor::Disconnected,
        }
    }

    fn description(&self) -> String {
        std::iter::once(self.snapshot.summary.clone())
            .chain(self.connected_phones().map(phone_line))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Hands control the other way. Hidden while it isn't possible.
    fn control_item(&self) -> ksni::MenuItem<Self> {
        let peer = self.peer_name();
        let (label, choice) = match self.snapshot.controller {
            Controller::Local => (
                format!("Let {peer} control this computer"),
                ControllerChoice::Peer,
            ),
            Controller::Peer => (format!("Control {peer} from here"), ControllerChoice::Local),
        };
        ksni::menu::StandardItem {
            icon_data: menu_icon_png(MenuIcon::Swap).to_vec(),
            label,
            visible: self.snapshot.can_switch_controller,
            enabled: !self.snapshot.switching_controller,
            activate: Box::new(move |tray: &mut Self| {
                tray.hub.command(ReceiverCommand::SetController(choice));
            }),
            ..Default::default()
        }
        .into()
    }

    /// Every place audio can go, in menu order.
    fn audio_targets(&self) -> Vec<MenuAudioTarget> {
        let mut targets = vec![MenuAudioTarget::ToPeer, MenuAudioTarget::FromPeer];
        for phone in self.connected_phones() {
            targets.push(MenuAudioTarget::ToPhone(phone.fingerprint.clone()));
            targets.push(MenuAudioTarget::FromPhone(phone.fingerprint.clone()));
        }
        targets.push(MenuAudioTarget::Off);
        targets
    }

    fn current_audio_target(&self) -> MenuAudioTarget {
        if let Some(fp) = &self.snapshot.audio.from_phone {
            return MenuAudioTarget::FromPhone(fp.clone());
        }
        match &self.snapshot.audio.target {
            AudioTarget::Off => MenuAudioTarget::Off,
            AudioTarget::ToPeer => MenuAudioTarget::ToPeer,
            AudioTarget::FromPeer => MenuAudioTarget::FromPeer,
            AudioTarget::ToPhone { fingerprint } => MenuAudioTarget::ToPhone(fingerprint.clone()),
        }
    }

    fn phone(&self, fingerprint: &str) -> &PhoneState {
        self.connected_phones()
            .find(|phone| phone.fingerprint == fingerprint)
            .expect("audio targets come from connected phones")
    }

    fn audio_items(&self) -> ksni::MenuItem<Self> {
        use ksni::menu::{RadioGroup, RadioItem};

        let peer = self.peer_name();
        let options = self
            .audio_targets()
            .into_iter()
            .map(|target| match &target {
                MenuAudioTarget::ToPeer => RadioItem {
                    label: format!("Send to {peer}"),
                    enabled: self.snapshot.audio.to_peer_available,
                    ..Default::default()
                },
                MenuAudioTarget::FromPeer => RadioItem {
                    label: format!("Play from {peer}"),
                    enabled: self.snapshot.audio.from_peer_available,
                    ..Default::default()
                },
                MenuAudioTarget::ToPhone(fingerprint) => {
                    let phone = self.phone(fingerprint);
                    RadioItem {
                        label: if phone.accepts_audio {
                            format!("Send to {}", phone.name)
                        } else {
                            format!("Send to {} (update HyprMobile)", phone.name)
                        },
                        enabled: phone.accepts_audio,
                        ..Default::default()
                    }
                }
                MenuAudioTarget::FromPhone(fingerprint) => {
                    let phone = self.phone(fingerprint);
                    RadioItem {
                        label: format!("Play from {}", phone.name),
                        visible: self.snapshot.audio.from_phone.as_deref()
                            == Some(fingerprint.as_str()),
                        ..Default::default()
                    }
                }
                MenuAudioTarget::Off => RadioItem {
                    label: "Off".to_string(),
                    ..Default::default()
                },
            })
            .collect();
        let current = self.current_audio_target();
        RadioGroup {
            selected: self
                .audio_targets()
                .iter()
                .position(|target| *target == current)
                .unwrap_or_default(),
            select: Box::new(|tray: &mut Self, selected| {
                let Some(target) = tray.audio_targets().into_iter().nth(selected) else {
                    return;
                };
                match target {
                    MenuAudioTarget::ToPeer => tray.hub.choose_audio(AudioTarget::ToPeer),
                    MenuAudioTarget::FromPeer => tray.hub.choose_audio(AudioTarget::FromPeer),
                    MenuAudioTarget::ToPhone(fingerprint) => {
                        tray.hub.choose_audio(AudioTarget::ToPhone { fingerprint });
                    }
                    // Already playing; only the phone can start it.
                    MenuAudioTarget::FromPhone(_) => {}
                    MenuAudioTarget::Off => tray.hub.choose_audio(AudioTarget::Off),
                }
            }),
            options,
        }
        .into()
    }

    fn connection_item(&self) -> ksni::MenuItem<Self> {
        use ksni::menu::StandardItem;

        let (label, icon, command): (&str, MenuIcon, fn() -> ReceiverCommand) =
            match self.snapshot.state {
                LinkState::Paused => ("Reconnect", MenuIcon::Pair, || ReceiverCommand::Reconnect),
                LinkState::Starting
                | LinkState::Listening
                | LinkState::Connected
                | LinkState::Error => ("Disconnect", MenuIcon::Disconnect, || {
                    ReceiverCommand::Disconnect
                }),
            };
        StandardItem {
            label: label.to_string(),
            icon_data: menu_icon_png(icon).to_vec(),
            activate: Box::new(move |tray: &mut Self| {
                tray.hub.command(command());
            }),
            ..Default::default()
        }
        .into()
    }

    /// Lets the user pick files, then queues them for the phone.
    fn send_files(&self, fingerprint: &str) {
        let Some(requests) = self.hub.phone_requests() else {
            return;
        };
        let device = fingerprint.to_string();
        tokio::spawn(async move {
            let paths = match crate::portal::pick_files("Send files to phone").await {
                Ok(paths) if paths.is_empty() => return,
                Ok(paths) => paths,
                Err(error) => {
                    tracing::warn!(%error, "file chooser unavailable");
                    return;
                }
            };
            let (reply, queued) = tokio::sync::oneshot::channel();
            let _ = requests.send(PhoneRequest::SendFiles {
                device,
                paths,
                reply,
            });
            match queued.await {
                Ok(Ok(id)) => tracing::info!(%id, "files queued for the phone"),
                Ok(Err(error)) => tracing::warn!(%error, "couldn't queue files"),
                Err(_) => {}
            }
        });
    }

    fn open_received(&self) {
        if let Some(dir) = self.hub.received_dir() {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::process::Command::new("xdg-open").arg(&dir).spawn();
        }
    }

    /// Asks the receiver loop to change a grant. The menu updates when the
    /// session reports the result.
    fn set_phone_grant(&self, fingerprint: &str, grant: &'static str, enabled: bool) {
        let Some(requests) = self.hub.phone_requests() else {
            return;
        };
        let (reply, outcome) = tokio::sync::oneshot::channel();
        let _ = requests.send(PhoneRequest::SetGrant {
            target: fingerprint.to_string(),
            expected: Some(fingerprint.to_string()),
            grant: grant.to_string(),
            enabled,
            reply,
        });
        tokio::spawn(async move {
            match outcome.await {
                Ok(crate::phone::GrantOutcome::Ok { warning: None }) => {}
                Ok(outcome) => tracing::warn!(grant, ?outcome, "grant change from the tray"),
                Err(_) => tracing::warn!(grant, "grant change from the tray got no answer"),
            }
        });
    }
}

impl ksni::Tray for ReceiverTray {
    fn id(&self) -> String {
        "edge-kvm-node".to_string()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::SystemServices
    }

    fn title(&self) -> String {
        format!("edge-kvm: {}", self.snapshot.summary)
    }

    fn status(&self) -> ksni::Status {
        match self.snapshot.state {
            LinkState::Error => ksni::Status::NeedsAttention,
            LinkState::Paused => ksni::Status::Passive,
            LinkState::Starting | LinkState::Listening | LinkState::Connected => {
                ksni::Status::Active
            }
        }
    }

    fn icon_name(&self) -> String {
        String::new()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        mouse_icons(self.icon_color())
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            icon_name: self.icon_name(),
            icon_pixmap: self.icon_pixmap(),
            title: "edge-kvm".to_string(),
            description: self.description(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.hub.command(ReceiverCommand::OpenSettings);
    }

    /// Status first, then everyday actions. Rows that only apply sometimes
    /// are hidden rather than removed, so the layout only changes when a
    /// phone connects or leaves.
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;

        let connected = self.snapshot.state == LinkState::Connected;
        let has_received_dir = self.hub.received_dir().is_some();
        let summary = self.snapshot.summary.clone();
        let mut items: Vec<ksni::MenuItem<Self>> = vec![
            StandardItem {
                icon_data: tagged_png(status_dot_png(self.icon_color()), &summary),
                label: summary,
                activate: Box::new(|tray: &mut Self| {
                    tray.hub.command(ReceiverCommand::OpenSettings);
                }),
                ..Default::default()
            }
            .into(),
        ];
        items.extend(self.connected_phones().map(|phone| {
            let line = phone_line(phone);
            let mut submenu: Vec<ksni::MenuItem<Self>> = vec![
                StandardItem {
                    label: "Settings…".to_string(),
                    activate: Box::new(|tray: &mut Self| {
                        tray.hub.command(ReceiverCommand::OpenSettings);
                    }),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
            ];
            for &(grant, label) in &GRANT_CHECKBOXES {
                let checked = match grant {
                    edge_crypto::GRANT_MEDIA => phone.media,
                    edge_crypto::GRANT_FILES => phone.files,
                    _ => false,
                };
                let fingerprint = phone.fingerprint.clone();
                submenu.push(
                    CheckmarkItem {
                        label: label.to_string(),
                        checked,
                        activate: Box::new(move |tray: &mut Self| {
                            tray.set_phone_grant(&fingerprint, grant, !checked);
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
            }
            if has_received_dir {
                let fingerprint = phone.fingerprint.clone();
                let name = phone.name.clone();
                let allowed = phone.files;
                submenu.push(MenuItem::Separator);
                submenu.push(
                    StandardItem {
                        label: if allowed {
                            format!("Send files to {name}…")
                        } else {
                            "Send files… (allow file transfer first)".to_string()
                        },
                        enabled: allowed,
                        activate: Box::new(move |tray: &mut Self| tray.send_files(&fingerprint)),
                        ..Default::default()
                    }
                    .into(),
                );
                submenu.push(
                    StandardItem {
                        label: "Open received files".to_string(),
                        activate: Box::new(|tray: &mut Self| tray.open_received()),
                        ..Default::default()
                    }
                    .into(),
                );
            }
            SubMenu {
                icon_data: tagged_png(menu_icon_png(MenuIcon::Phone), &line),
                label: line,
                submenu,
                ..Default::default()
            }
            .into()
        }));
        items.push(MenuItem::Separator);
        items.push(
            CheckmarkItem {
                label: "Share mouse and keyboard".to_string(),
                enabled: connected,
                checked: self.snapshot.input_forwarding,
                activate: Box::new(|tray: &mut Self| {
                    let next = !tray.snapshot.input_forwarding;
                    tray.hub.command(ReceiverCommand::SetInputForwarding(next));
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(self.control_item());
        items.push(MenuItem::Separator);
        items.push(disabled_item("Audio".to_string()));
        items.push(self.audio_items());
        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: "Add phone…".to_string(),
                icon_data: menu_icon_png(MenuIcon::Add).to_vec(),
                visible: self.snapshot.phones_supported,
                activate: Box::new(|tray: &mut Self| {
                    tray.hub.command(ReceiverCommand::AddPhone);
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            StandardItem {
                label: "Pair a computer…".to_string(),
                icon_data: menu_icon_png(MenuIcon::Pair).to_vec(),
                visible: !connected,
                enabled: !self.snapshot.pairing_armed,
                activate: Box::new(|tray: &mut Self| {
                    tray.hub.command(ReceiverCommand::ArmPairing);
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(self.connection_item());
        items.push(
            StandardItem {
                label: "Settings…".to_string(),
                icon_data: menu_icon_png(MenuIcon::Settings).to_vec(),
                activate: Box::new(|tray: &mut Self| {
                    tray.hub.command(ReceiverCommand::OpenSettings);
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            StandardItem {
                label: "Quit".to_string(),
                icon_data: menu_icon_png(MenuIcon::Quit).to_vec(),
                activate: Box::new(|tray: &mut Self| {
                    tray.hub.command(ReceiverCommand::Quit);
                }),
                ..Default::default()
            }
            .into(),
        );

        items
    }
}

/// A coloured dot for the status row, as PNG, drawn once per colour.
fn status_dot_png(color: IconColor) -> &'static [u8] {
    static DOTS: [std::sync::OnceLock<Vec<u8>>; 3] = [const { std::sync::OnceLock::new() }; 3];
    let (index, rgb) = match color {
        IconColor::Connected => (0, [0x3e, 0xcf, 0x8e]),
        IconColor::Connecting => (1, [0x9a, 0xa1, 0xad]),
        IconColor::Disconnected => (2, [0xf0, 0x71, 0x78]),
    };
    DOTS[index].get_or_init(|| {
        const SIZE: u32 = 16;
        const RADIUS: f32 = 4.5;
        let dot = image::RgbaImage::from_fn(SIZE, SIZE, |x, y| {
            let center = SIZE as f32 / 2.0;
            let distance =
                ((x as f32 + 0.5 - center).powi(2) + (y as f32 + 0.5 - center).powi(2)).sqrt();
            let alpha = (RADIUS + 0.5 - distance).clamp(0.0, 1.0);
            image::Rgba([rgb[0], rgb[1], rgb[2], (alpha * 255.0) as u8])
        });
        let mut png = std::io::Cursor::new(Vec::new());
        dot.write_to(&mut png, image::ImageFormat::Png)
            .expect("a 16×16 PNG always encodes");
        png.into_inner()
    })
}

/// Menu icons are drawn here rather than named from the icon theme, so they
/// look the same everywhere instead of falling back to the theme's
/// missing-icon square.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuIcon {
    Phone,
    Add,
    Swap,
    Pair,
    Disconnect,
    Settings,
    Quit,
}

const MENU_ICON_COUNT: usize = 7;

#[derive(Clone, Copy)]
enum Stroke {
    Line([f32; 2], [f32; 2]),
    /// A circle, open by `gap` radians either side of twelve o'clock.
    Ring {
        center: [f32; 2],
        radius: f32,
        gap: f32,
    },
}

impl Stroke {
    fn distance(&self, p: [f32; 2]) -> f32 {
        match *self {
            Stroke::Line(a, b) => {
                let ab = [b[0] - a[0], b[1] - a[1]];
                let ap = [p[0] - a[0], p[1] - a[1]];
                let length = ab[0] * ab[0] + ab[1] * ab[1];
                let t = ((ap[0] * ab[0] + ap[1] * ab[1]) / length).clamp(0.0, 1.0);
                (ap[0] - t * ab[0]).hypot(ap[1] - t * ab[1])
            }
            Stroke::Ring {
                center,
                radius,
                gap,
            } => {
                let (dx, dy) = (p[0] - center[0], p[1] - center[1]);
                let angle = dx.atan2(-dy);
                if angle.abs() >= gap {
                    return (dx.hypot(dy) - radius).abs();
                }
                let end = |angle: f32| {
                    let (x, y) = (radius * angle.sin(), -radius * angle.cos());
                    (dx - x).hypot(dy - y)
                };
                end(gap).min(end(-gap))
            }
        }
    }
}

impl MenuIcon {
    /// Strokes on a 16×16 grid.
    fn strokes(self) -> Vec<Stroke> {
        use Stroke::Line;
        let rect = |x0: f32, y0: f32, x1: f32, y1: f32| {
            [
                Line([x0, y0], [x1, y0]),
                Line([x1, y0], [x1, y1]),
                Line([x1, y1], [x0, y1]),
                Line([x0, y1], [x0, y0]),
            ]
        };
        match self {
            MenuIcon::Phone => {
                let mut strokes = rect(5.0, 1.0, 11.0, 14.0).to_vec();
                strokes.push(Line([7.0, 12.0], [9.0, 12.0]));
                strokes
            }
            MenuIcon::Add => vec![Line([8.0, 3.0], [8.0, 13.0]), Line([3.0, 8.0], [13.0, 8.0])],
            MenuIcon::Swap => vec![
                Line([2.0, 5.0], [13.0, 5.0]),
                Line([10.0, 2.0], [13.0, 5.0]),
                Line([10.0, 8.0], [13.0, 5.0]),
                Line([14.0, 11.0], [3.0, 11.0]),
                Line([6.0, 8.0], [3.0, 11.0]),
                Line([6.0, 14.0], [3.0, 11.0]),
            ],
            MenuIcon::Pair => {
                let mut strokes = rect(1.0, 2.0, 14.0, 10.0).to_vec();
                strokes.push(Line([8.0, 10.0], [8.0, 13.0]));
                strokes.push(Line([5.0, 13.0], [11.0, 13.0]));
                strokes
            }
            MenuIcon::Disconnect => {
                vec![
                    Line([4.0, 4.0], [12.0, 12.0]),
                    Line([12.0, 4.0], [4.0, 12.0]),
                ]
            }
            MenuIcon::Settings => {
                let mut strokes = vec![Stroke::Ring {
                    center: [8.0, 8.0],
                    radius: 3.8,
                    gap: 0.0,
                }];
                strokes.extend((0..8).map(|tooth| {
                    let angle = tooth as f32 * std::f32::consts::FRAC_PI_4;
                    let (sin, cos) = angle.sin_cos();
                    Line(
                        [8.0 + 4.5 * cos, 8.0 + 4.5 * sin],
                        [8.0 + 6.3 * cos, 8.0 + 6.3 * sin],
                    )
                }));
                strokes
            }
            MenuIcon::Quit => vec![
                Stroke::Ring {
                    center: [8.0, 8.0],
                    radius: 5.5,
                    gap: 0.6,
                },
                Line([8.0, 1.0], [8.0, 7.0]),
            ],
        }
    }
}

/// A light-grey line icon, as PNG, drawn once per icon.
fn menu_icon_png(icon: MenuIcon) -> &'static [u8] {
    static ICONS: [std::sync::OnceLock<Vec<u8>>; MENU_ICON_COUNT] =
        [const { std::sync::OnceLock::new() }; MENU_ICON_COUNT];
    ICONS[icon as usize].get_or_init(|| {
        const SIZE: u32 = 16;
        const HALF_WIDTH: f32 = 0.75;
        let strokes = icon.strokes();
        let image = image::RgbaImage::from_fn(SIZE, SIZE, |x, y| {
            let p = [x as f32, y as f32];
            let distance = strokes
                .iter()
                .map(|stroke| stroke.distance(p))
                .fold(f32::INFINITY, f32::min);
            let alpha = (HALF_WIDTH + 0.5 - distance).clamp(0.0, 1.0);
            image::Rgba([0xc8, 0xcc, 0xd4, (alpha * 255.0) as u8])
        });
        let mut png = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("a 16×16 PNG always encodes");
        png.into_inner()
    })
}

/// The icon with the row's label written into it as a PNG text chunk.
///
/// Quickshell (0.3.2) applies a property update as if it listed every
/// property, so changing just a row's label clears its icon. With the label
/// inside the icon, a new label always arrives with the icon alongside it.
fn tagged_png(png: &[u8], label: &str) -> Vec<u8> {
    const IEND_LEN: usize = 12;
    let (body, end) = png.split_at(png.len() - IEND_LEN);
    let mut chunk = b"tEXt".to_vec();
    chunk.extend_from_slice(b"Comment\0");
    chunk.extend_from_slice(label.as_bytes());
    let mut tagged = body.to_vec();
    tagged.extend_from_slice(&((chunk.len() - 4) as u32).to_be_bytes());
    tagged.extend_from_slice(&chunk);
    tagged.extend_from_slice(&crc32fast::hash(&chunk).to_be_bytes());
    tagged.extend_from_slice(end);
    tagged
}

/// The grants a phone's tray submenu can switch (hyprKvm's Settings has
/// them too).
const GRANT_CHECKBOXES: [(&str, &str); 2] = [
    (edge_crypto::GRANT_MEDIA, "Media controls"),
    (edge_crypto::GRANT_FILES, "File transfer"),
];

fn phone_line(phone: &PhoneState) -> String {
    match phone.round_trip_ms {
        Some(ms) => format!("{} · {}", phone.name, format_round_trip(Duration::from_millis(u64::from(ms)))),
        None => format!("{} · connected", phone.name),
    }
}

#[derive(Clone, Copy)]
enum IconColor {
    Connecting,
    Connected,
    Disconnected,
}

fn mouse_icons(color: IconColor) -> Vec<ksni::Icon> {
    [22, 32]
        .into_iter()
        .map(|size| mouse_icon(size, color))
        .collect()
}

fn mouse_icon(size: i32, color: IconColor) -> ksni::Icon {
    let fill = match color {
        IconColor::Connecting => [0x9c, 0xa3, 0xaf],
        IconColor::Connected => [0x22, 0xc5, 0x5e],
        IconColor::Disconnected => [0xef, 0x44, 0x44],
    };
    let outline = [0x11, 0x18, 0x27];
    let highlight = [0xff, 0xff, 0xff];
    let mut data = vec![0; (size * size * 4) as usize];

    for y in 0..size {
        for x in 0..size {
            let nx = (f64::from(x) + 0.5) / f64::from(size);
            let ny = (f64::from(y) + 0.5) / f64::from(size);
            let idx = ((y * size + x) * 4) as usize;

            let body = ellipse(nx, ny, 0.5, 0.56, 0.30, 0.39);
            let top = ellipse(nx, ny, 0.5, 0.30, 0.24, 0.20);
            let silhouette = body || top;
            if !silhouette {
                continue;
            }

            let border = !ellipse(nx, ny, 0.5, 0.56, 0.25, 0.34)
                || (top && !ellipse(nx, ny, 0.5, 0.30, 0.19, 0.15));
            let split = ny < 0.43 && (nx - 0.5).abs() < 0.018;
            let wheel = ellipse(nx, ny, 0.5, 0.34, 0.035, 0.075);
            let upper_highlight = ellipse(nx, ny, 0.41, 0.28, 0.055, 0.035);

            let (alpha, rgb) = if border || split {
                (0xee, outline)
            } else if wheel || upper_highlight {
                (0xd8, highlight)
            } else {
                (0xff, fill)
            };

            data[idx] = alpha;
            data[idx + 1] = rgb[0];
            data[idx + 2] = rgb[1];
            data[idx + 3] = rgb[2];
        }
    }

    ksni::Icon {
        width: size,
        height: size,
        data,
    }
}

fn ellipse(x: f64, y: f64, cx: f64, cy: f64, rx: f64, ry: f64) -> bool {
    let dx = (x - cx) / rx;
    let dy = (y - cy) / ry;
    dx * dx + dy * dy <= 1.0
}

fn disabled_item(label: String) -> ksni::MenuItem<ReceiverTray> {
    ksni::menu::StandardItem {
        label,
        enabled: false,
        ..Default::default()
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receiver_hub::{AudioChoice, HubConfig};
    use edge_protocol::AudioDirection;
    use ksni::Tray as _;
    use tokio::sync::mpsc;

    fn test_tray(state: LinkState) -> (ReceiverTray, ReceiverHub, mpsc::UnboundedReceiver<ReceiverCommand>) {
        let (hub, commands) = ReceiverHub::new(HubConfig {
            transport: "Listen: 0.0.0.0:42420".to_string(),
            backend: "hyprland".to_string(),
            pairing_armed: false,
            notifications_enabled: true,
        });
        match state {
            LinkState::Starting => {}
            LinkState::Listening => hub.listening(),
            LinkState::Connected => hub.connected("Main PC".to_string()),
            LinkState::Paused => hub.disconnected_by_user(),
            LinkState::Error => hub.error("connection lost".to_string()),
        }
        hub.role_assignment("Lua".to_string(), "Main PC".to_string(), false, true);
        hub.audio_route(AudioChoice::Off, true, true);
        let tray = ReceiverTray::new(hub.clone());
        (tray, hub, commands)
    }

    fn with_phone(
        tray: &mut ReceiverTray,
        hub: &ReceiverHub,
        accepts_audio_invite: bool,
    ) -> mpsc::UnboundedReceiver<PhoneRequest> {
        let (requests, received) = mpsc::unbounded_channel();
        hub.set_phone_requests(requests);
        hub.phone_connected(
            "phone-key".to_string(),
            "CMF Phone 2 Pro".to_string(),
            accepts_audio_invite,
            Vec::new(),
        );
        hub.phone_round_trip("phone-key", Duration::from_millis(38));
        tray.snapshot = hub.snapshot();
        received
    }

    fn labels(tray: &ReceiverTray) -> Vec<String> {
        tray.menu()
            .iter()
            .map(|item| match item {
                ksni::MenuItem::Standard(item) if item.visible => item.label.clone(),
                ksni::MenuItem::Standard(item) => format!("({})", item.label),
                ksni::MenuItem::Checkmark(item) => {
                    format!("[{}] {}", if item.checked { "x" } else { " " }, item.label)
                }
                ksni::MenuItem::RadioGroup(group) => group
                    .options
                    .iter()
                    .enumerate()
                    .filter(|(_, option)| option.visible)
                    .map(|(index, option)| {
                        format!(
                            "{} {}",
                            if index == group.selected {
                                "(o)"
                            } else {
                                "( )"
                            },
                            option.label
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" | "),
                ksni::MenuItem::Separator => "---".to_string(),
                ksni::MenuItem::SubMenu(item) => item.label.clone(),
            })
            .collect()
    }

    fn audio_group(tray: &ReceiverTray) -> ksni::menu::RadioGroup<ReceiverTray> {
        tray.menu()
            .into_iter()
            .find_map(|item| match item {
                ksni::MenuItem::RadioGroup(group) => Some(group),
                _ => None,
            })
            .expect("menu has an audio group")
    }

    #[test]
    fn connected_menu_leads_with_status_and_ping() {
        let (mut tray, hub, _) = test_tray(LinkState::Connected);
        let _requests = with_phone(&mut tray, &hub, true);
        tray.snapshot.summary = "Main PC is controlling this computer · 4 ms".to_string();
        assert_eq!(
            labels(&tray),
            [
                "Main PC is controlling this computer · 4 ms",
                "CMF Phone 2 Pro · 38 ms",
                "---",
                "[x] Share mouse and keyboard",
                "Control Main PC from here",
                "---",
                "Audio",
                "( ) Send to Main PC | ( ) Play from Main PC | ( ) Send to CMF Phone 2 Pro | (o) Off",
                "---",
                "Add phone…",
                "(Pair a computer…)",
                "Disconnect",
                "Settings…",
                "Quit",
            ]
        );
    }

    #[test]
    fn status_row_shows_a_coloured_dot_and_opens_settings() {
        let (mut tray, _, mut commands) = test_tray(LinkState::Connected);
        let menu = tray.menu();
        let ksni::MenuItem::Standard(status) = &menu[0] else {
            panic!("status row is not a standard item");
        };
        assert!(status.enabled);
        let mut slower = test_tray(LinkState::Connected).0;
        slower.snapshot.summary = "Main PC is controlling this computer · 40 ms".to_string();
        let ksni::MenuItem::Standard(slower) = &slower.menu()[0] else {
            panic!("status row is not a standard item");
        };
        assert_ne!(
            status.icon_data, slower.icon_data,
            "a new label must bring the icon with it"
        );
        let dot = image::load_from_memory(&status.icon_data)
            .unwrap()
            .to_rgba8();
        assert_eq!(dot.get_pixel(8, 8).0, [0x3e, 0xcf, 0x8e, 0xff]);
        assert_eq!(dot.get_pixel(0, 0).0[3], 0);
        (status.activate)(&mut tray);
        assert!(matches!(
            commands.try_recv(),
            Ok(ReceiverCommand::OpenSettings)
        ));
    }

    #[test]
    fn menu_icons_are_drawn_not_named_from_the_theme() {
        let (tray, _, _) = test_tray(LinkState::Connected);
        for item in tray.menu() {
            if let ksni::MenuItem::Standard(item) = item {
                assert!(
                    item.icon_name.is_empty(),
                    "{} names a theme icon",
                    item.label
                );
            }
        }
        for icon in [
            MenuIcon::Phone,
            MenuIcon::Add,
            MenuIcon::Swap,
            MenuIcon::Pair,
            MenuIcon::Disconnect,
            MenuIcon::Settings,
            MenuIcon::Quit,
        ] {
            let image = image::load_from_memory(menu_icon_png(icon))
                .unwrap()
                .to_rgba8();
            assert!(
                image.pixels().any(|pixel| pixel.0[3] == 0xff),
                "{icon:?} draws nothing"
            );
        }
    }

    #[test]
    fn layout_only_changes_with_phones() {
        let shape = |tray: &ReceiverTray| {
            tray.menu()
                .iter()
                .map(std::mem::discriminant)
                .collect::<Vec<_>>()
        };
        let (connected, _, _) = test_tray(LinkState::Connected);
        let expected = shape(&connected);
        for state in [
            LinkState::Starting,
            LinkState::Listening,
            LinkState::Paused,
            LinkState::Error,
        ] {
            assert_eq!(shape(&test_tray(state).0), expected, "{state:?}");
        }
    }

    #[test]
    fn choosing_audio_delegates_through_hub() {
        let (mut tray, hub, mut commands) = test_tray(LinkState::Connected);
        let mut requests = with_phone(&mut tray, &hub, true);
        hub.phone_audio("phone-key", Some(AudioDirection::FromPhone));
        tray.snapshot = hub.snapshot();
        let group = audio_group(&tray);
        assert!(group.options[3].visible);
        assert_eq!(group.selected, 3);

        (group.select)(&mut tray, 1);
        assert!(matches!(
            requests.try_recv(),
            Ok(PhoneRequest::Audio {
                direction: None,
                ..
            })
        ));
        assert!(matches!(
            commands.try_recv(),
            Ok(ReceiverCommand::SetAudio(AudioChoice::Peer))
        ));
    }

    #[test]
    fn phones_without_audio_invites_cannot_be_sent_audio() {
        let (mut tray, hub, _) = test_tray(LinkState::Connected);
        let _requests = with_phone(&mut tray, &hub, false);
        let group = audio_group(&tray);
        assert_eq!(
            group.options[2].label,
            "Send to CMF Phone 2 Pro (update HyprMobile)"
        );
        assert!(!group.options[2].enabled);
    }

    #[test]
    fn control_item_hands_control_the_other_way() {
        let (mut tray, hub, mut commands) = test_tray(LinkState::Connected);
        let menu = tray.menu();
        let ksni::MenuItem::Standard(control) = &menu[3] else {
            panic!("control item is not a standard item");
        };
        assert_eq!(control.label, "Control Main PC from here");
        (control.activate)(&mut tray);
        assert!(matches!(
            commands.try_recv(),
            Ok(ReceiverCommand::SetController(ControllerChoice::Local))
        ));

        hub.role_assignment("Lua".into(), "Main PC".into(), false, false);
        tray.snapshot = hub.snapshot();
        let menu = tray.menu();
        let ksni::MenuItem::Standard(control) = &menu[3] else {
            panic!("control item is not a standard item");
        };
        assert!(!control.visible);
    }

    #[test]
    fn connection_action_matches_state() {
        let label = |state| {
            let (tray, _, _) = test_tray(state);
            labels(&tray)[10].clone()
        };
        assert_eq!(label(LinkState::Connected), "Disconnect");
        assert_eq!(label(LinkState::Paused), "Reconnect");
        assert_eq!(label(LinkState::Listening), "Disconnect");
    }

    #[test]
    fn phone_submenu_offers_grant_checkboxes_that_request_changes() {
        let (mut tray, hub, _commands) = test_tray(LinkState::Connected);
        let mut requests = with_phone(&mut tray, &hub, true);
        hub.phone_grants("phone-key", vec!["media".to_string()]);
        tray.snapshot = hub.snapshot();
        let menu = tray.menu();
        let Some(ksni::MenuItem::SubMenu(phone)) = menu.get(1) else {
            panic!("the phone row is a submenu");
        };
        let checks: Vec<(String, bool)> = phone
            .submenu
            .iter()
            .filter_map(|item| match item {
                ksni::MenuItem::Checkmark(item) => Some((item.label.clone(), item.checked)),
                _ => None,
            })
            .collect();
        assert_eq!(
            checks,
            [
                ("Media controls".to_string(), true),
                ("File transfer".to_string(), false)
            ]
        );
        let Some(ksni::MenuItem::Checkmark(files)) = phone.submenu.last() else {
            panic!("file transfer is last");
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            (files.activate)(&mut tray);
            let Some(PhoneRequest::SetGrant {
                target,
                expected,
                grant,
                enabled,
                ..
            }) = requests.recv().await
            else {
                panic!("expected a SetGrant request");
            };
            assert_eq!(target, "phone-key");
            assert_eq!(expected.as_deref(), Some("phone-key"));
            assert_eq!((grant.as_str(), enabled), ("files", true));
        });
    }
}
