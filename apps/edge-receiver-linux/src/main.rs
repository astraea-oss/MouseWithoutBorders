#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::{
    fs::OpenOptions,
    future,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use edge_audio::SessionSecrets;
use edge_clipboard::{
    ClipboardChangeTracker, ClipboardContentId, ClipboardError, ClipboardItem,
    ClipboardPeerFeatures, IncomingClipboardTransfer, OutgoingClipboardTransfer, TransferLimits,
};
use edge_common::{
    AppConfig, AudioLocalPlayback, AudioRoutePreference, Role, default_state_dir,
    detect_primary_local_ip, init_tracing, portable_config_path,
};
#[cfg(target_os = "linux")]
use edge_crypto::initiate_noise_session;
use edge_crypto::{IdentityKey, NoiseSession, PinStatus, PinStore, pairing_code};
#[cfg(any(target_os = "linux", test))]
use edge_geometry::local_restore_point;
use edge_geometry::{Point, Rect, normalized_perpendicular};
use edge_linux_input::{
    HyprCursorPosition, HyprlandVirtualInputBackend, LibeiBackend, UinputBackend,
    hyprland_cursor_position, hyprland_screen_info, read_clipboard_item, read_clipboard_text,
    write_clipboard_image, write_clipboard_text,
};
use edge_protocol::{
    AUDIO_ROUTE_EXTENSION, AudioCodec, AudioControl, AudioStreamState, CLIPBOARD_IMAGE_EXTENSION,
    CLIPBOARD_TEXT_CHUNKS_EXTENSION, ClipboardCancelReason, ClipboardEvent, ControlEvent, Edge,
    Frame, HeartbeatPing, Hello, INITIAL_ROLE_EPOCH, INPUT_TOGGLE_EXTENSION, InputEvent,
    NodeCapability, OutputInfo, PAIRING_CONFIRMATION_EXTENSION, PROTOCOL_VERSION, PairingEvent,
    ReleaseReason, RemoteError, RoleEvent, ScreenInfo, decode_frame, encode_frame,
    fits_secure_frame,
};
#[cfg(target_os = "linux")]
use edge_runtime::{
    AudioRouteStore, CommittedAudioRoute, CommittedRole, InputDirectionCapabilities,
    InputEpochGate, LivenessConfig, LivenessEvent, LivenessTracker, RoleCoordinator, RoleDecision,
    RoleStore, select_initial_controller, validate_commit, validate_prepare,
};
use edge_runtime::{SecureFrameReader, SecureFrameSession, SecureFrameWriter};
use edge_ui::{
    PairingConfirmationInput, PairingUiState, SettingsUiInput, SettingsUiResult,
    run_phone_pairing_window, run_settings_window,
};
#[cfg(target_os = "linux")]
use socket2::SockRef;
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio::{
    io::{ReadHalf, WriteHalf},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{Notify, mpsc},
    task::JoinHandle,
    time,
};

use acceptor::{AcceptEvent, Acceptor, IncomingPeer};
use clipboard_hub::{ClipboardChanges, ClipboardHub, PhoneOrigin};
use phone::{LocalHello, PhoneSessions};

type TcpFrameReader = SecureFrameReader<ReadHalf<TcpStream>>;
type ScheduledNoiseWriter = SecureFrameWriter<WriteHalf<TcpStream>>;

const STATUS_LOG_INTERVAL: Duration = Duration::from_secs(10);
#[cfg(target_os = "linux")]
const CONTROLLER_STALL_TIMEOUT: Duration = Duration::from_secs(5);
const RETURN_EDGE_POLL_INTERVAL: Duration = Duration::from_millis(40);
const RETURN_EDGE_MARGIN: i32 = 12;
const RETURN_EDGE_ENTRY_GRACE: Duration = Duration::from_millis(350);
const RETURN_EDGE_CONFIRMATIONS: u8 = 2;
const RETURN_EDGE_QUERY_TIMEOUT: Duration = Duration::from_millis(250);
const RETURN_EDGE_FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(10);
static SETTINGS_PROCESS_OPEN: AtomicBool = AtomicBool::new(false);
static PHONE_PAIRING_PROCESS_OPEN: AtomicBool = AtomicBool::new(false);

mod acceptor;
mod clipboard_hub;
mod control;
mod control_link;
mod control_v1;
mod files_hub;
mod media_art_fetch;
mod media_cli;
mod media_hub;
mod media_mpris;
#[cfg(test)]
mod media_test_support;
mod notification_hub;
mod notification_removals;
mod notification_setup;
mod notifications;
mod phone;
mod phone_audio;
mod phone_files;
mod phone_media;
mod phone_pairing;
mod phone_players;
#[cfg(target_os = "linux")]
mod phone_projection;
mod phone_remote_udp;
mod phone_remote_video;
mod phone_remote_view;
mod phone_window_focus;
mod portal;
mod tray;
use tray::{ControllerChoice, ReceiverTrayHandle, TrayCommand};

#[derive(Debug, Parser)]
#[command(version, about = "Linux edge-kvm node")]
struct Args {
    #[command(subcommand)]
    command: Option<control::ControlCommand>,
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long, help = "Arm two-sided confirmation for the next pairing")]
    pair: bool,
    #[arg(long)]
    test_input: Option<TestInput>,
    #[arg(
        long,
        value_enum,
        num_args = 0..=1,
        default_missing_value = "left",
        help = "Capture local input at an edge without connecting to a peer"
    )]
    test_capture: Option<TestCaptureEdge>,
    #[arg(long)]
    test_clipboard: bool,
    #[arg(long, help = "Exercise and restore the Linux audio routing path")]
    test_audio_route: bool,
    #[arg(long, help = "Play a short test tone through the audio playback path")]
    test_audio_playback: bool,
    #[arg(long, help = "Watch and control MPRIS media players from the terminal")]
    test_media: bool,
    #[arg(long, help = "Disable the StatusNotifier tray item")]
    no_tray: bool,
    #[arg(long, hide = true)]
    settings: bool,
    #[arg(long, hide = true)]
    settings_parent_pid: Option<u32>,
    /// Show the phone pairing QR code for the running receiver.
    #[arg(long, hide = true)]
    add_phone: bool,
    /// Stop the receiver with this pid and start it again with `--config`,
    /// after settings were saved over the control socket.
    #[arg(long, hide = true)]
    restart_node: Option<u32>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TestInput {
    Pointer,
    Click,
    Wheel,
    Key,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TestCaptureEdge {
    Left,
    Right,
    Top,
    Bottom,
}

impl From<TestCaptureEdge> for Edge {
    fn from(edge: TestCaptureEdge) -> Self {
        match edge {
            TestCaptureEdge::Left => Self::Left,
            TestCaptureEdge::Right => Self::Right,
            TestCaptureEdge::Top => Self::Top,
            TestCaptureEdge::Bottom => Self::Bottom,
        }
    }
}

fn main() -> Result<()> {
    // Changing the environment is only sound before other threads exist.
    phone_remote_video::use_own_registry();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to start the async runtime")?
        .block_on(run())
}

async fn run() -> Result<()> {
    let args = Args::parse();
    // Control commands talk to the running receiver; they aren't receivers.
    if let Some(command) = args.command {
        return control::run_client(command).await;
    }
    let window_process = args.settings || args.add_phone;
    init_tracing();
    let receiver_log = default_state_dir().join("receiver.log");
    install_receiver_panic_log(receiver_log.clone());
    append_portable_log(&receiver_log, "receiver process starting");

    let result = tokio::select! {
        result = run_main(receiver_log.clone()) => result,
        signal = shutdown_signal() => {
            match signal {
                Ok(signal) => {
                    tracing::info!(signal, "receiver shutdown signal received");
                    append_portable_log(
                        &receiver_log,
                        format!("receiver shutdown signal received: {signal}"),
                    );
                    if signal == "SIGHUP"
                        && std::env::var_os("EDGE_KVM_SERVICE_MANAGED").is_some()
                    {
                        anyhow::bail!("service-managed restart requested after settings change")
                    }
                    Ok(())
                }
                Err(err) => Err(err).context("failed to install receiver shutdown signal handler"),
            }
        }
    };
    match &result {
        Ok(()) => append_portable_log(&receiver_log, "receiver process exited cleanly"),
        Err(err) => append_portable_log(
            &receiver_log,
            format!("receiver process exited with error: {err:#}"),
        ),
    }
    // A window runs on a blocking thread, which the runtime would wait for
    // on shutdown, so a signal alone wouldn't close it.
    if window_process {
        std::process::exit(i32::from(result.is_err()));
    }
    result
}

#[cfg(unix)]
async fn shutdown_signal() -> Result<&'static str> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;

    tokio::select! {
        _ = interrupt.recv() => Ok("SIGINT"),
        _ = terminate.recv() => Ok("SIGTERM"),
        _ = hangup.recv() => Ok("SIGHUP"),
    }
}

async fn run_main(receiver_log: PathBuf) -> Result<()> {
    let args = Args::parse();
    let config_path = args.config.unwrap_or_else(default_config_path);
    let config = load_or_create_config(&config_path).await?;

    if let Err(error) = edge_linux_audio::recover_portable_routing(&default_state_dir()).await {
        tracing::warn!(%error, "failed to recover previous Linux audio routing");
        append_portable_log(
            &receiver_log,
            format!("failed to recover previous Linux audio routing: {error:#}"),
        );
    }

    if let Some(pid) = args.restart_node {
        return restart_after_settings(pid, &config_path, &receiver_log).await;
    }

    if args.add_phone {
        let link = Arc::new(control_link::ControlLink::new(receiver_log.clone()));
        tokio::task::spawn_blocking(move || run_phone_pairing_window(link))
            .await
            .context("phone pairing window task failed")??;
        return Ok(());
    }

    if args.settings {
        let restart_config_path = config_path.clone();
        let link = Some(
            Arc::new(control_link::ControlLink::new(receiver_log.clone()))
                as Arc<dyn edge_ui::NodeLink>,
        );
        let settings_input = SettingsUiInput {
            role: config.preferred_role,
            connector_only: false,
            restart_on_save: args.settings_parent_pid.is_some(),
            config_path,
            config,
            local_ip: detect_primary_local_ip(),
            pairing: PairingUiState::Idle,
            link,
        };
        let result = tokio::task::spawn_blocking(move || run_settings_window(settings_input))
            .await
            .context("settings window task failed")??;
        if matches!(result, SettingsUiResult::Saved(_))
            && let Some(parent_pid) = args.settings_parent_pid
        {
            restart_after_settings(parent_pid, &restart_config_path, &receiver_log).await?;
        }
        return Ok(());
    }

    if args.test_audio_playback {
        edge_linux_audio::test_audio_playback().await?;
        return Ok(());
    }

    if args.test_media {
        return media_cli::run().await;
    }

    if args.test_audio_route {
        edge_linux_audio::test_audio_route(&default_state_dir()).await?;
        tracing::info!("Linux audio route test completed and restored");
        return Ok(());
    }

    if let Some(edge) = args.test_capture {
        run_capture_test(edge.into()).await?;
        return Ok(());
    }

    if let Some(test) = args.test_input {
        let backend = ReceiverBackend::from_config(&config)?;
        run_input_test(&backend, test).await?;
        return Ok(());
    }

    if args.test_clipboard {
        let text = read_clipboard_text(&config.clipboard)
            .await?
            .unwrap_or_default();
        println!("{text}");
        return Ok(());
    }

    // Probing video rebuilds GStreamer's plugin cache, which takes about a
    // second; do it now rather than when the first phone says hello.
    tokio::task::spawn_blocking(phone_remote_video::available);
    let backend = ReceiverBackend::from_config(&config)?;
    run_node(
        config,
        config_path,
        args.pair,
        backend,
        !args.no_tray,
        receiver_log,
    )
    .await
}

#[cfg(target_os = "linux")]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CaptureCounts {
    activations: u64,
    pointer_motion: u64,
    buttons: u64,
    wheel: u64,
    keyboard: u64,
    all_keys_up: u64,
    deactivations: u64,
    layout_changes: u64,
}

#[cfg(target_os = "linux")]
async fn run_capture_test(edge: Edge) -> Result<()> {
    use edge_linux_input::{CaptureEvent, PortalCaptureBackend};

    let mut backend = PortalCaptureBackend::preflight(edge)
        .await
        .context("InputCapture portal preflight failed")?;
    backend
        .arm()
        .await
        .context("failed to arm the InputCapture portal")?;

    println!(
        "Capture armed on the {edge:?} edge (zone set {}). Cross the edge to test; Ctrl+Alt+Esc or Ctrl+Alt+Pause releases locally; Ctrl+C exits.",
        backend.zone_set()
    );
    let mut counts = CaptureCounts::default();
    let mut displayed = counts;
    let mut status_tick = time::interval(Duration::from_secs(1));
    status_tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

    let outcome = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break Ok(()),
            _ = status_tick.tick() => {
                backend.keep_alive();
                if counts != displayed {
                    println!(
                        "events: activation={} motion={} button={} wheel={} keyboard={} release={} deactivation={} layout={}",
                        counts.activations,
                        counts.pointer_motion,
                        counts.buttons,
                        counts.wheel,
                        counts.keyboard,
                        counts.all_keys_up,
                        counts.deactivations,
                        counts.layout_changes,
                    );
                    displayed = counts;
                }
            }
            event = backend.next_event() => {
                match event {
                    Some(CaptureEvent::Activated { .. }) => counts.activations += 1,
                    Some(CaptureEvent::Input(InputEvent::PointerMotion { .. })) => {
                        counts.pointer_motion += 1;
                    }
                    Some(CaptureEvent::Input(InputEvent::PointerButton { .. })) => {
                        counts.buttons += 1;
                    }
                    Some(CaptureEvent::Input(InputEvent::PointerWheel { .. })) => {
                        counts.wheel += 1;
                    }
                    Some(CaptureEvent::Input(InputEvent::Key { .. })) => {
                        counts.keyboard += 1;
                    }
                    Some(CaptureEvent::Input(InputEvent::AllKeysUp)) => {
                        counts.all_keys_up += 1;
                    }
                    Some(CaptureEvent::Deactivated) => counts.deactivations += 1,
                    Some(CaptureEvent::EmergencyReleased) => {
                        println!("Emergency release accepted locally; capture is no longer active.");
                        break Ok(());
                    }
                    Some(CaptureEvent::LayoutChanged { .. }) => {
                        counts.layout_changes += 1;
                        if let Err(error) = backend.arm().await {
                            break Err(anyhow::Error::new(error)
                                .context("layout changed and capture could not be re-armed"));
                        }
                    }
                    Some(CaptureEvent::BackendFailed(error)) => {
                        break Err(anyhow::anyhow!("capture backend failed: {error}"));
                    }
                    None => break Err(anyhow::anyhow!("capture backend stopped unexpectedly")),
                }
            }
        }
    };

    let cleanup = backend.disarm().await;
    match (outcome, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(anyhow::Error::new(error).context("failed to disarm capture")),
        (Ok(()), Ok(())) => Ok(()),
    }
}

#[cfg(not(target_os = "linux"))]
async fn run_capture_test(_edge: Edge) -> Result<()> {
    anyhow::bail!("--test-capture is available only on Linux")
}

