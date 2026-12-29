use std::{process::Stdio, sync::Arc, time::Duration};

#[cfg(all(target_os = "linux", feature = "libei"))]
use std::collections::BTreeSet;

use edge_clipboard::{CanonicalImage, ClipboardItem};
use edge_common::ClipboardConfig;
#[cfg(all(target_os = "linux", feature = "libei"))]
use edge_protocol::MouseButton;
use edge_protocol::{InputEvent, OutputInfo, ScreenInfo};
use serde::Deserialize;
use std::sync::Mutex;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::mpsc,
    task::JoinHandle,
    time,
};

#[cfg(target_os = "linux")]
mod portal_capture;
#[cfg(target_os = "linux")]
mod uinput;
#[cfg(target_os = "linux")]
mod wayland_screencopy;
#[cfg(target_os = "linux")]
mod wayland_virtual_input;

pub const LIBEI_PKG_CONFIG: &str = "libei-1.0";
pub const LIBOEFFIS_PKG_CONFIG: &str = "liboeffis-1.0";

#[derive(Debug, thiserror::Error)]
pub enum LinuxInputError {
    #[error("{pkg_config} is not available through pkg-config")]
    LibeiUnavailable { pkg_config: &'static str },
    #[error("failed to initialize libei backend: {0}")]
    LibeiInit(String),
    #[error("libei backend is not connected")]
    LibeiNotConnected,
    #[error("libei backend is unavailable on this platform")]
    LibeiUnsupportedPlatform,
    #[error("libei backend lock was poisoned")]
    LibeiLockPoisoned,
    #[error("libei backend has no device for {0}")]
    LibeiMissingDevice(&'static str),
    #[error("failed to initialize Hyprland virtual input backend: {0}")]
    HyprlandVirtualInputInit(String),
    #[error("Hyprland virtual input connection failed: {0}")]
    HyprlandVirtualInputConnection(String),
    #[error("Hyprland stopped reading virtual input ({0} events waiting)")]
    HyprlandVirtualInputStalled(usize),
    #[error("Hyprland virtual input backend is unavailable on this platform")]
    HyprlandVirtualInputUnsupportedPlatform,
    #[error("Hyprland virtual input backend lock was poisoned")]
    HyprlandVirtualInputLockPoisoned,
    #[error("failed to initialize uinput backend: {0}")]
    UinputInit(String),
    #[error("uinput backend lock was poisoned")]
    UinputLockPoisoned,
    #[error("evdev key code {0} is outside the uinput device's supported range")]
    UinputUnsupportedKey(u16),
    #[error("command `{program}` failed: {message}")]
    CommandFailed { program: String, message: String },
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("clipboard text exceeds configured max_bytes ({max_bytes})")]
    ClipboardTooLarge { max_bytes: usize },
}

pub type Result<T> = std::result::Result<T, LinuxInputError>;

#[cfg(target_os = "linux")]
pub use portal_capture::{CaptureEvent, PortalCaptureBackend};
#[cfg(target_os = "linux")]
pub use uinput::UinputBackend;
#[cfg(target_os = "linux")]
pub use wayland_screencopy::{CapturedRegion, ScreenCopy};
#[cfg(target_os = "linux")]
pub use wayland_virtual_input::HyprlandVirtualInputBackend;

#[cfg(not(target_os = "linux"))]
#[derive(Debug, Clone)]
pub struct HyprlandVirtualInputBackend;

#[cfg(not(target_os = "linux"))]
impl HyprlandVirtualInputBackend {
    pub fn connect() -> Result<Self> {
        Err(LinuxInputError::HyprlandVirtualInputUnsupportedPlatform)
    }

    pub async fn inject(&self, _event: InputEvent) -> Result<()> {
        Err(LinuxInputError::HyprlandVirtualInputUnsupportedPlatform)
    }

    pub async fn move_absolute(&self, _x: u32, _y: u32, _width: u32, _height: u32) -> Result<()> {
        Err(LinuxInputError::HyprlandVirtualInputUnsupportedPlatform)
    }

    pub async fn all_keys_up(&self) -> Result<()> {
        Err(LinuxInputError::HyprlandVirtualInputUnsupportedPlatform)
    }
}

#[cfg(not(target_os = "linux"))]
#[derive(Debug, Clone)]
pub struct UinputBackend;

#[cfg(not(target_os = "linux"))]
#[derive(Debug, Clone, PartialEq)]
pub enum CaptureEvent {
    Activated {
        activation_id: u32,
        edge: edge_protocol::Edge,
        normalized_position: f32,
    },
    Input(InputEvent),
    Deactivated,
    EmergencyReleased,
    LayoutChanged {
        previous_zone_set: u32,
        current_zone_set: u32,
    },
    BackendFailed(String),
}

#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub struct PortalCaptureBackend;

#[cfg(not(target_os = "linux"))]
impl PortalCaptureBackend {
    pub async fn preflight(_edge: edge_protocol::Edge) -> Result<Self> {
        Err(LinuxInputError::LibeiUnsupportedPlatform)
    }
}

#[cfg(not(target_os = "linux"))]
impl UinputBackend {
    pub fn connect() -> Result<Self> {
        Err(LinuxInputError::UinputInit(
            "uinput is unavailable on this platform".to_string(),
        ))
    }

