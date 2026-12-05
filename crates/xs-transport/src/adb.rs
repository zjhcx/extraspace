//! Driving the `adb` command-line tool.
//!
//! We shell out rather than speak the adb server protocol directly. The protocol
//! is not hard, but `adb` is already a required dependency for USB debugging to
//! work at all, and reimplementing it would buy nothing.
//!
//! The one state worth handling carefully is [`DeviceState::Unauthorized`]: it is
//! by far the most common reason a first run fails, and it is entirely fixable by
//! the user, so it gets its own variant and its own error message rather than
//! being lumped in with "no device".

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;
use tracing::{debug, info, warn};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("adb not found. Install it with: sudo dnf install android-tools")]
    AdbNotFound,

    #[error("adb {command} failed (exit {code}): {stderr}")]
    CommandFailed {
        command: String,
        code: i32,
        stderr: String,
    },

    #[error("io error running adb: {0}")]
    Io(#[from] std::io::Error),

    #[error("no Android device connected over USB")]
    NoDevice,

    #[error(
        "tablet '{0}' is connected but not authorised. Unlock it and accept the \
         'Allow USB debugging?' prompt, ticking 'Always allow from this computer'."
    )]
    Unauthorized(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceState {
    /// Ready to use.
    Ready,
    /// Connected, but the user has not accepted the USB-debugging prompt.
    Unauthorized,
    /// Seen but not usable (booting, or a stale entry).
    Offline,
}

#[derive(Debug, Clone)]
pub struct Device {
    pub serial: String,
    pub state: DeviceState,
    /// From `adb devices -l`, e.g. `T_Tablet`. Shown in the UI.
    pub model: Option<String>,
    /// True when attached over a physical USB bus rather than `adb connect ip:port`.
    pub is_usb: bool,
}

impl Device {
    pub fn display_name(&self) -> String {
        self.model
            .as_ref()
            .map(|m| m.replace('_', " "))
            .unwrap_or_else(|| self.serial.clone())
    }
}

#[derive(Debug, Clone)]
pub struct Adb {
    binary: PathBuf,
}

impl Adb {
    /// Locates `adb` on `PATH`.
    pub fn find() -> Result<Self> {
        which("adb")
            .map(|binary| Self { binary })
            .ok_or(Error::AdbNotFound)
    }

    /// A handle that points at nothing, for the fake-tablet path where teardown
    /// has no forwards to remove. Every command against it simply fails, which
    /// the teardown path already treats as non-fatal.
    pub fn none() -> Self {
        Self {
            binary: PathBuf::from("/nonexistent/adb"),
        }
    }

    async fn run(&self, args: &[&str]) -> Result<String> {
        debug!(args = ?args, "adb");
        let output = Command::new(&self.binary)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .await?;

        if !output.status.success() {
            return Err(Error::CommandFailed {
                command: args.join(" "),
                code: output.status.code().unwrap_or(-1),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    /// Runs a command against a specific device.
    async fn run_on(&self, serial: &str, args: &[&str]) -> Result<String> {
        let mut full = vec!["-s", serial];
        full.extend_from_slice(args);
        self.run(&full).await
    }

    /// All devices adb currently knows about, in any state.
    pub async fn devices(&self) -> Result<Vec<Device>> {
        let out = self.run(&["devices", "-l"]).await?;
        Ok(out
            .lines()
            .skip(1) // "List of devices attached"
            .filter(|l| !l.trim().is_empty())
            .filter_map(parse_device_line)
            .collect())
    }

    /// The single usable device, with actionable errors for the common failures.
    pub async fn require_device(&self) -> Result<Device> {
        let devices = self.devices().await?;
        if let Some(d) = devices.iter().find(|d| d.state == DeviceState::Ready) {
            return Ok(d.clone());
        }
        if let Some(d) = devices
            .iter()
            .find(|d| d.state == DeviceState::Unauthorized)
        {
            return Err(Error::Unauthorized(d.display_name()));
        }
        Err(Error::NoDevice)
    }

    /// Finds a usable physical USB device (`is_usb == true`), ignoring TCP/wireless
    /// `adb connect ip:port` entries so USB priority vs TCP fallback is unambiguous.
    pub async fn require_usb_device(&self) -> Result<Device> {
        let devices = self.devices().await?;
        if let Some(d) = devices
            .iter()
            .find(|d| d.is_usb && d.state == DeviceState::Ready)
        {
            return Ok(d.clone());
        }
        if let Some(d) = devices
            .iter()
            .find(|d| d.is_usb && d.state == DeviceState::Unauthorized)
        {
            return Err(Error::Unauthorized(d.display_name()));
        }
        Err(Error::NoDevice)
    }

    /// Queries the tablet's Wi-Fi IPv4 address (`wlan0`) while connected over USB so
    /// subsequent experimental TCP fallback already knows the tablet's address even
    /// on networks that block UDP broadcast.
    pub async fn wlan_ipv4(&self, serial: &str) -> Option<String> {
        let fut = self.run_on(
            serial,
            &["shell", "ip", "-4", "-o", "addr", "show", "wlan0"],
        );
        let out = tokio::time::timeout(std::time::Duration::from_millis(1000), fut)
            .await
            .ok()?
            .ok()?;
        parse_ip_addr_output(&out)
    }

    /// Forwards a host TCP port to an abstract unix socket on the device.
    ///
    /// This is the direction scrcpy uses and the reason throughput is good: the
    /// bytes travel over the USB bulk endpoints adb already owns.
    pub async fn forward(&self, serial: &str, local_port: u16, remote_socket: &str) -> Result<()> {
        let local = format!("tcp:{local_port}");
        let remote = format!("localabstract:{remote_socket}");
        self.run_on(serial, &["forward", &local, &remote]).await?;
        debug!(local_port, remote_socket, "adb forward established");
        Ok(())
    }

    /// Removes forwards we created. Best-effort: failures here are not worth
    /// failing a teardown over.
    pub async fn remove_forward(&self, serial: &str, local_port: u16) {
        let local = format!("tcp:{local_port}");
        if let Err(e) = self.run_on(serial, &["forward", "--remove", &local]).await {
            debug!(error = %e, local_port, "could not remove forward");
        }
    }

    /// `versionCode` of an installed package, or `None` if it is not installed.
    pub async fn package_version(&self, serial: &str, package: &str) -> Result<Option<u32>> {
        let out = match self
            .run_on(serial, &["shell", "dumpsys", "package", package])
            .await
        {
            Ok(o) => o,
            // dumpsys exits non-zero for unknown packages on some builds.
            Err(_) => return Ok(None),
        };
        if !out.contains(package) {
            return Ok(None);
        }
        Ok(out
            .lines()
            .find_map(|l| l.trim().strip_prefix("versionCode="))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse().ok()))
    }

    /// Installs or upgrades the companion app.
    pub async fn install(&self, serial: &str, apk: &Path) -> Result<()> {
        let path = apk.to_string_lossy();
        info!(apk = %path, "installing companion app");
        // -r replace, -g grant runtime permissions (camera), -d allow downgrade
        // so a dev build can replace a newer store build.
        if let Err(err) = self
            .run_on(serial, &["install", "-r", "-g", "-d", &path])
            .await
        {
            let incompatible = matches!(
                &err,
                Error::CommandFailed { stderr, .. }
                    if stderr.contains("INSTALL_FAILED_UPDATE_INCOMPATIBLE")
            );
            if incompatible {
                // Debug-signed builds from different machines (e.g. CI release vs
                // local Gradle build) have different debug keystores; the companion
                // app holds no user state, so a clean reinstall is safe.
                info!("existing APK has a different debug signature; reinstalling cleanly");
                let _ = self
                    .run_on(
                        serial,
                        &[
                            "shell",
                            "dpm",
                            "remove-active-admin",
                            "io.github.tymonoman.extraspace/.SleepAdminReceiver",
                        ],
                    )
                    .await;
                let _ = self
                    .run_on(serial, &["uninstall", "io.github.tymonoman.extraspace"])
                    .await;
                self.run_on(serial, &["install", "-r", "-g", "-d", &path])
                    .await?;
            } else {
                return Err(err);
            }
        }
        info!("companion app installed");
        Ok(())
    }

    /// Launches an activity, e.g. `io.github.tymonoman.extraspace/.MirrorActivity`.
    pub async fn start_activity(&self, serial: &str, component: &str) -> Result<()> {
        self.run_on(serial, &["shell", "am", "start", "-n", component])
            .await?;
        debug!(component, "activity started");
        Ok(())
    }

    /// Force-stops the companion app.
    pub async fn force_stop(&self, serial: &str, package: &str) {
        if let Err(e) = self
            .run_on(serial, &["shell", "am", "force-stop", package])
            .await
        {
            warn!(error = %e, "could not force-stop companion app");
        }
    }

    /// Best-effort activation of `SleepAdminReceiver` over adb so the companion
    /// app can call `DevicePolicyManager.lockNow()` directly when it receives
    /// `HOST_LOCKED` or `HOST_SUSPEND`.
    pub async fn enable_sleep_admin(&self, serial: &str) {
        let fut = self.run_on(
            serial,
            &[
                "shell",
                "dpm",
                "set-active-admin",
                "io.github.tymonoman.extraspace/.SleepAdminReceiver",
            ],
        );
        let _ = tokio::time::timeout(std::time::Duration::from_millis(1500), fut).await;
    }

    /// Puts the tablet display to sleep (`KEYCODE_SLEEP` = 223). Bounded by a
    /// short timeout so host suspend preparation is never delayed if USB is
    /// already powering down.
    pub async fn sleep_device(&self, serial: &str) {
        let fut = self.run_on(serial, &["shell", "input", "keyevent", "223"]);
        if let Err(e) = tokio::time::timeout(std::time::Duration::from_millis(1500), fut).await {
            debug!(?e, "adb sleep keyevent timed out");
        }
    }

    /// Wakes the tablet display (`KEYCODE_WAKEUP` = 224), dismisses non-secure
    /// swipe keyguards, and brings the `singleTask` `MirrorActivity` (`showWhenLocked`
    /// + `turnScreenOn`) back on top so the desktop appears immediately on unlock.
    pub async fn wake_device(&self, serial: &str) {
        let fut = self.run_on(
            serial,
            &[
                "shell",
                "input keyevent 224 && wm dismiss-keyguard >/dev/null 2>&1; \
                 am start -n io.github.tymonoman.extraspace/.MirrorActivity >/dev/null 2>&1 || true",
            ],
        );
        if let Err(e) = tokio::time::timeout(std::time::Duration::from_millis(1500), fut).await {
            debug!(?e, "adb wake keyevent timed out");
        }
    }

    /// Device screen size in pixels, from `wm size`, as a fallback if the
    /// companion app has not reported it yet.
    pub async fn screen_size(&self, serial: &str) -> Result<Option<(u32, u32)>> {
        let out = self.run_on(serial, &["shell", "wm", "size"]).await?;
        // "Physical size: 1200x2000" (portrait-native on most tablets)
        Ok(out.lines().find_map(|l| {
            let (w, h) = l.split(':').nth(1)?.trim().split_once('x')?;
            Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
        }))
    }
}

fn parse_device_line(line: &str) -> Option<Device> {
    let mut parts = line.split_whitespace();
    let serial = parts.next()?.to_string();
    let state = match parts.next()? {
        "device" => DeviceState::Ready,
        "unauthorized" => DeviceState::Unauthorized,
        _ => DeviceState::Offline,
    };
    // Remaining fields are `key:value`, e.g. `model:T_Tablet`.
    let model = line
        .split_whitespace()
        .find_map(|f| f.strip_prefix("model:"))
        .map(str::to_string);
    let is_usb = line.split_whitespace().any(|f| f.starts_with("usb:"))
        || (!serial.contains(':') && !serial.starts_with("emulator-"));
    Some(Device {
        serial,
        state,
        model,
        is_usb,
    })
}

fn parse_ip_addr_output(out: &str) -> Option<String> {
    for line in out.lines() {
        let mut iter = line.split_whitespace();
        while let Some(tok) = iter.next() {
            if tok == "inet" {
                if let Some(cidr) = iter.next() {
                    let ip = cidr.split('/').next().unwrap_or("").trim();
                    if ip.parse::<std::net::Ipv4Addr>().is_ok() {
                        return Some(ip.to_string());
                    }
                }
            }
        }
    }
    None
}

fn which(binary: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(binary))
            .find(|p| p.is_file())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_ready_device() {
        let d =
            parse_device_line("R3CT90XMPLZ       device usb:1-6.1 product:T_Tablet model:T_Tablet")
                .unwrap();
        assert_eq!(d.serial, "R3CT90XMPLZ");
        assert_eq!(d.state, DeviceState::Ready);
        assert_eq!(d.display_name(), "T Tablet");
    }

    #[test]
    fn parses_the_unauthorized_state_we_actually_hit() {
        // Shape of a real unauthorized line; the serial is anonymised.
        let d = parse_device_line("R3CT90XMPLZ    unauthorized usb:1-6.1 transport_id:1").unwrap();
        assert_eq!(d.state, DeviceState::Unauthorized);
        // No model is reported until authorised, so the serial has to do.
        assert_eq!(d.display_name(), "R3CT90XMPLZ");
    }

    #[test]
    fn treats_unknown_states_as_offline() {
        let d = parse_device_line("emulator-5554   bootloader").unwrap();
        assert_eq!(d.state, DeviceState::Offline);
    }

    #[test]
    fn ignores_malformed_lines() {
        assert!(parse_device_line("").is_none());
        assert!(parse_device_line("onlyserial").is_none());
    }
}