async fn load_or_create_config(path: &PathBuf) -> Result<AppConfig> {
    match AppConfig::load_migrating(path).await {
        Ok(config) => Ok(config),
        Err(edge_common::CommonError::ReadConfig { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            let config = AppConfig::receiver_default();
            config
                .save(path)
                .await
                .with_context(|| format!("failed to write default config to {}", path.display()))?;
            Ok(config)
        }
        Err(err) => Err(err).with_context(|| format!("failed to load {}", path.display())),
    }
}

async fn run_input_test(backend: &ReceiverBackend, test: TestInput) -> Result<()> {
    match test {
        TestInput::Pointer => {
            backend
                .inject(InputEvent::PointerMotion { dx: 50.0, dy: 0.0 })
                .await?
        }
        TestInput::Click => {
            backend
                .inject(InputEvent::PointerButton {
                    button: edge_protocol::MouseButton::Left,
                    down: true,
                })
                .await?;
            backend
                .inject(InputEvent::PointerButton {
                    button: edge_protocol::MouseButton::Left,
                    down: false,
                })
                .await?;
        }
        TestInput::Wheel => {
            backend
                .inject(InputEvent::PointerWheel { x: 0.0, y: -1.0 })
                .await?;
        }
        TestInput::Key => {
            backend
                .inject(InputEvent::Key {
                    evdev_code: 30,
                    down: true,
                })
                .await?;
            backend
                .inject(InputEvent::Key {
                    evdev_code: 30,
                    down: false,
                })
                .await?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
struct LinuxPeerConnection {
    session: NoiseSession<TcpStream>,
    /// Pairing was confirmed on both computers during this connection.
    newly_paired: bool,
    local_name: String,
    local_fingerprint: String,
    peer_name: String,
    peer_fingerprint: String,
    peer_ip: std::net::IpAddr,
    initial_role_state: edge_protocol::RoleState,
    local_screen_info: Option<ScreenInfo>,
    peer_screen_info: Option<ScreenInfo>,
    peer_supports_input_capture: bool,
    peer_supports_input_injection: bool,
    peer_supports_role_switch: bool,
    peer_supports_audio_capture: bool,
    peer_supports_audio_playback: bool,
    peer_supports_audio_route: bool,
    peer_clipboard: ClipboardPeerFeatures,
    peer_supports_notifications: bool,
}

#[cfg(target_os = "linux")]
async fn connect_linux_peer(
    config: &AppConfig,
    identity: &IdentityKey,
    paired_computers: &[String],
    pairing_armed: bool,
    session_paused: bool,
    log_path: &Path,
) -> Result<LinuxPeerConnection> {
    let endpoint = format!("{}:{}", config.peer.host, config.peer.port);
    let stream = time::timeout(Duration::from_secs(5), TcpStream::connect(&endpoint))
        .await
        .with_context(|| format!("connection to {endpoint} timed out"))?
        .with_context(|| format!("failed to connect to {endpoint}"))?;
    let peer_ip = stream.peer_addr()?.ip();
    configure_controller_socket(&stream)?;
    // Trust is checked after the handshake, against every paired computer,
    // the same way an incoming computer is checked.
    let (mut session, peer_fingerprint) = time::timeout(
        Duration::from_secs(15),
        initiate_noise_session(stream, identity, None),
    )
    .await
    .context("encrypted handshake timed out")?
    .context("failed encrypted handshake with Linux peer")?;
    let locally_trusted = paired_computers.contains(&peer_fingerprint)
        || config.peer.pinned_fingerprint == peer_fingerprint;
    let mut newly_paired = false;

    write_secure_frame(
        &mut session,
        &Frame::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            device_name: config.device_name.clone(),
            role: config.preferred_role,
            public_key_fingerprint: identity.fingerprint(),
            capabilities: Vec::new(),
            extensions: vec![
                CLIPBOARD_IMAGE_EXTENSION.to_string(),
                CLIPBOARD_TEXT_CHUNKS_EXTENSION.to_string(),
                INPUT_TOGGLE_EXTENSION.to_string(),
                PAIRING_CONFIRMATION_EXTENSION.to_string(),
                AUDIO_ROUTE_EXTENSION.to_string(),
            ]
            .into_iter()
            .chain(
                config
                    .notifications
                    .enabled
                    .then(|| edge_protocol::NOTIFICATION_SYNC_EXTENSION.to_string()),
            )
            .collect(),
            node_capabilities: vec![
                NodeCapability::InputCaptureV1,
                NodeCapability::InputInjectV1,
                NodeCapability::RoleSwitchV1,
                NodeCapability::ScreenInfoBothSidesV1,
                NodeCapability::AudioCaptureV1,
                NodeCapability::AudioPlaybackV1,
            ],
        }),
    )
    .await?;

    let hello = time::timeout(Duration::from_secs(15), async {
        loop {
            match read_secure_frame(&mut session).await? {
                Frame::Hello(hello) => break Ok(hello),
                Frame::Error(error) => {
                    anyhow::bail!("peer error: {}: {}", error.code, error.message)
                }
                frame => tracing::debug!(?frame, "waiting for peer hello"),
            }
        }
    })
    .await
    .context("timed out waiting for peer hello")??;
    validate_controller_hello(&hello, &peer_fingerprint)?;

    let supports_confirmation = hello
        .extensions
        .iter()
        .any(|extension| extension == PAIRING_CONFIRMATION_EXTENSION);
    if supports_confirmation {
        write_secure_frame(
            &mut session,
            &Frame::Pairing(PairingEvent::Status {
                trusted: locally_trusted,
                armed: pairing_armed,
            }),
        )
        .await?;
        let (peer_trusted, peer_armed) = read_pairing_status(&mut session).await?;
        if !locally_trusted || !peer_trusted {
            if !pairing_armed || !peer_armed {
                write_secure_frame(
                    &mut session,
                    &Frame::Pairing(PairingEvent::Decision { accepted: false }),
                )
                .await
                .ok();
                anyhow::bail!("pairing needs approval on both computers");
            }
            let confirmation = PairingConfirmationInput {
                peer_name: hello.device_name.clone(),
                peer_addr: Some(endpoint.clone()),
                local_fingerprint: identity.fingerprint(),
                peer_fingerprint: peer_fingerprint.clone(),
                verification_code: pairing_code(&identity.fingerprint(), &peer_fingerprint),
                previous_peer_fingerprint: (!config.peer.pinned_fingerprint.is_empty()
                    && config.peer.pinned_fingerprint != peer_fingerprint)
                    .then(|| config.peer.pinned_fingerprint.clone()),
            };
            let accepted = tokio::task::spawn_blocking(move || {
                edge_ui::run_pairing_confirmation(confirmation)
            })
            .await
            .context("Linux pairing confirmation task failed")??;
            write_secure_frame(
                &mut session,
                &Frame::Pairing(PairingEvent::Decision { accepted }),
            )
            .await?;
            if !accepted || !read_pairing_decision(&mut session).await? {
                anyhow::bail!("pairing was not approved on both computers");
            }
            newly_paired = true;
            append_portable_log(
                log_path,
                format!("paired peer {} ({peer_fingerprint})", hello.device_name),
            );
        }
    } else if !locally_trusted {
        anyhow::bail!("peer does not support two-sided pairing confirmation; update it first");
    }

    let local_fingerprint = identity.fingerprint();
    let peer_supports_input_capture = hello
        .node_capabilities
        .contains(&NodeCapability::InputCaptureV1);
    let peer_supports_input_injection = hello
        .node_capabilities
        .contains(&NodeCapability::InputInjectV1);
    let peer_supports_role_switch = hello
        .node_capabilities
        .contains(&NodeCapability::RoleSwitchV1);
    let peer_supports_audio_capture = hello
        .node_capabilities
        .contains(&NodeCapability::AudioCaptureV1);
    let peer_supports_audio_playback = hello
        .node_capabilities
        .contains(&NodeCapability::AudioPlaybackV1);
    let peer_supports_audio_route = hello
        .extensions
        .iter()
        .any(|extension| extension == AUDIO_ROUTE_EXTENSION);
    let role_store = RoleStore::new(default_state_dir().join("role.toml"));
    let persisted = role_store.load().await.unwrap_or_else(|error| {
        tracing::warn!(%error, "failed to read committed role state; using fresh-pair selection");
        None
    });
    let persisted_controller = persisted
        .filter(|role| role.belongs_to(&local_fingerprint, &peer_fingerprint))
        .map(|role| role.controller_fingerprint);
    let selected_controller = persisted_controller.or_else(|| {
        select_initial_controller(
            &local_fingerprint,
            &peer_fingerprint,
            config.preferred_role == Role::Controller,
            InputDirectionCapabilities {
                controller_can_capture: true,
                receiver_can_inject: peer_supports_input_injection,
            },
            InputDirectionCapabilities {
                controller_can_capture: peer_supports_input_capture,
                receiver_can_inject: true,
            },
        )
        .map(str::to_string)
    });
    if let Some(controller) = &selected_controller {
        role_store
            .save(&CommittedRole::new(controller))
            .await
            .context("failed to persist initial controller assignment")?;
    } else {
        role_store.clear().await.ok();
    }
    let initial_role_state = edge_protocol::RoleState {
        controller_fingerprint: selected_controller,
        role_epoch: INITIAL_ROLE_EPOCH,
        transition: edge_protocol::RoleTransitionState::Stable,
        listener_position: peer_position_to_edge(config.layout.listener_position),
        paused: session_paused,
        failure_detail: None,
    };
    write_secure_frame(
        &mut session,
        &Frame::Role(RoleEvent::SessionState(initial_role_state.clone())),
    )
    .await?;

    let requested_output = linux_capture_output(config);
    let local_screen_info = match hyprland_screen_info(requested_output).await {
        Ok(info) => {
            write_secure_frame(&mut session, &Frame::ScreenInfo(info.clone())).await?;
            Some(info)
        }
        Err(error) => {
            tracing::warn!(%error, "failed to query local Linux screen geometry");
            None
        }
    };
    let peer_screen_info = read_initial_peer_screen(&mut session).await?;
    let peer_clipboard = ClipboardPeerFeatures::from_extensions(&hello.extensions);
    Ok(LinuxPeerConnection {
        session,
        newly_paired,
        local_name: config.device_name.clone(),
        local_fingerprint,
        peer_supports_notifications: hello
            .extensions
            .iter()
            .any(|extension| extension == edge_protocol::NOTIFICATION_SYNC_EXTENSION),
        peer_name: hello.device_name,
        peer_fingerprint,
        peer_ip,
        initial_role_state,
        local_screen_info,
        peer_screen_info,
        peer_supports_input_capture,
        peer_supports_input_injection,
        peer_supports_role_switch,
        peer_supports_audio_capture,
        peer_supports_audio_playback,
        peer_supports_audio_route,
        peer_clipboard,
    })
}

#[cfg(target_os = "linux")]
async fn read_initial_peer_screen(
    session: &mut NoiseSession<TcpStream>,
) -> Result<Option<ScreenInfo>> {
    time::timeout(Duration::from_secs(15), async {
        loop {
            match read_secure_frame(session).await? {
                Frame::ScreenInfo(info) => break Ok(Some(info)),
                Frame::Heartbeat(_) => break Ok(None),
                Frame::Error(error) => {
                    anyhow::bail!("peer error: {}: {}", error.code, error.message)
                }
                frame => tracing::debug!(?frame, "waiting for peer screen info"),
            }
        }
    })
    .await
    .context("timed out waiting for peer screen info")?
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn run_linux_controller_session(
    connection: LinuxPeerConnection,
    config: &AppConfig,
    config_path: &Path,
    tray: Option<&ReceiverTrayHandle>,
    tray_commands: &mut Option<mpsc::UnboundedReceiver<TrayCommand>>,
    connector_pause: &AtomicBool,
    log_path: &Path,
    clipboard_changes: Option<ClipboardChanges>,
    mut notification_link: Option<notification_hub::SessionLink>,
    capture: &mut Option<edge_linux_input::PortalCaptureBackend>,
    replaced: &Notify,
) -> Result<ControllerSessionExit> {
    use edge_linux_input::{CaptureEvent, PortalCaptureBackend};

    let LinuxPeerConnection {
        session,
        newly_paired: _,
        local_name,
        local_fingerprint,
        peer_name,
        peer_fingerprint,
        peer_ip,
        initial_role_state,
        local_screen_info,
        peer_screen_info,
        peer_supports_input_capture,
        peer_supports_input_injection,
        peer_supports_role_switch,
        peer_supports_audio_capture,
        peer_supports_audio_playback,
        peer_supports_audio_route,
        peer_clipboard,
        peer_supports_notifications: _,
    } = connection;
    if let Some(info) = &peer_screen_info {
        tracing::info!(
            primary = %info.primary_output,
            outputs = info.outputs.len(),
            "Linux node screen info"
        );
    }

    let edge = initial_role_state.listener_position;
    let injector = ReceiverBackend::from_config(config)
        .context("failed to prepare Linux connector input injection")?;
    let mut coordinator = RoleCoordinator::new(
        local_fingerprint.clone(),
        peer_fingerprint.clone(),
        initial_role_state.controller_fingerprint.clone(),
        initial_role_state.role_epoch,
        edge,
        initial_role_state.paused,
    )?;
    let mut role_epoch = initial_role_state.role_epoch;
    let mut local_is_controller =
        initial_role_state.controller_fingerprint.as_deref() == Some(local_fingerprint.as_str());
    let mut session_paused = initial_role_state.paused;
    let role_switch_available =
        peer_supports_role_switch && peer_supports_input_capture && peer_supports_input_injection;
    let mut input_forwarding_enabled = initial_role_state.controller_fingerprint.is_some();
    let mut initial_capture_failure = None;
    if local_is_controller && peer_supports_input_injection {
        if capture.is_none() {
            match PortalCaptureBackend::preflight(edge).await {
                Ok(backend) => *capture = Some(backend),
                Err(error) => {
                    initial_capture_failure = Some(format!(
                        "Linux controller capture preflight failed: {error}"
                    ));
                }
            }
        }
        if initial_capture_failure.is_none()
            && input_forwarding_enabled
            && !session_paused
            && let Some(backend) = capture.as_ref()
            && let Err(error) = backend.arm().await
        {
            initial_capture_failure =
                Some(format!("failed to arm Linux controller capture: {error}"));
            *capture = None;
        }
    }
    let mut return_watcher = RemoteReturnWatcher::new(local_screen_info.clone());
    let mut input_epoch = InputEpochGate::default();
    let mut pending_readiness: Option<ConnectorRoleReadiness> = None;
    let mut transition_deadline: Option<tokio::time::Instant> = None;
    let role_store = RoleStore::new(default_state_dir().join("role.toml"));
    let mut pending_role_persistence: Option<(u64, String)> = None;
    let audio_route_store = AudioRouteStore::new(default_state_dir().join("audio.toml"));
    let stored_audio_route = audio_route_store
        .load()
        .await
        .context("failed to load committed audio route")?
        .filter(|route| route.belongs_to(&local_fingerprint, &peer_fingerprint));
    let mut audio_source = match stored_audio_route.as_ref() {
        Some(route) => route.source_fingerprint.clone(),
        None => match config.audio.route {
            Some(AudioRoutePreference::Disabled) => None,
            Some(AudioRoutePreference::LocalToPeer) => Some(local_fingerprint.clone()),
            Some(AudioRoutePreference::PeerToLocal) => Some(peer_fingerprint.clone()),
            None if config.audio.enabled => Some(peer_fingerprint.clone()),
            None => None,
        },
    };
    if audio_source.as_deref() == Some(local_fingerprint.as_str())
        && (!peer_supports_audio_playback || !peer_supports_audio_route)
        || audio_source.as_deref() == Some(peer_fingerprint.as_str())
            && !peer_supports_audio_capture
    {
        audio_source = None;
    }
    if stored_audio_route.is_none() {
        let committed = audio_source.clone().map_or_else(
            CommittedAudioRoute::disabled,
            CommittedAudioRoute::from_source,
        );
        audio_route_store.save(&committed).await?;
    }
    let audio_socket = Arc::new(
        UdpSocket::bind(if peer_ip.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        })
        .await?,
    );
    let mut audio_sender: Option<edge_linux_audio::LinuxAudioSender> = None;
    let mut audio_receiver: Option<edge_linux_audio::LinuxAudioReceiver> = None;
    let (audio_start_tx, mut audio_start_rx) = mpsc::unbounded_channel::<AudioStartResult>();
    let mut audio_start_task: Option<AbortOnDropTask> = None;
    let mut audio_start_generation = 0_u64;
    if let Some(tray) = tray {
        tray.input_forwarding(input_forwarding_enabled).await;
        tray.audio_route(
            linux_audio_choice(&audio_source, &local_fingerprint, &peer_fingerprint),
            peer_supports_audio_playback && peer_supports_audio_route,
            peer_supports_audio_capture,
        )
        .await;
        tray.session_paused(session_paused).await;
        tray.role_assignment(
            local_name.clone(),
            peer_name.clone(),
            local_is_controller,
            role_switch_available && !session_paused,
        )
        .await;
    }

    let (reader, mut writer) = SecureFrameSession::new(session).split();
    if let Some(error) = initial_capture_failure {
        if role_switch_available && !session_paused {
            request_connector_control_after_capture_failure(
                &mut writer,
                &peer_fingerprint,
                &peer_name,
                tray,
                log_path,
                error,
            )
            .await?;
        } else {
            let message =
                format!("Linux input capture unavailable ({error}); keeping the session connected");
            tracing::warn!(%message);
            append_portable_log(log_path, &message);
            if let Some(tray) = tray {
                tray.role_failure(message).await;
            }
        }
    }
    send_linux_audio_route(
        &mut writer,
        peer_supports_audio_route,
        &audio_source,
        &peer_fingerprint,
    )
    .await?;
    if audio_source.as_deref() == Some(local_fingerprint.as_str()) && !session_paused {
        send_linux_audio_offer(&mut writer, &audio_socket).await?;
    }
    let mut frame_rx = spawn_controller_reader(reader);
    let mut clipboard_sync = ReceiverClipboardState::new(config, peer_clipboard)
        .await?
        .withholding_phone_content(config, clipboard_changes.as_ref());
    let mut clipboard_read = BackgroundClipboardRead::default();
    let mut clipboard_watcher = clipboard_changes;
    let mut clipboard_send = time::interval(Duration::from_millis(2));
    clipboard_send.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let liveness_config = LivenessConfig::default();
    let mut peer_liveness = LivenessTracker::new(liveness_config, tokio::time::Instant::now());
    let mut watchdog = time::interval(Duration::from_millis(250));
    watchdog.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let heartbeat = time::sleep(liveness_config.heartbeat_interval(false));
    tokio::pin!(heartbeat);
    let mut heartbeat_sequence = 0_u64;
    let mut heartbeat_ping = HeartbeatPing::default();
    let mut input_active = false;
    let mut capture_released_for_liveness = false;

    let outcome: Result<ControllerSessionExit> = async {
        loop {
            if let Some(tray) = tray {
                tray.input_activity(input_forwarding_enabled && !session_paused &&
                    if local_is_controller { input_active } else { input_epoch.accepts_input() }).await;
            }
            if !session_paused && writer.bulk_is_due() && clipboard_sync.outgoing.is_some() {
                clipboard_sync.send_next_image_frame(&mut writer).await?;
                continue;
            }

            tokio::select! {
                biased;
                _ = replaced.notified() => break Ok(ControllerSessionExit::Replaced),
                _ = watchdog.tick() => {
                    if local_is_controller
                        && input_forwarding_enabled
                        && !session_paused
                        && let Some(capture) = capture.as_ref()
                    {
                        capture.keep_alive();
                    }
                    if transition_deadline.is_some_and(|deadline| {
                        tokio::time::Instant::now() >= deadline
                    }) && coordinator.is_transitioning() {
                        transition_deadline = None;
                        pending_readiness = None;
                        let abort = coordinator.abort("peer did not complete role preflight in time")?;
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::Role(RoleEvent::Abort(abort)),
                        )
                        .await
                        .ok();
                        if local_is_controller
                            && input_forwarding_enabled
                            && !session_paused
                        {
                            arm_connector_capture(
                                capture,
                                "failed to re-arm capture after role switch timeout",
                            )
                            .await?;
                        }
                        if let Some(tray) = tray {
                            tray.role_failure("Role switch timed out".to_string()).await;
                        }
                    }
                    match peer_liveness.poll(tokio::time::Instant::now(), input_active) {
                        Some(LivenessEvent::SoftInputTimeout) => {
                            if local_is_controller && capture.is_some() {
                                release_local_capture(capture, log_path, "peer went silent").await;
                                capture_released_for_liveness = true;
                            } else {
                                input_epoch.suspend();
                                injector.all_keys_up().await.ok();
                            }
                            input_active = false;
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::input(role_epoch, InputEvent::AllKeysUp),
                            )
                            .await
                            .ok();
                            tracing::warn!("Linux peer was silent; released active input direction");
                        }
                        Some(LivenessEvent::HardSessionTimeout) => {
                            anyhow::bail!("Linux peer stopped responding for five seconds");
                        }
                        None => {}
                    }
                    if audio_sender.as_ref().is_some_and(|sender| sender.is_finished()) {
                        if let Some(sender) = audio_sender.take() {
                            sender.stop().await.ok();
                        }
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::Audio(AudioControl::State {
                                state: AudioStreamState::Error,
                                detail: Some("Linux audio capture stopped unexpectedly".to_string()),
                            }),
                        ).await.ok();
                    }
                    if audio_receiver.as_ref().is_some_and(|receiver| receiver.is_finished())
                        && let Some(receiver) = audio_receiver.take()
                    {
                        let failure = receiver.failure_reason().await;
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::Audio(AudioControl::State {
                                state: AudioStreamState::Error,
                                detail: Some(failure),
                            }),
                        ).await.ok();
                    }
                }
                _ = &mut heartbeat => {
                    heartbeat_sequence = heartbeat_sequence.wrapping_add(1);
                    write_secure_frame_writer(
                        &mut writer,
                        &Frame::Heartbeat(
                            heartbeat_ping.outgoing(heartbeat_sequence, std::time::Instant::now()),
                        ),
                    )
                    .await?;
                    heartbeat.as_mut().reset(
                        tokio::time::Instant::now()
                            + liveness_config.heartbeat_interval(
                                input_active || coordinator.is_transitioning(),
                            ),
                    );
                }
                event = recv_portal_capture_event(capture) => {
                    match event {
                        Some(CaptureEvent::Activated {
                            edge,
                            normalized_position,
                            ..
                        }) => {
                            if session_paused || !local_is_controller || !input_forwarding_enabled {
                                // Nothing would forward this input, so the
                                // grab must not stay on.
                                append_portable_log(
                                    log_path,
                                    "local input was captured while this computer is not forwarding it; releasing",
                                );
                                release_local_capture(capture, log_path, "unexpected capture activation").await;
                                continue;
                            }
                            input_active = true;
                            tracing::info!(?edge, normalized_position, "local input captured for the peer");
                            append_portable_log(
                                log_path,
                                format!("local input captured for the peer at {edge:?} edge"),
                            );
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::control(
                                    role_epoch,
                                    ControlEvent::EnterRemote {
                                        edge,
                                        normalized_position,
                                    },
                                ),
                            )
                            .await?;
                        }
                        Some(CaptureEvent::Input(event)) => {
                            if session_paused || !local_is_controller || !input_forwarding_enabled {
                                continue;
                            }
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::input(role_epoch, event),
                            )
                            .await?;
                            if let Some(tray) = tray {
                                tray.input_event();
                            }
                        }
                        Some(CaptureEvent::Deactivated) => {
                            input_active = false;
                            tracing::info!("local input returned to this computer");
                            append_portable_log(log_path, "local input returned to this computer");
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::input(role_epoch, InputEvent::AllKeysUp),
                            )
                            .await?;
                        }
                        Some(CaptureEvent::EmergencyReleased) => {
                            input_active = false;
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::input(role_epoch, InputEvent::AllKeysUp),
                            )
                            .await
                            .ok();
                            tracing::info!("Linux emergency release chord restored local input");
                        }
                        Some(CaptureEvent::LayoutChanged { .. }) => {
                            input_active = false;
                            if coordinator.is_transitioning() {
                                let abort = coordinator.abort(
                                    "monitor layout changed during capture preflight",
                                )?;
                                pending_readiness = None;
                                transition_deadline = None;
                                write_secure_frame_writer(
                                    &mut writer,
                                    &Frame::Role(RoleEvent::Abort(abort)),
                                )
                                .await?;
                                if let Some(tray) = tray {
                                    tray.role_switching(false).await;
                                }
                            }
                            if local_is_controller
                                && input_forwarding_enabled
                                && !session_paused
                            {
                                arm_connector_capture(capture,
                                    "monitor layout changed and capture could not be re-armed",
                                ).await?;
                            }
                        }
                        Some(CaptureEvent::BackendFailed(error)) => {
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::input(role_epoch, InputEvent::AllKeysUp),
                            )
                            .await
                            .ok();
                            // The backend object cannot recover once its EIS stream or
                            // portal session has ended. Do not retain it across the next
                            // transport reconnect; doing so creates an endless arm-fail
                            // loop and can leave the compositor pointer captured.
                            *capture = None;
                            input_active = false;
                            if local_is_controller
                                && role_switch_available
                                && !session_paused
                                && !coordinator.is_transitioning()
                            {
                                request_connector_control_after_capture_failure(
                                    &mut writer,
                                    &peer_fingerprint,
                                    &peer_name,
                                    tray,
                                    log_path,
                                    error,
                                )
                                .await?;
                            } else if let Some(tray) = tray {
                                tray.role_failure(format!(
                                    "Linux capture backend failed: {error}"
                                ))
                                .await;
                            }
                        }
                        None if capture.is_some() => {
                            *capture = None;
                            input_active = false;
                            let error = "capture backend stopped unexpectedly";
                            if local_is_controller
                                && role_switch_available
                                && !session_paused
                                && !coordinator.is_transitioning()
                            {
                                request_connector_control_after_capture_failure(
                                    &mut writer,
                                    &peer_fingerprint,
                                    &peer_name,
                                    tray,
                                    log_path,
                                    error,
                                )
                                .await?;
                            } else if let Some(tray) = tray {
                                tray.role_failure(format!("Linux {error}")).await;
                            }
                        }
                        None => {}
                    }
                }
                Some(started) = audio_start_rx.recv(), if audio_start_task.is_some() => {
                    if started.generation != audio_start_generation {
                        if let Ok((_, sender)) = started.result {
                            sender.stop().await.ok();
                        }
                        continue;
                    }
                    audio_start_task = None;
                    match started.result {
                        Ok((destination, sender)) => {
                            audio_sender = Some(sender);
                            append_portable_log(log_path, format!("authenticated peer audio UDP endpoint: {destination}"));
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Audio(AudioControl::State {
                                    state: AudioStreamState::Streaming,
                                    detail: None,
                                }),
                            ).await?;
                        }
                        Err(error) => {
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Audio(AudioControl::State {
                                    state: AudioStreamState::Error,
                                    detail: Some(error),
                                }),
                            ).await?;
                        }
                    }
                }
                command = recv_tray_command(tray_commands) => {
                    match command {
                        TrayCommandEvent::Command(TrayCommand::OpenSettings) => {
                            open_receiver_settings(config_path, log_path);
                        }
                        TrayCommandEvent::Command(TrayCommand::AddPhone) => {
                            open_phone_pairing(config_path, log_path);
                        }
                        TrayCommandEvent::Command(TrayCommand::ToggleInputForwarding) => {
                            if !session_paused
                                && !coordinator.is_transitioning()
                                && coordinator.state().controller_fingerprint.is_some()
                            {
                                input_forwarding_enabled = !input_forwarding_enabled;
                                input_active = false;
                                if local_is_controller {
                                    if input_forwarding_enabled {
                                        arm_connector_capture(
                                            capture,
                                            "failed to arm capture after enabling input forwarding",
                                        )
                                        .await?;
                                    } else {
                                        if let Err(error) = disarm_connector_capture(
                                            capture,
                                            "failed to disarm capture after disabling input forwarding",
                                        )
                                        .await
                                        {
                                            tracing::warn!(%error, "capture disable failed; keeping the peer session connected");
                                            append_portable_log(log_path, format!(
                                                "capture disable failed without disconnecting the peer session: {error:#}"
                                            ));
                                            if let Some(tray) = tray {
                                                tray.role_failure(error.to_string()).await;
                                            }
                                        }
                                    }
                                } else if !input_forwarding_enabled {
                                    injector.all_keys_up().await.ok();
                                }
                                write_secure_frame_writer(
                                    &mut writer,
                                    &Frame::control(
                                        role_epoch,
                                        ControlEvent::SetInputForwarding {
                                            enabled: input_forwarding_enabled,
                                        },
                                    ),
                                )
                                .await?;
                                if let Some(tray) = tray {
                                    tray.input_forwarding(input_forwarding_enabled).await;
                                }
                            }
                        }
                        TrayCommandEvent::Command(TrayCommand::SetController(choice)) => {
                            let requested = match choice {
                                ControllerChoice::Local => local_fingerprint.as_str(),
                                ControllerChoice::Peer => peer_fingerprint.as_str(),
                            };
                            if session_paused || !role_switch_available {
                                tracing::warn!("role switch is unavailable for this peer");
                            } else if coordinator.state().controller_fingerprint.as_deref()
                                != Some(requested)
                                && !coordinator.is_transitioning()
                            {
                                input_epoch.suspend();
                                pending_readiness = begin_connector_role_switch(
                                    requested,
                                    &local_fingerprint,
                                    &mut coordinator,
                                    capture,
                                    &injector,
                                    &mut writer,
                                    edge,
                                    log_path,
                                )
                                .await?;
                                transition_deadline = pending_readiness
                                    .as_ref()
                                    .map(|_| tokio::time::Instant::now() + Duration::from_secs(5));
                                input_active = false;
                                if let Some(tray) = tray {
                                    tray.role_switching(pending_readiness.is_some()).await;
                                }
                            }
                        }
                        TrayCommandEvent::Command(TrayCommand::SetAudio(choice)) => {
                            let requested_source = match choice {
                                tray::AudioChoice::Off => None,
                                tray::AudioChoice::Local if peer_supports_audio_playback && peer_supports_audio_route => Some(local_fingerprint.clone()),
                                tray::AudioChoice::Peer if peer_supports_audio_capture => Some(peer_fingerprint.clone()),
                                _ => {
                                    tracing::warn!(?choice, "requested audio direction is unavailable");
                                    continue;
                                }
                            };
                            audio_source = requested_source;
                            drop(audio_start_task.take());
                            audio_start_generation = audio_start_generation.wrapping_add(1);
                            if let Some(sender) = audio_sender.take() {
                                sender.stop().await.ok();
                            }
                            audio_receiver = None;
                            let committed = audio_source.clone().map_or_else(
                                CommittedAudioRoute::disabled,
                                CommittedAudioRoute::from_source,
                            );
                            audio_route_store.save(&committed).await?;
                            send_linux_audio_route(
                                &mut writer,
                                peer_supports_audio_route,
                                &audio_source,
                                &peer_fingerprint,
                            ).await?;
                            if audio_source.as_deref() == Some(local_fingerprint.as_str()) && !session_paused {
                                send_linux_audio_offer(&mut writer, &audio_socket).await?;
                            }
                            if let Some(tray) = tray {
                                tray.audio_route(
                                    choice,
                                    peer_supports_audio_playback && peer_supports_audio_route,
                                    peer_supports_audio_capture,
                                ).await;
                            }
                        }
                        TrayCommandEvent::Command(TrayCommand::Disconnect) => {
                            if !coordinator.is_transitioning() {
                                coordinator.set_paused(true)?;
                                session_paused = true;
                                connector_pause.store(true, Ordering::Release);
                                release_local_capture(capture, log_path, "pausing the session").await;
                                input_epoch.suspend();
                                injector.all_keys_up().await.ok();
                                drop(audio_start_task.take());
                                audio_start_generation = audio_start_generation.wrapping_add(1);
                                if let Some(sender) = audio_sender.take() {
                                    sender.stop().await.ok();
                                }
                                audio_receiver = None;
                                write_secure_frame_writer(
                                    &mut writer,
                                    &Frame::Audio(AudioControl::Stop {
                                        reason: edge_protocol::AudioStopReason::UserRequest,
                                    }),
                                ).await.ok();
                                write_secure_frame_writer(
                                    &mut writer,
                                    &Frame::Role(RoleEvent::SetPaused { paused: true }),
                                )
                                .await?;
                                if let Some(tray) = tray {
                                    tray.session_paused(true).await;
                                    tray.role_assignment(
                                        local_name.clone(),
                                        peer_name.clone(),
                                        local_is_controller,
                                        false,
                                    )
                                    .await;
                                }
                            }
                        }
                        TrayCommandEvent::Command(TrayCommand::Reconnect) => {
                            coordinator.set_paused(false)?;
                            session_paused = false;
                            connector_pause.store(false, Ordering::Release);
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Role(RoleEvent::SetPaused { paused: false }),
                            )
                            .await?;
                            send_linux_audio_route(
                                &mut writer,
                                peer_supports_audio_route,
                                &audio_source,
                                &peer_fingerprint,
                            ).await?;
                            if audio_source.as_deref() == Some(local_fingerprint.as_str()) {
                                send_linux_audio_offer(&mut writer, &audio_socket).await?;
                            }
                            if local_is_controller
                                && input_forwarding_enabled
                            {
                                arm_connector_capture(
                                    capture,
                                    "failed to re-arm capture after resuming the session",
                                )
                                .await?;
                            }
                            if let Some(tray) = tray {
                                tray.session_paused(false).await;
                                tray.role_assignment(
                                    local_name.clone(),
                                    peer_name.clone(),
                                    local_is_controller,
                                    role_switch_available,
                                )
                                .await;
                            }
                        }
                        TrayCommandEvent::Command(TrayCommand::Quit) => {
                            break Ok(ControllerSessionExit::QuitRequested);
                        }
                        TrayCommandEvent::Command(
                            TrayCommand::ArmPairing,
                        )
                        | TrayCommandEvent::Closed => {}
                    }
                }
                event = recv_clipboard_change(&mut clipboard_watcher) => {
                    match event {
                        ClipboardWatchEvent::Changed => {
                            if !session_paused {
                                clipboard_read.request(
                                    &config.clipboard,
                                    clipboard_sync.apply_generation,
                                );
                            }
                        }
                        ClipboardWatchEvent::Closed => {
                            tracing::warn!("clipboard hub stopped; clipboard sync is off for this session");
                            clipboard_watcher = None;
                        }
                    }
                }
                (read_generation, result) = clipboard_read.finished() => {
                    let Some(result) = accept_background_clipboard_read(
                        &mut clipboard_read,
                        &config.clipboard,
                        clipboard_sync.apply_generation,
                        read_generation,
                        result,
                    ) else {
                        continue;
                    };
                    if session_paused {
                        continue;
                    }
                    let offered = match result {
                        Ok(current) => {
                            clipboard_sync.offer_item(config, &mut writer, current, false).await
                        }
                        Err(error) => Err(error),
                    };
                    match offered {
                        Ok(true) => {
                            if let Some(tray) = tray {
                                tray.clipboard_event();
                            }
                        }
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(%error, "failed to synchronize changed Linux clipboard");
                        }
                    }
                }
                control = return_watcher.next_release() => {
                    if local_is_controller
                        || !input_forwarding_enabled
                        || session_paused
                        || !input_epoch.accepts_input()
                    {
                        return_watcher.retry_release();
                        continue;
                    }
                    return_watcher.disarm();
                    tracing::info!(?control, "real cursor reached return edge");
                    input_epoch.suspend();
                    injector.all_keys_up().await.ok();
                    write_secure_frame_writer(
                        &mut writer,
                        &Frame::control(role_epoch, control),
                    )
                    .await?;
                }
                event = notification_hub::next(&mut notification_link) => {
                    write_secure_frame_writer(&mut writer, &Frame::NotificationSync(event)).await?;
                }
                frame = frame_rx.recv() => {
                    let frame = frame.context("Linux peer frame reader ended")??;
                    peer_liveness.observe_authenticated_frame(tokio::time::Instant::now());
                    if capture_released_for_liveness
                        && local_is_controller
                        && input_forwarding_enabled
                        && !session_paused
                        && !coordinator.is_transitioning()
                    {
                        arm_connector_capture(
                            capture,
                            "failed to re-arm capture after peer recovered",
                        )
                        .await?;
                        capture_released_for_liveness = false;
                        tracing::info!("peer recovered; re-armed Linux edge capture");
                    }
                    writer.record_received(&frame);
                    match frame {
                        Frame::NotificationSync(event) => notification_hub::receive(&mut notification_link, event).await,
                        Frame::Heartbeat(heartbeat) => {
                            if let Some(echo) = heartbeat_ping.incoming(&heartbeat, std::time::Instant::now()) {
                                write_secure_frame_writer(&mut writer, &Frame::Heartbeat(echo)).await?;
                            }
                            if let Some(tray) = tray {
                                tray.peer_round_trip(heartbeat_ping.round_trip());
                            }
                        }
                        Frame::Clipboard(event) => {
                            if !session_paused
                                && clipboard_sync.handle_event(config, &mut writer, event).await?
                                && let Some(tray) = tray
                            {
                                tray.clipboard_event();
                            }
                        }
                        Frame::Input(input)
                            if input.role_epoch == role_epoch
                                && !local_is_controller
                                && input_forwarding_enabled
                            && !session_paused =>
                        {
                            if input.event == InputEvent::AllKeysUp {
                                // AllKeysUp resets held keys/buttons but does not
                                // mean the pointer left this computer. Capture
                                // backends may emit it when a focused window
                                // closes (for example after Ctrl+W).
                                injector.all_keys_up().await?;
                                continue;
                            }
                            if !input_epoch.accepts_input() {
                                continue;
                            }
                            let is_motion = matches!(input.event, InputEvent::PointerMotion { .. });
                            injector.inject(input.event).await?;
                            if is_motion {
                                return_watcher.note_motion();
                            }
                            if let Some(tray) = tray {
                                tray.input_event();
                            }
                        }
                        Frame::Input(input) => {
                            tracing::trace!(
                                role_epoch = input.role_epoch,
                                "ignored input outside the committed receiving epoch"
                            );
                        }
                        Frame::Control(control) if control.role_epoch == role_epoch => {
                            match control.event {
                                ControlEvent::LeaveRemote {
                                    edge,
                                    normalized_position,
                                } if local_is_controller => {
                                    write_secure_frame_writer(
                                        &mut writer,
                                        &Frame::input(role_epoch, InputEvent::AllKeysUp),
                                    )
                                    .await?;
                                    if let Some(capture) = &capture {
                                        let cursor = linux_release_cursor(
                                            local_screen_info.as_ref(),
                                            edge,
                                            normalized_position,
                                        );
                                        capture.release(cursor).await?;
                                    }
                                    input_active = false;
                                }
                                ControlEvent::ReleaseToLocal { .. } if local_is_controller => {
                                    if let Some(capture) = &capture {
                                        capture.release(None).await?;
                                    }
                                    input_active = false;
                                }
                                ControlEvent::EnterRemote { edge, normalized_position }
                                    if !local_is_controller =>
                                {
                                    input_epoch.observe_control(&ControlEvent::EnterRemote {
                                        edge,
                                        normalized_position,
                                    });
                                    return_watcher.record_control(&ControlEvent::EnterRemote {
                                        edge,
                                        normalized_position,
                                    });
                                }
                                ControlEvent::SetInputForwarding { enabled } => {
                                    input_forwarding_enabled = enabled;
                                    input_active = false;
                                    if local_is_controller {
                                        if enabled {
                                            if !session_paused {
                                                arm_connector_capture(
                                                    capture,
                                                    "failed to arm capture after peer enabled input forwarding",
                                                )
                                                .await?;
                                            }
                                        } else {
                                            if let Err(error) = disarm_connector_capture(
                                                capture,
                                                "failed to disarm capture after peer disabled input forwarding",
                                            )
                                            .await
                                            {
                                                tracing::warn!(%error, "peer-requested capture disable failed; keeping the session connected");
                                                append_portable_log(log_path, format!(
                                                    "peer-requested capture disable failed without disconnecting: {error:#}"
                                                ));
                                                if let Some(tray) = tray {
                                                    tray.role_failure(error.to_string()).await;
                                                }
                                            }
                                        }
                                    } else if !enabled {
                                        input_epoch.suspend();
                                        injector.all_keys_up().await.ok();
                                    }
                                    if let Some(tray) = tray {
                                        tray.input_forwarding(enabled).await;
                                    }
                                }
                                _ => {}
                            }
                        }
                        Frame::Control(control) => {
                            tracing::debug!(
                                role_epoch = control.role_epoch,
                                "ignored stale Linux peer control"
                            );
                        }
                        Frame::Role(RoleEvent::Request { controller_fingerprint }) => {
                            if !session_paused
                                && role_switch_available
                                && (controller_fingerprint == local_fingerprint
                                    || controller_fingerprint == peer_fingerprint)
                                && coordinator.state().controller_fingerprint.as_deref()
                                    != Some(controller_fingerprint.as_str())
                                && !coordinator.is_transitioning()
                            {
                                input_epoch.suspend();
                                pending_readiness = begin_connector_role_switch(
                                    &controller_fingerprint,
                                    &local_fingerprint,
                                    &mut coordinator,
                                    capture,
                                    &injector,
                                    &mut writer,
                                    edge,
                                    log_path,
                                )
                                .await?;
                                transition_deadline = pending_readiness
                                    .as_ref()
                                    .map(|_| tokio::time::Instant::now() + Duration::from_secs(5));
                                input_active = false;
                                if let Some(tray) = tray {
                                    tray.role_switching(pending_readiness.is_some()).await;
                                }
                            }
                        }
                        Frame::Role(RoleEvent::Ready {
                            role_epoch: ready_epoch,
                            capture_ready,
                            inject_ready,
                            failure_detail,
                        }) => {
                            let Some(local_ready) = pending_readiness.take() else {
                                tracing::debug!(ready_epoch, "ignored unexpected role readiness");
                                continue;
                            };
                            transition_deadline = None;
                            let readiness_failure = failure_detail
                                .or_else(|| local_ready.failure_detail.clone());
                            let decision = match coordinator.finish_ready(
                                ready_epoch,
                                local_ready.capture_ready,
                                local_ready.inject_ready,
                                capture_ready,
                                inject_ready,
                                readiness_failure,
                            ) {
                                Ok(decision) => decision,
                                Err(edge_runtime::RoleStateError::UnexpectedEpoch { .. }) => {
                                    pending_readiness = Some(local_ready);
                                    transition_deadline = Some(
                                        tokio::time::Instant::now() + Duration::from_secs(5),
                                    );
                                    tracing::debug!(ready_epoch, "ignored stale role readiness");
                                    continue;
                                }
                                Err(error) => return Err(error.into()),
                            };
                            match decision {
                                RoleDecision::Commit(commit) => {
                                    let controller = commit.controller_fingerprint.as_deref()
                                        .context("role commit omitted controller identity")?;
                                    write_secure_frame_writer(
                                        &mut writer,
                                        &Frame::Role(RoleEvent::Commit(commit.clone())),
                                    )
                                    .await?;
                                    pending_role_persistence = Some((
                                        commit.role_epoch,
                                        controller.to_string(),
                                    ));
                                    append_portable_log(
                                        log_path,
                                        format!(
                                            "role epoch {} committed in memory; waiting for peer apply confirmation before persisting {controller}",
                                            commit.role_epoch,
                                        ),
                                    );
                                    role_epoch = commit.role_epoch;
                                    local_is_controller = controller == local_fingerprint;
                                    input_epoch.suspend();
                                    injector.all_keys_up().await.ok();
                                    if local_is_controller
                                        && input_forwarding_enabled
                                        && !session_paused
                                    {
                                        arm_connector_capture(
                                            capture,
                                            "failed to arm capture after role commit",
                                        )
                                        .await?;
                                    }
                                    if let Some(tray) = tray {
                                        tray.role_assignment(
                                            local_name.clone(),
                                            peer_name.clone(),
                                            local_is_controller,
                                            role_switch_available && !session_paused,
                                        )
                                        .await;
                                    }
                                }
                                RoleDecision::Abort(abort) => {
                                    write_secure_frame_writer(
                                        &mut writer,
                                        &Frame::Role(RoleEvent::Abort(abort.clone())),
                                    )
                                    .await?;
                                    if local_is_controller
                                        && input_forwarding_enabled
                                        && !session_paused
                                    {
                                        arm_connector_capture(
                                            capture,
                                            "failed to re-arm capture after aborted role switch",
                                        )
                                        .await?;
                                    }
                                    if let Some(tray) = tray {
                                        tray.role_switching(false).await;
                                        if let Some(detail) = abort.failure_detail {
                                            tray.role_failure(detail).await;
                                        }
                                    }
                                }
                            }
                        }
                        Frame::Role(RoleEvent::Applied { role_epoch: applied_epoch }) => {
                            let Some((expected_epoch, controller)) =
                                pending_role_persistence.take()
                            else {
                                tracing::debug!(applied_epoch, "ignored unexpected role apply confirmation");
                                continue;
                            };
                            if applied_epoch != expected_epoch || applied_epoch != role_epoch {
                                pending_role_persistence = Some((expected_epoch, controller));
                                tracing::debug!(
                                    applied_epoch,
                                    expected_epoch,
                                    "ignored stale role apply confirmation"
                                );
                                continue;
                            }
                            role_store
                                .save(&CommittedRole::new(&controller))
                                .await
                                .context("failed to persist peer-confirmed role handover")?;
                            append_portable_log(
                                log_path,
                                format!(
                                    "peer applied role epoch {applied_epoch}; persisted controller {controller}"
                                ),
                            );
                        }
                        Frame::Error(error) => {
                            anyhow::bail!("Linux peer error: {}: {}", error.code, error.message);
                        }
                        Frame::ScreenInfo(info) => {
                            tracing::info!(primary = %info.primary_output, "updated Linux peer screen info");
                        }
                        Frame::Role(
                            RoleEvent::SessionState(_)
                            | RoleEvent::Prepare(_)
                            | RoleEvent::Commit(_)
                            | RoleEvent::Abort(_),
                        ) => {
                            tracing::warn!("ignored connector-authoritative role message from listener");
                        }
                        Frame::Role(RoleEvent::SetPaused { paused }) => {
                            if coordinator.is_transitioning() {
                                tracing::warn!("ignored pause request during role handover");
                                continue;
                            }
                            coordinator.set_paused(paused)?;
                            session_paused = paused;
                            connector_pause.store(paused, Ordering::Release);
                            if paused {
                                release_local_capture(capture, log_path, "peer paused the session").await;
                                input_epoch.suspend();
                                injector.all_keys_up().await.ok();
                                drop(audio_start_task.take());
                                audio_start_generation = audio_start_generation.wrapping_add(1);
                                if let Some(sender) = audio_sender.take() {
                                    sender.stop().await.ok();
                                }
                                audio_receiver = None;
                            } else if local_is_controller
                                && input_forwarding_enabled
                            {
                                arm_connector_capture(
                                    capture,
                                    "failed to re-arm capture after peer resumed the session",
                                )
                                .await?;
                            }
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Role(RoleEvent::SetPaused { paused }),
                            )
                            .await?;
                            if !paused {
                                send_linux_audio_route(
                                    &mut writer,
                                    peer_supports_audio_route,
                                    &audio_source,
                                    &peer_fingerprint,
                                ).await?;
                                if audio_source.as_deref() == Some(local_fingerprint.as_str()) {
                                    send_linux_audio_offer(&mut writer, &audio_socket).await?;
                                }
                            }
                            if let Some(tray) = tray {
                                tray.session_paused(paused).await;
                                tray.role_assignment(
                                    local_name.clone(),
                                    peer_name.clone(),
                                    local_is_controller,
                                    role_switch_available && !paused,
                                )
                                .await;
                            }
                        }
                        Frame::Audio(AudioControl::RequestRoute { source_fingerprint }) => {
                            let valid = source_fingerprint.as_deref().is_none_or(|source| {
                                source == local_fingerprint && peer_supports_audio_playback && peer_supports_audio_route
                                    || source == peer_fingerprint && peer_supports_audio_capture
                            });
                            if valid {
                                audio_source = source_fingerprint;
                                drop(audio_start_task.take());
                                audio_start_generation = audio_start_generation.wrapping_add(1);
                                if let Some(sender) = audio_sender.take() {
                                    sender.stop().await.ok();
                                }
                                audio_receiver = None;
                                let committed = audio_source.clone().map_or_else(
                                    CommittedAudioRoute::disabled,
                                    CommittedAudioRoute::from_source,
                                );
                                audio_route_store.save(&committed).await?;
                                send_linux_audio_route(
                                    &mut writer,
                                    peer_supports_audio_route,
                                    &audio_source,
                                    &peer_fingerprint,
                                ).await?;
                                if audio_source.as_deref() == Some(local_fingerprint.as_str()) && !session_paused {
                                    send_linux_audio_offer(&mut writer, &audio_socket).await?;
                                }
                                if let Some(tray) = tray {
                                    tray.audio_route(
                                        linux_audio_choice(&audio_source, &local_fingerprint, &peer_fingerprint),
                                        peer_supports_audio_playback && peer_supports_audio_route,
                                        peer_supports_audio_capture,
                                    ).await;
                                }
                            } else {
                                send_linux_audio_route(
                                    &mut writer,
                                    peer_supports_audio_route,
                                    &audio_source,
                                    &peer_fingerprint,
                                ).await?;
                            }
                        }
                        Frame::Audio(AudioControl::Offer { udp_port, codecs }) => {
                            if audio_source.as_deref() != Some(peer_fingerprint.as_str())
                                || !codecs.contains(&AudioCodec::PcmS16Stereo48Khz)
                            {
                                continue;
                            }
                            let secrets = SessionSecrets::generate();
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Audio(AudioControl::Start {
                                    udp_port: audio_socket.local_addr()?.port(),
                                    session_id: secrets.session_id,
                                    session_salt: secrets.session_salt,
                                    session_key: secrets.session_key,
                                    codec: AudioCodec::PcmS16Stereo48Khz,
                                    frame_ms: edge_audio::FRAME_MS,
                                    jitter_target_ms: config.audio.jitter_target_ms as u16,
                                }),
                            ).await?;
                            match edge_linux_audio::LinuxAudioReceiver::start(
                                audio_socket.clone(),
                                std::net::SocketAddr::new(peer_ip, udp_port),
                                secrets,
                                config.audio.jitter_target_ms,
                            ).await {
                                Ok(receiver) => {
                                    audio_receiver = Some(receiver);
                                    write_secure_frame_writer(
                                        &mut writer,
                                        &Frame::Audio(AudioControl::State {
                                            state: AudioStreamState::Streaming,
                                            detail: None,
                                        }),
                                    ).await?;
                                }
                                Err(error) => {
                                    write_secure_frame_writer(
                                        &mut writer,
                                        &Frame::Audio(AudioControl::State {
                                            state: AudioStreamState::Error,
                                            detail: Some(error.to_string()),
                                        }),
                                    ).await?;
                                }
                            }
                        }
                        Frame::Audio(AudioControl::Start {
                            udp_port,
                            session_id,
                            session_salt,
                            session_key,
                            codec,
                            frame_ms,
                            ..
                        }) => {
                            if audio_source.as_deref() != Some(local_fingerprint.as_str())
                                || udp_port == 0
                                || codec != AudioCodec::PcmS16Stereo48Khz
                                || frame_ms != edge_audio::FRAME_MS
                            {
                                continue;
                            }
                            if let Some(sender) = audio_sender.take() {
                                sender.stop().await.ok();
                            }
                            drop(audio_start_task.take());
                            audio_start_generation = audio_start_generation.wrapping_add(1);
                            let generation = audio_start_generation;
                            let secrets = SessionSecrets { session_id, session_salt, session_key };
                            let advertised_destination = std::net::SocketAddr::new(peer_ip, udp_port);
                            let redirect = config.audio.local_playback == AudioLocalPlayback::Redirect;
                            let start_socket = audio_socket.clone();
                            let state_dir = default_state_dir();
                            let result_tx = audio_start_tx.clone();
                            audio_start_task = Some(AbortOnDropTask(tokio::spawn(async move {
                                let result = async {
                                    let cipher = edge_audio::PacketCipher::new(&secrets);
                                    let destination = edge_linux_audio::establish_peer(
                                        &start_socket,
                                        &cipher,
                                        advertised_destination,
                                        peer_ip,
                                        Duration::from_secs(3),
                                    ).await?;
                                    let sender = edge_linux_audio::LinuxAudioSender::start(
                                        start_socket,
                                        destination,
                                        secrets,
                                        &state_dir,
                                        redirect,
                                    ).await?;
                                    Ok::<_, anyhow::Error>((destination, sender))
                                }.await.map_err(|error| format!("{error:#}"));
                                let _ = result_tx.send(AudioStartResult { generation, result });
                            })));
                        }
                        Frame::Audio(AudioControl::Stop { .. }) => {
                            drop(audio_start_task.take());
                            audio_start_generation = audio_start_generation.wrapping_add(1);
                            if let Some(sender) = audio_sender.take() {
                                sender.stop().await.ok();
                            }
                            audio_receiver = None;
                        }
                        Frame::Audio(AudioControl::SetEnabled { enabled }) => {
                            audio_source = enabled.then(|| peer_fingerprint.clone());
                            drop(audio_start_task.take());
                            audio_start_generation = audio_start_generation.wrapping_add(1);
                            if let Some(sender) = audio_sender.take() {
                                sender.stop().await.ok();
                            }
                            audio_receiver = None;
                            let committed = audio_source.clone().map_or_else(
                                CommittedAudioRoute::disabled,
                                CommittedAudioRoute::from_source,
                            );
                            audio_route_store.save(&committed).await?;
                            send_linux_audio_route(
                                &mut writer,
                                peer_supports_audio_route,
                                &audio_source,
                                &peer_fingerprint,
                            ).await?;
                            if let Some(tray) = tray {
                                tray.audio_route(
                                    linux_audio_choice(&audio_source, &local_fingerprint, &peer_fingerprint),
                                    peer_supports_audio_playback && peer_supports_audio_route,
                                    peer_supports_audio_capture,
                                ).await;
                            }
                        }
                        Frame::Audio(
                            AudioControl::SetRoute { .. }
                            | AudioControl::State { .. }
                        ) => {}
                        Frame::Hello(_) | Frame::Pairing(_) | Frame::Phone(_) | Frame::Notification(_) => {}
                    }
                }
                _ = clipboard_send.tick(), if !session_paused && clipboard_sync.outgoing.is_some() => {
                    clipboard_sync.send_next_image_frame(&mut writer).await?;
                }
            }
        }
    }
    .await;

    write_secure_frame_writer(
        &mut writer,
        &Frame::input(role_epoch, InputEvent::AllKeysUp),
    )
    .await
    .ok();
    release_local_capture(capture, log_path, "session ended").await;
    drop(audio_start_task.take());
    if let Some(sender) = audio_sender.take() {
        sender.stop().await.ok();
    }
    drop(audio_receiver.take());
    injector.all_keys_up().await.ok();
    outcome
}

