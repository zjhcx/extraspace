//! The orchestration loop.
//!
//! One `run` task owns the whole lifecycle; everything else is a child task it
//! can abort. Teardown is therefore simple: cancel the children, close the mutter
//! session, undo the adb forwards.
//!
//! The display half (`mutter` virtual monitor + `VideoPipeline`) and the
//! transport link half (`Link`, carried over USB by default or experimental LAN
//! TCP when USB is unavailable and explicitly enabled) are independently
//! hot-swappable:
//!
//! * When the host suspends without locking or the tablet turns its screen off,
//!   Mutter keeps the `RemoteDesktop.Session` alive, so `VideoPipeline` simply
//!   transitions to `gst::State::Paused` and the virtual monitor stays untouched.
//! * When GNOME Shell activates the lock screen (`screenShield`), `libmutter`'s
//!   `meta_remote_access_controller_inhibit_remote_access()` forcibly closes all
//!   `RemoteDesktop`/`ScreenCast` sessions. On unlock (`ActiveChanged(false)`),
//!   [`Active::ensure_display_healthy`] transparently opens a replacement Mutter
//!   session (restoring the saved monitor placement if enabled) and `VideoPipeline`
//!   onto the already-connected sockets so video and touch resume immediately.
//! * Conversely, if USB/TCP sockets close during deep host suspend, resuming
//!   re-attaches a fresh [`Link`] onto the existing display half without moving
//!   windows.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::{broadcast, mpsc, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};
use xs_mutter::{CaptureSource, CursorMode, DisplayConfig, MonitorPlacement};
use xs_proto::{
    flags, Channel, ControlKind, Hello, PowerEvent, PowerKind, TouchAction, TouchControl,
    TouchEvent, VideoConfig,
};
use xs_transport::{ConnectOptions, FrameReader, FrameWriter, Transport, TransportHandle};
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

/// Conservative initial bitrate ceiling when starting over Wi-Fi / LAN TCP; the
/// adaptive controller remains free to ramp higher if the link is clean.
const TCP_INITIAL_MAX_KBPS: u32 = 16_000;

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
    /// Whether to restore & persist virtual monitor placement.
    pub remember_placement: bool,
    /// Companion APK to push, if bundled with the build.
    pub apk_path: Option<PathBuf>,
    pub apk_version: u32,
    pub camera_enabled: bool,
    pub camera_id: String,
    /// Whether tablet touch input should be forwarded into Mutter.
    pub touch_enabled: bool,
    /// Whether the tablet should automatically sleep on host lock/suspend.
    pub tablet_auto_sleep: bool,
    /// Experimental: allow falling back to LAN TCP when USB is unavailable.
    pub tcp_enabled: bool,
    /// Optional explicit tablet IP/hostname for experimental TCP fallback.
    pub tcp_host: Option<String>,
    /// Last tablet LAN IPv4 address learned over USB or UDP discovery.
    pub last_tcp_host: Option<String>,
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
            remember_placement: true,
            apk_path: None,
            apk_version: 8,
            camera_enabled: false,
            camera_id: "0".into(),
            touch_enabled: true,
            tablet_auto_sleep: true,
            tcp_enabled: false,
            tcp_host: None,
            last_tcp_host: None,
        }
    }
}

