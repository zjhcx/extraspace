//! The orchestration loop.
//!
//! One `run` task owns the whole lifecycle; everything else is a child task it
//! can abort. Teardown is therefore simple: cancel the children, close the mutter
//! session, undo the adb forwards.
//!
//! The display half (`mutter` virtual monitor + `VideoPipeline`) is deliberately
//! decoupled from the USB transport link half (`Link`):
//!
//! * When the host locks its screen or enters suspend (`PrepareForSleep(true)`), or
//!   when the tablet turns its screen off, `VideoPipeline` transitions to
//!   `gst::State::Paused` while `mutter` stays open so the virtual monitor is
//!   never destroyed and desktop windows stay where they are.
//! * An independent bidirectional socket (`extraspace-power`, [`Channel::Power`])
//!   carries lock/unlock/suspend/resume transitions and wall-clock timestamps
//!   between host and tablet without waiting behind video frames or touch bursts.
//! * If USB VBUS resets while the host is suspended, resuming re-attaches a fresh
//!   [`Link`] onto the existing `mutter` session + `VideoPipeline` seamlessly.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{broadcast, mpsc, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};
use xs_mutter::{CaptureSource, CursorMode, DisplayConfig, MonitorPlacement};
use xs_proto::{
    flags, Channel, ControlKind, Hello, PowerEvent, PowerKind, TouchAction, TouchEvent, VideoConfig,
};
use xs_transport::{FrameReader, FrameWriter, Transport, TransportHandle};
use xs_video::{EncodedFrame, VideoConfig as PipelineConfig, VideoPipeline};

use crate::adaptive::{AdaptiveController, BitrateBounds, HealthSample};
use crate::power::{self, HostPowerSignal, PowerCoordinator};
use crate::{Command, ConnectStep, Event, State, Stats};

/// How often we probe round-trip latency.
const PING_INTERVAL: Duration = Duration::from_millis(500);

/// Minimum spacing between RFI-triggered forced IDR frames so a burst of
/// overwritten/dropped P-frames produces a single clean recovery IDR rather than
/// an IDR storm.
const MIN_RFI_INTERVAL: Duration = Duration::from_millis(60);

/// Timeout when flushing a power-state frame prior to host suspend.
const POWER_SEND_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayMode {
    /// A new monitor: the desktop gets bigger.
    Extend,
    /// A copy of an existing monitor.
    Mirror,
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub mode: DisplayMode,
    /// Logical scale. See [`virtual_size_for`] for what this actually does.
    pub scale: f64,
    pub framerate: u32,
    pub bounds: BitrateBounds,
    /// Connector to mirror when [`DisplayMode::Mirror`], e.g. `DP-3`.
    pub mirror_source: Option<String>,
    /// Saved virtual monitor position relative to a physical display.
    pub placement: Option<MonitorPlacement>,
    /// Companion APK to push, if bundled with the build.
    pub apk_path: Option<PathBuf>,
    pub apk_version: u32,
    pub camera_enabled: bool,
    pub camera_id: String,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            mode: DisplayMode::Extend,
            scale: 1.0,
            framerate: 60,
            bounds: BitrateBounds::default(),
            mirror_source: None,
            placement: None,
            apk_path: None,
            apk_version: 6,
            camera_enabled: false,
            camera_id: "0".into(),
        }
    }
}

/// Turns a panel size and a scale into the resolution to actually stream.
///
/// Dimensions are forced even because H.264 4:2:0 chroma cannot represent an odd
/// width or height; encoders either reject it or silently pad.
pub fn virtual_size_for(panel_width: u32, panel_height: u32, scale: f64) -> (u32, u32) {
    let scale = scale.clamp(1.0, 3.0);
    let w = ((panel_width as f64 / scale).round() as u32).max(640);
    let h = ((panel_height as f64 / scale).round() as u32).max(480);
    (w & !1, h & !1)
}

type SharedWriter = Arc<Mutex<FrameWriter<OwnedWriteHalf>>>;

/// USB socket link half attached to a live [`Active`] display session.
struct Link {
    transport: TransportHandle,
    _idle_camera: Option<tokio::net::TcpStream>,
    control_writer: SharedWriter,
    power_writer: SharedWriter,
    alive: Arc<AtomicBool>,
    tasks: Vec<JoinHandle<()>>,
}