#[cfg(target_os = "linux")]
async fn arm_connector_capture(
    capture: &mut Option<edge_linux_input::PortalCaptureBackend>,
    context: &'static str,
) -> Result<()> {
    let Some(backend) = capture.as_ref() else {
        anyhow::bail!("{context}: capture backend is unavailable");
    };
    if let Err(error) = backend.arm().await {
        // Portal command errors (including InvalidSession) do not necessarily
        // close the backend task, so channel liveness alone cannot tell us that
        // this object is unusable. Drop it and preflight a new session after the
        // transport reconnects.
        *capture = None;
        return Err(anyhow::Error::new(error).context(context));
    }
    Ok(())
}

/// Gives local keyboard and pointer input back to the compositor.
///
/// Release/disable failures used to be discarded, which could leave the
/// compositor grabbing all local input with nothing consuming it. When either
/// step fails the capture session is closed instead, which makes the portal
/// tear the grab down; the next session preflights a fresh one.
#[cfg(target_os = "linux")]
async fn release_local_capture(
    capture: &mut Option<edge_linux_input::PortalCaptureBackend>,
    log_path: &Path,
    context: &str,
) {
    let Some(backend) = capture.as_ref() else {
        return;
    };
    let released = backend.release(None).await;
    let disarmed = backend.disarm().await;
    if let Err(error) = released.and(disarmed) {
        let message = format!(
            "{context}: could not release local input ({error}); closing the capture session to restore it"
        );
        tracing::warn!(%message);
        append_portable_log(log_path, &message);
        if let Some(backend) = capture.take() {
            backend.close().await;
        }
        append_portable_log(log_path, format!("{context}: capture session closed"));
    }
}