    pub async fn inject(&self, _event: InputEvent) -> Result<()> {
        Err(LinuxInputError::UinputInit(
            "uinput is unavailable on this platform".to_string(),
        ))
    }

    pub async fn all_keys_up(&self) -> Result<()> {
        self.inject(InputEvent::AllKeysUp).await
    }
}

#[derive(Debug, Clone)]
pub struct LibeiBackend {
    available: bool,
    version: Option<String>,
    sender: Option<Arc<Mutex<LibeiSender>>>,
}

impl LibeiBackend {
    pub fn probe() -> Self {
        let version = std::process::Command::new("pkg-config")
            .arg("--modversion")
            .arg(LIBEI_PKG_CONFIG)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .filter(|version| !version.is_empty());

        Self {
            available: version.is_some(),
            version,
            sender: None,
        }
    }

    pub fn connect() -> Result<Self> {
        let probe = Self::probe();
        if !probe.available {
            return Err(LinuxInputError::LibeiUnavailable {
                pkg_config: LIBEI_PKG_CONFIG,
            });
        }

        Ok(Self {
            available: true,
            version: probe.version,
            sender: Some(Arc::new(Mutex::new(LibeiSender::connect()?))),
        })
    }

    pub fn is_available(&self) -> bool {
        self.available
    }

    pub fn pkg_config_name(&self) -> &'static str {
        LIBEI_PKG_CONFIG
    }

    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    pub async fn inject(&self, event: InputEvent) -> Result<()> {
        if !self.available {
            return Err(LinuxInputError::LibeiUnavailable {
                pkg_config: LIBEI_PKG_CONFIG,
            });
        }

        let sender = self
            .sender
            .as_ref()
            .ok_or(LinuxInputError::LibeiNotConnected)?;
        let mut sender = sender
            .lock()
            .map_err(|_| LinuxInputError::LibeiLockPoisoned)?;
        sender.inject(event)
    }

    pub async fn all_keys_up(&self) -> Result<()> {
        self.inject(InputEvent::AllKeysUp).await
    }
}

#[cfg(not(all(target_os = "linux", feature = "libei")))]
#[derive(Debug)]
struct LibeiSender;

#[cfg(not(all(target_os = "linux", feature = "libei")))]
impl LibeiSender {
    fn connect() -> Result<Self> {
        Err(LinuxInputError::LibeiUnsupportedPlatform)
    }

    fn inject(&mut self, _event: InputEvent) -> Result<()> {
        Err(LinuxInputError::LibeiUnsupportedPlatform)
    }
}

#[cfg(all(target_os = "linux", feature = "libei"))]
#[derive(Debug)]
struct LibeiSender {
    oeffis: *mut ffi::Oeffis,
    ei: *mut ffi::Ei,
    pointer: Option<*mut ffi::EiDevice>,
    button: Option<*mut ffi::EiDevice>,
    scroll: Option<*mut ffi::EiDevice>,
    keyboard: Option<*mut ffi::EiDevice>,
    started: BTreeSet<usize>,
    pressed_keys: BTreeSet<u16>,
    pressed_buttons: BTreeSet<u32>,
    sequence: u32,
}

#[cfg(all(target_os = "linux", feature = "libei"))]
unsafe impl Send for LibeiSender {}

#[cfg(all(target_os = "linux", feature = "libei"))]
impl LibeiSender {
    fn connect() -> Result<Self> {
        let oeffis = OeffisContext::connect_to_eis()?;
        let eis_fd = oeffis.eis_fd()?;
        let mut sender = Self::connect_ei(oeffis, eis_fd)?;
        sender.wait_for_devices()?;
        Ok(sender)
    }

    fn connect_ei(oeffis_context: OeffisContext, eis_fd: libc::c_int) -> Result<Self> {
        let ei = unsafe { ffi::ei_new_sender(std::ptr::null_mut()) };
        if ei.is_null() {
            return Err(LinuxInputError::LibeiInit(
                "ei_new_sender returned null".to_string(),
            ));
        }

        let name = std::ffi::CString::new("edge-kvm receiver")
            .map_err(|err| LinuxInputError::LibeiInit(err.to_string()))?;
        unsafe {
            ffi::ei_configure_name(ei, name.as_ptr());
            let rc = ffi::ei_setup_backend_fd(ei, eis_fd);
            if rc < 0 {
                ffi::ei_unref(ei);
                return Err(LinuxInputError::LibeiInit(format!(
                    "ei_setup_backend_fd failed: {rc}"
                )));
            }
        }

        Ok(Self {
            oeffis: oeffis_context.into_raw(),
            ei,
            pointer: None,
            button: None,
            scroll: None,
            keyboard: None,
            started: BTreeSet::new(),
            pressed_keys: BTreeSet::new(),
            pressed_buttons: BTreeSet::new(),
            sequence: 1,
        })
    }