impl Link {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    fn abort_tasks(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

/// Everything belonging to one live virtual-display session.
struct Active {
    mutter: Arc<xs_mutter::Session>,
    pipeline: Arc<VideoPipeline>,
    /// Held behind a mutex so transport link replacement during suspend/resume
    /// never drops the receiver (which would send EOS to `appsink`).
    frames_rx: Arc<Mutex<mpsc::Receiver<EncodedFrame>>>,
    controller: Arc<Mutex<AdaptiveController>>,
    bitrate_tx: mpsc::UnboundedSender<u32>,
    display_tasks: Vec<JoinHandle<()>>,
    link: Link,
    device_name: String,
    encoder_name: String,
    width: u32,
    height: u32,
    panel_width: u32,
    panel_height: u32,
    framerate: u32,
}

impl Active {
    fn streaming_state(&self) -> State {
        State::Streaming {
            device: self.device_name.clone(),
            width: self.width,
            height: self.height,
            panel_width: self.panel_width,
            panel_height: self.panel_height,
            encoder: self.encoder_name.clone(),
            paused: self.pipeline.is_paused(),
        }
    }

    /// Synchronises GStreamer `Paused` / `Playing` state with [`PowerCoordinator`]
    /// without touching the Mutter virtual monitor.
    fn reconcile_pipeline(&self, coord: &PowerCoordinator, events: &broadcast::Sender<Event>) {
        let want_paused = coord.should_pause_pipeline();
        let was_paused = self.pipeline.is_paused();
        if want_paused && !was_paused {
            if let Err(e) = self.pipeline.pause() {
                warn!(error = %e, "could not pause video pipeline");
            }
            let _ = events.send(Event::State(self.streaming_state()));
        } else if !want_paused && was_paused {
            if let Err(e) = self.pipeline.resume() {
                warn!(error = %e, "could not resume video pipeline");
            }
            let _ = events.send(Event::State(self.streaming_state()));
        }
    }

    async fn send_power(&self, kind: PowerKind, coord: &PowerCoordinator, reason: &str) {
        let mono = monotonic_us();
        let ev = coord.make_host_event(mono, reason);
        let Ok(payload) = serde_json::to_vec(&ev) else {
            return;
        };
        let writer = Arc::clone(&self.link.power_writer);
        let fut = async move {
            writer
                .lock()
                .await
                .write_frame(Channel::Power, kind as u8, 0, mono, &payload)
                .await
        };
        if let Err(e) = tokio::time::timeout(POWER_SEND_TIMEOUT, fut).await {
            debug!(?e, ?kind, "sending power event timed out");
        }
    }

    async fn shutdown(mut self) {
        for task in self.display_tasks.drain(..) {
            task.abort();
        }
        self.link.abort_tasks();
        self.pipeline.stop();
        self.link.transport.disconnect().await;
        if let Err(e) = self.mutter.close().await {
            debug!(error = %e, "mutter session close");
        }
        info!("session stopped");
    }
}

pub async fn run(
    mut config: SessionConfig,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: broadcast::Sender<Event>,
) {
    let mut active: Option<Active> = None;
    let shared_placement = Arc::new(std::sync::Mutex::new(config.placement.clone()));

    let initial_locked = power::query_host_locked().await;
    let mut power_coord = PowerCoordinator::new(initial_locked);
    let mut host_power_rx = power::spawn_host_monitor();
    let (tablet_power_tx, mut tablet_power_rx) =
        mpsc::unbounded_channel::<(PowerKind, PowerEvent)>();

    let emit = |state: State| {
        let _ = events.send(Event::State(state));
    };
    emit(State::Idle);

    loop {
        tokio::select! {
            maybe_cmd = commands.recv() => {
                let Some(command) = maybe_cmd else {
                    break;
                };
                match command {
                    Command::Connect => {
                        if active.is_some() {
                            continue;
                        }
                        if let Ok(g) = shared_placement.lock() {
                            config.placement = g.clone();
                        }
                        power_coord.host_locked = power::query_host_locked().await;
                        power_coord.tablet_sleeping = false;
                        active = try_connect(
                            &config,
                            &shared_placement,
                            &power_coord,
                            &tablet_power_tx,
                            &events,
                        )
                        .await;
                    }

                    Command::Disconnect => {
                        if let Some(session) = active.take() {
                            session.shutdown().await;
                        }
                        emit(State::Idle);
                    }

                    Command::SetScale(scale) => {
                        config.scale = scale;
                        if let Some(session) = active.take() {
                            session.shutdown().await;
                            if let Ok(g) = shared_placement.lock() {
                                config.placement = g.clone();
                            }
                            active = try_connect(
                                &config,
                                &shared_placement,
                                &power_coord,
                                &tablet_power_tx,
                                &events,
                            )
                            .await;
                        }
                    }

                    Command::SetMode(mode) => {
                        config.mode = mode;
                        if let Some(session) = active.take() {
                            session.shutdown().await;
                            if let Ok(g) = shared_placement.lock() {
                                config.placement = g.clone();
                            }
                            active = try_connect(
                                &config,
                                &shared_placement,
                                &power_coord,
                                &tablet_power_tx,
                                &events,
                            )
                            .await;
                        }
                    }

                    Command::SetBitrateBounds(bounds) => {
                        config.bounds = bounds;
                        if let Some(session) = active.as_ref() {
                            let mut controller = session.controller.lock().await;
                            controller.set_bounds(bounds);
                            session.pipeline.set_bitrate(controller.current_kbps());
                        }
                    }

                    Command::SetCamera { enabled, camera_id } => {
                        config.camera_enabled = enabled;
                        config.camera_id = camera_id.clone();
                        if let Some(session) = active.as_ref() {
                            if let Err(e) = send_camera_control(
                                &session.link.control_writer,
                                enabled,
                                &camera_id,
                            )
                            .await
                            {
                                warn!(error = %e, "camera control failed");
                                let _ = events.send(Event::Warning(format!("Camera: {e}")));
                            }
                        }
                    }

                    Command::Shutdown => {
                        if let Some(session) = active.take() {
                            session.shutdown().await;
                        }
                        break;
                    }
                }
            }

            Some(sig) = host_power_rx.recv() => {
                let now_ms = power::unix_time_ms();
                match sig {
                    HostPowerSignal::Locked => {
                        if power_coord.on_host_locked(now_ms) {
                            info!(unix_time_ms = now_ms, "host locked: pausing pipeline, keeping virtual display");
                            if let Some(session) = active.as_ref() {
                                session.reconcile_pipeline(&power_coord, &events);
                                session.send_power(PowerKind::HostLocked, &power_coord, "host-locked").await;
                            }
                        }
                    }

                    HostPowerSignal::Unlocked => {
                        if power_coord.on_host_unlocked(now_ms) {
                            info!(unix_time_ms = now_ms, "host unlocked: waking tablet and resuming pipeline");
                            if let Some(session) = active.as_mut() {
                                if !session.link.is_alive() {
                                    reattach_session_link(
                                        session,
                                        &config,
                                        &power_coord,
                                        &tablet_power_tx,
                                        &events,
                                    )
                                    .await;
                                }
                                session.link.transport.wake_tablet().await;
                                session.reconcile_pipeline(&power_coord, &events);
                                session
                                    .send_power(PowerKind::HostUnlocked, &power_coord, "host-unlocked")
                                    .await;
                            }
                        }
                    }

                    HostPowerSignal::Suspend { release_inhibitor } => {
                        power_coord.on_host_suspend(now_ms);
                        info!(
                            unix_time_ms = now_ms,
                            "host suspending: pausing pipeline, keeping virtual display, sleeping tablet"
                        );
                        if let Some(session) = active.as_ref() {
                            session.reconcile_pipeline(&power_coord, &events);
                            session
                                .send_power(PowerKind::HostSuspend, &power_coord, "host-suspend")
                                .await;
                            session.link.transport.sleep_tablet().await;
                        }
                        let _ = release_inhibitor.send(());
                    }

                    HostPowerSignal::Resume => {
                        let current_locked = power::query_host_locked().await;
                        power_coord.on_host_resume(now_ms, current_locked);
                        info!(
                            unix_time_ms = now_ms,
                            host_locked = current_locked,
                            "host resumed from suspend"
                        );
                        if let Some(session) = active.as_mut() {
                            if !session.link.is_alive() {
                                reattach_session_link(
                                    session,
                                    &config,
                                    &power_coord,
                                    &tablet_power_tx,
                                    &events,
                                )
                                .await;
                            }
                            if !current_locked {
                                session.link.transport.wake_tablet().await;
                            }
                            session
                                .send_power(PowerKind::HostResume, &power_coord, "host-resume")
                                .await;
                            session.reconcile_pipeline(&power_coord, &events);
                        }
                    }
                }
            }

            Some((kind, ev)) = tablet_power_rx.recv() => {
                let now_ms = power::unix_time_ms();
                power_coord.on_tablet_event(kind, &ev, now_ms);
                info!(
                    ?kind,
                    tablet_locked = ev.locked,
                    tablet_sleeping = ev.sleeping,
                    clock_offset_ms = power_coord.clock_offset_ms,
                    "received tablet power event on dedicated channel"
                );
                if let Some(session) = active.as_ref() {
                    session.reconcile_pipeline(&power_coord, &events);
                    if matches!(kind, PowerKind::TabletWake | PowerKind::TabletUnlocked)
                        && power_coord.host_locked
                    {
                        session
                            .send_power(PowerKind::HostLocked, &power_coord, "host-still-locked")
                            .await;
                    }
                }
            }
        }
    }
    debug!("engine loop exited");
}

/// Reconnects the 4 USB sockets onto an existing [`Active`] session when USB
/// re-enumerates across host suspend/resume, preserving `mutter` + `pipeline`.
async fn reattach_session_link(
    session: &mut Active,
    config: &SessionConfig,
    power_coord: &PowerCoordinator,
    tablet_power_tx: &mpsc::UnboundedSender<(PowerKind, PowerEvent)>,
    events: &broadcast::Sender<Event>,
) {
    info!("USB transport closed during sleep; re-attaching sockets without destroying virtual monitor");
    session.link.abort_tasks();
    match Transport::reconnect(config.apk_path.as_deref(), config.apk_version).await {
        Ok(transport) => {
            let (handle, control, video, camera, power_sock) = transport.split();
            let (control_rx, control_tx) = control.into_split();
            let mut control_reader = FrameReader::new(control_rx);
            let control_writer: SharedWriter = Arc::new(Mutex::new(FrameWriter::new(control_tx)));

            if let Err(e) = read_hello(&mut control_reader).await {
                warn!(error = %e, "reconnected tablet failed Hello handshake");
                handle.disconnect().await;
                return;
            }

            let current_kbps = session.controller.lock().await.current_kbps();
            match spawn_link(
                handle,
                control_reader,
                control_writer,
                video,
                camera,
                power_sock,
                session.width,
                session.height,
                session.framerate,
                current_kbps,
                config.camera_enabled,
                &config.camera_id,
                &session.mutter,
                &session.pipeline,
                &session.frames_rx,
                &session.controller,
                &session.bitrate_tx,
                power_coord,
                tablet_power_tx,
                events,
            )
            .await
            {
                Ok(new_link) => {
                    session.link = new_link;
                    info!("transport link re-attached to existing virtual monitor");
                }
                Err(e) => warn!(error = %e, "could not initialise re-attached link"),
            }
        }
        Err(e) => {
            warn!(error = %e, "could not reconnect USB transport after resume");
        }
    }
}

/// Connects and reports the outcome, returning the session on success.
async fn try_connect(
    config: &SessionConfig,
    shared_placement: &Arc<std::sync::Mutex<Option<MonitorPlacement>>>,
    power_coord: &PowerCoordinator,
    tablet_power_tx: &mpsc::UnboundedSender<(PowerKind, PowerEvent)>,
    events: &broadcast::Sender<Event>,
) -> Option<Active> {
    match connect(
        config,
        shared_placement,
        power_coord,
        tablet_power_tx,
        events,
    )
    .await
    {
        Ok(session) => {
            let _ = events.send(Event::State(session.streaming_state()));
            Some(session)
        }
        Err(e) => {
            error!(error = %e, "connect failed");
            let _ = events.send(Event::State(state_for_error(&e)));
            None
        }
    }
}

fn state_for_error(e: &anyhow::Error) -> State {
    match e.downcast_ref::<xs_transport::adb::Error>() {
        Some(xs_transport::adb::Error::Unauthorized(device)) => State::Unauthorized {
            device: device.clone(),
        },
        Some(xs_transport::adb::Error::NoDevice) => State::NoTablet,
        _ => State::Failed {
            message: format!("{e:#}"),
        },
    }
}

async fn connect(
    config: &SessionConfig,
    shared_placement: &Arc<std::sync::Mutex<Option<MonitorPlacement>>>,
    power_coord: &PowerCoordinator,
    tablet_power_tx: &mpsc::UnboundedSender<(PowerKind, PowerEvent)>,
    events: &broadcast::Sender<Event>,
) -> anyhow::Result<Active> {
    let step = |step: ConnectStep| {
        let _ = events.send(Event::State(State::Connecting { step }));
    };

    step(ConnectStep::LookingForTablet);
    let transport = Transport::connect(config.apk_path.as_deref(), config.apk_version).await?;
    let device_name = transport.device.display_name();
    let (handle, control, video, camera, power_sock) = transport.split();

    let (control_rx, control_tx) = control.into_split();
    let mut control_reader = FrameReader::new(control_rx);
    let control_writer: SharedWriter = Arc::new(Mutex::new(FrameWriter::new(control_tx)));

    step(ConnectStep::WaitingForHello);
    let hello = read_hello(&mut control_reader).await?;
    info!(
        device = %hello.device_name,
        panel = format!("{}x{}", hello.width, hello.height),
        android = %hello.android_release,
        "tablet said hello"
    );

    let (width, height) = virtual_size_for(hello.width, hello.height, config.scale);

    step(ConnectStep::CreatingDisplay);
    let source = match (config.mode, &config.mirror_source) {
        (DisplayMode::Mirror, Some(connector)) => CaptureSource::Monitor(connector.clone()),
        (DisplayMode::Mirror, None) => {
            match xs_mutter::list_monitors().await.unwrap_or_default().first() {
                Some(c) => CaptureSource::Monitor(c.clone()),
                None => CaptureSource::Virtual,
            }
        }
        (DisplayMode::Extend, _) => CaptureSource::Virtual,
    };

    let mutter = Arc::new(
        xs_mutter::Session::open(DisplayConfig {
            width,
            height,
            refresh_rate: config.framerate as f64,
            cursor_mode: CursorMode::Embedded,
            source,
        })
        .await?,
    );

    step(ConnectStep::StartingPipeline);
    let start_kbps = starting_bitrate(width, height, config.framerate, config.bounds);
    let pin_source_size = matches!(mutter.config().source, CaptureSource::Virtual);
    let (pipeline, frames) = VideoPipeline::new(
        mutter.node_id(),
        PipelineConfig {
            width,
            height,
            framerate: config.framerate,
            bitrate_kbps: start_kbps,
            pin_source_size,
        },
    )?;
    let encoder_name = pipeline.encoder().human_name().to_string();
    pipeline.start()?;
    if power_coord.should_pause_pipeline() {
        let _ = pipeline.pause();
    }
    let pipeline = Arc::new(pipeline);
    let frames_rx = Arc::new(Mutex::new(frames));

    let controller = Arc::new(Mutex::new(AdaptiveController::new(
        config.bounds,
        start_kbps,
    )));
    let (bitrate_tx, mut bitrate_rx) = mpsc::unbounded_channel::<u32>();
    let mut display_tasks = Vec::new();

    if matches!(mutter.config().source, CaptureSource::Virtual) {
        let mutter_for_layout = Arc::clone(&mutter);
        let initial = config.placement.clone();
        let shared_placement = Arc::clone(shared_placement);
        let events_for_layout = events.clone();
        let (place_tx, mut place_rx) = mpsc::unbounded_channel();

        display_tasks.push(tokio::spawn(async move {
            mutter_for_layout
                .restore_and_watch_placement(initial, place_tx)
                .await;
        }));
        display_tasks.push(tokio::spawn(async move {
            while let Some(placement) = place_rx.recv().await {
                if let Ok(mut guard) = shared_placement.lock() {
                    *guard = Some(placement.clone());
                }
                let _ = events_for_layout.send(Event::PlacementChanged(placement));
            }
        }));
    }

    {
        let pipeline = Arc::clone(&pipeline);
        display_tasks.push(tokio::spawn(async move {
            while let Some(kbps) = bitrate_rx.recv().await {
                pipeline.set_bitrate(kbps);
            }
        }));
    }

    let link = spawn_link(
        handle,
        control_reader,
        control_writer,
        video,
        camera,
        power_sock,
        width,
        height,
        config.framerate,
        start_kbps,
        config.camera_enabled,
        &config.camera_id,
        &mutter,
        &pipeline,
        &frames_rx,
        &controller,
        &bitrate_tx,
        power_coord,
        tablet_power_tx,
        events,
    )
    .await?;

    Ok(Active {
        mutter,
        pipeline,
        frames_rx,
        controller,
        bitrate_tx,
        display_tasks,
        link,
        device_name,
        encoder_name,
        width,
        height,
        panel_width: hello.width,
        panel_height: hello.height,
        framerate: config.framerate,
    })
}

#[allow(clippy::too_many_arguments)]
async fn spawn_link(
    handle: TransportHandle,
    mut control_reader: FrameReader<tokio::net::tcp::OwnedReadHalf>,
    control_writer: SharedWriter,
    video: tokio::net::TcpStream,
    camera: tokio::net::TcpStream,
    power_sock: tokio::net::TcpStream,
    width: u32,
    height: u32,
    framerate: u32,
    bitrate_kbps: u32,
    camera_enabled: bool,
    camera_id: &str,
    mutter: &Arc<xs_mutter::Session>,
    pipeline: &Arc<VideoPipeline>,
    frames_rx: &Arc<Mutex<mpsc::Receiver<EncodedFrame>>>,
    controller: &Arc<Mutex<AdaptiveController>>,
    bitrate_tx: &mpsc::UnboundedSender<u32>,
    power_coord: &PowerCoordinator,
    tablet_power_tx: &mpsc::UnboundedSender<(PowerKind, PowerEvent)>,
    events: &broadcast::Sender<Event>,
) -> anyhow::Result<Link> {
    let (power_rx, power_tx) = power_sock.into_split();
    let mut power_reader = FrameReader::new(power_rx);
    let power_writer: SharedWriter = Arc::new(Mutex::new(FrameWriter::new(power_tx)));

    let video_config = VideoConfig {
        width,
        height,
        framerate,
        bitrate_kbps,
        codec: "h264".into(),
    };
    control_writer
        .lock()
        .await
        .write_frame(
            Channel::Control,
            ControlKind::VideoConfig as u8,
            0,
            0,
            serde_json::to_string(&video_config)?.as_bytes(),
        )
        .await?;

    // Send initial host lock/sleep + wall-clock snapshot over the independent
    // bidirectional power channel immediately upon connecting.
    {
        let mono = monotonic_us();
        let initial_ev = power_coord.make_host_event(mono, "initial-sync");
        let initial_kind = if power_coord.host_sleeping {
            PowerKind::HostSuspend
        } else if power_coord.host_locked {
            PowerKind::HostLocked
        } else {
            PowerKind::StateSync
        };
        power_writer
            .lock()
            .await
            .write_frame(
                Channel::Power,
                initial_kind as u8,
                0,
                mono,
                &serde_json::to_vec(&initial_ev)?,
            )
            .await?;
    }

    if !pipeline.is_paused() {
        pipeline.request_keyframe();
    }

    if camera_enabled {
        send_camera_control(&control_writer, true, camera_id).await?;
    }

    let alive = Arc::new(AtomicBool::new(true));
    let rtt_us = Arc::new(AtomicU64::new(0));
    let mut tasks = Vec::new();

    // --- independent bidirectional power channel reader -------------------
    {
        let tablet_power_tx = tablet_power_tx.clone();
        let alive = Arc::clone(&alive);
        tasks.push(tokio::spawn(async move {
            loop {
                let frame = match power_reader.read_frame().await {
                    Ok(f) => f,
                    Err(e) => {
                        alive.store(false, Ordering::Relaxed);
                        debug!(error = %e, "power channel closed");
                        break;
                    }
                };
                if frame.channel() != Channel::Power {
                    continue;
                }
                let Some(kind) = PowerKind::from_u8(frame.header.kind) else {
                    debug!(kind = frame.header.kind, "unknown power frame kind");
                    continue;
                };
                let Ok(ev) = serde_json::from_slice::<PowerEvent>(&frame.payload) else {
                    warn!("malformed PowerEvent payload");
                    continue;
                };
                if tablet_power_tx.send((kind, ev)).is_err() {
                    break;
                }
            }
        }));
    }

    // --- video out -------------------------------------------------------
    {
        let frames_rx = Arc::clone(frames_rx);
        let mut video_writer = FrameWriter::new(video);
        let alive = Arc::clone(&alive);
        tasks.push(tokio::spawn(async move {
            let mut rx = frames_rx.lock().await;
            while let Some(mut frame) = rx.recv().await {
                let mut skipped_non_key = false;
                while let Ok(newer) = rx.try_recv() {
                    if !frame.keyframe || frame.discontinuity {
                        skipped_non_key = true;
                    }
                    frame = newer;
                    if frame.keyframe {
                        skipped_non_key = false;
                    }
                }

                let mut flag = 0u16;
                if frame.keyframe {
                    flag |= flags::KEYFRAME;
                }
                if frame.discontinuity || skipped_non_key {
                    flag |= flags::DISCONTINUITY;
                }
                if let Err(e) = video_writer
                    .write_frame(Channel::VideoDown, 0, flag, frame.pts_us, &frame.data)
                    .await
                {
                    alive.store(false, Ordering::Relaxed);
                    debug!(error = %e, "video channel closed");
                    break;
                }
            }
        }));
    }

    // --- ping: measure real round-trip latency ---------------------------
    {
        let writer = Arc::clone(&control_writer);
        tasks.push(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(PING_INTERVAL);
            loop {
                ticker.tick().await;
                let sent = monotonic_us();
                let result = writer
                    .lock()
                    .await
                    .write_frame(Channel::Control, ControlKind::Ping as u8, 0, sent, &[])
                    .await;
                if result.is_err() {
                    break;
                }
            }
        }));
    }