#[cfg(target_os = "linux")]
async fn disarm_connector_capture(
    capture: &mut Option<edge_linux_input::PortalCaptureBackend>,
    context: &'static str,
) -> Result<()> {
    let Some(backend) = capture.as_ref() else {
        return Ok(());
    };
    if let Err(error) = backend.disarm().await {
        *capture = None;
        return Err(anyhow::Error::new(error).context(context));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
struct ConnectorRoleReadiness {
    capture_ready: bool,
    inject_ready: bool,
    failure_detail: Option<String>,
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn begin_connector_role_switch(
    requested_controller: &str,
    local_fingerprint: &str,
    coordinator: &mut RoleCoordinator,
    capture: &mut Option<edge_linux_input::PortalCaptureBackend>,
    injector: &ReceiverBackend,
    writer: &mut ScheduledNoiseWriter,
    local_exit_edge: Edge,
    log_path: &Path,
) -> Result<Option<ConnectorRoleReadiness>> {
    let old_local_controller =
        coordinator.state().controller_fingerprint.as_deref() == Some(local_fingerprint);
    if old_local_controller {
        release_local_capture(capture, log_path, "handing control to the peer").await;
        write_secure_frame_writer(
            writer,
            &Frame::input(coordinator.state().role_epoch, InputEvent::AllKeysUp),
        )
        .await
        .ok();
    } else {
        injector.all_keys_up().await.ok();
    }

    let prepare = coordinator.prepare(requested_controller)?;
    write_secure_frame_writer(writer, &Frame::Role(RoleEvent::Prepare(prepare))).await?;

    let mut readiness = ConnectorRoleReadiness {
        capture_ready: true,
        inject_ready: true,
        failure_detail: None,
    };
    if requested_controller == local_fingerprint && capture.is_none() {
        match edge_linux_input::PortalCaptureBackend::preflight(local_exit_edge).await {
            Ok(backend) => *capture = Some(backend),
            Err(error) => {
                readiness.capture_ready = false;
                readiness.failure_detail = Some(format!("capture preflight failed: {error}"));
            }
        }
    }
    Ok(Some(readiness))
}

#[cfg(target_os = "linux")]
fn linux_audio_choice(
    source: &Option<String>,
    local_fingerprint: &str,
    peer_fingerprint: &str,
) -> tray::AudioChoice {
    match source.as_deref() {
        Some(source) if source == local_fingerprint => tray::AudioChoice::Local,
        Some(source) if source == peer_fingerprint => tray::AudioChoice::Peer,
        _ => tray::AudioChoice::Off,
    }
}

#[cfg(target_os = "linux")]
async fn send_linux_audio_offer(
    writer: &mut ScheduledNoiseWriter,
    socket: &UdpSocket,
) -> Result<()> {
    write_secure_frame_writer(
        writer,
        &Frame::Audio(AudioControl::Offer {
            udp_port: socket.local_addr()?.port(),
            codecs: vec![AudioCodec::PcmS16Stereo48Khz],
        }),
    )
    .await
}

#[cfg(target_os = "linux")]
async fn send_linux_audio_route(
    writer: &mut ScheduledNoiseWriter,
    peer_supports_route: bool,
    source: &Option<String>,
    peer_fingerprint: &str,
) -> Result<()> {
    let control = if peer_supports_route {
        AudioControl::SetRoute {
            source_fingerprint: source.clone(),
        }
    } else {
        AudioControl::SetEnabled {
            enabled: source.as_deref() == Some(peer_fingerprint),
        }
    };
    write_secure_frame_writer(writer, &Frame::Audio(control)).await
}

#[cfg(target_os = "linux")]
async fn recv_portal_capture_event(
    capture: &mut Option<edge_linux_input::PortalCaptureBackend>,
) -> Option<edge_linux_input::CaptureEvent> {
    match capture {
        Some(capture) => capture.next_event().await,
        None => future::pending().await,
    }
}

#[cfg(target_os = "linux")]
async fn request_connector_control_after_capture_failure(
    writer: &mut ScheduledNoiseWriter,
    connector_fingerprint: &str,
    connector_name: &str,
    tray: Option<&ReceiverTrayHandle>,
    log_path: &Path,
    detail: impl std::fmt::Display,
) -> Result<()> {
    let message = format!(
        "Linux input capture unavailable ({detail}); returning control to {connector_name}"
    );
    tracing::warn!(%message);
    append_portable_log(log_path, &message);
    write_secure_frame_writer(
        writer,
        &Frame::Role(RoleEvent::Request {
            controller_fingerprint: connector_fingerprint.to_string(),
        }),
    )
    .await?;
    if let Some(tray) = tray {
        tray.role_failure(message).await;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn linux_release_cursor(
    screen_info: Option<&ScreenInfo>,
    edge: Edge,
    normalized_position: f32,
) -> Option<(f64, f64)> {
    let info = screen_info?;
    let output = info
        .outputs
        .iter()
        .find(|output| output.name == info.primary_output)
        .or_else(|| info.outputs.first())?;
    let point = local_restore_point(
        edge,
        normalized_position,
        Rect {
            x: f64::from(output.x),
            y: f64::from(output.y),
            width: output.width,
            height: output.height,
        },
        3.0,
    );
    Some((point.x, point.y))
}

#[cfg(any(target_os = "linux", test))]
fn linux_capture_output(config: &AppConfig) -> &str {
    if config.input.capture.output.trim().is_empty() {
        config.input.inject.output.as_str()
    } else {
        config.input.capture.output.as_str()
    }
}

#[cfg(any(target_os = "linux", test))]
fn peer_position_to_edge(position: edge_common::PeerPosition) -> Edge {
    match position {
        edge_common::PeerPosition::Left => Edge::Left,
        edge_common::PeerPosition::Right => Edge::Right,
        edge_common::PeerPosition::Top => Edge::Top,
        edge_common::PeerPosition::Bottom => Edge::Bottom,
    }
}

fn edge_to_peer_position(edge: Edge) -> edge_common::PeerPosition {
    match edge {
        Edge::Left => edge_common::PeerPosition::Left,
        Edge::Right => edge_common::PeerPosition::Right,
        Edge::Top => edge_common::PeerPosition::Top,
        Edge::Bottom => edge_common::PeerPosition::Bottom,
    }
}

/// The computer that dialled sets the layout for the session, as where this
/// computer sits from its side. Saving it from this side means the screens
/// line up the same way when this computer is the one that dials.
async fn remember_peer_position(config_path: &Path, listener_position: Edge) {
    let position = edge_to_peer_position(opposite_edge(listener_position));
    let mut config = match AppConfig::load(config_path).await {
        Ok(config) if config.layout.listener_position != position => config,
        Ok(_) => return,
        Err(error) => {
            tracing::warn!(%error, "couldn't read the config to save the screen layout");
            return;
        }
    };
    config.layout.listener_position = position;
    if let Err(error) = config.save(config_path).await {
        tracing::warn!(%error, "couldn't save the screen layout");
    }
}

fn opposite_edge(edge: Edge) -> Edge {
    match edge {
        Edge::Left => Edge::Right,
        Edge::Right => Edge::Left,
        Edge::Top => Edge::Bottom,
        Edge::Bottom => Edge::Top,
    }
}

async fn run_node(
    config: AppConfig,
    config_path: PathBuf,
    initial_pairing_armed: bool,
    backend: ReceiverBackend,
    enable_tray: bool,
    log_path: PathBuf,
) -> Result<()> {
    let state_dir = default_state_dir();
    let identity = IdentityKey::load_or_create(state_dir.join("identity.toml"))
        .await
        .context("failed to load receiver identity")?;
    let mut pins = PinStore::load_or_default(state_dir.join("pins.toml"))
        .await
        .context("failed to load pin store")?;

    let listen = config
        .listen
        .clone()
        .unwrap_or_else(|| "0.0.0.0:42420".to_string());
    let listener = TcpListener::bind(&listen)
        .await
        .with_context(|| format!("failed to bind {listen}"))?;
    let listen_addr = listener
        .local_addr()
        .context("failed to read the listen address")?;

    // Every node accepts computers and phones that dial it, and dials the
    // computer it has an address for.
    let dial_endpoint = (!config.peer.host.trim().is_empty())
        .then(|| format!("{}:{}", config.peer.host.trim(), config.peer.port));
    let (tray, mut tray_commands) = if enable_tray {
        match ReceiverTrayHandle::spawn(
            match &dial_endpoint {
                Some(endpoint) => format!("Listen: {listen} · dial: {endpoint}"),
                None => format!("Listen: {listen}"),
            },
            backend.label().to_string(),
            initial_pairing_armed,
        )
        .await
        {
            Ok((tray, commands)) => {
                tray.listening().await;
                (Some(tray), Some(commands))
            }
            Err(err) => {
                tracing::warn!(%err, "failed to start tray status item");
                append_portable_log(
                    &log_path,
                    format!("failed to start tray status item: {err:#}"),
                );
                (None, None)
            }
        }
    } else {
        (None, None)
    };

    tracing::info!(
        listen,
        fingerprint = %identity.fingerprint(),
        pairing_armed = initial_pairing_armed,
        "receiver listening"
    );
    append_portable_log(
        &log_path,
        format!(
            "receiver listening on {listen}; fingerprint={}; pairing_armed={initial_pairing_armed}",
            identity.fingerprint(),
        ),
    );

    let mut acceptor = Acceptor::spawn(listener, identity.clone(), log_path.clone());
    let clipboard_hub = config.clipboard.enabled.then(ClipboardHub::spawn);
    let notification_service = notification_hub::NotificationHub::start(
        &config.notifications,
        &identity.fingerprint(),
        &config.device_name,
        &state_dir.join("notifications"),
    )
    .await;
    let mut notification_error = None;
    let notification_service = match notification_service {
        Ok(service) => service,
        Err(error) => {
            notification_error = Some(format!("{error:#}"));
            tracing::warn!(%error, "notification synchronization unavailable");
            append_portable_log(
                &log_path,
                format!("notification synchronization unavailable: {error:#}"),
            );
            None
        }
    };
    let notification_hub = notification_service.as_ref().map(|service| &service.hub);
    let pins_path = state_dir.join("pins.toml");
    let connected_notification_peer = Arc::new(std::sync::Mutex::new(None));
    let (mut phones, _control) = start_phone_sessions(
        &config,
        &identity,
        listen_addr,
        clipboard_hub.as_ref(),
        tray.as_ref(),
        &log_path,
        notification_setup::NotificationControl {
            identity: identity.fingerprint(),
            coordinator: config.notifications.coordinator_fingerprint.clone(),
            configured_peer: (!config.peer.pinned_fingerprint.is_empty()).then(|| {
                edge_ui::NotificationComputer {
                    name: config.peer.name.clone(),
                    fingerprint: config.peer.pinned_fingerprint.clone(),
                }
            }),
            hub: notification_hub.cloned(),
            error: notification_error,
            connected: connected_notification_peer.clone(),
        },
        &config_path,
    )
    .await;
    // A newer connection from the connected peer, waiting for its session to end.
    let mut replacement: Option<IncomingPeer> = None;
    let mut connection_enabled = true;
    let mut pairing_armed = initial_pairing_armed;
    let local_fingerprint = identity.fingerprint();
    // First run with an address goes straight to the two-sided confirmation.
    if dial_endpoint.is_some() && paired_computer_keys(&pins, &config).is_empty() && !pairing_armed
    {
        pairing_armed = true;
        if let Some(tray) = &tray {
            tray.pairing_armed(true).await;
        }
    }
    let connector_pause = AtomicBool::new(false);
    let mut dial_at = dial_endpoint.as_ref().map(|_| {
        time::Instant::now()
            + dial_delay(
                &local_fingerprint,
                &paired_computer_keys(&pins, &config),
                Duration::ZERO,
            )
    });
    let mut dialing: Option<DialAttempt<'_>> = None;
    // Set by a version mismatch; cleared by Reconnect or Pair.
    let mut dial_blocked = false;
    let mut last_dial_error: Option<String> = None;
    // Keep one compositor capture session across transport reconnects. Creating a
    // fresh portal session for every short network interruption is wasteful and
    // triggers session leaks in affected xdg-desktop-portal-hyprland releases.
    #[cfg(target_os = "linux")]
    let mut capture: Option<edge_linux_input::PortalCaptureBackend> = None;
    loop {
        if let Ok(mut peer) = connected_notification_peer.lock() {
            *peer = None;
        }
        if dial_at.is_none()
            && dialing.is_none()
            && !dial_blocked
            && connection_enabled
            && dial_endpoint.is_some()
        {
            dial_at = Some(
                time::Instant::now()
                    + dial_delay(
                        &local_fingerprint,
                        &paired_computer_keys(&pins, &config),
                        DIAL_RETRY,
                    ),
            );
        }
        let may_dial = dial_endpoint.is_some()
            && connection_enabled
            && !dial_blocked
            && dialing.is_none()
            && (pairing_armed || !paired_computer_keys(&pins, &config).is_empty());
        let incoming = if let Some(peer) = replacement.take() {
            peer
        } else {
            tokio::select! {
                command = recv_tray_command(&mut tray_commands) => {
                    match command {
                        TrayCommandEvent::Command(TrayCommand::OpenSettings) => {
                            open_receiver_settings(&config_path, &log_path);
                        }
                        TrayCommandEvent::Command(TrayCommand::AddPhone) => {
                            open_phone_pairing(&config_path, &log_path);
                        }
                        TrayCommandEvent::Command(TrayCommand::ArmPairing) => {
                            pairing_armed = true;
                            dial_blocked = false;
                            dial_at = dial_endpoint.as_ref().map(|_| time::Instant::now());
                            if let Some(tray) = &tray {
                                tray.pairing_armed(true).await;
                                tray.listening().await;
                            }
                            tracing::info!("pairing armed from tray");
                            append_portable_log(
                                &log_path,
                                "pairing armed; waiting for confirmation on both computers",
                            );
                        }
                        TrayCommandEvent::Command(TrayCommand::Quit) => {
                            tracing::info!("quit requested from tray");
                            append_portable_log(&log_path, "quit requested from tray");
                            break;
                        }
                        TrayCommandEvent::Command(TrayCommand::Disconnect) => {
                            connection_enabled = false;
                            dialing = None;
                            dial_at = None;
                            if let Some(tray) = &tray {
                                tray.disconnected_by_user().await;
                            }
                        }
                        TrayCommandEvent::Command(TrayCommand::Reconnect) => {
                            connection_enabled = true;
                            dial_blocked = false;
                            dial_at = dial_endpoint.as_ref().map(|_| time::Instant::now());
                            if let Some(tray) = &tray {
                                tray.listening().await;
                            }
                            tracing::info!("reconnect requested from tray");
                            append_portable_log(&log_path, "reconnect requested from tray");
                        }
                        TrayCommandEvent::Command(TrayCommand::SetAudio(_)) => {
                            tracing::info!("audio route ignored while no peer is connected");
                        }
                        TrayCommandEvent::Command(TrayCommand::ToggleInputForwarding) => {
                            tracing::info!(
                                "input forwarding toggle ignored while no controller is connected"
                            );
                        }
                        TrayCommandEvent::Command(TrayCommand::SetController(_)) => {
                            tracing::info!("role selection ignored while no peer is connected");
                        }
                        TrayCommandEvent::Closed => {
                            tracing::warn!("tray command channel closed; continuing without tray commands");
                            append_portable_log(
                                &log_path,
                                "tray command channel closed; continuing without tray commands",
                            );
                        }
                    }
                    continue;
                }
                request = phones.next_request() => {
                    phones.handle_request(request, &mut pins, &pins_path).await;
                    continue;
                }
                event = acceptor.recv() => match event {
                    Some(AcceptEvent::Peer(peer)) => {
                        if dialing.is_some() && !phone::is_phone_hello(&peer.hello) {
                            // Both computers dialled at once. Each side keeps
                            // the connection dialled by the lower key.
                            if keep_own_dial(&local_fingerprint, &peer.fingerprint) {
                                reject_peer(
                                    *peer,
                                    DUPLICATE_SESSION,
                                    "both computers connected at once; keeping the other connection",
                                    &log_path,
                                );
                                continue;
                            }
                            dialing = None;
                        }
                        *peer
                    }
                    Some(AcceptEvent::Failed(message)) => {
                        if let Some(tray) = &tray {
                            tray.error(message).await;
                        }
                        continue;
                    }
                    None => anyhow::bail!("connection acceptor stopped"),
                },
                _ = sleep_until_due(dial_at), if may_dial => {
                    dial_at = None;
                    let paired = paired_computer_keys(&pins, &config);
                    let paused = connector_pause.load(Ordering::Acquire);
                    let (config, config_path, identity, log_path) =
                        (&config, &config_path, &identity, &log_path);
                    dialing = Some(Box::pin(async move {
                        // Fresh from disk: accepting a session may have
                        // updated the saved screen layout since startup.
                        let config = AppConfig::load(config_path)
                            .await
                            .unwrap_or_else(|_| config.clone());
                        connect_linux_peer(&config, identity, &paired, pairing_armed, paused, log_path)
                            .await
                    }));
                    continue;
                }
                result = finish_dial(&mut dialing), if dialing.is_some() => {
                    dialing = None;
                    let endpoint = dial_endpoint.as_deref().unwrap_or_default();
                    let connection = match result {
                        Ok(connection) => connection,
                        Err(error) => {
                            let message = error.to_string();
                            if last_dial_error.as_deref() != Some(message.as_str()) {
                                append_portable_log(
                                    &log_path,
                                    format!("connecting to {endpoint} failed: {error:#}"),
                                );
                                last_dial_error = Some(message.clone());
                            }
                            dial_at = match dial_failure(&message) {
                                DialFailure::Unreachable => {
                                    Some(time::Instant::now() + DIAL_UNREACHABLE_RETRY)
                                }
                                DialFailure::Duplicate => None,
                                DialFailure::UpgradeRequired => {
                                    dial_blocked = true;
                                    None
                                }
                                DialFailure::Other => None,
                            };
                            if matches!(
                                dial_failure(&message),
                                DialFailure::UpgradeRequired | DialFailure::Other
                            ) && let Some(tray) = &tray
                            {
                                tray.error(message).await;
                            }
                            continue;
                        }
                    };
                    last_dial_error = None;
                    let peer_name = connection.peer_name.clone();
                    let peer_fingerprint = connection.peer_fingerprint.clone();
                    if let Some(hub) = notification_hub {
                        hub.set_peer_name(&peer_fingerprint, &peer_name);
                    }
                    if connection.newly_paired {
                        pins.pin(peer_name.clone(), peer_fingerprint.clone());
                        pins.save(&pins_path).await?;
                    }
                    if let Ok(mut current) = connected_notification_peer.lock() {
                        *current = Some(edge_ui::NotificationComputer { name: peer_name.clone(), fingerprint: peer_fingerprint.clone() });
                    }
                    pairing_armed = false;
                    if let Some(tray) = &tray {
                        tray.pairing_armed(false).await;
                        tray.connected(peer_name.clone()).await;
                    }
                    let replaced = Notify::new();
                    let exit = {
                        let notification_link = notification_hub.and_then(|hub| hub.link(&connection.peer_fingerprint, connection.peer_supports_notifications).map(notification_hub::SessionLink::spawn));
                        let session = run_linux_controller_session(
                            connection,
                            &config,
                            &config_path,
                            tray.as_ref(),
                            &mut tray_commands,
                            &connector_pause,
                            &log_path,
                            clipboard_hub.as_ref().map(ClipboardHub::subscribe),
                            notification_link,
                            &mut capture,
                            &replaced,
                        );
                        tokio::pin!(session);
                        let mut acceptor_open = true;
                        loop {
                            tokio::select! {
                                exit = &mut session => break exit,
                                request = phones.next_request() => {
                                    phones.handle_request(request, &mut pins, &pins_path).await;
                                }
                                event = acceptor.recv(), if acceptor_open => match event {
                                    Some(AcceptEvent::Peer(peer)) if phone::is_phone_hello(&peer.hello) => {
                                        start_phone(&mut phones, *peer, &pins);
                                    }
                                    Some(AcceptEvent::Peer(peer))
                                        if peer.fingerprint == peer_fingerprint
                                            && !keep_own_dial(&local_fingerprint, &peer_fingerprint) =>
                                    {
                                        replaced.notify_one();
                                        replacement = Some(*peer);
                                    }
                                    Some(AcceptEvent::Peer(peer)) => {
                                        let (code, message) = if peer.fingerprint == peer_fingerprint {
                                            (
                                                DUPLICATE_SESSION,
                                                "both computers connected at once; keeping the other connection",
                                            )
                                        } else {
                                            ("receiver_busy", "this computer is already connected to another computer")
                                        };
                                        reject_peer(*peer, code, message, &log_path);
                                    }
                                    Some(AcceptEvent::Failed(_)) => {}
                                    None => acceptor_open = false,
                                },
                            }
                        }
                    };
                    match exit {
                        Ok(ControllerSessionExit::QuitRequested) => break,
                        Ok(ControllerSessionExit::Replaced) => {}
                        Ok(ControllerSessionExit::DisconnectRequested) => {
                            connection_enabled = false;
                            dial_at = None;
                            if let Some(tray) = &tray {
                                tray.disconnected_by_user().await;
                            }
                        }
                        Err(error) => {
                            append_portable_log(
                                &log_path,
                                format!("session with {peer_name} ended: {error:#}"),
                            );
                            if let Some(tray) = &tray {
                                tray.disconnected(Some(error.to_string())).await;
                            }
                        }
                    }
                    continue;
                }
            }
        };
        // Phones are always accepted; the tray's Disconnect is about PC peers.
        if phone::is_phone_hello(&incoming.hello) {
            start_phone(&mut phones, incoming, &pins);
            continue;
        }
        if !connection_enabled {
            reject_peer(
                incoming,
                "receiver_disconnected",
                "the other computer is disconnected from its tray",
                &log_path,
            );
            continue;
        }
        let IncomingPeer {
            mut session,
            addr,
            fingerprint: peer_fingerprint,
            hello,
        } = incoming;
        if pins.is_phone_key(&peer_fingerprint) {
            let message = "this key is paired as a phone; it can't connect as a computer";
            reject_pairing(&mut session, "key_is_phone", message).await;
            tracing::warn!(%addr, "rejected a phone key connecting as a computer");
            append_portable_log(
                &log_path,
                format!("rejected {} ({addr}): {message}", hello.device_name),
            );
            continue;
        }

        let pin_status = pins.status(&hello.device_name, &peer_fingerprint);
        let controller_trusted = pin_status.is_trusted();
        let session_pairing_armed = pairing_armed || matches!(pin_status, PinStatus::Unknown);
        let controller_supports_pairing_confirmation = hello
            .extensions
            .iter()
            .any(|extension| extension == PAIRING_CONFIRMATION_EXTENSION);

        if let Err(error) = write_secure_frame(
            &mut session,
            &Frame::Hello(Hello {
                protocol_version: PROTOCOL_VERSION,
                device_name: config.device_name.clone(),
                role: config.preferred_role,
                public_key_fingerprint: identity.fingerprint(),
                capabilities: Vec::new(),
                extensions: vec![
                    CLIPBOARD_IMAGE_EXTENSION.to_string(),
                    CLIPBOARD_TEXT_CHUNKS_EXTENSION.to_string(),
                    INPUT_TOGGLE_EXTENSION.to_string(),
                    PAIRING_CONFIRMATION_EXTENSION.to_string(),
                    AUDIO_ROUTE_EXTENSION.to_string(),
                ]
                .into_iter()
                .chain(
                    config
                        .notifications
                        .enabled
                        .then(|| edge_protocol::NOTIFICATION_SYNC_EXTENSION.to_string()),
                )
                .collect(),
                node_capabilities: vec![
                    NodeCapability::InputCaptureV1,
                    NodeCapability::InputInjectV1,
                    NodeCapability::RoleSwitchV1,
                    NodeCapability::ScreenInfoBothSidesV1,
                    NodeCapability::AudioCaptureV1,
                    NodeCapability::AudioPlaybackV1,
                ],
            }),
        )
        .await
        {
            log_peer_write_failure(&log_path, addr, &error);
            continue;
        }

        if controller_supports_pairing_confirmation {
            if let Err(error) = write_secure_frame(
                &mut session,
                &Frame::Pairing(PairingEvent::Status {
                    trusted: controller_trusted,
                    armed: session_pairing_armed,
                }),
            )
            .await
            {
                log_peer_write_failure(&log_path, addr, &error);
                continue;
            }
            let (peer_trusted, peer_armed) = match read_pairing_status(&mut session).await {
                Ok(status) => status,
                Err(error) => {
                    if let Some(tray) = &tray {
                        tray.error(error.to_string()).await;
                    }
                    append_portable_log(
                        &log_path,
                        format!("failed pairing status exchange: {error:#}"),
                    );
                    continue;
                }
            };
            if !controller_trusted || !peer_trusted {
                if !session_pairing_armed || !peer_armed {
                    let message = "the saved peer identity changed; choose 'Pair or replace peer...' on both computers";
                    reject_pairing(&mut session, "pairing_not_armed", message).await;
                    if let Some(tray) = &tray {
                        tray.error(message.to_string()).await;
                    }
                    append_portable_log(&log_path, message);
                    continue;
                }

                let confirmation = PairingConfirmationInput {
                    peer_name: hello.device_name.clone(),
                    peer_addr: Some(addr.to_string()),
                    local_fingerprint: identity.fingerprint(),
                    peer_fingerprint: peer_fingerprint.clone(),
                    verification_code: pairing_code(&identity.fingerprint(), &peer_fingerprint),
                    previous_peer_fingerprint: match &pin_status {
                        PinStatus::Changed { expected } => Some(expected.clone()),
                        PinStatus::Trusted | PinStatus::Unknown => None,
                    },
                };
                let accepted = match tokio::task::spawn_blocking(move || {
                    edge_ui::run_pairing_confirmation(confirmation)
                })
                .await
                {
                    Ok(Ok(accepted)) => accepted,
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "pairing confirmation window failed");
                        false
                    }
                    Err(error) => {
                        tracing::warn!(%error, "pairing confirmation task failed");
                        false
                    }
                };
                if let Err(error) = write_secure_frame(
                    &mut session,
                    &Frame::Pairing(PairingEvent::Decision { accepted }),
                )
                .await
                {
                    log_peer_write_failure(&log_path, addr, &error);
                    continue;
                }
                let peer_accepted = if accepted {
                    read_pairing_decision(&mut session).await.unwrap_or(false)
                } else {
                    false
                };
                pairing_armed = false;
                if let Some(tray) = &tray {
                    tray.pairing_armed(false).await;
                }
                if !accepted || !peer_accepted {
                    let message = if accepted {
                        "pairing was declined on the peer"
                    } else {
                        "pairing was cancelled on this computer"
                    };
                    if let Some(tray) = &tray {
                        tray.error(message.to_string()).await;
                    }
                    append_portable_log(&log_path, message);
                    continue;
                }

                pins.pin(hello.device_name.clone(), peer_fingerprint.clone());
                pins.save(&pins_path).await?;
                tracing::info!(fingerprint = %peer_fingerprint, "paired peer after two-sided confirmation");
                append_portable_log(
                    &log_path,
                    format!(
                        "paired peer {} ({peer_fingerprint}) after confirmation on both computers",
                        hello.device_name
                    ),
                );
            }
        } else if !controller_trusted {
            let message = "peer does not support two-sided pairing confirmation; update it first";
            reject_pairing(&mut session, "pairing_update_required", message).await;
            if let Some(tray) = &tray {
                tray.error(message.to_string()).await;
            }
            append_portable_log(&log_path, message);
            continue;
        }

        if pairing_armed {
            pairing_armed = false;
            if let Some(tray) = &tray {
                tray.pairing_armed(false).await;
            }
        }

        if let Ok(mut current) = connected_notification_peer.lock() {
            *current = Some(edge_ui::NotificationComputer {
                name: hello.device_name.clone(),
                fingerprint: peer_fingerprint.clone(),
            });
        }
        if let Some(hub) = notification_hub {
            hub.set_peer_name(&peer_fingerprint, &hello.device_name);
        }
        if let Some(tray) = &tray {
            tray.connected(hello.device_name.clone()).await;
        }
        let controller_supports_audio_playback = hello
            .node_capabilities
            .contains(&NodeCapability::AudioPlaybackV1);
        let controller_supports_audio_capture = hello
            .node_capabilities
            .contains(&NodeCapability::AudioCaptureV1);
        let controller_supports_audio_route = hello
            .extensions
            .iter()
            .any(|extension| extension == AUDIO_ROUTE_EXTENSION);
        let controller_supports_input_capture = hello
            .node_capabilities
            .contains(&NodeCapability::InputCaptureV1);
        let controller_supports_input_injection = hello
            .node_capabilities
            .contains(&NodeCapability::InputInjectV1);
        let controller_supports_role_switch = hello
            .node_capabilities
            .contains(&NodeCapability::RoleSwitchV1);
        let controller_supports_input_toggle = hello
            .extensions
            .iter()
            .any(|extension| extension == INPUT_TOGGLE_EXTENSION);
        let controller_clipboard = ClipboardPeerFeatures::from_extensions(&hello.extensions);
        if let Some(tray) = &tray {
            tray.audio_route(
                tray::AudioChoice::Off,
                controller_supports_audio_playback,
                controller_supports_audio_capture && controller_supports_audio_route,
            )
            .await;
        }

        let requested_monitor = config.input.inject.output.as_str();
        let screen_info = match hyprland_screen_info(requested_monitor).await {
            Ok(info) => {
                if let Err(error) =
                    write_secure_frame(&mut session, &Frame::ScreenInfo(info.clone())).await
                {
                    log_peer_write_failure(&log_path, addr, &error);
                    continue;
                }
                Some(info)
            }
            Err(err) => {
                tracing::warn!(%err, "failed to query Hyprland monitor geometry");
                None
            }
        };

        let audio_bind = if addr.ip().is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        let audio_socket = Arc::new(
            UdpSocket::bind(audio_bind)
                .await
                .context("failed to bind Linux audio UDP socket")?,
        );

        let replaced = Notify::new();
        let local_fingerprint = identity.fingerprint();
        // Scoped so the session future releases `capture` before cleanup below.
        let exit = {
            let controller = handle_controller(
                session,
                &config,
                &config_path,
                &backend,
                tray.as_ref(),
                &mut tray_commands,
                &log_path,
                screen_info,
                audio_socket,
                addr.ip(),
                controller_supports_audio_playback,
                controller_supports_audio_capture,
                controller_supports_audio_route,
                controller_supports_input_toggle,
                controller_clipboard,
                controller_supports_input_capture,
                controller_supports_input_injection,
                controller_supports_role_switch,
                &peer_fingerprint,
                &local_fingerprint,
                &hello.device_name,
                &replaced,
                clipboard_hub.as_ref().map(ClipboardHub::subscribe),
                notification_hub.and_then(|hub| {
                    hub.link(
                        &peer_fingerprint,
                        hello.extensions.iter().any(|extension| {
                            extension == edge_protocol::NOTIFICATION_SYNC_EXTENSION
                        }),
                    )
                    .map(notification_hub::SessionLink::spawn)
                }),
                #[cfg(target_os = "linux")]
                &mut capture,
            );
            tokio::pin!(controller);
            let mut acceptor_open = true;
            loop {
                tokio::select! {
                    exit = &mut controller => break exit,
                    request = phones.next_request() => {
                        phones.handle_request(request, &mut pins, &pins_path).await;
                    }
                    event = acceptor.recv(), if acceptor_open => match event {
                        Some(AcceptEvent::Peer(peer)) if phone::is_phone_hello(&peer.hello) => {
                            start_phone(&mut phones, *peer, &pins);
                        }
                        Some(AcceptEvent::Peer(peer)) => {
                            if let Some(peer) = peer_while_connected(
                                &hello.device_name,
                                &peer_fingerprint,
                                *peer,
                                &log_path,
                            ) {
                                replaced.notify_one();
                                replacement = Some(peer);
                            }
                        }
                        // Already logged; the tray keeps showing the live session.
                        Some(AcceptEvent::Failed(_)) => {}
                        None => acceptor_open = false,
                    },
                }
            }
        };
        match exit {
            Ok(ControllerSessionExit::Replaced) => {
                tracing::info!("controller session replaced by a newer connection");
                append_portable_log(
                    &log_path,
                    "controller session replaced by a newer connection",
                );
            }
            Ok(ControllerSessionExit::QuitRequested) => {
                tracing::info!("quit requested from tray");
                append_portable_log(&log_path, "quit requested from tray");
                break;
            }
            Ok(ControllerSessionExit::DisconnectRequested) => {
                connection_enabled = false;
                replacement = None;
                if let Some(tray) = &tray {
                    tray.disconnected_by_user().await;
                }
                tracing::info!("disconnect requested from tray");
                append_portable_log(&log_path, "disconnect requested from tray");
            }
            Err(err) => {
                if let Some(tray) = &tray {
                    tray.disconnected(Some(err.to_string())).await;
                }
                tracing::warn!(%err, "controller session ended");
                append_portable_log(&log_path, format!("controller session ended: {err:#}"));
            }
        }
        #[cfg(target_os = "linux")]
        release_local_capture(&mut capture, &log_path, "controller session ended").await;
        backend.all_keys_up().await.ok();
    }

    backend.all_keys_up().await.ok();
    if let Some(tray) = &tray {
        tray.shutdown().await;
    }
    append_portable_log(&log_path, "receiver shutdown complete");
    Ok(())
}

fn configure_controller_socket(stream: &TcpStream) -> Result<()> {
    stream
        .set_nodelay(true)
        .context("failed to enable TCP_NODELAY")?;
    #[cfg(target_os = "linux")]
    SockRef::from(stream)
        .set_tcp_user_timeout(Some(CONTROLLER_STALL_TIMEOUT))
        .context("failed to set TCP_USER_TIMEOUT")?;
    let _ = stream;
    Ok(())
}

fn install_receiver_panic_log(log_path: PathBuf) {
    std::panic::set_hook(Box::new(move |panic_info| {
        append_portable_log(&log_path, format!("receiver panic: {panic_info}"));
    }));
}

/// Past this size the log moves to `<name>.1`, replacing the previous one.
const PORTABLE_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;

fn append_portable_log(path: &Path, message: impl AsRef<str>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > PORTABLE_LOG_MAX_BYTES) {
        let mut rotated = path.as_os_str().to_owned();
        rotated.push(".1");
        let _ = std::fs::rename(path, rotated);
    }

    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(
            file,
            "{} {}",
            utc_timestamp(SystemTime::now()),
            message.as_ref()
        );
    }
}

/// `2026-10-13T12:34:56.789Z`.
fn utc_timestamp(time: SystemTime) -> String {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since_epoch.as_secs();
    let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
    let of_day = seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60,
        since_epoch.subsec_millis()
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's
/// algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// During the migration the tray opens hyprKvm instead of the egui windows
/// only when asked to with `EDGE_KVM_DESKTOP_UI=hyprkvm`, and only if the
/// `hyprkvm` executable sits next to this one. A second launch of hyprKvm
/// routes its running window rather than opening another.
fn open_hyprkvm(route: &str, config_path: &Path, log_path: &Path) -> bool {
    if std::env::var("EDGE_KVM_DESKTOP_UI").as_deref() != Ok("hyprkvm") {
        return false;
    }
    let Some(ui) = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("hyprkvm")))
        .filter(|ui| ui.is_file())
    else {
        append_portable_log(
            log_path,
            "EDGE_KVM_DESKTOP_UI=hyprkvm but hyprkvm isn't next to the receiver; using the old windows",
        );
        return false;
    };
    match Command::new(&ui)
        .arg("--route")
        .arg(route)
        .arg("--config")
        .arg(config_path)
        .spawn()
    {
        Ok(mut child) => {
            // Reap it; a second launch exits as soon as it hands over.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(error) => {
            append_portable_log(
                log_path,
                format!(
                    "failed to start {}: {error}; using the old windows",
                    ui.display()
                ),
            );
            false
        }
    }
}