impl SessionConfig {
    fn connect_options(&self) -> ConnectOptions<'_> {
        ConnectOptions {
            tcp_enabled: self.tcp_enabled,
            tcp_host: self.tcp_host.as_deref(),
            last_tcp_host: self.last_tcp_host.as_deref(),
            apk: self.apk_path.as_deref(),
            apk_version: self.apk_version,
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
type MutterSlot = Arc<RwLock<Arc<xs_mutter::Session>>>;
type PipelineSlot = Arc<RwLock<Arc<VideoPipeline>>>;

/// Socket link half attached to a live [`Active`] display session.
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
    mutter_slot: MutterSlot,
    pipeline_slot: PipelineSlot,
    video_pump_tx: mpsc::Sender<EncodedFrame>,
    frames_rx: Arc<Mutex<mpsc::Receiver<EncodedFrame>>>,
    controller: Arc<Mutex<AdaptiveController>>,
    bitrate_tx: mpsc::UnboundedSender<u32>,
    touch_enabled: Arc<AtomicBool>,
    remember_placement: Arc<AtomicBool>,
    display_generation_tasks: Vec<JoinHandle<()>>,
    persistent_tasks: Vec<JoinHandle<()>>,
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
    fn mutter(&self) -> Arc<xs_mutter::Session> {
        self.mutter_slot.read().unwrap().clone()
    }

    fn pipeline(&self) -> Arc<VideoPipeline> {
        self.pipeline_slot.read().unwrap().clone()
    }

    fn streaming_state(&self) -> State {
        State::Streaming {
            device: self.device_name.clone(),
            transport: self.link.transport.kind.clone(),
            width: self.width,
            height: self.height,
            panel_width: self.panel_width,
            panel_height: self.panel_height,
            encoder: self.encoder_name.clone(),
            paused: self.pipeline().is_paused(),
        }
    }

    fn reconcile_pipeline(&self, coord: &PowerCoordinator, events: &broadcast::Sender<Event>) {
        let pipeline = self.pipeline();
        let want_paused = coord.should_pause_pipeline();
        let was_paused = pipeline.is_paused();
        if want_paused && !was_paused {
            if let Err(e) = pipeline.pause() {
                warn!(error = %e, "could not pause video pipeline");
            }
            let _ = events.send(Event::State(self.streaming_state()));
        } else if !want_paused && was_paused {
            if let Err(e) = pipeline.resume() {
                debug!(error = %e, "pipeline could not resume in place; will rebuild display");
            } else {
                let _ = events.send(Event::State(self.streaming_state()));
            }
        }
    }

    async fn ensure_display_healthy(
        &mut self,
        config: &SessionConfig,
        shared_placement: &Arc<std::sync::Mutex<Option<MonitorPlacement>>>,
        coord: &PowerCoordinator,
        events: &broadcast::Sender<Event>,
    ) {
        if coord.should_pause_pipeline() {
            self.reconcile_pipeline(coord, events);
            return;
        }

        let mutter_alive = self.mutter().is_alive().await;
        let pipeline_ok = !self.pipeline().has_error();
        if mutter_alive && pipeline_ok {
            self.reconcile_pipeline(coord, events);
            return;
        }

        info!(
            mutter_alive,
            pipeline_ok,
            "Mutter session was closed during screen lock; rebuilding display onto live sockets"
        );

        for task in self.display_generation_tasks.drain(..) {
            task.abort();
        }
        self.pipeline().stop();
        let _ = self.mutter().close().await;

        let current_kbps = self.controller.lock().await.current_kbps();
        let saved_placement = if self.remember_placement.load(Ordering::Relaxed) {
            shared_placement
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .or_else(|| config.placement.clone())
        } else {
            None
        };

        let mut last_err = None;
        for attempt in 0..10 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            match build_display_generation(
                config,
                self.width,
                self.height,
                current_kbps,
                saved_placement.clone(),
                &self.remember_placement,
                shared_placement,
                &self.video_pump_tx,
                events,
            )
            .await
            {
                Ok((new_mutter, new_pipeline, gen_tasks)) => {
                    self.encoder_name = new_pipeline.encoder().human_name().to_string();
                    let vc = VideoConfig {
                        width: self.width,
                        height: self.height,
                        framerate: self.framerate,
                        bitrate_kbps: current_kbps,
                        codec: "h264".into(),
                    };
                    if let Ok(payload) = serde_json::to_vec(&vc) {
                        let writer = Arc::clone(&self.link.control_writer);
                        let _ = tokio::time::timeout(POWER_SEND_TIMEOUT, async move {
                            writer
                                .lock()
                                .await
                                .write_frame(
                                    Channel::Control,
                                    ControlKind::VideoConfig as u8,
                                    0,
                                    0,
                                    &payload,
                                )
                                .await
                        })
                        .await;
                    }
                    new_pipeline.request_keyframe();
                    *self.mutter_slot.write().unwrap() = new_mutter;
                    *self.pipeline_slot.write().unwrap() = new_pipeline;
                    self.display_generation_tasks = gen_tasks;
                    let _ = events.send(Event::State(self.streaming_state()));
                    info!(attempt, "display and touch session rebuilt after unlock");
                    return;
                }
                Err(e) => {
                    debug!(attempt, error = %e, "rebuilding Mutter session after unlock not ready yet");
                    last_err = Some(e);
                }
            }
        }

        if let Some(e) = last_err {
            error!(error = %e, "could not rebuild Mutter display after unlock");
            let _ = events.send(Event::Warning(format!("Display resume failed: {e}")));
        }
    }