    // --- touch injection: coalesces back-to-back motion per finger -------
    let (touch_tx, mut touch_rx) = mpsc::unbounded_channel::<TouchEvent>();
    {
        let mutter = Arc::clone(mutter);
        tasks.push(tokio::spawn(async move {
            let mut batch: Vec<TouchEvent> = Vec::with_capacity(16);
            while let Some(first) = touch_rx.recv().await {
                batch.clear();
                push_coalesced_touch(&mut batch, first);
                while let Ok(next) = touch_rx.try_recv() {
                    push_coalesced_touch(&mut batch, next);
                }

                for touch in batch.drain(..) {
                    if !matches!(touch.action, TouchAction::Motion) {
                        debug!(
                            action = ?touch.action,
                            slot = touch.slot,
                            x = touch.x,
                            y = touch.y,
                            "touch"
                        );
                    }
                    let result = match touch.action {
                        TouchAction::Down => mutter.touch_down(touch.slot, touch.x, touch.y).await,
                        TouchAction::Motion => {
                            mutter.touch_motion(touch.slot, touch.x, touch.y).await
                        }
                        TouchAction::Up => mutter.touch_up(touch.slot).await,
                    };
                    if let Err(e) = result {
                        warn!(error = %e, "touch injection failed");
                    }
                }
            }
        }));
    }