fn open_receiver_settings(config_path: &Path, log_path: &Path) {
    if open_hyprkvm("home", config_path, log_path) {
        return;
    }
    let parent = std::process::id().to_string();
    spawn_window_process(
        &SETTINGS_PROCESS_OPEN,
        "settings",
        &[
            "--settings".as_ref(),
            "--settings-parent-pid".as_ref(),
            parent.as_ref(),
            "--config".as_ref(),
            config_path.as_os_str(),
        ],
        log_path,
    );
}

/// The phone pairing QR code, in a window of its own.
fn open_phone_pairing(config_path: &Path, log_path: &Path) {
    if open_hyprkvm("pair-phone", config_path, log_path) {
        return;
    }
    spawn_window_process(
        &PHONE_PAIRING_PROCESS_OPEN,
        "phone pairing",
        &["--add-phone".as_ref()],
        log_path,
    );
}

/// Runs a window as a child process, at most one of each at a time.
fn spawn_window_process(
    open: &'static AtomicBool,
    what: &str,
    args: &[&std::ffi::OsStr],
    log_path: &Path,
) {
    if open.swap(true, Ordering::AcqRel) {
        return;
    }

    append_portable_log(log_path, format!("opening {what} window"));
    let executable = match std::env::current_exe() {
        Ok(executable) => executable,
        Err(err) => {
            open.store(false, Ordering::Release);
            tracing::warn!(%err, "failed to locate receiver executable for {what} window");
            append_portable_log(
                log_path,
                format!("failed to locate receiver executable for {what} window: {err}"),
            );
            return;
        }
    };

    match Command::new(executable).args(args).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
                open.store(false, Ordering::Release);
            });
        }
        Err(err) => {
            open.store(false, Ordering::Release);
            tracing::warn!(%err, "failed to start {what} process");
            append_portable_log(log_path, format!("failed to start {what} process: {err}"));
        }
    }
}

async fn restart_after_settings(
    parent_pid: u32,
    config_path: &Path,
    log_path: &Path,
) -> Result<()> {
    append_portable_log(log_path, "settings saved; restarting node");
    let service_managed = std::env::var_os("EDGE_KVM_SERVICE_MANAGED").is_some();
    let signal = if service_managed {
        libc::SIGHUP
    } else {
        libc::SIGTERM
    };
    let result = unsafe { libc::kill(parent_pid as libc::pid_t, signal) };
    if result != 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to stop node after saving settings");
    }

    // A service manager will replace the stopped main process. Do not race it
    // by launching a second unmanaged copy from the settings helper.
    if service_managed {
        return Ok(());
    }

    let parent_process = PathBuf::from(format!("/proc/{parent_pid}"));
    for _ in 0..50 {
        if !parent_process.exists() {
            let executable = std::env::current_exe().context("failed to locate node executable")?;
            Command::new(executable)
                .arg("--config")
                .arg(config_path)
                .spawn()
                .context("failed to restart node after saving settings")?;
            return Ok(());
        }
        time::sleep(Duration::from_millis(100)).await;
    }

    anyhow::bail!("node did not stop within five seconds after saving settings")
}

enum ControllerSessionExit {
    QuitRequested,
    DisconnectRequested,
    /// A newer connection from the same peer took over.
    Replaced,
}

/// Phone sessions, their control socket and desktop notifications. Both ends
/// of a computer link accept phones, so this serves the waiting receiver and
/// the connector alike.
#[allow(clippy::too_many_arguments)]
async fn start_phone_sessions(
    config: &AppConfig,
    identity: &IdentityKey,
    listen_addr: std::net::SocketAddr,
    clipboard_hub: Option<&ClipboardHub>,
    tray: Option<&ReceiverTrayHandle>,
    log_path: &Path,
    notifications: notification_setup::NotificationControl,
    config_path: &Path,
) -> (PhoneSessions, Option<AbortOnDropTask>) {
    let mut phones = PhoneSessions::new(
        LocalHello {
            device_name: config.device_name.clone(),
            role: config.preferred_role,
            fingerprint: identity.fingerprint(),
        },
        listen_addr,
        log_path.to_path_buf(),
        clipboard_hub.map(|hub| phone::ClipboardSource {
            config: Arc::new(config.clone()),
            changes: hub.subscribe(),
        }),
    );
    phones.set_notification_hub(notifications.hub.clone());
    // The watcher itself starts when a phone first subscribes.
    let art_fetcher = if config.media.fetch_remote_artwork {
        match media_art_fetch::ArtFetcher::new() {
            Ok(fetcher) => Some(fetcher),
            Err(error) => {
                tracing::warn!(%error, "network artwork unavailable");
                None
            }
        }
    } else {
        None
    };
    phones.set_media_hub(media_hub::MediaHub::new(art_fetcher));
    if config.files.enabled {
        let hub = files_hub::FilesHub::new(files_hub::FilesSettings::from_config(
            &config.files,
            &config.device_name,
            &edge_common::default_state_dir(),
        ));
        // A phone's offer that waits for an answer opens hyprKvm's popup.
        let (ui_config, ui_log) = (config_path.to_path_buf(), log_path.to_path_buf());
        hub.on_ask(Arc::new(move || {
            open_hyprkvm("files", &ui_config, &ui_log);
        }));
        phones.set_files_hub(hub);
    }
    if notifications.hub.is_some()
        && let Some(shell) = notification_setup::detect_shell()
        && std::fs::read_to_string(&shell)
            .is_ok_and(|text| text.contains("    EdgeNotificationBridge {"))
        && !notification_setup::integration_installed(
            &shell,
            &edge_common::default_state_dir().join("notifications/bridge.sock"),
        )
        && let Err(error) = notification_setup::install_bridge(
            &shell,
            &edge_common::default_state_dir().join("notifications/bridge.sock"),
        )
    {
        tracing::warn!(%error, "couldn't refresh the installed Quickshell notification bridge");
    }
    if let Some(tray) = tray {
        phones.set_tray(tray.clone()).await;
    }
    let control = control::spawn_server(
        phones.requests(),
        tray.cloned(),
        log_path,
        notifications,
        config_path,
    )
    .await;
    match control::socket_path() {
        Some(control) => {
            let icons = control.with_file_name("phone-icons");
            match notifications::FreedesktopNotifications::connect(icons).await {
                Ok(desktop) => phones.set_desktop_notifications(desktop),
                Err(error) => append_portable_log(
                    log_path,
                    format!("phone notifications unavailable: {error:#}"),
                ),
            }
        }
        None => append_portable_log(
            log_path,
            "no runtime directory; phone notifications unavailable",
        ),
    }
    (phones, control)
}

/// A computer's own dial in progress.
type DialAttempt<'a> = std::pin::Pin<Box<dyn Future<Output = Result<LinuxPeerConnection>> + 'a>>;

/// Sent when both computers dial each other at once and this connection
/// is the one dropped.
const DUPLICATE_SESSION: &str = "duplicate_session";
const DIAL_RETRY: Duration = Duration::from_secs(2);
/// How much later a node dials a computer whose key sorts below its own, so
/// that computer's dial usually arrives first and nothing has to be dropped.
const DIAL_DEFER: Duration = Duration::from_secs(3);
/// Slower retries while nothing answers at the address, which is normal
/// when the other computer can only dial (the Windows app) or is off.
const DIAL_UNREACHABLE_RETRY: Duration = Duration::from_secs(30);

/// When both computers dial each other at once, each keeps the connection
/// dialled by the computer with the lower key, so both keep the same one.
fn keep_own_dial(local_fingerprint: &str, peer_fingerprint: &str) -> bool {
    local_fingerprint < peer_fingerprint
}

fn dial_delay(local_fingerprint: &str, paired: &[String], base: Duration) -> Duration {
    if paired
        .iter()
        .all(|peer| keep_own_dial(local_fingerprint, peer))
    {
        base
    } else {
        base + DIAL_DEFER
    }
}

/// Keys of every paired computer: the pin store, plus the single peer that
/// older dialling configs pinned in the config file.
fn paired_computer_keys(pins: &PinStore, config: &AppConfig) -> Vec<String> {
    let mut keys: Vec<String> = pins
        .peers
        .values()
        .map(|pinned| pinned.fingerprint.clone())
        .collect();
    let legacy = &config.peer.pinned_fingerprint;
    if !legacy.is_empty() && !keys.contains(legacy) {
        keys.push(legacy.clone());
    }
    keys
}

#[derive(Debug, PartialEq, Eq)]
enum DialFailure {
    /// Nothing answered; try again slowly.
    Unreachable,
    /// The other computer kept its own connection to this one.
    Duplicate,
    UpgradeRequired,
    Other,
}

fn dial_failure(message: &str) -> DialFailure {
    if message.contains("Upgrade the other computer") {
        DialFailure::UpgradeRequired
    } else if message.contains(DUPLICATE_SESSION) {
        DialFailure::Duplicate
    } else if message.starts_with("failed to connect to") || message.starts_with("connection to ") {
        DialFailure::Unreachable
    } else {
        DialFailure::Other
    }
}

async fn sleep_until_due(at: Option<time::Instant>) {
    match at {
        Some(at) => time::sleep_until(at).await,
        None => future::pending().await,
    }
}

async fn finish_dial(dialing: &mut Option<DialAttempt<'_>>) -> Result<LinuxPeerConnection> {
    match dialing {
        Some(attempt) => attempt.await,
        None => future::pending().await,
    }
}

fn start_phone(phones: &mut PhoneSessions, peer: IncomingPeer, pins: &PinStore) {
    phones.start(
        peer.session,
        peer.addr,
        peer.hello.device_name,
        peer.fingerprint,
        &peer.hello.extensions,
        pins,
    );
}

/// Turns a peer away with an error it can show, without blocking the caller.
fn reject_peer(mut peer: IncomingPeer, code: &'static str, message: &'static str, log_path: &Path) {
    tracing::warn!(addr = %peer.addr, peer = %peer.hello.device_name, code, "rejected peer");
    append_portable_log(
        log_path,
        format!(
            "rejected {} ({}): {message}",
            peer.hello.device_name, peer.addr
        ),
    );
    tokio::spawn(async move {
        reject_pairing(&mut peer.session, code, message).await;
    });
}

/// A peer that goes away while being set up only ends its own connection, not
/// the receiver.
fn log_peer_write_failure(log_path: &Path, addr: std::net::SocketAddr, error: &anyhow::Error) {
    tracing::warn!(%error, %addr, "peer disconnected during setup");
    append_portable_log(
        log_path,
        format!("peer {addr} disconnected during setup: {error:#}"),
    );
}

/// Whether a new connection comes from the peer already connected. Only that
/// peer may take over a live session, which recovers a dropped connection
/// without waiting for the old socket to time out. The new connection still
/// goes through the usual pin checks.
fn is_connected_peer(
    connected_name: &str,
    connected_fingerprint: &str,
    name: &str,
    fingerprint: &str,
) -> bool {
    name == connected_name && fingerprint == connected_fingerprint
}

/// Handles a peer that connects while a controller session is live. Returns
/// the peer if it should replace that session; anyone else is told the
/// receiver is busy.
fn peer_while_connected(
    connected_name: &str,
    connected_fingerprint: &str,
    peer: IncomingPeer,
    log_path: &Path,
) -> Option<IncomingPeer> {
    if is_connected_peer(
        connected_name,
        connected_fingerprint,
        &peer.hello.device_name,
        &peer.fingerprint,
    ) {
        tracing::info!(addr = %peer.addr, "newer connection from the connected peer; replacing its session");
        append_portable_log(
            log_path,
            format!(
                "newer connection from {} ({}); replacing its session",
                peer.hello.device_name, peer.addr
            ),
        );
        return Some(peer);
    }
    reject_peer(
        peer,
        "receiver_busy",
        "this receiver is already connected to another computer",
        log_path,
    );
    None
}

struct AbortOnDropTask(JoinHandle<()>);

impl Drop for AbortOnDropTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct AudioStartResult {
    generation: u64,
    result: std::result::Result<(std::net::SocketAddr, edge_linux_audio::LinuxAudioSender), String>,
}

enum ClipboardWatchEvent {
    Changed,
    Closed,
}

async fn recv_clipboard_change(changes: &mut Option<ClipboardChanges>) -> ClipboardWatchEvent {
    match changes {
        Some(changes) => {
            if changes.changed().await {
                ClipboardWatchEvent::Changed
            } else {
                ClipboardWatchEvent::Closed
            }
        }
        None => future::pending().await,
    }
}

fn validate_controller_hello(hello: &Hello, noise_fingerprint: &str) -> Result<()> {
    if hello.protocol_version != PROTOCOL_VERSION {
        anyhow::bail!(
            "Upgrade the other computer: peer protocol version {} is incompatible with {}",
            hello.protocol_version,
            PROTOCOL_VERSION
        );
    }
    if hello.public_key_fingerprint != noise_fingerprint {
        anyhow::bail!("peer hello fingerprint does not match its encrypted identity");
    }
    Ok(())
}

async fn reject_pairing(session: &mut NoiseSession<TcpStream>, code: &str, message: &str) {
    write_secure_frame(
        session,
        &Frame::Error(RemoteError {
            code: code.to_string(),
            message: message.to_string(),
        }),
    )
    .await
    .ok();
}

async fn read_pairing_status(session: &mut NoiseSession<TcpStream>) -> Result<(bool, bool)> {
    match time::timeout(Duration::from_secs(15), read_secure_frame(session)).await {
        Ok(Ok(Frame::Pairing(PairingEvent::Status { trusted, armed }))) => Ok((trusted, armed)),
        Ok(Ok(Frame::Error(error))) => {
            anyhow::bail!("peer error: {}: {}", error.code, error.message)
        }
        Ok(Ok(frame)) => anyhow::bail!("expected peer pairing status, got {frame:?}"),
        Ok(Err(error)) => Err(error).context("failed to read peer pairing status"),
        Err(_) => anyhow::bail!("timed out waiting for peer pairing status"),
    }
}

