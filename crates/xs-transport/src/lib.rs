//! Getting bytes between the host and the tablet over USB (default) or direct
//! LAN TCP (experimental opt-in fallback when USB is unavailable).
//!
//! Four separate streams (`control`, `video`, `camera`, `power`) are established
//! rather than multiplexing everything onto one socket so high-rate video frames
//! never head-of-line block touch events or urgent lock/sleep power messages.

use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use tokio::net::TcpStream;
use tracing::{debug, info, warn};
use xs_proto::ports;

pub mod adb;
pub mod discovery;
pub mod frame;

pub use adb::{Adb, Device, DeviceState};
pub use discovery::discover_lan_tablet;
pub use frame::{Frame, FrameReader, FrameWriter};

/// Android package of the companion app.
pub const PACKAGE: &str = "io.github.tymonoman.extraspace";
/// Activity that renders the mirrored display.
pub const ACTIVITY: &str = "io.github.tymonoman.extraspace/.MirrorActivity";

/// Abstract socket names the companion app listens on over USB (`adb forward`).
pub mod sockets {
    pub const CONTROL: &str = "extraspace-control";
    pub const VIDEO: &str = "extraspace-video";
    pub const CAMERA: &str = "extraspace-camera";
    pub const POWER: &str = "extraspace-power";
}

/// How long to keep retrying the initial USB connect while the app starts up.
const USB_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Per-candidate timeout when attempting direct TCP over Wi-Fi / LAN.
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_millis(2200);
/// LAN UDP discovery scan window when USB is unavailable.
const LAN_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(450);
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(50);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Adb(#[from] adb::Error),

    #[error(transparent)]
    Frame(#[from] frame::Error),

    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    #[error(
        "the companion app did not accept a connection on {host}:{port} within {}ms. \
         Make sure Extraspace is open on the tablet.",
        timeout_ms
    )]
    ConnectTimeout {
        host: String,
        port: u16,
        timeout_ms: u64,
    },
}

pub type Result<T> = std::result::Result<T, Error>;

/// How the active session is physically carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionKind {
    /// USB bulk transport via `adb forward` (`127.0.0.1` -> `localabstract:*`).
    Usb,
    /// Direct Wi-Fi / LAN TCP sockets (`<host>:27183..27186`).
    Tcp { host: String },
    /// Local loopback stand-in (`EXTRASPACE_FAKE_TABLET=1`).
    Simulated,
}

impl ConnectionKind {
    pub fn is_tcp(&self) -> bool {
        matches!(self, Self::Tcp { .. })
    }

    pub fn label(&self) -> String {
        match self {
            Self::Usb => "USB".into(),
            Self::Tcp { host } => format!("TCP ({host})"),
            Self::Simulated => "Simulated".into(),
        }
    }
}

/// Options controlling USB-first connection and optional experimental TCP fallback.
#[derive(Debug, Clone, Default)]
pub struct ConnectOptions<'a> {
    /// Whether experimental TCP fallback is permitted when USB is unavailable.
    /// Disabled (`false`) by default; must be explicitly enabled in Settings.
    pub tcp_enabled: bool,
    /// Optional user-specified tablet IP/hostname for TCP fallback.
    pub tcp_host: Option<&'a str>,
    /// Last tablet Wi-Fi IP learned from USB or LAN discovery.
    pub last_tcp_host: Option<&'a str>,
    pub apk: Option<&'a Path>,
    pub apk_version: u32,
}

/// A connected tablet with all four channels established.
pub struct Transport {
    pub device: Device,
    pub kind: ConnectionKind,
    /// Tablet Wi-Fi IP learned during this connect attempt, if any.
    pub learned_tcp_host: Option<String>,
    pub control: TcpStream,
    pub video: TcpStream,
    pub camera: TcpStream,
    pub power: TcpStream,
    adb: Adb,
}

/// The teardown half of a [`Transport`], kept after the sockets are handed out.
#[derive(Clone)]
pub struct TransportHandle {
    pub device: Device,
    pub kind: ConnectionKind,
    adb: Adb,
}

impl TransportHandle {
    /// Removes USB port forwards and stops the companion app when connected via USB.
    ///
    /// Over direct TCP (no USB cable), leaves `MirrorActivity` running on the
    /// tablet in its waiting state so subsequent wireless reconnections work
    /// without touching the tablet.
    pub async fn disconnect(&self) {
        if self.kind != ConnectionKind::Usb {
            debug!(kind = ?self.kind, "non-USB transport closed; leaving tablet listener open");
            return;
        }
        for port in [ports::CONTROL, ports::VIDEO, ports::CAMERA, ports::POWER] {
            self.adb.remove_forward(&self.device.serial, port).await;
        }
        self.adb.force_stop(&self.device.serial, PACKAGE).await;
        debug!("USB transport torn down");
    }