    fn wait_for_devices(&mut self) -> Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            self.dispatch_once(500)?;
            if self.pointer.is_some() || self.button.is_some() || self.keyboard.is_some() {
                tracing::info!(
                    pointer = self.pointer.is_some(),
                    button = self.button.is_some(),
                    scroll = self.scroll.is_some(),
                    keyboard = self.keyboard.is_some(),
                    "libei sender backend ready"
                );
                return Ok(());
            }
        }

        Err(LinuxInputError::LibeiInit(
            "timed out waiting for libei devices".to_string(),
        ))
    }

    fn inject(&mut self, event: InputEvent) -> Result<()> {
        self.dispatch_available()?;

        match event {
            InputEvent::PointerMotion { dx, dy } => {
                let device = self.device_for(self.pointer, "pointer")?;
                self.start(device);
                unsafe {
                    ffi::ei_device_pointer_motion(device, dx, dy);
                    ffi::ei_device_frame(device, ffi::ei_now(self.ei));
                }
                Ok(())
            }
            InputEvent::PointerButton { button, down } => {
                let code = linux_button_code(button);
                let device = self.device_for(self.button, "button")?;
                self.start(device);
                unsafe {
                    ffi::ei_device_button_button(device, code, down);
                    ffi::ei_device_frame(device, ffi::ei_now(self.ei));
                }
                if down {
                    self.pressed_buttons.insert(code);
                } else {
                    self.pressed_buttons.remove(&code);
                }
                Ok(())
            }
            InputEvent::PointerWheel { x, y } => {
                let device = self.device_for(self.scroll, "scroll")?;
                self.start(device);
                unsafe {
                    ffi::ei_device_scroll_delta(device, x, y);
                    ffi::ei_device_frame(device, ffi::ei_now(self.ei));
                }
                Ok(())
            }
            InputEvent::Key { evdev_code, down } => {
                let device = self.device_for(self.keyboard, "keyboard")?;
                self.start(device);
                unsafe {
                    ffi::ei_device_keyboard_key(device, u32::from(evdev_code), down);
                    ffi::ei_device_frame(device, ffi::ei_now(self.ei));
                }
                if down {
                    self.pressed_keys.insert(evdev_code);
                } else {
                    self.pressed_keys.remove(&evdev_code);
                }
                Ok(())
            }
            InputEvent::AllKeysUp => self.all_keys_up(),
        }
    }

    fn all_keys_up(&mut self) -> Result<()> {
        if let Some(device) = self.keyboard {
            self.start(device);
            for key in std::mem::take(&mut self.pressed_keys) {
                unsafe {
                    ffi::ei_device_keyboard_key(device, u32::from(key), false);
                }
            }
            unsafe {
                ffi::ei_device_frame(device, ffi::ei_now(self.ei));
            }
        }

        if let Some(device) = self.button {
            self.start(device);
            for button in std::mem::take(&mut self.pressed_buttons) {
                unsafe {
                    ffi::ei_device_button_button(device, button, false);
                }
            }
            unsafe {
                ffi::ei_device_frame(device, ffi::ei_now(self.ei));
            }
        }

        Ok(())
    }

    fn dispatch_available(&mut self) -> Result<()> {
        loop {
            let fd = unsafe { ffi::ei_get_fd(self.ei) };
            if fd < 0 || !poll_fd(fd, 0)? {
                break;
            }
            self.dispatch_events();
        }
        Ok(())
    }

    fn dispatch_once(&mut self, timeout_ms: i32) -> Result<()> {
        let fd = unsafe { ffi::ei_get_fd(self.ei) };
        if fd < 0 {
            return Err(LinuxInputError::LibeiInit(
                "ei_get_fd returned an invalid fd".to_string(),
            ));
        }
        if poll_fd(fd, timeout_ms)? {
            self.dispatch_events();
        }
        Ok(())
    }

    fn dispatch_events(&mut self) {
        unsafe {
            ffi::ei_dispatch(self.ei);
        }

        loop {
            let event = unsafe { ffi::ei_get_event(self.ei) };
            if event.is_null() {
                break;
            }
            self.handle_event(event);
            unsafe {
                ffi::ei_event_unref(event);
            }
        }
    }

    fn handle_event(&mut self, event: *mut ffi::EiEvent) {
        let event_type = unsafe { ffi::ei_event_get_type(event) };
        match event_type {
            ffi::EI_EVENT_CONNECT => tracing::info!("libei connected"),
            ffi::EI_EVENT_DISCONNECT => tracing::warn!("libei disconnected"),
            ffi::EI_EVENT_SEAT_ADDED => {
                let seat = unsafe { ffi::ei_event_get_seat(event) };
                if !seat.is_null() {
                    unsafe {
                        ffi::ei_seat_bind_capabilities(
                            seat,
                            ffi::EI_DEVICE_CAP_POINTER,
                            ffi::EI_DEVICE_CAP_BUTTON,
                            ffi::EI_DEVICE_CAP_SCROLL,
                            ffi::EI_DEVICE_CAP_KEYBOARD,
                            0 as libc::c_uint,
                        );
                        ffi::ei_seat_request_device_with_capabilities(
                            seat,
                            ffi::EI_DEVICE_CAP_POINTER,
                            ffi::EI_DEVICE_CAP_BUTTON,
                            ffi::EI_DEVICE_CAP_SCROLL,
                            ffi::EI_DEVICE_CAP_KEYBOARD,
                            0 as libc::c_uint,
                        );
                    }
                    tracing::info!("requested libei pointer/button/scroll/keyboard capabilities");
                }
            }
            ffi::EI_EVENT_DEVICE_ADDED => {
                let device = unsafe { ffi::ei_event_get_device(event) };
                if !device.is_null() {
                    self.register_device(device);
                }
            }
            ffi::EI_EVENT_DEVICE_RESUMED => {
                let device = unsafe { ffi::ei_event_get_device(event) };
                if !device.is_null() {
                    self.start(device);
                }
            }
            ffi::EI_EVENT_DEVICE_PAUSED => {
                let device = unsafe { ffi::ei_event_get_device(event) };
                if !device.is_null() {
                    self.started.remove(&(device as usize));
                }
            }
            _ => {}
        }
    }

    fn register_device(&mut self, device: *mut ffi::EiDevice) {
        let name = unsafe {
            let ptr = ffi::ei_device_get_name(device);
            if ptr.is_null() {
                "(unnamed)".to_string()
            } else {
                std::ffi::CStr::from_ptr(ptr).to_string_lossy().to_string()
            }
        };

        unsafe {
            if self.pointer.is_none()
                && ffi::ei_device_has_capability(device, ffi::EI_DEVICE_CAP_POINTER)
            {
                self.pointer = Some(ffi::ei_device_ref(device));
            }
            if self.button.is_none()
                && ffi::ei_device_has_capability(device, ffi::EI_DEVICE_CAP_BUTTON)
            {
                self.button = Some(ffi::ei_device_ref(device));
            }
            if self.scroll.is_none()
                && ffi::ei_device_has_capability(device, ffi::EI_DEVICE_CAP_SCROLL)
            {
                self.scroll = Some(ffi::ei_device_ref(device));
            }
            if self.keyboard.is_none()
                && ffi::ei_device_has_capability(device, ffi::EI_DEVICE_CAP_KEYBOARD)
            {
                self.keyboard = Some(ffi::ei_device_ref(device));
            }
        }

        tracing::info!(%name, "libei device added");
    }

    fn start(&mut self, device: *mut ffi::EiDevice) {
        if self.started.insert(device as usize) {
            let sequence = self.sequence;
            self.sequence = self.sequence.wrapping_add(1).max(1);
            unsafe {
                ffi::ei_device_start_emulating(device, sequence);
            }
        }
    }

    fn device_for(
        &mut self,
        device: Option<*mut ffi::EiDevice>,
        capability: &'static str,
    ) -> Result<*mut ffi::EiDevice> {
        if let Some(device) = device {
            return Ok(device);
        }
        self.wait_for_devices()?;
        device.ok_or(LinuxInputError::LibeiMissingDevice(capability))
    }
}