async fn read_pairing_decision(session: &mut NoiseSession<TcpStream>) -> Result<bool> {
    match time::timeout(Duration::from_secs(120), read_secure_frame(session)).await {
        Ok(Ok(Frame::Pairing(PairingEvent::Decision { accepted }))) => Ok(accepted),
        Ok(Ok(Frame::Error(error))) => {
            anyhow::bail!("peer error: {}: {}", error.code, error.message)
        }
        Ok(Ok(frame)) => anyhow::bail!("expected peer pairing decision, got {frame:?}"),
        Ok(Err(error)) => Err(error).context("failed to read peer pairing decision"),
        Err(_) => anyhow::bail!("timed out waiting for pairing confirmation on the peer"),
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn handle_controller(
    session: NoiseSession<TcpStream>,
    config: &AppConfig,
    config_path: &Path,
    backend: &ReceiverBackend,
    tray: Option<&ReceiverTrayHandle>,
    tray_commands: &mut Option<mpsc::UnboundedReceiver<TrayCommand>>,
    log_path: &Path,
    screen_info: Option<ScreenInfo>,
    audio_socket: Arc<UdpSocket>,
    controller_ip: std::net::IpAddr,
    controller_supports_audio_playback: bool,
    controller_supports_audio_capture: bool,
    controller_supports_audio_route: bool,
    controller_supports_input_toggle: bool,
    controller_clipboard: ClipboardPeerFeatures,
    controller_supports_input_capture: bool,
    controller_supports_input_injection: bool,
    controller_supports_role_switch: bool,
    controller_fingerprint: &str,
    local_fingerprint: &str,
    controller_name: &str,
    replaced: &Notify,
    clipboard_changes: Option<ClipboardChanges>,
    mut notification_link: Option<notification_hub::SessionLink>,
    capture: &mut Option<edge_linux_input::PortalCaptureBackend>,
) -> Result<ControllerSessionExit> {
    use edge_linux_input::{CaptureEvent, PortalCaptureBackend};

    let mut heartbeat_sequence = 0_u64;
    let mut heartbeat_ping = HeartbeatPing::default();
    let liveness_config = LivenessConfig::default();
    let heartbeat = time::sleep(liveness_config.heartbeat_interval(false));
    tokio::pin!(heartbeat);
    let mut connection_watchdog = time::interval(Duration::from_millis(250));
    connection_watchdog.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut controller_liveness =
        LivenessTracker::new(liveness_config, tokio::time::Instant::now());
    let mut input_epoch = InputEpochGate::default();
    let mut status_log = time::interval(STATUS_LOG_INTERVAL);
    let mut stats = ReceiverInputStats::default();
    let mut logged_stats = None;
    let (reader, mut writer) = SecureFrameSession::new(session).split();
    let mut frame_rx = spawn_controller_reader(reader);
    let mut return_watcher = RemoteReturnWatcher::new(screen_info.clone());
    let mut clipboard_sync = ReceiverClipboardState::new(config, controller_clipboard)
        .await?
        .withholding_phone_content(config, clipboard_changes.as_ref());
    let mut clipboard_read = BackgroundClipboardRead::default();
    let mut clipboard_send = time::interval(Duration::from_millis(2));
    clipboard_send.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut clipboard_watcher = clipboard_changes;
    let mut audio_sender: Option<edge_linux_audio::LinuxAudioSender> = None;
    let mut audio_receiver: Option<edge_linux_audio::LinuxAudioReceiver> = None;
    let (audio_start_tx, mut audio_start_rx) = mpsc::unbounded_channel::<AudioStartResult>();
    let mut audio_start_task: Option<AbortOnDropTask> = None;
    let mut audio_start_generation = 0_u64;
    let mut audio_source: Option<String> = None;
    let mut input_forwarding_enabled = true;
    let mut session_paused = false;
    let mut role_epoch = INITIAL_ROLE_EPOCH;
    let role_switch_available = controller_supports_role_switch
        && controller_supports_input_capture
        && controller_supports_input_injection;
    let mut current_role_state = edge_protocol::RoleState {
        controller_fingerprint: Some(controller_fingerprint.to_string()),
        role_epoch,
        transition: edge_protocol::RoleTransitionState::Stable,
        listener_position: peer_position_to_edge(config.layout.listener_position),
        paused: false,
        failure_detail: None,
    };
    let mut local_is_controller = false;
    let mut capture_input_active = false;
    let mut prepared_role: Option<edge_protocol::RoleState> = None;
    let mut role_request_deadline: Option<tokio::time::Instant> = None;
    let role_store = RoleStore::new(default_state_dir().join("role.toml"));
    if let Some(tray) = tray {
        tray.input_forwarding(true).await;
        tray.audio_route(
            tray::AudioChoice::Off,
            controller_supports_audio_playback,
            controller_supports_audio_capture && controller_supports_audio_route,
        )
        .await;
    }

    loop {
        if let Some(tray) = tray {
            tray.input_activity(
                input_forwarding_enabled
                    && !session_paused
                    && if local_is_controller {
                        capture_input_active
                    } else {
                        input_epoch.accepts_input()
                    },
            )
            .await;
        }
        if !session_paused && writer.bulk_is_due() && clipboard_sync.outgoing.is_some() {
            match clipboard_sync.send_next_image_frame(&mut writer).await {
                Ok(true) => {
                    tracing::info!("completed Linux clipboard image transfer to controller");
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, "failed to send Linux clipboard image chunk");
                    clipboard_sync.outgoing = None;
                }
            }
            continue;
        }

        tokio::select! {
            biased;
            _ = connection_watchdog.tick() => {
                if local_is_controller
                    && input_forwarding_enabled
                    && !session_paused
                    && let Some(capture) = capture.as_ref()
                {
                    capture.keep_alive();
                }
                if role_request_deadline.is_some_and(|deadline| {
                    tokio::time::Instant::now() >= deadline
                }) {
                    role_request_deadline = None;
                    prepared_role = None;
                    if local_is_controller
                        && input_forwarding_enabled
                        && !session_paused
                        && let Some(capture) = &capture
                    {
                        capture.arm().await.ok();
                    }
                    if let Some(tray) = tray {
                        tray.role_assignment(
                            config.device_name.clone(),
                            controller_name.to_string(),
                            local_is_controller,
                            role_switch_available && !session_paused,
                        )
                        .await;
                    }
                    tracing::warn!("role request timed out; retained committed assignment");
                }
                let input_active = if local_is_controller {
                    capture_input_active
                } else {
                    input_epoch.accepts_input()
                };
                match controller_liveness.poll(tokio::time::Instant::now(), input_active) {
                    Some(LivenessEvent::SoftInputTimeout) => {
                        capture_input_active = false;
                        input_epoch.suspend();
                        backend.all_keys_up().await.ok();
                        if let Some(capture) = &capture {
                            capture.release(None).await.ok();
                        }
                        tracing::warn!("peer was silent for one second; released injected input and suspended its input epoch");
                        append_portable_log(log_path, "peer liveness soft timeout; released injected input and suspended stale frames");
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::control(role_epoch, ControlEvent::ReleaseToLocal {
                                reason: ReleaseReason::HeartbeatTimeout,
                            }),
                        )
                        .await
                        .ok();
                    }
                    Some(LivenessEvent::HardSessionTimeout) => {
                        anyhow::bail!(
                            "peer stopped responding for {:?}; closing session",
                            controller_liveness.elapsed(tokio::time::Instant::now())
                        );
                    }
                    None => {}
                }
            }
            event = recv_portal_capture_event(capture) => {
                match event {
                    Some(CaptureEvent::Activated { edge, normalized_position, .. })
                        if local_is_controller && input_forwarding_enabled && !session_paused =>
                    {
                        capture_input_active = true;
                        tracing::info!(?edge, normalized_position, "local input captured for the peer");
                        append_portable_log(
                            log_path,
                            format!("local input captured for the peer at {edge:?} edge"),
                        );
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::control(role_epoch, ControlEvent::EnterRemote {
                                edge,
                                normalized_position,
                            }),
                        )
                        .await?;
                    }
                    Some(CaptureEvent::Input(event))
                        if local_is_controller && input_forwarding_enabled && !session_paused =>
                    {
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::input(role_epoch, event),
                        )
                        .await?;
                        if let Some(tray) = tray {
                            tray.input_event();
                        }
                    }
                    Some(CaptureEvent::Activated { .. }) => {
                        // Nothing would forward this input, so the grab must
                        // not stay on.
                        append_portable_log(
                            log_path,
                            "local input was captured while this computer is not forwarding it; releasing",
                        );
                        release_local_capture(capture, log_path, "unexpected capture activation").await;
                    }
                    Some(CaptureEvent::Deactivated | CaptureEvent::EmergencyReleased) => {
                        capture_input_active = false;
                        tracing::info!("local input returned to this computer");
                        append_portable_log(log_path, "local input returned to this computer");
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::input(role_epoch, InputEvent::AllKeysUp),
                        )
                        .await
                        .ok();
                    }
                    Some(CaptureEvent::LayoutChanged { .. }) => {
                        capture_input_active = false;
                        if let Some(prepared) = prepared_role.take() {
                            role_request_deadline = None;
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Role(RoleEvent::Ready {
                                    role_epoch: prepared.role_epoch,
                                    capture_ready: false,
                                    inject_ready: true,
                                    failure_detail: Some(
                                        "monitor layout changed during capture preflight".to_string(),
                                    ),
                                }),
                            )
                            .await
                            .ok();
                        } else if local_is_controller
                            && input_forwarding_enabled
                            && !session_paused
                            && let Some(capture) = &capture
                        {
                            capture.arm().await?;
                        }
                    }
                    Some(CaptureEvent::BackendFailed(error)) => {
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::input(role_epoch, InputEvent::AllKeysUp),
                        )
                        .await
                        .ok();
                        capture_input_active = false;
                        *capture = None;
                        if local_is_controller
                            && role_switch_available
                            && !session_paused
                            && role_request_deadline.is_none()
                        {
                            request_connector_control_after_capture_failure(
                                &mut writer,
                                controller_fingerprint,
                                controller_name,
                                tray,
                                log_path,
                                error,
                            )
                            .await?;
                            role_request_deadline = Some(
                                tokio::time::Instant::now() + Duration::from_secs(5),
                            );
                            continue;
                        }
                        anyhow::bail!("Linux capture backend failed: {error}");
                    }
                    None if capture.is_some() && local_is_controller => {
                        anyhow::bail!("Linux capture backend stopped unexpectedly");
                    }
                    _ => {}
                }
            }
            _ = &mut heartbeat => {
                if let Some(transfer_id) = clipboard_sync.incoming.expire_transfer_id() {
                    tracing::warn!(transfer_id, "expired incomplete controller clipboard image");
                    write_secure_frame_writer(
                        &mut writer,
                        &Frame::Clipboard(ClipboardEvent::ImageCancel {
                            transfer_id,
                            reason: ClipboardCancelReason::TimedOut,
                        }),
                    )
                    .await?;
                }
                heartbeat_sequence += 1;
                write_secure_frame_writer(
                    &mut writer,
                    &Frame::Heartbeat(heartbeat_ping.outgoing(heartbeat_sequence, std::time::Instant::now())),
                )
                .await?;
                stats.heartbeats = stats.heartbeats.saturating_add(1);
                let input_active = if local_is_controller {
                    capture_input_active
                } else {
                    input_epoch.accepts_input()
                };
                heartbeat.as_mut().reset(
                    tokio::time::Instant::now()
                        + liveness_config.heartbeat_interval(
                            input_active || prepared_role.is_some(),
                        ),
                );
            }
            _ = status_log.tick() => {
                stats.log_if_changed(log_path, "receiver", &mut logged_stats);
                if audio_sender.as_ref().is_some_and(|sender| sender.is_finished()) {
                    if let Some(sender) = audio_sender.take() {
                        sender.stop().await.ok();
                    }
                    tracing::warn!("Linux audio capture task stopped unexpectedly");
                    append_portable_log(log_path, "Linux audio capture task stopped unexpectedly; routing restored");
                    write_secure_frame_writer(
                        &mut writer,
                        &Frame::Audio(AudioControl::State {
                            state: AudioStreamState::Error,
                            detail: Some("Linux audio capture stopped unexpectedly".to_string()),
                        }),
                    )
                    .await
                    .ok();
                }
                if audio_receiver.as_ref().is_some_and(|receiver| receiver.is_finished())
                    && let Some(receiver) = audio_receiver.take()
                {
                    let failure = receiver.failure_reason().await;
                    tracing::warn!(%failure, "Linux audio playback stopped unexpectedly");
                    write_secure_frame_writer(
                        &mut writer,
                        &Frame::Audio(AudioControl::State {
                            state: AudioStreamState::Error,
                            detail: Some(failure),
                        }),
                    ).await.ok();
                }
            }
            Some(started) = audio_start_rx.recv(), if audio_start_task.is_some() => {
                if started.generation != audio_start_generation {
                    if let Ok((_, sender)) = started.result {
                        sender.stop().await.ok();
                    }
                    continue;
                }
                audio_start_task = None;
                match started.result {
                    Ok((destination, sender)) => {
                        audio_sender = Some(sender);
                        append_portable_log(
                            log_path,
                            format!("authenticated Windows audio UDP endpoint: {destination}"),
                        );
                        append_portable_log(log_path, "Linux audio capture is streaming");
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::Audio(AudioControl::State {
                                state: AudioStreamState::Streaming,
                                detail: None,
                            }),
                        )
                        .await?;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "failed to start Linux audio transport");
                        append_portable_log(
                            log_path,
                            format!("failed to start Linux audio transport: {error}"),
                        );
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::Audio(AudioControl::State {
                                state: AudioStreamState::Error,
                                detail: Some(error),
                            }),
                        )
                        .await?;
                    }
                }
            }
            _ = replaced.notified() => {
                drop(audio_start_task.take());
                if let Some(sender) = audio_sender.take() {
                    sender.stop().await.ok();
                }
                drop(audio_receiver.take());
                return Ok(ControllerSessionExit::Replaced);
            }
            command = recv_tray_command(tray_commands) => {
                match command {
                    TrayCommandEvent::Command(TrayCommand::OpenSettings) => {
                        open_receiver_settings(config_path, log_path);
                    }
                    TrayCommandEvent::Command(TrayCommand::AddPhone) => {
                        open_phone_pairing(config_path, log_path);
                    }
                    TrayCommandEvent::Command(TrayCommand::ArmPairing) => {
                        tracing::debug!("ignored pairing request while connected");
                    }
                    TrayCommandEvent::Command(TrayCommand::Quit) => {
                        drop(audio_start_task.take());
                        if let Some(sender) = audio_sender.take() {
                            sender.stop().await.ok();
                        }
                        drop(audio_receiver.take());
                        return Ok(ControllerSessionExit::QuitRequested);
                    }
                    TrayCommandEvent::Command(TrayCommand::Disconnect) => {
                        if controller_supports_role_switch {
                            session_paused = true;
                            drop(audio_start_task.take());
                            audio_start_generation = audio_start_generation.wrapping_add(1);
                            if let Some(sender) = audio_sender.take() {
                                sender.stop().await.ok();
                            }
                            audio_receiver = None;
                            backend.all_keys_up().await.ok();
                            release_local_capture(capture, log_path, "pausing the session").await;
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Role(RoleEvent::SetPaused { paused: true }),
                            )
                            .await?;
                            if let Some(tray) = tray {
                                tray.session_paused(true).await;
                                tray.role_assignment(
                                    config.device_name.clone(),
                                    controller_name.to_string(),
                                    local_is_controller,
                                    false,
                                )
                                .await;
                            }
                            continue;
                        }
                        drop(audio_start_task.take());
                        if let Some(sender) = audio_sender.take() {
                            sender.stop().await.ok();
                        }
                        drop(audio_receiver.take());
                        backend.all_keys_up().await.ok();
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::control(role_epoch, ControlEvent::ReleaseToLocal {
                                reason: ReleaseReason::UserRequest,
                            }),
                        )
                        .await
                        .ok();
                        return Ok(ControllerSessionExit::DisconnectRequested);
                    }
                    TrayCommandEvent::Command(TrayCommand::Reconnect) => {
                        if controller_supports_role_switch {
                            session_paused = false;
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Role(RoleEvent::SetPaused { paused: false }),
                            )
                            .await?;
                            if local_is_controller
                                && input_forwarding_enabled
                                && let Some(capture) = &capture
                            {
                                capture.arm().await?;
                            }
                            if let Some(tray) = tray {
                                tray.session_paused(false).await;
                                tray.role_assignment(
                                    config.device_name.clone(),
                                    controller_name.to_string(),
                                    local_is_controller,
                                    role_switch_available,
                                )
                                .await;
                            }
                        }
                    }
                    TrayCommandEvent::Command(TrayCommand::SetController(choice)) => {
                        let requested = match choice {
                            ControllerChoice::Local => local_fingerprint,
                            ControllerChoice::Peer => controller_fingerprint,
                        };
                        if session_paused || !role_switch_available {
                            tracing::warn!("role switch is unavailable for this peer");
                        } else if prepared_role.is_none()
                            && role_request_deadline.is_none()
                            && current_role_state.controller_fingerprint.as_deref()
                                != Some(requested)
                        {
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Role(RoleEvent::Request {
                                    controller_fingerprint: requested.to_string(),
                                }),
                            )
                            .await?;
                            role_request_deadline = Some(
                                tokio::time::Instant::now() + Duration::from_secs(5),
                            );
                            if let Some(tray) = tray {
                                tray.role_switching(true).await;
                            }
                        }
                    }
                    TrayCommandEvent::Command(TrayCommand::ToggleInputForwarding) => {
                        if prepared_role.is_some() {
                            continue;
                        }
                        input_forwarding_enabled = !input_forwarding_enabled;
                        if !input_forwarding_enabled {
                            backend.all_keys_up().await.ok();
                            return_watcher.record_control(
                                &ControlEvent::SetInputForwarding { enabled: false },
                            );
                            release_local_capture(capture, log_path, "input forwarding disabled").await;
                        } else if local_is_controller && let Some(capture) = &capture {
                            capture.arm().await?;
                        }
                        if let Some(tray) = tray {
                            tray.input_forwarding(input_forwarding_enabled).await;
                        }
                        append_portable_log(
                            log_path,
                            format!(
                                "input forwarding toggled to {input_forwarding_enabled} from receiver"
                            ),
                        );
                        if controller_supports_input_toggle {
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::control(role_epoch, ControlEvent::SetInputForwarding {
                                    enabled: input_forwarding_enabled,
                                }),
                            )
                            .await?;
                        } else if !input_forwarding_enabled {
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::control(role_epoch, ControlEvent::ReleaseToLocal {
                                    reason: ReleaseReason::BackendFailure,
                                }),
                            )
                            .await?;
                        }
                    }
                    TrayCommandEvent::Command(TrayCommand::SetAudio(choice)) => {
                        let source_fingerprint = match choice {
                            tray::AudioChoice::Off => None,
                            tray::AudioChoice::Local if controller_supports_audio_playback => {
                                Some(local_fingerprint.to_string())
                            }
                            tray::AudioChoice::Peer if controller_supports_audio_capture && controller_supports_audio_route => {
                                Some(controller_fingerprint.to_string())
                            }
                            _ => {
                                tracing::warn!(?choice, "requested audio direction is unavailable");
                                continue;
                            }
                        };
                        let control = if controller_supports_audio_route {
                            AudioControl::RequestRoute { source_fingerprint }
                        } else {
                            AudioControl::SetEnabled {
                                enabled: source_fingerprint.as_deref() == Some(local_fingerprint),
                            }
                        };
                        write_secure_frame_writer(&mut writer, &Frame::Audio(control)).await?;
                    }
                    TrayCommandEvent::Closed => {
                        tracing::warn!("tray command channel closed; continuing session without tray commands");
                        append_portable_log(
                            log_path,
                            "tray command channel closed; continuing session without tray commands",
                        );
                    }
                }
            }
            event = recv_clipboard_change(&mut clipboard_watcher) => {
                match event {
                    ClipboardWatchEvent::Changed => {
                        if !session_paused {
                            clipboard_read.request(
                                &config.clipboard,
                                clipboard_sync.apply_generation,
                            );
                        }
                    }
                    ClipboardWatchEvent::Closed => {
                        tracing::warn!("clipboard hub stopped; clipboard sync is off for this session");
                        append_portable_log(log_path, "clipboard hub stopped; clipboard sync is off for this session");
                        clipboard_watcher = None;
                    }
                }
            }
            (read_generation, result) = clipboard_read.finished() => {
                let Some(result) = accept_background_clipboard_read(
                    &mut clipboard_read,
                    &config.clipboard,
                    clipboard_sync.apply_generation,
                    read_generation,
                    result,
                ) else {
                    continue;
                };
                if session_paused {
                    continue;
                }
                let offered = match result {
                    Ok(current) => clipboard_sync.offer_item(config, &mut writer, current, false).await,
                    Err(error) => Err(error),
                };
                match offered {
                    Ok(true) => {
                        stats.clipboard = stats.clipboard.saturating_add(1);
                        tracing::info!("sent changed Linux clipboard to controller");
                        if let Some(tray) = tray {
                            tray.clipboard_event();
                        }
                    }
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%error, "failed to synchronize changed Linux clipboard");
                        append_portable_log(log_path, format!("failed to synchronize changed Linux clipboard: {error}"));
                    }
                }
            }
            control = return_watcher.next_release() => {
                if local_is_controller
                    || !input_forwarding_enabled
                    || session_paused
                    || !input_epoch.accepts_input()
                {
                    return_watcher.retry_release();
                    continue;
                }
                return_watcher.disarm();
                stats.return_releases = stats.return_releases.saturating_add(1);
                tracing::info!(?control, "real cursor reached return edge");
                append_portable_log(
                    log_path,
                    format!("real cursor reached return edge: {control:?}"),
                );
                input_epoch.suspend();
                backend.all_keys_up().await.ok();
                write_secure_frame_writer(
                    &mut writer,
                    &Frame::control(role_epoch, control),
                )
                .await?;
            }
            event = notification_hub::next(&mut notification_link) => {
                write_secure_frame_writer(&mut writer, &Frame::NotificationSync(event)).await?;
            }
            frame = frame_rx.recv() => {
                let frame = frame.context("controller frame reader ended")??;
                controller_liveness.observe_authenticated_frame(tokio::time::Instant::now());
                writer.record_received(&frame);
                match frame {
                    Frame::NotificationSync(event) => notification_hub::receive(&mut notification_link, event).await,
                    Frame::Input(input) => {
                        if input.role_epoch != role_epoch {
                            tracing::debug!(
                                role_epoch = input.role_epoch,
                                "ignored input from a stale role epoch"
                            );
                            continue;
                        }
                        if session_paused || local_is_controller {
                            tracing::trace!("ignored input while this node is the controller");
                            continue;
                        }
                        let event = input.event;
                        if event == InputEvent::AllKeysUp {
                            stats.all_keys_up = stats.all_keys_up.saturating_add(1);
                            // Keep accepting pointer input in the current epoch.
                            // Only an explicit control event ends remote entry.
                            backend.all_keys_up().await?;
                            if let Some(tray) = tray {
                                tray.input_event();
                            }
                            continue;
                        }
                        if !input_forwarding_enabled {
                            tracing::trace!(?event, "ignored input while forwarding is disabled");
                            continue;
                        }
                        if !input_epoch.accepts_input() {
                            tracing::trace!(?event, "ignored stale input from a suspended input epoch");
                            continue;
                        }
                        stats.record_input(&event);
                        let is_motion = matches!(event, InputEvent::PointerMotion { .. });
                        backend.inject(event).await?;
                        if is_motion {
                            return_watcher.note_motion();
                        }
                        if let Some(tray) = tray {
                            tray.input_event();
                        }
                    }
                    Frame::Clipboard(event) => {
                        if session_paused {
                            continue;
                        }
                        match clipboard_sync.handle_event(config, &mut writer, event).await {
                            Ok(true) => {
                                stats.clipboard = stats.clipboard.saturating_add(1);
                                if let Some(tray) = tray {
                                    tray.clipboard_event();
                                }
                            }
                            Ok(false) => {}
                            Err(error) => {
                                tracing::warn!(%error, "failed to synchronize controller clipboard");
                                append_portable_log(log_path, format!("failed to synchronize controller clipboard: {error}"));
                            }
                        }
                    }
                    Frame::Heartbeat(heartbeat) => {
                        if let Some(echo) = heartbeat_ping.incoming(&heartbeat, std::time::Instant::now()) {
                            write_secure_frame_writer(&mut writer, &Frame::Heartbeat(echo)).await?;
                        }
                        if let Some(tray) = tray {
                            tray.peer_round_trip(heartbeat_ping.round_trip());
                        }
                    }
                    Frame::Control(control) => {
                        if control.role_epoch != role_epoch {
                            tracing::debug!(
                                role_epoch = control.role_epoch,
                                "ignored control from a stale role epoch"
                            );
                            continue;
                        }
                        let control = control.event;
                        if let ControlEvent::SetInputForwarding { enabled } = control {
                            if controller_supports_input_toggle {
                                input_forwarding_enabled = enabled;
                                if !enabled {
                                    capture_input_active = false;
                                    input_epoch.suspend();
                                    backend.all_keys_up().await.ok();
                                    release_local_capture(capture, log_path, "peer disabled input forwarding").await;
                                } else if local_is_controller
                                    && let Some(capture) = &capture
                                {
                                    capture.arm().await?;
                                }
                                return_watcher.record_control(
                                    &ControlEvent::SetInputForwarding { enabled },
                                );
                                if let Some(tray) = tray {
                                    tray.input_forwarding(enabled).await;
                                }
                                stats.control = stats.control.saturating_add(1);
                                append_portable_log(
                                    log_path,
                                    format!("controller set input forwarding to {enabled}"),
                                );
                            }
                            continue;
                        }
                        stats.control = stats.control.saturating_add(1);
                        tracing::info!(?control, "control event");
                        if local_is_controller {
                            match control {
                                ControlEvent::LeaveRemote {
                                    edge,
                                    normalized_position,
                                } => {
                                    capture_input_active = false;
                                    write_secure_frame_writer(
                                        &mut writer,
                                        &Frame::input(role_epoch, InputEvent::AllKeysUp),
                                    )
                                    .await?;
                                    if let Some(capture) = &capture {
                                        let cursor = linux_release_cursor(
                                            screen_info.as_ref(),
                                            edge,
                                            normalized_position,
                                        );
                                        capture.release(cursor).await?;
                                    }
                                }
                                ControlEvent::ReleaseToLocal { .. } => {
                                    capture_input_active = false;
                                    if let Some(capture) = &capture {
                                        capture.release(None).await?;
                                    }
                                }
                                ControlEvent::EnterRemote { .. }
                                | ControlEvent::SetInputForwarding { .. } => {}
                            }
                            continue;
                        }
                        input_epoch.observe_control(&control);
                        return_watcher.record_control(&control);
                        if should_release_legacy_controller(
                            input_forwarding_enabled,
                            controller_supports_input_toggle,
                            &control,
                        ) {
                            tracing::info!(
                                "releasing legacy controller that entered while input forwarding is disabled"
                            );
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::control(
                                    role_epoch,
                                    ControlEvent::ReleaseToLocal {
                                        reason: ReleaseReason::BackendFailure,
                                    },
                                ),
                            )
                            .await?;
                        }
                    }
                    Frame::Audio(AudioControl::Start {
                        udp_port,
                        session_id,
                        session_salt,
                        session_key,
                        codec,
                        frame_ms,
                        jitter_target_ms: _,
                    }) => {
                        if audio_source.as_deref() != Some(local_fingerprint) {
                            tracing::warn!("ignored audio start while this machine is not the source");
                            continue;
                        }
                        append_portable_log(log_path, "received peer audio start request");
                        if udp_port == 0
                            || codec != AudioCodec::PcmS16Stereo48Khz
                            || frame_ms != edge_audio::FRAME_MS
                        {
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Audio(AudioControl::State {
                                    state: AudioStreamState::Error,
                                    detail: Some("unsupported audio format".to_string()),
                                }),
                            )
                            .await?;
                            continue;
                        }
                        if let Some(sender) = audio_sender.take() {
                            sender.stop().await.ok();
                        }
                        drop(audio_start_task.take());
                        audio_start_generation = audio_start_generation.wrapping_add(1);
                        let generation = audio_start_generation;
                        let secrets = SessionSecrets {
                            session_id,
                            session_salt,
                            session_key,
                        };
                        let advertised_destination =
                            std::net::SocketAddr::new(controller_ip, udp_port);
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::Audio(AudioControl::State {
                                state: AudioStreamState::WaitingForUdp,
                                detail: None,
                            }),
                        )
                        .await?;
                        append_portable_log(
                            log_path,
                            format!(
                                "establishing authenticated UDP audio path to {advertised_destination}"
                            ),
                        );
                        let redirect = config.audio.local_playback
                            == AudioLocalPlayback::Redirect;
                        let start_socket = audio_socket.clone();
                        let state_dir = default_state_dir();
                        let result_tx = audio_start_tx.clone();
                        audio_start_task = Some(AbortOnDropTask(tokio::spawn(async move {
                            let result = async {
                                let cipher = edge_audio::PacketCipher::new(&secrets);
                                let destination = edge_linux_audio::establish_peer(
                                    &start_socket,
                                    &cipher,
                                    advertised_destination,
                                    controller_ip,
                                    Duration::from_secs(3),
                                )
                                .await?;
                                let sender = edge_linux_audio::LinuxAudioSender::start(
                                    start_socket,
                                    destination,
                                    secrets,
                                    &state_dir,
                                    redirect,
                                )
                                .await?;
                                Ok::<_, anyhow::Error>((destination, sender))
                            }
                            .await
                            .map_err(|error| format!("{error:#}"));
                            let _ = result_tx.send(AudioStartResult { generation, result });
                        })));
                    }
                    Frame::Audio(AudioControl::SetRoute { source_fingerprint }) => {
                        let valid = source_fingerprint.as_deref().is_none_or(|source| {
                            source == local_fingerprint && controller_supports_audio_playback
                                || source == controller_fingerprint
                                    && controller_supports_audio_capture
                                    && controller_supports_audio_route
                        });
                        if !valid {
                            anyhow::bail!("connector committed an unsupported audio route");
                        }
                        audio_source = source_fingerprint;
                        drop(audio_start_task.take());
                        audio_start_generation = audio_start_generation.wrapping_add(1);
                        if let Some(sender) = audio_sender.take() {
                            sender.stop().await.ok();
                        }
                        audio_receiver = None;
                        let choice = match audio_source.as_deref() {
                            Some(source) if source == local_fingerprint => tray::AudioChoice::Local,
                            Some(source) if source == controller_fingerprint => tray::AudioChoice::Peer,
                            _ => tray::AudioChoice::Off,
                        };
                        if let Some(tray) = tray {
                            tray.audio_route(
                                choice,
                                controller_supports_audio_playback,
                                controller_supports_audio_capture && controller_supports_audio_route,
                            ).await;
                        }
                        if audio_source.as_deref() == Some(local_fingerprint) && !session_paused {
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Audio(AudioControl::Offer {
                                    udp_port: audio_socket.local_addr()?.port(),
                                    codecs: vec![AudioCodec::PcmS16Stereo48Khz],
                                }),
                            ).await?;
                        } else if audio_source.is_none() {
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Audio(AudioControl::State {
                                    state: AudioStreamState::Disabled,
                                    detail: None,
                                }),
                            ).await?;
                        }
                    }
                    Frame::Audio(AudioControl::Stop { reason }) => {
                        drop(audio_start_task.take());
                        audio_start_generation = audio_start_generation.wrapping_add(1);
                        if let Some(sender) = audio_sender.take() {
                            sender.stop().await.ok();
                        }
                        audio_receiver = None;
                        append_portable_log(log_path, format!("audio stopped by connector: {reason:?}"));
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::Audio(AudioControl::State {
                                state: AudioStreamState::Disabled,
                                detail: None,
                            }),
                        )
                        .await?;
                    }
                    Frame::Audio(AudioControl::Offer { udp_port, codecs }) => {
                        if audio_source.as_deref() != Some(controller_fingerprint)
                            || !codecs.contains(&AudioCodec::PcmS16Stereo48Khz)
                        {
                            continue;
                        }
                        let secrets = SessionSecrets::generate();
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::Audio(AudioControl::Start {
                                udp_port: audio_socket.local_addr()?.port(),
                                session_id: secrets.session_id,
                                session_salt: secrets.session_salt,
                                session_key: secrets.session_key,
                                codec: AudioCodec::PcmS16Stereo48Khz,
                                frame_ms: edge_audio::FRAME_MS,
                                jitter_target_ms: config.audio.jitter_target_ms as u16,
                            }),
                        ).await?;
                        match edge_linux_audio::LinuxAudioReceiver::start(
                            audio_socket.clone(),
                            std::net::SocketAddr::new(controller_ip, udp_port),
                            secrets,
                            config.audio.jitter_target_ms,
                        ).await {
                            Ok(receiver) => {
                                audio_receiver = Some(receiver);
                                write_secure_frame_writer(
                                    &mut writer,
                                    &Frame::Audio(AudioControl::State {
                                        state: AudioStreamState::Streaming,
                                        detail: None,
                                    }),
                                ).await?;
                            }
                            Err(error) => {
                                write_secure_frame_writer(
                                    &mut writer,
                                    &Frame::Audio(AudioControl::State {
                                        state: AudioStreamState::Error,
                                        detail: Some(error.to_string()),
                                    }),
                                ).await?;
                            }
                        }
                    }
                    Frame::Audio(AudioControl::RequestRoute { .. }) => {
                        tracing::warn!("ignored connector-only audio route request from connector");
                    }
                    Frame::Audio(AudioControl::SetEnabled { enabled }) => {
                        audio_source = enabled.then(|| local_fingerprint.to_string());
                        drop(audio_start_task.take());
                        audio_start_generation = audio_start_generation.wrapping_add(1);
                        if let Some(sender) = audio_sender.take() {
                            sender.stop().await.ok();
                        }
                        audio_receiver = None;
                        if let Some(tray) = tray {
                            tray.audio_route(
                                if enabled { tray::AudioChoice::Local } else { tray::AudioChoice::Off },
                                controller_supports_audio_playback,
                                false,
                            ).await;
                        }
                        if enabled && !session_paused {
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Audio(AudioControl::Offer {
                                    udp_port: audio_socket.local_addr()?.port(),
                                    codecs: vec![AudioCodec::PcmS16Stereo48Khz],
                                }),
                            ).await?;
                        } else {
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Audio(AudioControl::State {
                                    state: AudioStreamState::Disabled,
                                    detail: None,
                                }),
                            ).await?;
                        }
                    }
                    Frame::Audio(AudioControl::State { .. }) => {}
                    Frame::Role(RoleEvent::SessionState(state)) => {
                        if state.controller_fingerprint.as_deref().is_some_and(|controller| {
                            controller != controller_fingerprint && controller != local_fingerprint
                        }) {
                            anyhow::bail!(
                                "connector role state names a controller outside the authenticated pair"
                            );
                        }
                        if state.role_epoch == 0
                            || !matches!(
                                state.transition,
                                edge_protocol::RoleTransitionState::Stable
                            )
                        {
                            anyhow::bail!("connector sent invalid zero role epoch");
                        }
                        role_epoch = state.role_epoch;
                        session_paused = state.paused;
                        local_is_controller = state.controller_fingerprint.as_deref()
                            == Some(local_fingerprint);
                        let mut capture_failure = None;
                        if local_is_controller {
                            backend.all_keys_up().await.ok();
                            if capture.is_none() {
                                match PortalCaptureBackend::preflight(opposite_edge(
                                    state.listener_position,
                                ))
                                .await
                                {
                                    Ok(backend) => *capture = Some(backend),
                                    Err(error) => capture_failure = Some(error.to_string()),
                                }
                            }
                            if input_forwarding_enabled
                                && !session_paused
                                && let Some(capture) = &capture
                                && capture_failure.is_none()
                                && let Err(error) = capture.arm().await
                            {
                                capture_failure = Some(error.to_string());
                            }
                            if capture_failure.is_some() {
                                *capture = None;
                            }
                        } else {
                            release_local_capture(capture, log_path, "role state no longer makes this computer the controller").await;
                        }
                        if state.paused || state.controller_fingerprint.is_none() {
                            input_epoch.suspend();
                            backend.all_keys_up().await.ok();
                        }
                        if let Some(controller) = &state.controller_fingerprint {
                            role_store
                                .save(&CommittedRole::new(controller))
                                .await
                                .context("failed to mirror connector role state")?;
                        }
                        current_role_state = state.clone();
                        capture_input_active = false;
                        prepared_role = None;
                        role_request_deadline = None;
                        if let Some(tray) = tray {
                            tray.input_forwarding(input_forwarding_enabled).await;
                            tray.session_paused(session_paused).await;
                            tray.role_assignment(
                                config.device_name.clone(),
                                controller_name.to_string(),
                                local_is_controller,
                                role_switch_available && !session_paused,
                            )
                            .await;
                        }
                        if let Some(error) = capture_failure {
                            if role_switch_available && !session_paused {
                                request_connector_control_after_capture_failure(
                                    &mut writer,
                                    controller_fingerprint,
                                    controller_name,
                                    tray,
                                    log_path,
                                    error,
                                )
                                .await?;
                                role_request_deadline = Some(
                                    tokio::time::Instant::now() + Duration::from_secs(5),
                                );
                            } else if let Some(tray) = tray {
                                tray.role_failure(format!(
                                    "Linux input capture unavailable: {error}"
                                ))
                                .await;
                            }
                        }
                        tracing::info!(
                            role_epoch,
                            listener_position = ?state.listener_position,
                            paused = state.paused,
                            "adopted connector-authoritative session state"
                        );
                        remember_peer_position(config_path, state.listener_position).await;
                    }
                    Frame::Role(RoleEvent::Prepare(prepare)) => {
                        if session_paused || !role_switch_available {
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::Role(RoleEvent::Ready {
                                    role_epoch: prepare.role_epoch,
                                    capture_ready: false,
                                    inject_ready: false,
                                    failure_detail: Some(
                                        "role switching is unavailable while this session is paused"
                                            .to_string(),
                                    ),
                                }),
                            )
                            .await?;
                            continue;
                        }
                        if let Err(error) = validate_prepare(
                            &current_role_state,
                            &prepare,
                            controller_fingerprint,
                            local_fingerprint,
                        ) {
                            tracing::debug!(%error, "ignored invalid or stale role prepare");
                            continue;
                        }
                        if local_is_controller {
                            capture_input_active = false;
                            release_local_capture(capture, log_path, "handing control to the peer").await;
                            write_secure_frame_writer(
                                &mut writer,
                                &Frame::input(role_epoch, InputEvent::AllKeysUp),
                            )
                            .await
                            .ok();
                        } else {
                            input_epoch.suspend();
                            backend.all_keys_up().await.ok();
                        }

                        let proposed_local = prepare.controller_fingerprint.as_deref()
                            == Some(local_fingerprint);
                        let mut capture_ready = true;
                        let inject_ready = true;
                        let mut failure_detail = None;
                        if proposed_local && capture.is_none() {
                            match PortalCaptureBackend::preflight(opposite_edge(
                                prepare.listener_position,
                            ))
                            .await
                            {
                                Ok(backend) => *capture = Some(backend),
                                Err(error) => {
                                    capture_ready = false;
                                    failure_detail = Some(format!(
                                        "listener capture preflight failed: {error}"
                                    ));
                                }
                            }
                        }
                        prepared_role = Some(prepare.clone());
                        role_request_deadline = Some(
                            tokio::time::Instant::now() + Duration::from_secs(5),
                        );
                        if let Some(tray) = tray {
                            tray.role_switching(true).await;
                        }
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::Role(RoleEvent::Ready {
                                role_epoch: prepare.role_epoch,
                                capture_ready,
                                inject_ready,
                                failure_detail,
                            }),
                        )
                        .await?;
                    }
                    Frame::Role(RoleEvent::Commit(commit)) => {
                        let prepared = prepared_role
                            .as_ref()
                            .context("received role commit without a matching prepare")?;
                        if let Err(error) = validate_commit(prepared, &commit) {
                            tracing::debug!(%error, "ignored invalid or stale role commit");
                            continue;
                        }
                        let controller = commit
                            .controller_fingerprint
                            .as_deref()
                            .context("role commit omitted controller identity")?
                            .to_string();
                        role_epoch = commit.role_epoch;
                        local_is_controller = controller == local_fingerprint;
                        capture_input_active = false;
                        current_role_state = commit;
                        prepared_role = None;
                        role_request_deadline = None;
                        input_epoch.suspend();
                        backend.all_keys_up().await.ok();
                        let mut capture_failure = None;
                        if local_is_controller
                            && input_forwarding_enabled
                            && !session_paused
                            && let Some(capture) = &capture
                            && let Err(error) = capture.arm().await
                        {
                            capture_failure = Some(error.to_string());
                        }
                        if let Some(error) = capture_failure {
                            *capture = None;
                            if role_switch_available && !session_paused {
                                request_connector_control_after_capture_failure(
                                    &mut writer,
                                    controller_fingerprint,
                                    controller_name,
                                    tray,
                                    log_path,
                                    error,
                                )
                                .await?;
                                role_request_deadline = Some(
                                    tokio::time::Instant::now() + Duration::from_secs(5),
                                );
                                continue;
                            }
                            anyhow::bail!("failed to apply Linux controller role: {error}");
                        }
                        role_store
                            .save(&CommittedRole::new(&controller))
                            .await
                            .context("failed to mirror applied role")?;
                        write_secure_frame_writer(
                            &mut writer,
                            &Frame::Role(RoleEvent::Applied { role_epoch }),
                        )
                        .await?;
                        if let Some(tray) = tray {
                            tray.role_assignment(
                                config.device_name.clone(),
                                controller_name.to_string(),
                                local_is_controller,
                                role_switch_available && !session_paused,
                            )
                            .await;
                        }
                    }
                    Frame::Role(RoleEvent::Abort(abort)) => {
                        let Some(_prepared) = prepared_role.as_ref() else {
                            tracing::debug!("ignored role abort without an active prepare");
                            continue;
                        };
                        if abort.role_epoch != current_role_state.role_epoch
                            || abort.controller_fingerprint
                                != current_role_state.controller_fingerprint
                        {
                            tracing::debug!("ignored stale role abort");
                            continue;
                        }
                        prepared_role = None;
                        role_request_deadline = None;
                        if local_is_controller
                            && input_forwarding_enabled
                            && !session_paused
                            && let Some(capture) = &capture
                        {
                            capture.arm().await?;
                        }
                        if let Some(tray) = tray {
                            tray.role_assignment(
                                config.device_name.clone(),
                                controller_name.to_string(),
                                local_is_controller,
                                role_switch_available && !session_paused,
                            )
                            .await;
                            if let Some(detail) = abort.failure_detail {
                                tray.role_failure(detail).await;
                            }
                        }
                    }
                    Frame::Role(RoleEvent::SetPaused { paused }) => {
                        session_paused = paused;
                        if paused {
                            capture_input_active = false;
                            drop(audio_start_task.take());
                            audio_start_generation = audio_start_generation.wrapping_add(1);
                            if let Some(sender) = audio_sender.take() {
                                sender.stop().await.ok();
                            }
                            audio_receiver = None;
                            input_epoch.suspend();
                            backend.all_keys_up().await.ok();
                            release_local_capture(capture, log_path, "input forwarding disabled").await;
                        } else if local_is_controller && let Some(capture) = &capture {
                            capture.arm().await?;
                        }
                        if let Some(tray) = tray {
                            tray.input_forwarding(input_forwarding_enabled).await;
                            tray.session_paused(paused).await;
                            tray.role_assignment(
                                config.device_name.clone(),
                                controller_name.to_string(),
                                local_is_controller,
                                role_switch_available && !paused,
                            )
                            .await;
                        }
                    }
                    Frame::Role(
                        RoleEvent::Request { .. }
                        | RoleEvent::Ready { .. }
                        | RoleEvent::Applied { .. },
                    ) => {
                        tracing::warn!("ignored connector-only role event from connector");
                    }
                    Frame::ScreenInfo(info) => {
                        tracing::info!(
                            primary = %info.primary_output,
                            outputs = info.outputs.len(),
                            "controller screen info"
                        );
                    }
                    Frame::Hello(_) | Frame::Error(_) | Frame::Pairing(_) | Frame::Phone(_) | Frame::Notification(_) => {}
                }
            },
            _ = clipboard_send.tick(), if !session_paused && clipboard_sync.outgoing.is_some() => {
                match clipboard_sync.send_next_image_frame(&mut writer).await {
                    Ok(true) => {
                        tracing::info!("completed Linux clipboard image transfer to controller");
                    }
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(%error, "failed to send Linux clipboard image chunk");
                        clipboard_sync.outgoing = None;
                    }
                }
            },
        }
    }
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
async fn handle_controller(
    _session: NoiseSession<TcpStream>,
    _config: &AppConfig,
    _config_path: &Path,
    _backend: &ReceiverBackend,
    _tray: Option<&ReceiverTrayHandle>,
    _tray_commands: &mut Option<mpsc::UnboundedReceiver<TrayCommand>>,
    _log_path: &Path,
    _screen_info: Option<ScreenInfo>,
    _audio_socket: Arc<UdpSocket>,
    _controller_ip: std::net::IpAddr,
    _controller_supports_audio_playback: bool,
    _controller_supports_audio_capture: bool,
    _controller_supports_audio_route: bool,
    _controller_supports_input_toggle: bool,
    _controller_clipboard: ClipboardPeerFeatures,
    _controller_supports_input_capture: bool,
    _controller_supports_input_injection: bool,
    _controller_supports_role_switch: bool,
    _controller_fingerprint: &str,
    _local_fingerprint: &str,
    _controller_name: &str,
    _replaced: &Notify,
    _clipboard_changes: Option<ClipboardChanges>,
) -> Result<ControllerSessionExit> {
    anyhow::bail!("Linux receiver sessions are available only on Linux")
}