    /// Sends `KEYCODE_SLEEP` to the tablet over adb when connected via USB.
    /// Over TCP, `MirrorActivity` sleeps directly via `SleepAdminReceiver` on
    /// receiving `HostLocked` / `HostSuspend` over `extraspace-power`.
    pub async fn sleep_tablet(&self) {
        if self.kind == ConnectionKind::Usb {
            self.adb.sleep_device(&self.device.serial).await;
        }
    }

    /// Sends `KEYCODE_WAKEUP` and brings `MirrorActivity` to the front when
    /// connected via USB.
    pub async fn wake_tablet(&self) {
        if self.kind == ConnectionKind::Usb {
            self.adb.wake_device(&self.device.serial).await;
        }
    }
}

pub const FAKE_TABLET_ENV: &str = "EXTRASPACE_FAKE_TABLET";

fn fake_tablet_requested() -> bool {
    std::env::var_os(FAKE_TABLET_ENV).is_some_and(|v| v != "0" && !v.is_empty())
}

impl Transport {
    /// Default USB-only connect wrapper used by examples/tests.
    pub async fn connect(apk: Option<&Path>, apk_version: u32) -> Result<Self> {
        Self::connect_with(
            ConnectOptions {
                tcp_enabled: false,
                tcp_host: None,
                last_tcp_host: None,
                apk,
                apk_version,
            },
            || {},
        )
        .await
    }