#[cfg(all(target_os = "linux", feature = "libei"))]
impl Drop for LibeiSender {
    fn drop(&mut self) {
        let _ = self.all_keys_up();
        unsafe {
            if let Some(device) = self.pointer.take() {
                ffi::ei_device_unref(device);
            }
            if let Some(device) = self.button.take() {
                ffi::ei_device_unref(device);
            }
            if let Some(device) = self.scroll.take() {
                ffi::ei_device_unref(device);
            }
            if let Some(device) = self.keyboard.take() {
                ffi::ei_device_unref(device);
            }
            if !self.ei.is_null() {
                ffi::ei_disconnect(self.ei);
                ffi::ei_unref(self.ei);
            }
            if !self.oeffis.is_null() {
                ffi::oeffis_unref(self.oeffis);
            }
        }
    }
}

#[cfg(all(target_os = "linux", feature = "libei"))]
#[derive(Debug)]
struct OeffisContext {
    raw: *mut ffi::Oeffis,
}

#[cfg(all(target_os = "linux", feature = "libei"))]
impl OeffisContext {
    fn connect_to_eis() -> Result<Self> {
        let raw = unsafe { ffi::oeffis_new(std::ptr::null_mut()) };
        if raw.is_null() {
            return Err(LinuxInputError::LibeiInit(
                "oeffis_new returned null".to_string(),
            ));
        }

        unsafe {
            ffi::oeffis_create_session(
                raw,
                ffi::OEFFIS_DEVICE_POINTER | ffi::OEFFIS_DEVICE_KEYBOARD,
            );
        }

        let context = Self { raw };
        context.wait_connected()?;
        Ok(context)
    }