#[derive(Default)]
struct ReceiverClipboardState {
    tracker: ClipboardChangeTracker,
    outgoing: Option<OutgoingClipboardTransfer>,
    incoming: IncomingClipboardTransfer,
    next_transfer_id: u64,
    peer: ClipboardPeerFeatures,
    /// Incremented whenever a remote item is written into the local clipboard.
    /// A background read started before that write may have observed the old
    /// content, so its result is discarded and the clipboard read again.
    apply_generation: u64,
    /// Set for phone peers: what they write is recorded as phone content.
    records_phone_writes: Option<PhoneOrigin>,
    /// Set for PC peers when phone content mustn't be forwarded to them.
    withholds_phone_content: Option<PhoneOrigin>,
}

#[cfg(not(unix))]
async fn shutdown_signal() -> Result<&'static str> {
    tokio::signal::ctrl_c().await?;
    Ok("Ctrl+C")
}

/// Reads the local clipboard off the session loop.
///
/// `wl-paste` runs as a subprocess, so awaiting it inline delayed every input
/// frame queued behind a local copy. Only reads triggered by local change
/// notifications run here. Applying a remote offer stays inline, because a
/// paste that follows it depends on the clipboard already being written.
#[derive(Default)]
struct BackgroundClipboardRead {
    task: Option<(
        u64,
        tokio::task::JoinHandle<edge_linux_input::Result<Option<ClipboardItem>>>,
    )>,
    rerun: bool,
}

impl BackgroundClipboardRead {
    fn request(&mut self, config: &edge_common::ClipboardConfig, generation: u64) {
        if self.task.is_some() {
            self.rerun = true;
            return;
        }
        let config = config.clone();
        self.task = Some((
            generation,
            tokio::spawn(async move { read_clipboard_item(&config).await }),
        ));
    }

    /// Completes when the in-flight read finishes and stays pending while idle.
    /// Polling the join handle by reference keeps this cancellation-safe.
    async fn finished(&mut self) -> (u64, Result<Option<ClipboardItem>>) {
        let Some((_, task)) = self.task.as_mut() else {
            return future::pending().await;
        };
        let joined = task.await;
        let (generation, _) = self
            .task
            .take()
            .expect("background clipboard read disappeared");
        let result = match joined {
            Ok(result) => result.map_err(anyhow::Error::from),
            Err(error) => Err(anyhow::anyhow!("clipboard read task failed: {error}")),
        };
        (generation, result)
    }

    fn take_rerun(&mut self) -> bool {
        std::mem::take(&mut self.rerun)
    }
}

impl Drop for BackgroundClipboardRead {
    fn drop(&mut self) {
        if let Some((_, task)) = self.task.take() {
            task.abort();
        }
    }
}

/// Starts a fresh background read when a change arrived mid-read or a remote
/// write made the finished result stale. Returns the result only when it is
/// still current.
fn accept_background_clipboard_read(
    reader: &mut BackgroundClipboardRead,
    config: &edge_common::ClipboardConfig,
    current_generation: u64,
    read_generation: u64,
    result: Result<Option<ClipboardItem>>,
) -> Option<Result<Option<ClipboardItem>>> {
    let stale = read_generation != current_generation;
    if reader.take_rerun() || stale {
        reader.request(config, current_generation);
    }
    (!stale).then_some(result)
}

impl ReceiverClipboardState {
    async fn new(config: &AppConfig, peer: ClipboardPeerFeatures) -> Result<Self> {
        let last_observed = match read_clipboard_item(&config.clipboard).await {
            Ok(item) => item.as_ref().map(ClipboardItem::id),
            Err(error) => {
                tracing::debug!(%error, "skipped initial Linux clipboard observation");
                None
            }
        };
        Ok(Self {
            tracker: ClipboardChangeTracker::new(last_observed),
            outgoing: None,
            incoming: IncomingClipboardTransfer::default(),
            next_transfer_id: 0,
            peer,
            apply_generation: 0,
            records_phone_writes: None,
            withholds_phone_content: None,
        })
    }

    fn transfer_limits(config: &AppConfig) -> TransferLimits {
        TransferLimits {
            max_image_bytes: config.clipboard.max_image_bytes,
            max_text_bytes: config.clipboard.max_bytes,
        }
    }

    /// For a phone peer: text it sends is recorded as phone content.
    fn for_phone(mut self, origin: PhoneOrigin) -> Self {
        self.records_phone_writes = Some(origin);
        self
    }

    /// For a PC peer, unless `[phone] forward_clipboard_to_pcs` is on: never
    /// offer it what a phone put on the clipboard.
    fn withholding_phone_content(
        mut self,
        config: &AppConfig,
        changes: Option<&ClipboardChanges>,
    ) -> Self {
        if !config.phone.forward_clipboard_to_pcs {
            self.withholds_phone_content = changes.map(ClipboardChanges::phone_origin);
        }
        self
    }

    async fn handle_event(
        &mut self,
        config: &AppConfig,
        writer: &mut impl FrameSink,
        event: ClipboardEvent,
    ) -> Result<bool> {
        match event {
            ClipboardEvent::TextOffer { text, .. } => {
                self.handle_text_offer(config, writer, text).await?;
                Ok(true)
            }
            ClipboardEvent::TextRequest => self.send_local_text_offer(config, writer).await,
            ClipboardEvent::ContentRequest => self.send_local_offer(config, writer).await,
            event @ (ClipboardEvent::ImageStart { .. }
            | ClipboardEvent::ImageChunk { .. }
            | ClipboardEvent::ImageEnd { .. }
            | ClipboardEvent::ImageCancel { .. }
            | ClipboardEvent::TextStart { .. }
            | ClipboardEvent::TextChunk { .. }
            | ClipboardEvent::TextEnd { .. }) => {
                let transfer_id = event.transfer_id();
                let is_cancel = matches!(&event, ClipboardEvent::ImageCancel { .. });
                if is_cancel
                    && self
                        .outgoing
                        .as_ref()
                        .is_some_and(|active| Some(active.transfer_id()) == transfer_id)
                {
                    self.outgoing = None;
                    tracing::info!("peer cancelled Linux clipboard transfer");
                    return Ok(false);
                }
                let supported = if is_cancel {
                    true
                } else if event.is_text_transfer() {
                    self.peer.text_chunks
                } else {
                    self.peer.images && config.clipboard.images_enabled
                };
                if !supported {
                    if let Some(transfer_id) = transfer_id {
                        write_secure_frame_writer(
                            writer,
                            &Frame::Clipboard(ClipboardEvent::ImageCancel {
                                transfer_id,
                                reason: ClipboardCancelReason::Rejected,
                            }),
                        )
                        .await?;
                    }
                    return Ok(false);
                }
                match self.incoming.handle(event, Self::transfer_limits(config)) {
                    Ok(Some(ClipboardItem::Image(image))) => {
                        let remote_id = ClipboardContentId::Image(image.content_sha256);
                        let current = read_clipboard_item(&config.clipboard).await?;
                        let current_id = current.as_ref().map(ClipboardItem::id);
                        if current_id == Some(remote_id) {
                            self.tracker.mark_observed(current_id);
                            return Ok(false);
                        }
                        if self.local_copy_wins(config, &current_id) {
                            self.offer_item(config, writer, current, false).await?;
                            return Ok(false);
                        }
                        write_clipboard_image(&config.clipboard, &image).await?;
                        self.apply_generation = self.apply_generation.wrapping_add(1);
                        self.tracker.mark_observed(Some(remote_id));
                        tracing::info!(
                            width = image.width,
                            height = image.height,
                            bytes = image.png.len(),
                            "updated Linux image clipboard from peer"
                        );
                        Ok(true)
                    }
                    Ok(Some(ClipboardItem::Text(text))) => {
                        tracing::info!(bytes = text.len(), "received chunked clipboard text");
                        self.handle_text_offer(config, writer, text).await?;
                        Ok(true)
                    }
                    Ok(None) => Ok(false),
                    Err(error) => {
                        self.incoming.clear();
                        if let Some(transfer_id) = transfer_id.filter(|_| !is_cancel) {
                            let reason = match &error {
                                ClipboardError::EncodedTooLarge { .. }
                                | ClipboardError::TooManyPixels { .. }
                                | ClipboardError::InvalidDimensions => {
                                    ClipboardCancelReason::Rejected
                                }
                                _ => ClipboardCancelReason::Invalid,
                            };
                            write_secure_frame_writer(
                                writer,
                                &Frame::Clipboard(ClipboardEvent::ImageCancel {
                                    transfer_id,
                                    reason,
                                }),
                            )
                            .await?;
                        }
                        tracing::warn!(%error, "rejected peer clipboard transfer");
                        Ok(false)
                    }
                }
            }
        }
    }

    /// Whether an incoming offer loses to a local copy this peer hasn't seen,
    /// in which case the local copy is offered back instead. That settles two
    /// sides copying at once. A phone that only gets this machine's clipboard
    /// when it's sent on purpose never sees local copies, so its sends would
    /// always lose; there it always wins.
    fn local_copy_wins(&self, config: &AppConfig, current_id: &Option<ClipboardContentId>) -> bool {
        if self.records_phone_writes.is_some() && !config.phone.send_clipboard_to_phones {
            return false;
        }
        current_id.is_some() && !self.tracker.is_observed(current_id)
    }

    async fn handle_text_offer(
        &mut self,
        config: &AppConfig,
        writer: &mut impl FrameSink,
        remote_text: String,
    ) -> Result<()> {
        let remote_item = ClipboardItem::Text(remote_text.clone());
        let remote_id = remote_item.id();
        let current = read_clipboard_item(&config.clipboard).await?;
        let current_id = current.as_ref().map(ClipboardItem::id);
        if current_id == Some(remote_id) {
            self.tracker.mark_observed(current_id);
            return Ok(());
        }
        if self.local_copy_wins(config, &current_id) {
            self.offer_item(config, writer, current, false).await?;
            return Ok(());
        }
        write_clipboard_text(&config.clipboard, &remote_text).await?;
        self.apply_generation = self.apply_generation.wrapping_add(1);
        self.tracker.mark_observed(Some(remote_id));
        if let Some(origin) = &self.records_phone_writes {
            origin.record(remote_id);
        }
        tracing::info!("updated Linux clipboard from peer");
        Ok(())
    }

    async fn send_local_offer(
        &mut self,
        config: &AppConfig,
        writer: &mut impl FrameSink,
    ) -> Result<bool> {
        let current = read_clipboard_item(&config.clipboard).await?;
        self.offer_item(config, writer, current, true).await
    }

    async fn send_local_text_offer(
        &mut self,
        config: &AppConfig,
        writer: &mut impl FrameSink,
    ) -> Result<bool> {
        let Some(text) = read_clipboard_text(&config.clipboard).await? else {
            return Ok(false);
        };
        let item = ClipboardItem::Text(text.clone());
        let Some(sequence) = self.tracker.offer_current(Some(item.id())) else {
            return Ok(false);
        };
        self.send_text(writer, sequence, text).await
    }

    /// Reads the clipboard inline and offers it. Phone sessions carry no
    /// input, so a slow read there has nothing to delay.
    async fn send_changed_offer(
        &mut self,
        config: &AppConfig,
        writer: &mut impl FrameSink,
    ) -> Result<bool> {
        let current = read_clipboard_item(&config.clipboard).await?;
        self.offer_item(config, writer, current, false).await
    }