    /// Connects using **USB by default**, falling back to **TCP** only when USB is
    /// unavailable and `opts.tcp_enabled` has been enabled by the user in Settings.
    pub async fn connect_with<F>(opts: ConnectOptions<'_>, on_tcp_fallback: F) -> Result<Self>
    where
        F: FnOnce(),
    {
        if fake_tablet_requested() {
            return Self::connect_fake().await;
        }

        match Self::try_connect_usb(&opts, false).await {
            Ok(transport) => return Ok(transport),
            Err(Error::Adb(adb::Error::Unauthorized(dev))) => {
                // A USB tablet IS plugged in and awaiting debugging authorisation;
                // always surface that prompt rather than silently masking it.
                return Err(Error::Adb(adb::Error::Unauthorized(dev)));
            }
            Err(usb_err) => {
                if !opts.tcp_enabled {
                    return Err(usb_err);
                }
                info!(reason = %usb_err, "USB unavailable; falling back to experimental TCP transport");
            }
        }

        on_tcp_fallback();
        Self::try_connect_tcp(&opts).await
    }

    /// Re-establishes sockets after host suspend/resume without destroying the
    /// virtual monitor: tries USB first, then falls back to TCP if enabled.
    pub async fn reconnect_with(opts: ConnectOptions<'_>) -> Result<Self> {
        if fake_tablet_requested() {
            return Self::connect_fake().await;
        }
        match Self::try_connect_usb(&opts, true).await {
            Ok(transport) => Ok(transport),
            Err(usb_err) if opts.tcp_enabled => {
                info!(reason = %usb_err, "USB unavailable on resume; reconnecting via experimental TCP");
                Self::try_connect_tcp(&opts).await
            }
            Err(e) => Err(e),
        }
    }

    async fn try_connect_usb(opts: &ConnectOptions<'_>, is_reconnect: bool) -> Result<Self> {
        let adb = Adb::find()?;
        let device = adb.require_usb_device().await?;
        info!(device = %device.display_name(), serial = %device.serial, "USB tablet found");

        if let Some(apk) = opts.apk {
            ensure_app_installed(&adb, &device.serial, apk, opts.apk_version).await?;
        }
        adb.enable_sleep_admin(&device.serial).await;
        let learned_tcp_host = adb.wlan_ipv4(&device.serial).await;
        if let Some(ref ip) = learned_tcp_host {
            debug!(wlan_ip = %ip, "learned tablet Wi-Fi IP over USB");
        }

        adb.forward(&device.serial, ports::CONTROL, sockets::CONTROL)
            .await?;
        adb.forward(&device.serial, ports::VIDEO, sockets::VIDEO)
            .await?;
        adb.forward(&device.serial, ports::CAMERA, sockets::CAMERA)
            .await?;
        adb.forward(&device.serial, ports::POWER, sockets::POWER)
            .await?;

        let control = if is_reconnect {
            adb.wake_device(&device.serial).await;
            adb.start_activity(&device.serial, ACTIVITY).await?;
            match tokio::time::timeout(
                Duration::from_secs(2),
                connect_once_listening("127.0.0.1", ports::CONTROL, Duration::from_secs(2)),
            )
            .await
            {
                Ok(Ok(stream)) => stream,
                _ => {
                    adb.force_stop(&device.serial, PACKAGE).await;
                    adb.start_activity(&device.serial, ACTIVITY).await?;
                    connect_once_listening("127.0.0.1", ports::CONTROL, USB_CONNECT_TIMEOUT).await?
                }
            }
        } else {
            adb.force_stop(&device.serial, PACKAGE).await;
            adb.start_activity(&device.serial, ACTIVITY).await?;
            connect_once_listening("127.0.0.1", ports::CONTROL, USB_CONNECT_TIMEOUT).await?
        };

        let video = connect_with_retry("127.0.0.1", ports::VIDEO, USB_CONNECT_TIMEOUT).await?;
        let camera = connect_with_retry("127.0.0.1", ports::CAMERA, USB_CONNECT_TIMEOUT).await?;
        let power = connect_with_retry("127.0.0.1", ports::POWER, USB_CONNECT_TIMEOUT).await?;
        info!("all four channels connected over USB");

        Ok(Self {
            device,
            kind: ConnectionKind::Usb,
            learned_tcp_host,
            control,
            video,
            camera,
            power,
            adb,
        })
    }

    async fn try_connect_tcp(opts: &ConnectOptions<'_>) -> Result<Self> {
        let mut candidates: Vec<(String, Option<String>)> = Vec::new();
        let mut push_unique = |host: String, name: Option<String>| {
            let trimmed = host.trim();
            // Strip optional `:port` if the user pasted `192.168.1.88:27183`.
            let clean = match trimmed.parse::<IpAddr>() {
                Ok(_) => trimmed.to_string(),
                Err(_) => trimmed
                    .split_once(':')
                    .map(|(h, _)| h)
                    .unwrap_or(trimmed)
                    .trim()
                    .to_string(),
            };
            if !clean.is_empty() && !candidates.iter().any(|(h, _)| h == &clean) {
                candidates.push((clean, name));
            }
        };

        if let Some(manual) = opts.tcp_host {
            push_unique(manual.to_string(), None);
        }

        if let Some((ip, reply)) = discover_lan_tablet(LAN_DISCOVERY_TIMEOUT).await {
            push_unique(ip.to_string(), Some(reply.device_name));
        }

        if let Some(remembered) = opts.last_tcp_host {
            push_unique(remembered.to_string(), None);
        }

        // Also check if a wireless ADB session (`ip:port`) is active; if so, we
        // can even wake/start `MirrorActivity` over wireless ADB before connecting!
        if let Ok(adb) = Adb::find() {
            if let Ok(devs) = adb.devices().await {
                for d in devs
                    .into_iter()
                    .filter(|d| !d.is_usb && d.state == DeviceState::Ready)
                {
                    if let Some((ip, _)) = d.serial.split_once(':') {
                        let _ = adb.start_activity(&d.serial, ACTIVITY).await;
                        push_unique(ip.to_string(), d.model);
                    }
                }
            }
        }

        if candidates.is_empty() {
            return Err(Error::Adb(adb::Error::NoDevice));
        }

        let mut last_err = None;
        for (host, discovered_model) in candidates {
            info!(host = %host, "attempting experimental TCP connection to tablet");
            match connect_tcp_four(&host).await {
                Ok((control, video, camera, power)) => {
                    info!(host = %host, "all four channels connected over experimental TCP");
                    return Ok(Self {
                        device: Device {
                            serial: host.clone(),
                            state: DeviceState::Ready,
                            model: discovered_model,
                            is_usb: false,
                        },
                        kind: ConnectionKind::Tcp { host: host.clone() },
                        learned_tcp_host: Some(host),
                        control,
                        video,
                        camera,
                        power,
                        adb: Adb::find().unwrap_or_else(|_| Adb::none()),
                    });
                }
                Err(e) => {
                    debug!(host = %host, error = %e, "TCP candidate did not respond");
                    last_err = Some(e);
                }
            }
        }

        // If the user explicitly entered a manual TCP IP that failed, return the
        // timeout error naming that host so they know why it didn't connect;
        // otherwise report `NoDevice` so the friendly NoTablet view is shown.
        if opts.tcp_host.is_some_and(|h| !h.trim().is_empty()) {
            if let Some(err) = last_err {
                return Err(err);
            }
        }
        Err(Error::Adb(adb::Error::NoDevice))
    }

    async fn connect_fake() -> Result<Self> {
        info!("{FAKE_TABLET_ENV} is set: connecting to a local stand-in, not a real tablet");
        let control =
            connect_once_listening("127.0.0.1", ports::CONTROL, USB_CONNECT_TIMEOUT).await?;
        let video = connect_with_retry("127.0.0.1", ports::VIDEO, USB_CONNECT_TIMEOUT).await?;
        let camera = connect_with_retry("127.0.0.1", ports::CAMERA, USB_CONNECT_TIMEOUT).await?;
        let power = connect_with_retry("127.0.0.1", ports::POWER, USB_CONNECT_TIMEOUT).await?;
        Ok(Self {
            device: Device {
                serial: "fake".into(),
                state: DeviceState::Ready,
                model: Some("Simulated_Tablet".into()),
                is_usb: false,
            },
            kind: ConnectionKind::Simulated,
            learned_tcp_host: None,
            control,
            video,
            camera,
            power,
            adb: Adb::find().unwrap_or_else(|_| Adb::none()),
        })
    }

    /// Splits into a teardown handle and the four sockets, so each can be moved
    /// into its own task.
    pub fn split(self) -> (TransportHandle, TcpStream, TcpStream, TcpStream, TcpStream) {
        (
            TransportHandle {
                device: self.device,
                kind: self.kind,
                adb: self.adb,
            },
            self.control,
            self.video,
            self.camera,
            self.power,
        )
    }
}

async fn connect_tcp_four(host: &str) -> Result<(TcpStream, TcpStream, TcpStream, TcpStream)> {
    let control = connect_once_listening(host, ports::CONTROL, TCP_CONNECT_TIMEOUT).await?;
    let video = connect_with_retry(host, ports::VIDEO, TCP_CONNECT_TIMEOUT).await?;
    let camera = connect_with_retry(host, ports::CAMERA, TCP_CONNECT_TIMEOUT).await?;
    let power = connect_with_retry(host, ports::POWER, TCP_CONNECT_TIMEOUT).await?;
    Ok((control, video, camera, power))
}

async fn ensure_app_installed(
    adb: &Adb,
    serial: &str,
    apk: &Path,
    bundled_version: u32,
) -> Result<()> {
    match adb.package_version(serial, PACKAGE).await? {
        Some(installed) if installed >= bundled_version => {
            debug!(installed, "companion app is up to date");
        }
        Some(installed) => {
            info!(
                installed,
                bundled = bundled_version,
                "upgrading companion app"
            );
            adb.install(serial, apk).await?;
        }
        None => {
            info!("companion app not installed, installing");
            adb.install(serial, apk).await?;
        }
    }
    Ok(())
}

async fn connect_once_listening(host: &str, port: u16, timeout: Duration) -> Result<TcpStream> {
    const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

    let deadline = tokio::time::Instant::now() + timeout;
    let mut attempts = 0u32;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(Error::ConnectTimeout {
                host: host.to_string(),
                port,
                timeout_ms: timeout.as_millis() as u64,
            });
        }
        if let Ok(Ok(stream)) =
            tokio::time::timeout(remaining, TcpStream::connect((host, port))).await
        {
            let _ = stream.set_nodelay(true);
            let mut probe = [0u8; 1];
            match tokio::time::timeout(PROBE_TIMEOUT, stream.peek(&mut probe)).await {
                Ok(Ok(n)) if n > 0 => {
                    debug!(
                        host,
                        port, attempts, "control channel connected and talking"
                    );
                    return Ok(stream);
                }
                _ => {}
            }
        }
        attempts += 1;
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::ConnectTimeout {
                host: host.to_string(),
                port,
                timeout_ms: timeout.as_millis() as u64,
            });
        }
        tokio::time::sleep(CONNECT_RETRY_DELAY).await;
    }
}

async fn connect_with_retry(host: &str, port: u16, timeout: Duration) -> Result<TcpStream> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut attempts = 0u32;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(Error::ConnectTimeout {
                host: host.to_string(),
                port,
                timeout_ms: timeout.as_millis() as u64,
            });
        }
        match tokio::time::timeout(remaining, TcpStream::connect((host, port))).await {
            Ok(Ok(stream)) => {
                if let Err(e) = stream.set_nodelay(true) {
                    warn!(error = %e, host, port, "could not disable Nagle");
                }
                debug!(host, port, attempts, "channel connected");
                return Ok(stream);
            }
            _ if tokio::time::Instant::now() < deadline => {
                attempts += 1;
                tokio::time::sleep(CONNECT_RETRY_DELAY).await;
            }
            _ => {
                return Err(Error::ConnectTimeout {
                    host: host.to_string(),
                    port,
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
        }
    }
}