    fn wait_connected(&self) -> Result<()> {
        let fd = unsafe { ffi::oeffis_get_fd(self.raw) };
        if fd < 0 {
            return Err(LinuxInputError::LibeiInit(
                "oeffis_get_fd returned an invalid fd".to_string(),
            ));
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            if poll_fd(fd, 500)? {
                unsafe {
                    ffi::oeffis_dispatch(self.raw);
                }
                loop {
                    let event = unsafe { ffi::oeffis_get_event(self.raw) };
                    match event {
                        ffi::OEFFIS_EVENT_NONE => break,
                        ffi::OEFFIS_EVENT_CONNECTED_TO_EIS => return Ok(()),
                        ffi::OEFFIS_EVENT_CLOSED => {
                            return Err(LinuxInputError::LibeiInit(
                                "RemoteDesktop portal session was closed".to_string(),
                            ));
                        }
                        ffi::OEFFIS_EVENT_DISCONNECTED => {
                            return Err(LinuxInputError::LibeiInit(self.error_message()));
                        }
                        other => tracing::debug!(event = other, "unknown oeffis event"),
                    }
                }
            }
        }

        Err(LinuxInputError::LibeiInit(
            "timed out waiting for RemoteDesktop portal EIS fd".to_string(),
        ))
    }

    fn eis_fd(&self) -> Result<libc::c_int> {
        let fd = unsafe { ffi::oeffis_get_eis_fd(self.raw) };
        if fd < 0 {
            return Err(LinuxInputError::LibeiInit(
                "oeffis_get_eis_fd failed".to_string(),
            ));
        }
        Ok(fd)
    }

    fn error_message(&self) -> String {
        unsafe {
            let ptr = ffi::oeffis_get_error_message(self.raw);
            if ptr.is_null() {
                "RemoteDesktop portal disconnected".to_string()
            } else {
                std::ffi::CStr::from_ptr(ptr).to_string_lossy().to_string()
            }
        }
    }

    fn into_raw(mut self) -> *mut ffi::Oeffis {
        let raw = self.raw;
        self.raw = std::ptr::null_mut();
        raw
    }
}

#[cfg(all(target_os = "linux", feature = "libei"))]
impl Drop for OeffisContext {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                ffi::oeffis_unref(self.raw);
            }
        }
    }
}

#[cfg(all(target_os = "linux", feature = "libei"))]
fn poll_fd(fd: libc::c_int, timeout_ms: i32) -> Result<bool> {
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
    if rc < 0 {
        return Err(LinuxInputError::Io(std::io::Error::last_os_error()));
    }
    Ok(rc > 0 && (pollfd.revents & libc::POLLIN) != 0)
}

#[cfg(all(target_os = "linux", feature = "libei"))]
fn linux_button_code(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => 0x110,
        MouseButton::Right => 0x111,
        MouseButton::Middle => 0x112,
        MouseButton::Back => 0x116,
        MouseButton::Forward => 0x115,
    }
}

#[cfg(all(target_os = "linux", feature = "libei"))]
#[allow(non_upper_case_globals)]
mod ffi {
    use libc::{c_char, c_int, c_uint, c_void, size_t};

    pub enum Ei {}
    pub enum EiEvent {}
    pub enum EiSeat {}
    pub enum EiDevice {}
    pub enum Oeffis {}

    pub const EI_DEVICE_CAP_POINTER: c_uint = 1 << 0;
    pub const EI_DEVICE_CAP_KEYBOARD: c_uint = 1 << 2;
    pub const EI_DEVICE_CAP_SCROLL: c_uint = 1 << 4;
    pub const EI_DEVICE_CAP_BUTTON: c_uint = 1 << 5;

    pub const EI_EVENT_CONNECT: c_uint = 1;
    pub const EI_EVENT_DISCONNECT: c_uint = 2;
    pub const EI_EVENT_SEAT_ADDED: c_uint = 3;
    pub const EI_EVENT_DEVICE_ADDED: c_uint = 5;
    pub const EI_EVENT_DEVICE_PAUSED: c_uint = 7;
    pub const EI_EVENT_DEVICE_RESUMED: c_uint = 8;