    // --- control in: touch dispatch, RFI, stats and pongs ----------------
    {
        let events = events.clone();
        let pipeline_for_rfi = Arc::clone(pipeline);
        let stats_source = Arc::clone(pipeline.stats());
        let controller = Arc::clone(controller);
        let rtt_us = Arc::clone(&rtt_us);
        let bitrate_tx = bitrate_tx.clone();
        let alive = Arc::clone(&alive);

        tasks.push(tokio::spawn(async move {
            let mut last_encoded = 0u64;
            let mut last_dropped = 0u64;
            let mut last_bytes = 0u64;
            let mut smoothed_fps = 0.0f64;
            let mut last_sample_at = Instant::now();
            let mut last_rfi_at: Option<Instant> = None;

            loop {
                let frame = match control_reader.read_frame().await {
                    Ok(f) => f,
                    Err(e) => {
                        alive.store(false, Ordering::Relaxed);
                        debug!(error = %e, "control channel closed");
                        break;
                    }
                };

                match frame.channel() {
                    Channel::Touch => {
                        if pipeline_for_rfi.is_paused() {
                            continue;
                        }
                        let Some(touch) = TouchEvent::decode(&frame.payload) else {
                            warn!("malformed touch event");
                            continue;
                        };
                        let _ = touch_tx.send(touch);
                    }

                    Channel::Control if frame.header.kind == ControlKind::Pong as u8 => {
                        let elapsed = monotonic_us().saturating_sub(frame.header.pts_us);
                        rtt_us.store(elapsed, Ordering::Relaxed);
                    }

                    Channel::Control if frame.header.kind == ControlKind::Rfi as u8 => {
                        if pipeline_for_rfi.is_paused() {
                            continue;
                        }
                        let now = Instant::now();
                        if last_rfi_at.is_none_or(|t| now.duration_since(t) >= MIN_RFI_INTERVAL) {
                            last_rfi_at = Some(now);
                            debug!(
                                last_good_pts_us = frame.header.pts_us,
                                "RFI received from tablet; requesting immediate IDR"
                            );
                            pipeline_for_rfi.request_keyframe();
                        }
                    }

                    Channel::Control if frame.header.kind == ControlKind::Stats as u8 => {
                        if pipeline_for_rfi.is_paused() {
                            continue;
                        }
                        let Ok(device) = serde_json::from_slice::<xs_proto::Stats>(&frame.payload)
                        else {
                            continue;
                        };

                        let now = Instant::now();
                        let (encoded, dropped, bytes) = stats_source.snapshot();

                        let elapsed = now.duration_since(last_sample_at).as_secs_f64().max(0.001);
                        last_sample_at = now;

                        let inst_fps = encoded.saturating_sub(last_encoded) as f64 / elapsed;
                        last_encoded = encoded;
                        smoothed_fps = if smoothed_fps == 0.0 {
                            inst_fps
                        } else {
                            smoothed_fps * 0.4 + inst_fps * 0.6
                        };

                        let total_dropped = dropped + device.frames_dropped;
                        let rtt = Duration::from_micros(rtt_us.load(Ordering::Relaxed));
                        let sample = HealthSample {
                            decode_queue_depth: device.decode_queue_depth,
                            dropped_delta: total_dropped.saturating_sub(last_dropped),
                            rtt,
                        };
                        last_dropped = total_dropped;

                        if sample.dropped_delta > 0
                            && last_rfi_at.is_none_or(|t| now.duration_since(t) >= MIN_RFI_INTERVAL)
                        {
                            last_rfi_at = Some(now);
                            pipeline_for_rfi.request_keyframe();
                        }

                        debug!(
                            queue = sample.decode_queue_depth,
                            drops = sample.dropped_delta,
                            rtt_ms = sample.rtt.as_millis() as u64,
                            host_dropped = dropped,
                            device_dropped = device.frames_dropped,
                            encoded,
                            "health sample"
                        );

                        if let Some(new_kbps) = controller.lock().await.observe(sample, now) {
                            info!(new_kbps, "adapting bitrate");
                            let _ = bitrate_tx.send(new_kbps);
                        }

                        let bitrate_kbps = ((bytes.saturating_sub(last_bytes)) as f64 * 8.0
                            / 1000.0
                            / elapsed) as u32;
                        last_bytes = bytes;

                        let _ = events.send(Event::Stats(Stats {
                            bitrate_kbps,
                            fps: smoothed_fps,
                            latency_ms: rtt.as_secs_f64() * 1000.0,
                            frames_encoded: encoded,
                            frames_dropped: total_dropped,
                            decode_queue_depth: device.decode_queue_depth,
                        }));
                    }

                    _ => debug!(kind = frame.header.kind, "unhandled control frame"),
                }
            }
        }));
    }