    async fn offer_item(
        &mut self,
        config: &AppConfig,
        writer: &mut impl FrameSink,
        current: Option<ClipboardItem>,
        force: bool,
    ) -> Result<bool> {
        let current_id = current.as_ref().map(ClipboardItem::id);
        if let (Some(origin), Some(id)) = (&self.withholds_phone_content, &current_id)
            && origin.is_from_phone(id)
        {
            self.tracker.mark_observed(current_id);
            return Ok(false);
        }
        let sequence = if force {
            self.tracker.offer_current(current_id)
        } else {
            self.tracker.offer_if_changed(current_id)
        };
        let Some(sequence) = sequence else {
            return Ok(false);
        };
        match current {
            Some(ClipboardItem::Text(text)) => self.send_text(writer, sequence, text).await,
            Some(ClipboardItem::Image(image))
                if self.peer.images && config.clipboard.images_enabled =>
            {
                self.cancel_outgoing(writer).await?;
                self.outgoing = Some(OutgoingClipboardTransfer::image(
                    self.next_transfer_id(),
                    sequence,
                    image,
                ));
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Sends text inline when it fits in one encrypted frame, otherwise as a
    /// chunked transfer. Text that is too large for a peer without chunking is
    /// skipped with a warning instead of failing the session.
    async fn send_text(
        &mut self,
        writer: &mut impl FrameSink,
        sequence: u64,
        text: String,
    ) -> Result<bool> {
        self.cancel_outgoing(writer).await?;
        let frame = Frame::Clipboard(ClipboardEvent::TextOffer { sequence, text });
        if fits_secure_frame(&frame) {
            write_secure_frame_writer(writer, &frame).await?;
            return Ok(true);
        }
        let Frame::Clipboard(ClipboardEvent::TextOffer { text, .. }) = frame else {
            unreachable!("frame was constructed as a text offer");
        };
        if !self.peer.text_chunks {
            tracing::warn!(
                bytes = text.len(),
                "clipboard text is too large for one frame and the peer cannot receive chunked text; not sent"
            );
            return Ok(false);
        }
        tracing::info!(
            bytes = text.len(),
            "sending clipboard text as a chunked transfer"
        );
        self.outgoing = Some(OutgoingClipboardTransfer::text(
            self.next_transfer_id(),
            sequence,
            text,
        ));
        Ok(true)
    }

    async fn cancel_outgoing(&mut self, writer: &mut impl FrameSink) -> Result<()> {
        if let Some(active) = self.outgoing.take() {
            write_secure_frame_writer(
                writer,
                &Frame::Clipboard(active.cancel_event(ClipboardCancelReason::Replaced)),
            )
            .await?;
        }
        Ok(())
    }

    fn next_transfer_id(&mut self) -> u64 {
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1).max(1);
        self.next_transfer_id
    }

    async fn send_next_image_frame(&mut self, writer: &mut impl FrameSink) -> Result<bool> {
        let Some(transfer) = self.outgoing.as_mut() else {
            return Ok(false);
        };
        let Some(event) = transfer.next_event() else {
            self.outgoing = None;
            return Ok(false);
        };
        let completed = matches!(
            event,
            ClipboardEvent::ImageEnd { .. } | ClipboardEvent::TextEnd { .. }
        );
        write_secure_frame_writer(writer, &Frame::Clipboard(event)).await?;
        if completed {
            self.outgoing = None;
        }
        Ok(completed)
    }
}

#[derive(Default, Clone, PartialEq, Eq)]
struct ReceiverInputStats {
    motion: u64,
    buttons: u64,
    wheel: u64,
    keys: u64,
    all_keys_up: u64,
    clipboard: u64,
    control: u64,
    return_releases: u64,
    heartbeats: u64,
}

impl ReceiverInputStats {
    fn record_input(&mut self, event: &InputEvent) {
        match event {
            InputEvent::PointerMotion { .. } => {
                self.motion = self.motion.saturating_add(1);
            }
            InputEvent::PointerButton { .. } => {
                self.buttons = self.buttons.saturating_add(1);
            }
            InputEvent::PointerWheel { .. } => {
                self.wheel = self.wheel.saturating_add(1);
            }
            InputEvent::Key { .. } => {
                self.keys = self.keys.saturating_add(1);
            }
            InputEvent::AllKeysUp => {
                self.all_keys_up = self.all_keys_up.saturating_add(1);
            }
        }
    }

    /// Logs the counters if they changed since the last line, so an idle
    /// session doesn't fill the log.
    fn log_if_changed(&self, path: &Path, side: &str, logged: &mut Option<Self>) {
        if logged.as_ref() == Some(self) {
            return;
        }
        *logged = Some(self.clone());
        append_portable_log(
            path,
            format!(
                "{side} status motion={} buttons={} wheel={} keys={} all_keys_up={} clipboard={} control={} return_releases={} heartbeats={}",
                self.motion,
                self.buttons,
                self.wheel,
                self.keys,
                self.all_keys_up,
                self.clipboard,
                self.control,
                self.return_releases,
                self.heartbeats
            ),
        );
    }
}

fn should_release_legacy_controller(
    input_forwarding_enabled: bool,
    controller_supports_input_toggle: bool,
    control: &ControlEvent,
) -> bool {
    !input_forwarding_enabled
        && !controller_supports_input_toggle
        && matches!(control, ControlEvent::EnterRemote { .. })
}

/// Watches the real cursor while this node receives remote input and reports
/// when it reaches the return edge.
///
/// The cursor query runs in a background task, so it never delays input
/// injection. Edge confirmations are counted inside that task, so every
/// confirmation is a fresh sample rather than a re-read of a cached position.
/// Each result carries the arming generation; results from an earlier arming
/// are ignored.
struct RemoteReturnWatcher {
    output: Option<OutputInfo>,
    edge: Option<Edge>,
    generation: u64,
    motion_seen: Arc<AtomicBool>,
    poller: Option<JoinHandle<()>>,
    release_tx: mpsc::UnboundedSender<(u64, ControlEvent)>,
    release_rx: mpsc::UnboundedReceiver<(u64, ControlEvent)>,
}

impl RemoteReturnWatcher {
    fn new(screen_info: Option<ScreenInfo>) -> Self {
        let output = screen_info.and_then(|info| {
            info.outputs
                .iter()
                .find(|output| output.name == info.primary_output)
                .cloned()
                .or_else(|| info.outputs.first().cloned())
        });
        let (release_tx, release_rx) = mpsc::unbounded_channel();
        Self {
            output,
            edge: None,
            generation: 0,
            motion_seen: Arc::new(AtomicBool::new(false)),
            poller: None,
            release_tx,
            release_rx,
        }
    }

    fn record_control(&mut self, control: &ControlEvent) {
        match control {
            ControlEvent::EnterRemote { edge, .. } => self.arm(*edge),
            ControlEvent::ReleaseToLocal { .. }
            | ControlEvent::LeaveRemote { .. }
            | ControlEvent::SetInputForwarding { enabled: false } => self.disarm(),
            ControlEvent::SetInputForwarding { enabled: true } => {}
        }
    }

    fn arm(&mut self, edge: Edge) {
        self.disarm();
        self.edge = Some(edge);
        let Some(output) = self.output.clone() else {
            return;
        };
        self.motion_seen.store(false, Ordering::Relaxed);
        self.poller = Some(tokio::spawn(poll_return_edge(
            self.generation,
            edge,
            output,
            self.motion_seen.clone(),
            self.release_tx.clone(),
        )));
    }

    fn disarm(&mut self) {
        self.edge = None;
        self.generation = self.generation.wrapping_add(1);
        if let Some(poller) = self.poller.take() {
            poller.abort();
        }
    }

    /// Records that remote motion was injected. The poller only samples the
    /// cursor while motion is arriving, matching the previous inline check.
    fn note_motion(&self) {
        if self.poller.is_some() {
            self.motion_seen.store(true, Ordering::Relaxed);
        }
    }

    fn retry_release(&mut self) {
        if let Some(edge) = self.edge {
            // A gated session must get a fresh confirmation after it resumes,
            // rather than applying a cached cursor position or losing the arm.
            self.arm(edge);
        }
    }

    /// Resolves with the release control once the poller confirms the edge.
    /// Receiving from the channel is cancellation-safe inside `select!`.
    async fn next_release(&mut self) -> ControlEvent {
        loop {
            let Some((generation, control)) = self.release_rx.recv().await else {
                return future::pending().await;
            };
            if generation == self.generation && self.edge.is_some() {
                return control;
            }
        }
    }
}

impl Drop for RemoteReturnWatcher {
    fn drop(&mut self) {
        if let Some(poller) = self.poller.take() {
            poller.abort();
        }
    }
}

async fn poll_return_edge(
    generation: u64,
    edge: Edge,
    output: OutputInfo,
    motion_seen: Arc<AtomicBool>,
    release_tx: mpsc::UnboundedSender<(u64, ControlEvent)>,
) {
    time::sleep(RETURN_EDGE_ENTRY_GRACE).await;
    let mut poll = time::interval(RETURN_EDGE_POLL_INTERVAL);
    poll.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let mut confirmations = 0_u8;
    let mut last_failure_log: Option<Instant> = None;
    loop {
        poll.tick().await;
        if !motion_seen.swap(false, Ordering::Relaxed) {
            continue;
        }
        let cursor = match time::timeout(RETURN_EDGE_QUERY_TIMEOUT, hyprland_cursor_position())
            .await
        {
            Ok(Ok(cursor)) => cursor,
            failure => {
                confirmations = 0;
                if last_failure_log
                    .is_none_or(|logged| logged.elapsed() >= RETURN_EDGE_FAILURE_LOG_INTERVAL)
                {
                    match failure {
                        Ok(Err(error)) => {
                            tracing::warn!(%error, "failed to query the cursor for the return edge");
                        }
                        _ => tracing::warn!("cursor query for the return edge timed out"),
                    }
                    last_failure_log = Some(Instant::now());
                }
                continue;
            }
        };
        if !real_cursor_at_return_edge(cursor, &output, edge) {
            confirmations = 0;
            continue;
        }
        confirmations = confirmations.saturating_add(1);
        if confirmations < RETURN_EDGE_CONFIRMATIONS {
            continue;
        }
        let normalized_position = normalized_perpendicular(
            edge,
            Point {
                x: f64::from(cursor.x),
                y: f64::from(cursor.y),
            },
            Rect {
                x: f64::from(output.x),
                y: f64::from(output.y),
                width: output.width,
                height: output.height,
            },
        );
        let _ = release_tx.send((
            generation,
            ControlEvent::LeaveRemote {
                edge,
                normalized_position,
            },
        ));
        return;
    }
}

fn real_cursor_at_return_edge(cursor: HyprCursorPosition, output: &OutputInfo, edge: Edge) -> bool {
    let left = output.x;
    let top = output.y;
    let right = output.x + output.width.saturating_sub(1) as i32;
    let bottom = output.y + output.height.saturating_sub(1) as i32;

    match edge {
        Edge::Left => cursor.x >= right - RETURN_EDGE_MARGIN,
        Edge::Right => cursor.x <= left + RETURN_EDGE_MARGIN,
        Edge::Top => cursor.y >= bottom - RETURN_EDGE_MARGIN,
        Edge::Bottom => cursor.y <= top + RETURN_EDGE_MARGIN,
    }
}

fn spawn_controller_reader(mut reader: TcpFrameReader) -> mpsc::UnboundedReceiver<Result<Frame>> {
    let (sender, receiver) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let frame = read_secure_frame_reader(&mut reader)
                .await
                .context("failed to read controller frame");
            let should_stop = frame.is_err();
            if sender.send(frame).is_err() || should_stop {
                break;
            }
        }
    });
    receiver
}

enum TrayCommandEvent {
    Command(TrayCommand),
    Closed,
}

async fn recv_tray_command(
    receiver: &mut Option<mpsc::UnboundedReceiver<TrayCommand>>,
) -> TrayCommandEvent {
    let Some(command_rx) = receiver.as_mut() else {
        return future::pending().await;
    };

    match command_rx.recv().await {
        Some(command) => TrayCommandEvent::Command(command),
        None => {
            *receiver = None;
            TrayCommandEvent::Closed
        }
    }
}

async fn write_secure_frame(session: &mut NoiseSession<TcpStream>, frame: &Frame) -> Result<()> {
    let payload = encode_frame(frame)?;
    session.write_packet(&payload).await?;
    Ok(())
}

/// Where a session's frames go: written inline (computer sessions) or
/// queued for a writer task (phone sessions).
pub(crate) trait FrameSink: Send {
    fn send_frame(&mut self, frame: &Frame)
    -> impl std::future::Future<Output = Result<()>> + Send;
}

impl FrameSink for ScheduledNoiseWriter {
    async fn send_frame(&mut self, frame: &Frame) -> Result<()> {
        self.write(frame).await?;
        Ok(())
    }
}

impl FrameSink for edge_protocol::outbox::Outbox {
    /// Clipboard chunks take the clipboard's bulk turn; everything else is
    /// control. The session only offers a chunk when that slot is free.
    async fn send_frame(&mut self, frame: &Frame) -> Result<()> {
        use edge_protocol::scheduler::BulkClass;
        let chunk = matches!(
            frame,
            Frame::Clipboard(ClipboardEvent::ImageChunk { .. } | ClipboardEvent::TextChunk { .. })
        );
        if chunk
            && self
                .bulk(BulkClass::Clipboard, frame.clone(), Some("clipboard"))
                .map_err(anyhow::Error::msg)?
        {
            return Ok(());
        }
        self.control_tagged(frame.clone(), chunk.then_some("clipboard"))
            .map_err(anyhow::Error::msg)
    }
}

async fn write_secure_frame_writer(writer: &mut impl FrameSink, frame: &Frame) -> Result<()> {
    writer.send_frame(frame).await
}

async fn read_secure_frame(session: &mut NoiseSession<TcpStream>) -> Result<Frame> {
    let payload = session.read_packet().await?;
    Ok(decode_frame(&payload)?)
}

async fn read_secure_frame_reader(reader: &mut TcpFrameReader) -> Result<Frame> {
    Ok(reader.read().await?)
}

fn default_config_path() -> PathBuf {
    portable_config_path("receiver.toml")
}

#[derive(Debug, Clone)]
enum ReceiverBackend {
    Libei(LibeiBackend),
    Uinput(UinputBackend),
    Hyprland(HyprlandVirtualInputBackend),
    LogOnly,
}

impl ReceiverBackend {
    fn label(&self) -> &'static str {
        match self {
            Self::Libei(_) => "libei",
            Self::Uinput(_) => "uinput",
            Self::Hyprland(_) => "hyprland",
            Self::LogOnly => "log",
        }
    }

    fn from_config(config: &AppConfig) -> Result<Self> {
        let requested = config.input.inject.backend.to_ascii_lowercase();
        let libei = LibeiBackend::probe();

        match requested.as_str() {
            "auto" => {
                if is_niri_session() {
                    match UinputBackend::connect() {
                        Ok(backend) => {
                            tracing::info!("using uinput input backend for Niri session");
                            return Ok(Self::Uinput(backend));
                        }
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                "failed to initialize Niri-compatible uinput backend; trying other input backends"
                            );
                        }
                    }
                }

                if libei.is_available() {
                    match LibeiBackend::connect() {
                        Ok(backend) => {
                            tracing::info!(
                                pkg_config = backend.pkg_config_name(),
                                version = backend.version().unwrap_or("unknown"),
                                "using libei input backend"
                            );
                            return Ok(Self::Libei(backend));
                        }
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                pkg_config = libei.pkg_config_name(),
                                version = libei.version().unwrap_or("unknown"),
                                "failed to initialize libei; trying Hyprland virtual input backend"
                            );
                        }
                    }
                } else {
                    tracing::warn!(
                        pkg_config = libei.pkg_config_name(),
                        "libei was not found through pkg-config; trying Hyprland virtual input backend"
                    );
                }

                match HyprlandVirtualInputBackend::connect() {
                    Ok(backend) => {
                        tracing::info!("using Hyprland virtual input backend");
                        Ok(Self::Hyprland(backend))
                    }
                    Err(err) => Err(err).context(
                        "input.backend is \"auto\", but no real input backend could be initialized; \
                         ensure the receiver starts inside the graphical session or set \
                         input.backend = \"log\" explicitly for protocol-only testing",
                    ),
                }
            }
            "hyprland" => {
                let backend = HyprlandVirtualInputBackend::connect().context(
                    "input.backend is \"hyprland\", but Hyprland virtual input initialization failed",
                )?;
                tracing::info!("using Hyprland virtual input backend");
                Ok(Self::Hyprland(backend))
            }
            "uinput" => {
                let backend = UinputBackend::connect().context(
                    "input.backend is \"uinput\", but /dev/uinput initialization failed",
                )?;
                tracing::info!("using Linux uinput backend");
                Ok(Self::Uinput(backend))
            }
            "libei" if libei.is_available() => {
                let backend = LibeiBackend::connect()
                    .context("input.backend is \"libei\", but libei initialization failed")?;
                tracing::info!(
                    pkg_config = backend.pkg_config_name(),
                    version = backend.version().unwrap_or("unknown"),
                    "using libei input backend"
                );
                Ok(Self::Libei(backend))
            }
            "libei" => anyhow::bail!(
                "input.backend is \"libei\", but {} is not available through pkg-config",
                libei.pkg_config_name()
            ),
            "log" | "mock" | "none" => {
                tracing::warn!("using log-only input backend; no local input will be injected");
                Ok(Self::LogOnly)
            }
            other => {
                anyhow::bail!(
                    "unsupported input.backend \"{other}\"; expected auto, uinput, hyprland, libei, or log"
                )
            }
        }
    }

    async fn inject(&self, event: InputEvent) -> Result<()> {
        match self {
            Self::Libei(backend) => backend.inject(event).await.map_err(Into::into),
            Self::Uinput(backend) => backend.inject(event).await.map_err(Into::into),
            Self::Hyprland(backend) => backend.inject(event).await.map_err(Into::into),
            Self::LogOnly => {
                tracing::info!(?event, "received input event");
                Ok(())
            }
        }
    }

    async fn all_keys_up(&self) -> Result<()> {
        match self {
            Self::Libei(backend) => backend.all_keys_up().await.map_err(Into::into),
            Self::Uinput(backend) => backend.all_keys_up().await.map_err(Into::into),
            Self::Hyprland(backend) => backend.all_keys_up().await.map_err(Into::into),
            Self::LogOnly => {
                tracing::info!("received all-keys-up");
                Ok(())
            }
        }
    }
}

fn is_niri_session() -> bool {
    ["XDG_CURRENT_DESKTOP", "XDG_SESSION_DESKTOP"]
        .into_iter()
        .filter_map(std::env::var_os)
        .filter_map(|value| value.into_string().ok())
        .any(|value| desktop_names_include_niri(&value))
        || std::env::var_os("NIRI_SOCKET").is_some()
}

fn desktop_names_include_niri(value: &str) -> bool {
    value
        .split([':', ';'])
        .any(|desktop| desktop.eq_ignore_ascii_case("niri"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gated_return_release_is_rearmed_and_requires_a_fresh_confirmation() {
        let mut watcher = RemoteReturnWatcher::new(None);
        watcher.arm(Edge::Left);
        let old_generation = watcher.generation;
        let control = ControlEvent::LeaveRemote {
            edge: Edge::Left,
            normalized_position: 0.5,
        };
        watcher
            .release_tx
            .send((old_generation, control.clone()))
            .unwrap();
        assert_eq!(watcher.next_release().await, control);
        // Both session loops retry when paused, suspended, or no longer receivers.
        watcher.retry_release();
        assert_eq!(watcher.edge, Some(Edge::Left));
        assert_ne!(watcher.generation, old_generation);
        watcher
            .release_tx
            .send((old_generation, control.clone()))
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), watcher.next_release())
                .await
                .is_err()
        );
        watcher
            .release_tx
            .send((watcher.generation, control.clone()))
            .unwrap();
        assert_eq!(watcher.next_release().await, control);
        watcher.disarm();
        assert!(watcher.edge.is_none());
    }

    #[tokio::test]
    async fn return_watcher_ignores_results_from_an_earlier_arming() {
        let mut watcher = RemoteReturnWatcher::new(None);
        watcher.record_control(&ControlEvent::EnterRemote {
            edge: Edge::Left,
            normalized_position: 0.5,
        });
        let stale = watcher.generation.wrapping_sub(1);
        let current = watcher.generation;
        for (generation, normalized_position) in [(stale, 0.1), (current, 0.9)] {
            watcher
                .release_tx
                .send((
                    generation,
                    ControlEvent::LeaveRemote {
                        edge: Edge::Left,
                        normalized_position,
                    },
                ))
                .unwrap();
        }
        let control = tokio::time::timeout(Duration::from_secs(1), watcher.next_release())
            .await
            .unwrap();
        assert_eq!(
            control,
            ControlEvent::LeaveRemote {
                edge: Edge::Left,
                normalized_position: 0.9,
            }
        );
        assert_eq!(watcher.edge, Some(Edge::Left));
        watcher.disarm();
        assert!(watcher.edge.is_none());

        watcher
            .release_tx
            .send((
                current,
                ControlEvent::LeaveRemote {
                    edge: Edge::Left,
                    normalized_position: 0.9,
                },
            ))
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), watcher.next_release())
                .await
                .is_err(),
            "a disarmed watcher must not release again"
        );
    }

    #[test]
    fn log_timestamps_are_readable_utc() {
        let at =
            |seconds: u64, millis: u64| UNIX_EPOCH + Duration::from_millis(seconds * 1000 + millis);
        assert_eq!(utc_timestamp(at(0, 0)), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            utc_timestamp(at(951_782_400, 5)),
            "2000-02-29T00:00:00.005Z"
        );
        assert_eq!(
            utc_timestamp(at(1_791_895_167, 237)),
            "2026-10-13T12:39:27.237Z"
        );
    }

    #[test]
    fn the_portable_log_rotates_when_large() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("receiver.log");
        std::fs::write(&path, vec![b'x'; PORTABLE_LOG_MAX_BYTES as usize + 1]).unwrap();

        append_portable_log(&path, "fresh");

        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .ends_with(" fresh\n")
        );
        assert_eq!(
            std::fs::metadata(dir.path().join("receiver.log.1"))
                .unwrap()
                .len(),
            PORTABLE_LOG_MAX_BYTES + 1
        );
    }

    #[test]
    fn only_the_connected_peer_may_replace_a_live_session() {
        assert!(is_connected_peer("windows", "fp-a", "windows", "fp-a"));
        // Same name with a different key: someone else, or a re-paired peer
        // that must wait for the live session to end.
        assert!(!is_connected_peer("windows", "fp-a", "windows", "fp-b"));
        assert!(!is_connected_peer("windows", "fp-a", "laptop", "fp-a"));
    }

    #[test]
    fn recognizes_niri_in_desktop_name_lists() {
        assert!(desktop_names_include_niri("niri"));
        assert!(desktop_names_include_niri("NIRI"));
        assert!(desktop_names_include_niri("niri:GNOME"));
        assert!(!desktop_names_include_niri("Hyprland"));
    }

    #[test]
    fn controller_hello_must_match_noise_identity() {
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            device_name: "Main PC".to_string(),
            role: Role::Controller,
            public_key_fingerprint: "actual".to_string(),
            capabilities: Vec::new(),
            extensions: Vec::new(),
            node_capabilities: Vec::new(),
        };
        assert!(validate_controller_hello(&hello, "actual").is_ok());
        assert!(validate_controller_hello(&hello, "different").is_err());
    }

    #[test]
    fn disabled_input_releases_a_legacy_controller_on_each_remote_entry() {
        let enter = ControlEvent::EnterRemote {
            edge: Edge::Left,
            normalized_position: 0.5,
        };

        assert!(should_release_legacy_controller(false, false, &enter));
        assert!(!should_release_legacy_controller(true, false, &enter));
        assert!(!should_release_legacy_controller(false, true, &enter));
        assert!(!should_release_legacy_controller(
            false,
            false,
            &ControlEvent::ReleaseToLocal {
                reason: ReleaseReason::UserRequest,
            },
        ));
    }

    #[test]
    fn linux_release_lands_on_the_matching_local_edge() {
        let screen = ScreenInfo {
            outputs: vec![OutputInfo {
                name: "DP-1".to_string(),
                width: 2560,
                height: 1440,
                scale: 1.25,
                x: -1920,
                y: 0,
            }],
            primary_output: "DP-1".to_string(),
        };

        assert_eq!(
            linux_release_cursor(Some(&screen), Edge::Left, 0.25),
            Some((-1917.0, 360.0))
        );
        assert_eq!(
            linux_release_cursor(Some(&screen), Edge::Right, 0.25),
            Some((636.0, 360.0))
        );
        assert_eq!(
            linux_release_cursor(Some(&screen), Edge::Top, 0.25),
            Some((-1280.0, 3.0))
        );
        assert_eq!(
            linux_release_cursor(Some(&screen), Edge::Bottom, 0.25),
            Some((-1280.0, 1436.0))
        );
    }

    #[test]
    fn empty_capture_output_reuses_the_injection_output() {
        let mut config = AppConfig::receiver_default();
        assert_eq!(linux_capture_output(&config), "eDP-1");
        config.input.capture.output = "DP-2".to_string();
        assert_eq!(linux_capture_output(&config), "DP-2");
        assert_eq!(
            peer_position_to_edge(edge_common::PeerPosition::Top),
            Edge::Top
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn controller_socket_is_low_latency_and_uses_bounded_user_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let connect = TcpStream::connect(address);
        let accept = listener.accept();
        let (client, accepted) = tokio::join!(connect, accept);
        let _client = client.unwrap();
        let (server, _) = accepted.unwrap();

        configure_controller_socket(&server).unwrap();

        assert!(server.nodelay().unwrap());
        assert_eq!(
            SockRef::from(&server).tcp_user_timeout().unwrap(),
            Some(CONTROLLER_STALL_TIMEOUT)
        );
    }

    #[tokio::test]
    async fn legacy_clipboard_config_is_migrated_with_images_enabled() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receiver.toml");
        tokio::fs::write(
            &path,
            r#"device_name = "Lua"
role = "receiver"
listen = "0.0.0.0:42420"

[clipboard]
enabled = true
text_only = true
max_bytes = 1048576
"#,
        )
        .await
        .unwrap();

        let config = load_or_create_config(&path).await.unwrap();
        let migrated = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(config.clipboard.images_enabled);
        assert!(migrated.contains("images_enabled = true"));
        assert!(!migrated.contains("text_only"));
    }

    #[tokio::test]
    async fn obsolete_text_only_key_is_dropped_without_re_enabling_images() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receiver.toml");
        tokio::fs::write(
            &path,
            r#"device_name = "Lua"
role = "receiver"
listen = "0.0.0.0:42420"

[clipboard]
enabled = true
text_only = true
images_enabled = false
max_bytes = 1048576
max_image_bytes = 4194304
"#,
        )
        .await
        .unwrap();

        let config = load_or_create_config(&path).await.unwrap();
        let migrated = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(!config.clipboard.images_enabled);
        assert!(!migrated.contains("text_only"));
        assert!(migrated.contains("images_enabled = false"));
    }

    #[test]
    fn both_computers_keep_the_same_connection_when_both_dial() {
        let (low, high) = ("aa:01", "bb:02");
        // The lower key keeps its own dial; the higher drops its own.
        assert!(keep_own_dial(low, high));
        assert!(!keep_own_dial(high, low));
    }

    #[test]
    fn the_lower_key_dials_first() {
        let paired = ["bb:02".to_string()];
        assert_eq!(dial_delay("aa:01", &paired, DIAL_RETRY), DIAL_RETRY);
        assert_eq!(
            dial_delay("cc:03", &paired, DIAL_RETRY),
            DIAL_RETRY + DIAL_DEFER
        );
        assert_eq!(dial_delay("cc:03", &[], Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn dial_failures_are_sorted_by_what_to_do_next() {
        assert_eq!(
            dial_failure("failed to connect to 192.168.0.9:42420"),
            DialFailure::Unreachable
        );
        assert_eq!(
            dial_failure("connection to 192.168.0.9:42420 timed out"),
            DialFailure::Unreachable
        );
        assert_eq!(
            dial_failure("peer error: duplicate_session: both computers connected at once"),
            DialFailure::Duplicate
        );
        assert_eq!(
            dial_failure("Upgrade the other computer to protocol 2"),
            DialFailure::UpgradeRequired
        );
        assert_eq!(
            dial_failure("pairing needs approval on both computers"),
            DialFailure::Other
        );
    }

    #[test]
    fn paired_computers_come_from_pins_and_the_old_config_pin() {
        let mut pins = PinStore::default();
        pins.pin("Tera", "bb:02");
        let mut config = AppConfig::receiver_default();
        assert_eq!(paired_computer_keys(&pins, &config), ["bb:02"]);
        config.peer.pinned_fingerprint = "cc:03".to_string();
        assert_eq!(paired_computer_keys(&pins, &config), ["bb:02", "cc:03"]);
        config.peer.pinned_fingerprint = "bb:02".to_string();
        assert_eq!(paired_computer_keys(&pins, &config), ["bb:02"]);
    }

    #[test]
    fn the_accepting_side_saves_the_layout_from_its_own_side() {
        // The dialler says this computer sits to its right, so the dialler
        // sits to this computer's left.
        assert_eq!(
            edge_to_peer_position(opposite_edge(Edge::Right)),
            edge_common::PeerPosition::Left
        );
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            assert_eq!(peer_position_to_edge(edge_to_peer_position(edge)), edge);
        }
    }
}