    pub const OEFFIS_DEVICE_KEYBOARD: c_uint = 1 << 0;
    pub const OEFFIS_DEVICE_POINTER: c_uint = 1 << 1;

    pub const OEFFIS_EVENT_NONE: c_uint = 0;
    pub const OEFFIS_EVENT_CONNECTED_TO_EIS: c_uint = 1;
    pub const OEFFIS_EVENT_CLOSED: c_uint = 2;
    pub const OEFFIS_EVENT_DISCONNECTED: c_uint = 3;

    #[link(name = "ei")]
    unsafe extern "C" {
        pub fn ei_new_sender(user_data: *mut c_void) -> *mut Ei;
        pub fn ei_unref(ei: *mut Ei) -> *mut Ei;
        pub fn ei_configure_name(ei: *mut Ei, name: *const c_char);
        pub fn ei_setup_backend_fd(ei: *mut Ei, fd: c_int) -> c_int;
        pub fn ei_get_fd(ei: *mut Ei) -> c_int;
        pub fn ei_dispatch(ei: *mut Ei);
        pub fn ei_get_event(ei: *mut Ei) -> *mut EiEvent;
        pub fn ei_now(ei: *mut Ei) -> u64;
        pub fn ei_disconnect(ei: *mut Ei);

        pub fn ei_event_unref(event: *mut EiEvent) -> *mut EiEvent;
        pub fn ei_event_get_type(event: *mut EiEvent) -> c_uint;
        pub fn ei_event_get_device(event: *mut EiEvent) -> *mut EiDevice;
        pub fn ei_event_get_seat(event: *mut EiEvent) -> *mut EiSeat;

        pub fn ei_seat_bind_capabilities(seat: *mut EiSeat, ...);
        pub fn ei_seat_request_device_with_capabilities(seat: *mut EiSeat, ...);

        pub fn ei_device_ref(device: *mut EiDevice) -> *mut EiDevice;
        pub fn ei_device_unref(device: *mut EiDevice) -> *mut EiDevice;
        pub fn ei_device_get_name(device: *mut EiDevice) -> *const c_char;
        pub fn ei_device_has_capability(device: *mut EiDevice, cap: c_uint) -> bool;
        pub fn ei_device_start_emulating(device: *mut EiDevice, sequence: u32);
        pub fn ei_device_pointer_motion(device: *mut EiDevice, x: f64, y: f64);
        pub fn ei_device_button_button(device: *mut EiDevice, button: u32, is_press: bool);
        pub fn ei_device_scroll_delta(device: *mut EiDevice, x: f64, y: f64);
        pub fn ei_device_keyboard_key(device: *mut EiDevice, keycode: u32, is_press: bool);
        pub fn ei_device_frame(device: *mut EiDevice, time: u64);
    }

    #[link(name = "oeffis")]
    unsafe extern "C" {
        pub fn oeffis_new(user_data: *mut c_void) -> *mut Oeffis;
        pub fn oeffis_unref(oeffis: *mut Oeffis) -> *mut Oeffis;
        pub fn oeffis_get_fd(oeffis: *mut Oeffis) -> c_int;
        pub fn oeffis_get_eis_fd(oeffis: *mut Oeffis) -> c_int;
        pub fn oeffis_create_session(oeffis: *mut Oeffis, devices: c_uint);
        pub fn oeffis_dispatch(oeffis: *mut Oeffis);
        pub fn oeffis_get_event(oeffis: *mut Oeffis) -> c_uint;
        pub fn oeffis_get_error_message(oeffis: *mut Oeffis) -> *const c_char;
    }

    #[allow(dead_code)]
    type _KeepSizeT = size_t;
}