    // --- camera in -------------------------------------------------------
    let mut idle_camera = None;
    if camera_enabled {
        let events = events.clone();
        let mut camera_reader = FrameReader::new(camera);
        tasks.push(tokio::spawn(async move {
            let mut writer = match xs_camera::V4l2Writer::open_default() {
                Ok(w) => w,
                Err(e) => {
                    warn!(error = %e, "virtual camera unavailable");
                    let _ = events.send(Event::Warning(format!("Camera: {e}")));
                    return;
                }
            };
            loop {
                match camera_reader.read_frame().await {
                    Ok(frame) => {
                        let is_config = frame.header.flags & flags::CODEC_CONFIG != 0;
                        if let Err(e) = writer.push(&frame.payload, frame.header.pts_us, is_config)
                        {
                            warn!(error = %e, "writing to the virtual camera failed");
                            break;
                        }
                    }
                    Err(e) => {
                        debug!(error = %e, "camera channel closed");
                        break;
                    }
                }
            }
        }));
    } else {
        idle_camera = Some(camera);
    }

    Ok(Link {
        transport: handle,
        _idle_camera: idle_camera,
        control_writer,
        power_writer,
        alive,
        tasks,
    })
}

/// Reads frames until the tablet's `Hello` turns up.
async fn read_hello<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut FrameReader<R>,
) -> anyhow::Result<Hello> {
    for _ in 0..8 {
        let frame = reader.read_frame().await?;
        if frame.header.channel == Channel::Control && frame.header.kind == ControlKind::Hello as u8
        {
            let hello: Hello = serde_json::from_slice(&frame.payload)?;
            anyhow::ensure!(
                hello.protocol_version == xs_proto::PROTOCOL_VERSION,
                "the tablet app speaks protocol v{} but this build speaks v{}. \
                 Reinstall the companion app.",
                hello.protocol_version,
                xs_proto::PROTOCOL_VERSION
            );
            return Ok(hello);
        }
    }
    anyhow::bail!("tablet never sent a Hello message")
}