    async fn send_power(
        &self,
        kind: PowerKind,
        coord: &PowerCoordinator,
        allow_sleep: bool,
        reason: &str,
    ) {
        let mono = monotonic_us();
        let ev = coord.make_host_event(mono, allow_sleep, reason);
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
        for task in self.display_generation_tasks.drain(..) {
            task.abort();
        }
        for task in self.persistent_tasks.drain(..) {
            task.abort();
        }
        self.link.abort_tasks();
        self.pipeline().stop();
        self.link.transport.disconnect().await;
        if let Err(e) = self.mutter().close().await {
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
                            &mut config,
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
                                &mut config,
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
                                &mut config,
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
                            session.pipeline().set_bitrate(controller.current_kbps());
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

                    Command::SetTouchEnabled(enabled) => {
                        config.touch_enabled = enabled;
                        if let Some(session) = active.as_ref() {
                            session.touch_enabled.store(enabled, Ordering::Relaxed);
                            let _ = send_touch_control(&session.link.control_writer, enabled).await;
                        }
                    }

                    Command::SetTabletAutoSleep(enabled) => {
                        config.tablet_auto_sleep = enabled;
                        if !enabled {
                            power_coord.tablet_sleeping = false;
                        }
                        if let Some(session) = active.as_ref() {
                            session
                                .send_power(
                                    PowerKind::StateSync,
                                    &power_coord,
                                    enabled,
                                    "auto-sleep-setting-changed",
                                )
                                .await;
                        }
                    }

                    Command::SetRememberPlacement(enabled) => {
                        config.remember_placement = enabled;
                        if let Some(session) = active.as_ref() {
                            session.remember_placement.store(enabled, Ordering::Relaxed);
                        }
                    }

                    Command::SetTcp { enabled, host } => {
                        config.tcp_enabled = enabled;
                        config.tcp_host = host.filter(|s| !s.trim().is_empty());
                        if !enabled
                            && active
                                .as_ref()
                                .is_some_and(|s| s.link.transport.kind.is_tcp())
                        {
                            if let Some(session) = active.take() {
                                session.shutdown().await;
                            }
                            emit(State::Idle);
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
                let allow_sleep = config.tablet_auto_sleep;
                match sig {
                    HostPowerSignal::Locked => {
                        if power_coord.on_host_locked(now_ms, allow_sleep) {
                            info!(
                                unix_time_ms = now_ms,
                                allow_sleep,
                                "host locked: pausing pipeline"
                            );
                            if let Some(session) = active.as_ref() {
                                session.reconcile_pipeline(&power_coord, &events);
                                session
                                    .send_power(
                                        PowerKind::HostLocked,
                                        &power_coord,
                                        allow_sleep,
                                        "host-locked",
                                    )
                                    .await;
                                if allow_sleep {
                                    session.link.transport.sleep_tablet().await;
                                }
                            }
                        }
                    }

                    HostPowerSignal::Unlocked => {
                        if power_coord.on_host_unlocked(now_ms) {
                            info!(unix_time_ms = now_ms, "host unlocked: waking tablet and restoring display");
                            if let Some(session) = active.as_mut() {
                                if !session.link.is_alive() {
                                    reattach_session_link(
                                        session,
                                        &mut config,
                                        &power_coord,
                                        &tablet_power_tx,
                                        &events,
                                    )
                                    .await;
                                }
                                session.link.transport.wake_tablet().await;
                                session
                                    .ensure_display_healthy(
                                        &config,
                                        &shared_placement,
                                        &power_coord,
                                        &events,
                                    )
                                    .await;
                                session
                                    .send_power(
                                        PowerKind::HostUnlocked,
                                        &power_coord,
                                        allow_sleep,
                                        "host-unlocked",
                                    )
                                    .await;
                            }
                        }
                    }

                    HostPowerSignal::Suspend { release_inhibitor } => {
                        power_coord.on_host_suspend(now_ms, allow_sleep);
                        info!(
                            unix_time_ms = now_ms,
                            allow_sleep,
                            "host suspending: pausing pipeline, keeping virtual display"
                        );
                        if let Some(session) = active.as_ref() {
                            session.reconcile_pipeline(&power_coord, &events);
                            session
                                .send_power(
                                    PowerKind::HostSuspend,
                                    &power_coord,
                                    allow_sleep,
                                    "host-suspend",
                                )
                                .await;
                            if allow_sleep {
                                session.link.transport.sleep_tablet().await;
                            }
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
                                    &mut config,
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
                                .send_power(
                                    PowerKind::HostResume,
                                    &power_coord,
                                    allow_sleep,
                                    "host-resume",
                                )
                                .await;
                            session
                                .ensure_display_healthy(
                                    &config,
                                    &shared_placement,
                                    &power_coord,
                                    &events,
                                )
                                .await;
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
                if let Some(session) = active.as_mut() {
                    if power_coord.should_pause_pipeline() {
                        session.reconcile_pipeline(&power_coord, &events);
                    } else {
                        session
                            .ensure_display_healthy(
                                &config,
                                &shared_placement,
                                &power_coord,
                                &events,
                            )
                            .await;
                    }
                    if matches!(kind, PowerKind::TabletWake | PowerKind::TabletUnlocked)
                        && power_coord.host_locked
                    {
                        session
                            .send_power(
                                PowerKind::HostLocked,
                                &power_coord,
                                config.tablet_auto_sleep,
                                "host-still-locked",
                            )
                            .await;
                    }
                }
            }
        }
    }
    debug!("engine loop exited");
}

#[allow(clippy::too_many_arguments)]
async fn build_display_generation(
    config: &SessionConfig,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    initial_placement: Option<MonitorPlacement>,
    remember_placement: &Arc<AtomicBool>,
    shared_placement: &Arc<std::sync::Mutex<Option<MonitorPlacement>>>,
    pump_tx: &mpsc::Sender<EncodedFrame>,
    events: &broadcast::Sender<Event>,
) -> anyhow::Result<(
    Arc<xs_mutter::Session>,
    Arc<VideoPipeline>,
    Vec<JoinHandle<()>>,
)> {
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

    let pin_source_size = matches!(mutter.config().source, CaptureSource::Virtual);
    let (pipeline, mut raw_frames) = VideoPipeline::new(
        mutter.node_id(),
        PipelineConfig {
            width,
            height,
            framerate: config.framerate,
            bitrate_kbps,
            pin_source_size,
        },
    )?;
    pipeline.start()?;
    let pipeline = Arc::new(pipeline);

    let mut gen_tasks = Vec::new();
    {
        let pump_tx = pump_tx.clone();
        gen_tasks.push(tokio::spawn(async move {
            while let Some(frame) = raw_frames.recv().await {
                if pump_tx.send(frame).await.is_err() {
                    break;
                }
            }
        }));
    }

    if matches!(mutter.config().source, CaptureSource::Virtual) {
        let mutter_for_layout = Arc::clone(&mutter);
        let shared_placement = Arc::clone(shared_placement);
        let remember_flag = Arc::clone(remember_placement);
        let events_for_layout = events.clone();
        let restore_target = if remember_flag.load(Ordering::Relaxed) {
            initial_placement
        } else {
            None
        };
        let (place_tx, mut place_rx) = mpsc::unbounded_channel();

        gen_tasks.push(tokio::spawn(async move {
            mutter_for_layout
                .restore_and_watch_placement(restore_target, place_tx)
                .await;
        }));
        gen_tasks.push(tokio::spawn(async move {
            while let Some(placement) = place_rx.recv().await {
                if !remember_flag.load(Ordering::Relaxed) {
                    continue;
                }
                if let Ok(mut guard) = shared_placement.lock() {
                    *guard = Some(placement.clone());
                }
                let _ = events_for_layout.send(Event::PlacementChanged(placement));
            }
        }));
    }

    Ok((mutter, pipeline, gen_tasks))
}

async fn reattach_session_link(
    session: &mut Active,
    config: &mut SessionConfig,
    power_coord: &PowerCoordinator,
    tablet_power_tx: &mpsc::UnboundedSender<(PowerKind, PowerEvent)>,
    events: &broadcast::Sender<Event>,
) {
    info!("transport closed during sleep; re-attaching sockets without destroying virtual monitor");
    session.link.abort_tasks();
    match Transport::reconnect_with(config.connect_options()).await {
        Ok(mut transport) => {
            if let Some(ip) = transport.learned_tcp_host.take() {
                config.last_tcp_host = Some(ip.clone());
                let _ = events.send(Event::TcpHostLearned(ip));
            }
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
                &session.touch_enabled,
                config.tablet_auto_sleep,
                &session.mutter_slot,
                &session.pipeline_slot,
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
                    let _ = events.send(Event::State(session.streaming_state()));
                    info!("transport link re-attached to existing virtual monitor");
                }
                Err(e) => warn!(error = %e, "could not initialise re-attached link"),
            }
        }
        Err(e) => {
            warn!(error = %e, "could not reconnect transport after resume");
        }
    }
}

async fn try_connect(
    config: &mut SessionConfig,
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
    config: &mut SessionConfig,
    shared_placement: &Arc<std::sync::Mutex<Option<MonitorPlacement>>>,
    power_coord: &PowerCoordinator,
    tablet_power_tx: &mpsc::UnboundedSender<(PowerKind, PowerEvent)>,
    events: &broadcast::Sender<Event>,
) -> anyhow::Result<Active> {
    let step = |step: ConnectStep| {
        let _ = events.send(Event::State(State::Connecting { step }));
    };

    step(ConnectStep::LookingForTablet);
    let mut transport = Transport::connect_with(config.connect_options(), || {
        step(ConnectStep::ConnectingTcp);
    })
    .await?;

    if let Some(ip) = transport.learned_tcp_host.take() {
        config.last_tcp_host = Some(ip.clone());
        let _ = events.send(Event::TcpHostLearned(ip));
    }

    let is_tcp = transport.kind.is_tcp();
    let device_name = if transport.device.model.is_some() {
        transport.device.display_name()
    } else {
        String::new()
    };
    let (handle, control, video, camera, power_sock) = transport.split();

    let (control_rx, control_tx) = control.into_split();
    let mut control_reader = FrameReader::new(control_rx);
    let control_writer: SharedWriter = Arc::new(Mutex::new(FrameWriter::new(control_tx)));

    step(ConnectStep::WaitingForHello);
    let hello = read_hello(&mut control_reader).await?;
    let device_name = if device_name.is_empty() {
        hello.device_name.clone()
    } else {
        device_name
    };
    info!(
        device = %hello.device_name,
        transport = %handle.kind.label(),
        panel = format!("{}x{}", hello.width, hello.height),
        android = %hello.android_release,
        "tablet said hello"
    );

    let (width, height) = virtual_size_for(hello.width, hello.height, config.scale);
    let mut start_kbps = starting_bitrate(width, height, config.framerate, config.bounds);
    if is_tcp {
        start_kbps = start_kbps
            .min(TCP_INITIAL_MAX_KBPS)
            .clamp(config.bounds.min_kbps, config.bounds.max_kbps);
    }

    let touch_enabled = Arc::new(AtomicBool::new(config.touch_enabled));
    let remember_placement = Arc::new(AtomicBool::new(config.remember_placement));

    step(ConnectStep::CreatingDisplay);
    let (video_pump_tx, video_out_rx) = mpsc::channel::<EncodedFrame>(4);
    let frames_rx = Arc::new(Mutex::new(video_out_rx));

    step(ConnectStep::StartingPipeline);
    let initial_placement = if config.remember_placement {
        config.placement.clone()
    } else {
        None
    };
    let (mutter, pipeline, display_generation_tasks) = build_display_generation(
        config,
        width,
        height,
        start_kbps,
        initial_placement,
        &remember_placement,
        shared_placement,
        &video_pump_tx,
        events,
    )
    .await?;

    let encoder_name = pipeline.encoder().human_name().to_string();
    if power_coord.should_pause_pipeline() {
        let _ = pipeline.pause();
    }

    let mutter_slot: MutterSlot = Arc::new(RwLock::new(mutter));
    let pipeline_slot: PipelineSlot = Arc::new(RwLock::new(pipeline));

    let controller = Arc::new(Mutex::new(AdaptiveController::new(
        config.bounds,
        start_kbps,
    )));
    let (bitrate_tx, mut bitrate_rx) = mpsc::unbounded_channel::<u32>();
    let mut persistent_tasks = Vec::new();
    {
        let pipeline_slot = Arc::clone(&pipeline_slot);
        persistent_tasks.push(tokio::spawn(async move {
            while let Some(kbps) = bitrate_rx.recv().await {
                let pipeline = pipeline_slot.read().unwrap().clone();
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
        &touch_enabled,
        config.tablet_auto_sleep,
        &mutter_slot,
        &pipeline_slot,
        &frames_rx,
        &controller,
        &bitrate_tx,
        power_coord,
        tablet_power_tx,
        events,
    )
    .await?;

    Ok(Active {
        mutter_slot,
        pipeline_slot,
        video_pump_tx,
        frames_rx,
        controller,
        bitrate_tx,
        touch_enabled,
        remember_placement,
        display_generation_tasks,
        persistent_tasks,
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
    touch_enabled: &Arc<AtomicBool>,
    allow_sleep: bool,
    mutter_slot: &MutterSlot,
    pipeline_slot: &PipelineSlot,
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

    send_touch_control(&control_writer, touch_enabled.load(Ordering::Relaxed)).await?;

    {
        let mono = monotonic_us();
        let initial_ev = power_coord.make_host_event(mono, allow_sleep, "initial-sync");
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

    {
        let current_pipeline = pipeline_slot.read().unwrap().clone();
        if !current_pipeline.is_paused() {
            current_pipeline.request_keyframe();
        }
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
        let mutter_slot = Arc::clone(mutter_slot);
        let touch_enabled = Arc::clone(touch_enabled);
        tasks.push(tokio::spawn(async move {
            let mut batch: Vec<TouchEvent> = Vec::with_capacity(16);
            while let Some(first) = touch_rx.recv().await {
                batch.clear();
                push_coalesced_touch(&mut batch, first);
                while let Ok(next) = touch_rx.try_recv() {
                    push_coalesced_touch(&mut batch, next);
                }

                if !touch_enabled.load(Ordering::Relaxed) {
                    continue;
                }

                let mutter = mutter_slot.read().unwrap().clone();
                if mutter.is_closed() {
                    continue;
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
                    match result {
                        Ok(()) => {}
                        Err(xs_mutter::Error::SessionClosed) => {
                            debug!("ignoring touch on compositor-closed session");
                            break;
                        }
                        Err(e) => {
                            warn!(error = %e, "touch injection failed");
                        }
                    }
                }
            }
        }));
    }

    // --- control in: touch dispatch, RFI, stats and pongs ----------------
    {
        let events = events.clone();
        let pipeline_slot = Arc::clone(pipeline_slot);
        let touch_enabled = Arc::clone(touch_enabled);
        let controller = Arc::clone(controller);
        let rtt_us = Arc::clone(&rtt_us);
        let bitrate_tx = bitrate_tx.clone();
        let alive = Arc::clone(&alive);

        tasks.push(tokio::spawn(async move {
            let mut prev_pipeline = pipeline_slot.read().unwrap().clone();
            let mut last_encoded = 0u64;
            let mut last_host_dropped = 0u64;
            let mut last_device_dropped: Option<u64> = None;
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

                let current_pipeline = pipeline_slot.read().unwrap().clone();
                if !Arc::ptr_eq(&current_pipeline, &prev_pipeline) {
                    prev_pipeline = Arc::clone(&current_pipeline);
                    last_encoded = 0;
                    last_host_dropped = 0;
                    last_bytes = 0;
                }

                match frame.channel() {
                    Channel::Touch => {
                        if current_pipeline.is_paused() || !touch_enabled.load(Ordering::Relaxed) {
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
                        if current_pipeline.is_paused() {
                            continue;
                        }
                        let now = Instant::now();
                        if last_rfi_at.is_none_or(|t| now.duration_since(t) >= MIN_RFI_INTERVAL) {
                            last_rfi_at = Some(now);
                            debug!(
                                last_good_pts_us = frame.header.pts_us,
                                "RFI received from tablet; requesting immediate IDR"
                            );
                            current_pipeline.request_keyframe();
                        }
                    }

                    Channel::Control if frame.header.kind == ControlKind::Stats as u8 => {
                        if current_pipeline.is_paused() {
                            continue;
                        }
                        let Ok(device) = serde_json::from_slice::<xs_proto::Stats>(&frame.payload)
                        else {
                            continue;
                        };

                        let now = Instant::now();
                        let (encoded, host_dropped, bytes) = current_pipeline.stats().snapshot();

                        let elapsed = now.duration_since(last_sample_at).as_secs_f64().max(0.001);
                        last_sample_at = now;

                        let inst_fps = encoded.saturating_sub(last_encoded) as f64 / elapsed;
                        last_encoded = encoded;
                        smoothed_fps = if smoothed_fps == 0.0 {
                            inst_fps
                        } else {
                            smoothed_fps * 0.4 + inst_fps * 0.6
                        };

                        let host_drop_delta = host_dropped.saturating_sub(last_host_dropped);
                        last_host_dropped = host_dropped;
                        let dev_drop_delta = match last_device_dropped {
                            Some(prev) => device.frames_dropped.saturating_sub(prev),
                            None => 0,
                        };
                        last_device_dropped = Some(device.frames_dropped);
                        let dropped_delta = host_drop_delta + dev_drop_delta;

                        let rtt = Duration::from_micros(rtt_us.load(Ordering::Relaxed));
                        let sample = HealthSample {
                            decode_queue_depth: device.decode_queue_depth,
                            dropped_delta,
                            rtt,
                        };

                        if sample.dropped_delta > 0
                            && last_rfi_at.is_none_or(|t| now.duration_since(t) >= MIN_RFI_INTERVAL)
                        {
                            last_rfi_at = Some(now);
                            current_pipeline.request_keyframe();
                        }

                        debug!(
                            queue = sample.decode_queue_depth,
                            drops = sample.dropped_delta,
                            rtt_ms = sample.rtt.as_millis() as u64,
                            host_dropped,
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
                            frames_dropped: host_dropped + device.frames_dropped,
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
                 Connect over USB once so Extraspace can upgrade the companion app.",
                hello.protocol_version,
                xs_proto::PROTOCOL_VERSION
            );
            return Ok(hello);
        }
    }
    anyhow::bail!("tablet never sent a Hello message")
}

async fn send_touch_control(writer: &SharedWriter, enabled: bool) -> anyhow::Result<()> {
    let msg = TouchControl { enabled };
    writer
        .lock()
        .await
        .write_frame(
            Channel::Control,
            ControlKind::TouchControl as u8,
            0,
            0,
            serde_json::to_string(&msg)?.as_bytes(),
        )
        .await?;
    Ok(())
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