pub async fn hyprland_screen_info(primary: &str) -> Result<ScreenInfo> {
    let output = Command::new("hyprctl")
        .arg("monitors")
        .arg("-j")
        .output()
        .await?;
    if !output.status.success() {
        return Err(LinuxInputError::CommandFailed {
            program: "hyprctl".to_string(),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let monitors: Vec<HyprMonitor> = serde_json::from_slice(&output.stdout)?;
    let primary_output = monitors
        .iter()
        .find(|monitor| !primary.is_empty() && monitor.name == primary)
        .or_else(|| monitors.first())
        .map(|monitor| monitor.name.clone())
        .unwrap_or_else(|| primary.to_string());
    let outputs = monitors
        .into_iter()
        .map(|monitor| OutputInfo {
            name: monitor.name,
            width: monitor.width,
            height: monitor.height,
            scale: monitor.scale,
            x: monitor.x,
            y: monitor.y,
        })
        .collect();

    Ok(ScreenInfo {
        outputs,
        primary_output,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HyprCursorPosition {
    pub x: i32,
    pub y: i32,
}

/// Upper bound for one Hyprland IPC cursor query.
#[cfg(unix)]
const HYPRLAND_IPC_TIMEOUT: Duration = Duration::from_millis(100);

/// Queries the cursor position, preferring Hyprland's IPC socket.
///
/// A socket request takes well under a millisecond, while spawning `hyprctl`
/// takes several. The `hyprctl` process is kept as a fallback for sessions
/// where the socket path cannot be resolved.
pub async fn hyprland_cursor_position() -> Result<HyprCursorPosition> {
    #[cfg(unix)]
    if let Some(path) = hyprland_socket_path() {
        match hyprland_ipc_request(&path, "cursorpos").await {
            Ok(text) => {
                if let Some(position) = parse_hypr_cursor_position(text.trim()) {
                    return Ok(position);
                }
                tracing::debug!(response = %text.trim(), "unexpected Hyprland IPC cursor response");
            }
            Err(error) => tracing::debug!(%error, "Hyprland IPC cursor query failed"),
        }
    }
    hyprctl_cursor_position().await
}

#[cfg(unix)]
fn hyprland_socket_path() -> Option<std::path::PathBuf> {
    let signature = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from);
    [
        runtime_dir.map(|dir| dir.join("hypr")),
        Some(std::path::PathBuf::from("/tmp/hypr")),
    ]
    .into_iter()
    .flatten()
    .map(|base| base.join(&signature).join(".socket.sock"))
    .find(|path| path.exists())
}

#[cfg(unix)]
async fn hyprland_ipc_request(path: &std::path::Path, request: &str) -> Result<String> {
    let exchange = async {
        let mut stream = tokio::net::UnixStream::connect(path).await?;
        stream.write_all(request.as_bytes()).await?;
        let mut response = Vec::with_capacity(64);
        stream.read_to_end(&mut response).await?;
        Ok::<_, std::io::Error>(response)
    };
    let response = time::timeout(HYPRLAND_IPC_TIMEOUT, exchange)
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "Hyprland IPC timed out")
        })??;
    Ok(String::from_utf8_lossy(&response).into_owned())
}

async fn hyprctl_cursor_position() -> Result<HyprCursorPosition> {
    let output = Command::new("hyprctl").arg("cursorpos").output().await?;
    if !output.status.success() {
        return Err(LinuxInputError::CommandFailed {
            program: "hyprctl cursorpos".to_string(),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let text = String::from_utf8_lossy(&output.stdout);
    parse_hypr_cursor_position(text.trim()).ok_or_else(|| LinuxInputError::CommandFailed {
        program: "hyprctl cursorpos".to_string(),
        message: format!("unexpected output: {text:?}"),
    })
}

fn parse_hypr_cursor_position(text: &str) -> Option<HyprCursorPosition> {
    let (x, y) = text.split_once(',')?;
    Some(HyprCursorPosition {
        x: x.trim().parse().ok()?,
        y: y.trim().parse().ok()?,
    })
}

pub async fn read_clipboard_text(config: &ClipboardConfig) -> Result<Option<String>> {
    if !config.enabled {
        return Ok(None);
    }

    let output = Command::new("wl-paste")
        .arg("--no-newline")
        .arg("--type")
        .arg("text")
        .output()
        .await?;
    if !output.status.success() {
        return Ok(None);
    }
    if output.stdout.len() > config.max_bytes {
        return Err(LinuxInputError::ClipboardTooLarge {
            max_bytes: config.max_bytes,
        });
    }
    Ok(Some(String::from_utf8_lossy(&output.stdout).to_string()))
}

pub async fn read_clipboard_item(config: &ClipboardConfig) -> Result<Option<ClipboardItem>> {
    if !config.enabled {
        return Ok(None);
    }

    if config.images_enabled {
        let types = Command::new("wl-paste")
            .arg("--list-types")
            .output()
            .await?;
        if types.status.success() {
            let offered = String::from_utf8_lossy(&types.stdout);
            let supported = [
                "image/png",
                "image/jpeg",
                "image/jpg",
                "image/bmp",
                "image/x-bmp",
            ]
            .into_iter()
            .find(|mime| offered.lines().any(|line| line.trim() == *mime));
            if let Some(mime) = supported {
                let bytes = read_clipboard_bytes(mime, config.max_image_bytes).await?;
                let image = CanonicalImage::from_encoded(&bytes, mime, config.max_image_bytes)
                    .map_err(|error| LinuxInputError::CommandFailed {
                        program: "wl-paste".to_string(),
                        message: error.to_string(),
                    })?;
                return Ok(Some(ClipboardItem::Image(image)));
            }
            if offered
                .lines()
                .any(|line| line.trim().starts_with("image/"))
            {
                return Ok(None);
            }
        }
    }

    Ok(read_clipboard_text(config).await?.map(ClipboardItem::Text))
}

async fn read_clipboard_bytes(mime: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let mut child = Command::new("wl-paste")
        .arg("--no-newline")
        .arg("--type")
        .arg(mime)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut bytes = Vec::new();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| LinuxInputError::CommandFailed {
            program: "wl-paste".to_string(),
            message: "stdout pipe was unavailable".to_string(),
        })?;
    stdout
        .take(max_bytes.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > max_bytes {
        child.kill().await.ok();
        return Err(LinuxInputError::ClipboardTooLarge { max_bytes });
    }
    let status = child.wait().await?;
    if !status.success() {
        return Err(LinuxInputError::CommandFailed {
            program: "wl-paste".to_string(),
            message: format!("exited with {status}"),
        });
    }
    Ok(bytes)
}

pub struct ClipboardChangeWatcher {
    receiver: mpsc::Receiver<()>,
    task: JoinHandle<()>,
}

impl ClipboardChangeWatcher {
    pub async fn recv(&mut self) -> Option<()> {
        self.receiver.recv().await
    }
}

impl Drop for ClipboardChangeWatcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn spawn_clipboard_change_watcher() -> ClipboardChangeWatcher {
    let (sender, receiver) = mpsc::channel(1);
    let task = tokio::spawn(async move {
        loop {
            let mut command = Command::new("wl-paste");
            command
                .arg("--watch")
                .arg("sh")
                .arg("-c")
                .arg("cat >/dev/null; printf .")
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);

            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    tracing::warn!(%error, "failed to start Wayland clipboard watcher");
                    if sender.is_closed() {
                        return;
                    }
                    time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            let Some(mut stdout) = child.stdout.take() else {
                tracing::warn!("Wayland clipboard watcher has no stdout pipe");
                time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            let mut notifications = [0_u8; 64];
            loop {
                match stdout.read(&mut notifications).await {
                    Ok(0) => break,
                    Ok(count) => {
                        for _ in 0..count {
                            match sender.try_send(()) {
                                Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
                                Err(mpsc::error::TrySendError::Closed(())) => return,
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "failed to read Wayland clipboard watcher");
                        break;
                    }
                }
            }

            match child.wait().await {
                Ok(status) => {
                    tracing::warn!(%status, "Wayland clipboard watcher exited; restarting")
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to wait for Wayland clipboard watcher")
                }
            }
            if sender.is_closed() {
                return;
            }
            time::sleep(Duration::from_secs(1)).await;
        }
    });
    ClipboardChangeWatcher { receiver, task }
}

pub async fn write_clipboard_text(config: &ClipboardConfig, text: &str) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }
    if text.len() > config.max_bytes {
        return Err(LinuxInputError::ClipboardTooLarge {
            max_bytes: config.max_bytes,
        });
    }

    let mut child = Command::new("wl-copy")
        .arg("--type")
        .arg("text/plain")
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(stdin) = &mut child.stdin {
        stdin.write_all(text.as_bytes()).await?;
    }
    let status = child.wait().await?;
    if !status.success() {
        return Err(LinuxInputError::CommandFailed {
            program: "wl-copy".to_string(),
            message: format!("exited with {status}"),
        });
    }
    Ok(())
}

pub async fn write_clipboard_image(config: &ClipboardConfig, image: &CanonicalImage) -> Result<()> {
    if !config.enabled || !config.images_enabled {
        return Ok(());
    }
    if image.png.len() > config.max_image_bytes {
        return Err(LinuxInputError::ClipboardTooLarge {
            max_bytes: config.max_image_bytes,
        });
    }
    let mut child = Command::new("wl-copy")
        .arg("--type")
        .arg("image/png")
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(stdin) = &mut child.stdin {
        stdin.write_all(&image.png).await?;
    }
    let status = child.wait().await?;
    if !status.success() {
        return Err(LinuxInputError::CommandFailed {
            program: "wl-copy".to_string(),
            message: format!("exited with {status}"),
        });
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct HyprMonitor {
    name: String,
    width: u32,
    height: u32,
    #[serde(default)]
    scale: f32,
    x: i32,
    y: i32,
}

#[cfg(all(test, unix))]
mod hyprland_ipc_tests {
    use super::*;

    #[tokio::test]
    async fn ipc_request_reads_the_full_response_and_parses_the_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".socket.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 32];
            let length = stream.read(&mut request).await.unwrap();
            assert_eq!(&request[..length], b"cursorpos");
            stream.write_all(b"1256, 1263").await.unwrap();
        });

        let response = hyprland_ipc_request(&path, "cursorpos").await.unwrap();
        server.await.unwrap();
        assert_eq!(
            parse_hypr_cursor_position(response.trim()),
            Some(HyprCursorPosition { x: 1256, y: 1263 })
        );
    }

    #[tokio::test]
    async fn ipc_request_times_out_instead_of_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".socket.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let _server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        assert!(hyprland_ipc_request(&path, "cursorpos").await.is_err());
    }
}