async fn send_camera_control(
    writer: &SharedWriter,
    enabled: bool,
    camera_id: &str,
) -> anyhow::Result<()> {
    let control = xs_proto::CameraControl {
        enabled,
        camera_id: camera_id.to_string(),
        width: 1920,
        height: 1080,
        framerate: 30,
        bitrate_kbps: 8_000,
    };
    writer
        .lock()
        .await
        .write_frame(
            Channel::Control,
            ControlKind::CameraControl as u8,
            0,
            0,
            serde_json::to_string(&control)?.as_bytes(),
        )
        .await?;
    Ok(())
}

fn push_coalesced_touch(batch: &mut Vec<TouchEvent>, incoming: TouchEvent) {
    if matches!(incoming.action, TouchAction::Motion) {
        if let Some(prev) = batch.iter_mut().rev().find(|e| e.slot == incoming.slot) {
            if matches!(prev.action, TouchAction::Motion) {
                *prev = incoming;
                return;
            }
        }
    }
    batch.push(incoming);
}

fn monotonic_us() -> u64 {
    use std::sync::OnceLock;
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed().as_micros() as u64
}

const BITS_PER_PIXEL_PER_FRAME: f64 = 0.2;

fn starting_bitrate(width: u32, height: u32, framerate: u32, bounds: BitrateBounds) -> u32 {
    let pixels_per_second = width as f64 * height as f64 * framerate as f64;
    let kbps = (pixels_per_second * BITS_PER_PIXEL_PER_FRAME / 1000.0) as u32;
    kbps.clamp(bounds.min_kbps, bounds.max_kbps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_scale_streams_the_full_panel() {
        assert_eq!(virtual_size_for(2000, 1200, 1.0), (2000, 1200));
    }

    #[test]
    fn scaling_shrinks_the_monitor_so_ui_looks_bigger() {
        assert_eq!(virtual_size_for(2000, 1200, 1.5), (1332, 800));
        assert_eq!(virtual_size_for(2000, 1200, 2.0), (1000, 600));
    }

    #[test]
    fn dimensions_are_always_even_for_h264() {
        for scale in [1.0, 1.1, 1.25, 1.3, 1.5, 1.75, 2.0, 2.3, 3.0] {
            let (w, h) = virtual_size_for(2000, 1200, scale);
            assert_eq!(w % 2, 0, "width {w} odd at scale {scale}");
            assert_eq!(h % 2, 0, "height {h} odd at scale {scale}");
        }
    }

    #[test]
    fn absurd_scales_are_clamped_rather_than_producing_a_useless_monitor() {
        let (w, h) = virtual_size_for(2000, 1200, 99.0);
        assert!(w >= 640 && h >= 480, "got {w}x{h}");
        assert_eq!(virtual_size_for(2000, 1200, 0.1), (2000, 1200));
    }

    #[test]
    fn starting_bitrate_is_reasonable_and_bounded() {
        let bounds = BitrateBounds::default();
        let kbps = starting_bitrate(1332, 800, 60, bounds);
        assert!(
            (bounds.min_kbps..=bounds.max_kbps).contains(&kbps),
            "got {kbps}"
        );
        assert_eq!(starting_bitrate(640, 480, 30, bounds), bounds.min_kbps);
        assert_eq!(starting_bitrate(3840, 2160, 60, bounds), bounds.max_kbps);
    }

    #[test]
    fn touch_motion_coalescing_keeps_latest_position_and_exact_transitions() {
        let mut batch = Vec::new();
        push_coalesced_touch(
            &mut batch,
            TouchEvent {
                action: TouchAction::Down,
                slot: 0,
                x: 10.0,
                y: 20.0,
            },
        );
        push_coalesced_touch(
            &mut batch,
            TouchEvent {
                action: TouchAction::Motion,
                slot: 0,
                x: 15.0,
                y: 25.0,
            },
        );
        push_coalesced_touch(
            &mut batch,
            TouchEvent {
                action: TouchAction::Motion,
                slot: 1,
                x: 100.0,
                y: 200.0,
            },
        );
        push_coalesced_touch(
            &mut batch,
            TouchEvent {
                action: TouchAction::Motion,
                slot: 0,
                x: 30.0,
                y: 40.0,
            },
        );
        push_coalesced_touch(
            &mut batch,
            TouchEvent {
                action: TouchAction::Up,
                slot: 0,
                x: 30.0,
                y: 40.0,
            },
        );

        assert_eq!(batch.len(), 4);
        assert_eq!(batch[0].action, TouchAction::Down);
        assert_eq!((batch[1].slot, batch[1].x, batch[1].y), (0, 30.0, 40.0));
        assert_eq!((batch[2].slot, batch[2].x, batch[2].y), (1, 100.0, 200.0));
        assert_eq!(batch[3].action, TouchAction::Up);
    }

    #[test]
    fn monotonic_clock_moves_forward_only() {
        let a = monotonic_us();
        std::thread::sleep(Duration::from_millis(2));
        assert!(monotonic_us() > a);
    }
}
