//! Host lock-screen / unlock / suspend / resume monitoring (`systemd-logind` +
//! `org.gnome.ScreenSaver`) and bidirectional power-state coordination.
//!
//! Taking a `systemd-logind` `"delay"` sleep inhibitor gives the session loop a
//! brief window on `PrepareForSleep(true)` to pause the GStreamer pipeline,
//! transmit [`PowerKind::HostSuspend`] over the independent `extraspace-power`
//! socket, and send `KEYCODE_SLEEP` to the tablet before releasing the inhibitor
//! file descriptor so host suspend proceeds cleanly.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};
use xs_proto::{PowerEvent, PowerKind};
use zbus::{Connection, MatchRule, MessageStream};
use zvariant::{OwnedFd, OwnedValue};

const LOGIN1_DEST: &str = "org.freedesktop.login1";
const LOGIN1_MANAGER_PATH: &str = "/org/freedesktop/login1";
const LOGIN1_MANAGER_IFACE: &str = "org.freedesktop.login1.Manager";
const LOGIN1_AUTO_SESSION_PATH: &str = "/org/freedesktop/login1/session/auto";
const LOGIN1_SESSION_IFACE: &str = "org.freedesktop.login1.Session";

const GNOME_SCREENSAVER_DEST: &str = "org.gnome.ScreenSaver";
const GNOME_SCREENSAVER_PATH: &str = "/org/gnome/ScreenSaver";
const GNOME_SCREENSAVER_IFACE: &str = "org.gnome.ScreenSaver";

/// Maximum time we ever hold a `systemd-logind` sleep delay inhibitor while
/// flushing `HostSuspend` to the tablet.
const INHIBITOR_RELEASE_TIMEOUT: Duration = Duration::from_millis(1800);

/// Host power / lock transitions observed from D-Bus.
#[derive(Debug)]
pub enum HostPowerSignal {
    Locked,
    Unlocked,
    /// Host is about to suspend; dropping or sending on `release_inhibitor`
    /// closes the `logind` delay fd immediately.
    Suspend {
        release_inhibitor: oneshot::Sender<()>,
    },
    Resume,
}

/// Pure state machine coordinating host and tablet lock/sleep states and
/// synchronised event timestamps.
#[derive(Debug, Clone)]
pub struct PowerCoordinator {
    pub host_locked: bool,
    pub host_sleeping: bool,
    pub tablet_locked: bool,
    pub tablet_sleeping: bool,
    /// `tablet_unix_time_ms - host_unix_time_ms`, updated on every tablet event.
    pub clock_offset_ms: i64,
    pub last_host_event_ms: u64,
    pub last_tablet_event_ms: u64,
}

impl Default for PowerCoordinator {
    fn default() -> Self {
        Self {
            host_locked: false,
            host_sleeping: false,
            tablet_locked: false,
            tablet_sleeping: false,
            clock_offset_ms: 0,
            last_host_event_ms: unix_time_ms(),
            last_tablet_event_ms: 0,
        }
    }
}

impl PowerCoordinator {
    pub fn new(initial_host_locked: bool) -> Self {
        Self {
            host_locked: initial_host_locked,
            ..Self::default()
        }
    }

    /// GStreamer must be in `gst::State::Paused` whenever the host is locked,
    /// the host is suspended, or the tablet's display is asleep, while keeping
    /// the Mutter virtual display alive.
    pub fn should_pause_pipeline(&self) -> bool {
        self.host_locked || self.host_sleeping || self.tablet_sleeping
    }

    pub fn on_host_locked(&mut self, now_ms: u64, allow_sleep: bool) -> bool {
        if self.host_locked {
            return false;
        }
        self.host_locked = true;
        if allow_sleep {
            self.tablet_sleeping = true;
        }
        self.last_host_event_ms = now_ms;
        true
    }

    pub fn on_host_unlocked(&mut self, now_ms: u64) -> bool {
        if !self.host_locked {
            return false;
        }
        self.host_locked = false;
        // Unlocking the host explicitly wakes the paired tablet display.
        self.tablet_sleeping = false;
        self.last_host_event_ms = now_ms;
        true
    }

    pub fn on_host_suspend(&mut self, now_ms: u64, allow_sleep: bool) -> bool {
        if self.host_sleeping {
            return false;
        }
        self.host_sleeping = true;
        if allow_sleep {
            self.tablet_sleeping = true;
        }
        self.last_host_event_ms = now_ms;
        true
    }

    pub fn on_host_resume(&mut self, now_ms: u64, current_locked: bool) -> bool {
        let was_sleeping = self.host_sleeping;
        self.host_sleeping = false;
        self.host_locked = current_locked;
        if !current_locked {
            self.tablet_sleeping = false;
        }
        self.last_host_event_ms = now_ms;
        was_sleeping
    }

    pub fn on_tablet_event(&mut self, kind: PowerKind, ev: &PowerEvent, host_now_ms: u64) {
        self.tablet_locked = ev.locked;
        self.tablet_sleeping = match kind {
            PowerKind::TabletWake | PowerKind::TabletUnlocked => false,
            PowerKind::TabletSleep => true,
            _ => ev.sleeping,
        };
        if ev.unix_time_ms > 0 {
            self.clock_offset_ms = ev.unix_time_ms as i64 - host_now_ms as i64;
            self.last_tablet_event_ms = ev.unix_time_ms;
        }
    }

    pub fn make_host_event(
        &self,
        monotonic_us: u64,
        allow_sleep: bool,
        reason: &str,
    ) -> PowerEvent {
        PowerEvent {
            unix_time_ms: unix_time_ms(),
            monotonic_us,
            locked: self.host_locked,
            sleeping: self.host_sleeping,
            allow_sleep,
            reason: reason.to_string(),
        }
    }
}

pub fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Queries whether the host desktop is currently locked.
pub async fn query_host_locked() -> bool {
    if let Ok(session_bus) = Connection::session().await {
        if let Ok(reply) = session_bus
            .call_method(
                Some(GNOME_SCREENSAVER_DEST),
                GNOME_SCREENSAVER_PATH,
                Some(GNOME_SCREENSAVER_IFACE),
                "GetActive",
                &(),
            )
            .await
        {
            if let Ok(active) = reply.body().deserialize::<bool>() {
                return active;
            }
        }
    }

    if let Ok(system_bus) = Connection::system().await {
        if let Ok(reply) = system_bus
            .call_method(
                Some(LOGIN1_DEST),
                LOGIN1_AUTO_SESSION_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(LOGIN1_SESSION_IFACE, "LockedHint"),
            )
            .await
        {
            if let Ok(val) = reply.body().deserialize::<OwnedValue>() {
                if let Ok(locked) = bool::try_from(val) {
                    return locked;
                }
            }
        }
    }

    false
}

/// Spawns background D-Bus watchers for host screen lock/unlock and system
/// suspend/resume, returning the signal receiver.
pub fn spawn_host_monitor() -> mpsc::UnboundedReceiver<HostPowerSignal> {
    let (tx, rx) = mpsc::unbounded_channel();

    let tx_session = tx.clone();
    tokio::spawn(async move {
        watch_gnome_screensaver(tx_session).await;
    });

    tokio::spawn(async move {
        watch_logind(tx).await;
    });

    rx
}

async fn acquire_sleep_inhibitor(conn: &Connection) -> Option<OwnedFd> {
    match conn
        .call_method(
            Some(LOGIN1_DEST),
            LOGIN1_MANAGER_PATH,
            Some(LOGIN1_MANAGER_IFACE),
            "Inhibit",
            &(
                "sleep",
                "Extraspace",
                "Synchronize sleep state with connected tablet",
                "delay",
            ),
        )
        .await
    {
        Ok(reply) => match reply.body().deserialize::<OwnedFd>() {
            Ok(fd) => {
                debug!("acquired systemd-logind sleep delay inhibitor");
                Some(fd)
            }
            Err(e) => {
                debug!(error = %e, "could not deserialize logind inhibitor fd");
                None
            }
        },
        Err(e) => {
            debug!(error = %e, "could not acquire logind sleep inhibitor");
            None
        }
    }
}

async fn watch_gnome_screensaver(tx: mpsc::UnboundedSender<HostPowerSignal>) {
    let Ok(conn) = Connection::session().await else {
        return;
    };
    let Ok(builder) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(GNOME_SCREENSAVER_IFACE)
        .and_then(|b| b.path(GNOME_SCREENSAVER_PATH))
        .and_then(|b| b.member("ActiveChanged"))
    else {
        return;
    };
    let Ok(mut stream) = MessageStream::for_match_rule(builder.build(), &conn, Some(16)).await
    else {
        return;
    };

    while let Some(Ok(msg)) = stream.next().await {
        if let Ok(locked) = msg.body().deserialize::<bool>() {
            info!(locked, "GNOME ScreenSaver ActiveChanged");
            let sig = if locked {
                HostPowerSignal::Locked
            } else {
                HostPowerSignal::Unlocked
            };
            if tx.send(sig).is_err() {
                break;
            }
        }
    }
}

async fn watch_logind(tx: mpsc::UnboundedSender<HostPowerSignal>) {
    let Ok(conn) = Connection::system().await else {
        warn!("could not connect to system bus for logind power monitoring");
        return;
    };

    let mut inhibitor_fd = acquire_sleep_inhibitor(&conn).await;

    let Ok(sleep_rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(LOGIN1_MANAGER_IFACE)
        .and_then(|b| b.path(LOGIN1_MANAGER_PATH))
        .and_then(|b| b.member("PrepareForSleep"))
    else {
        return;
    };
    let Ok(session_sig_rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(LOGIN1_SESSION_IFACE)
    else {
        return;
    };
    let Ok(props_rule) = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.DBus.Properties")
        .and_then(|b| b.member("PropertiesChanged"))
    else {
        return;
    };

    let Ok(mut sleep_stream) =
        MessageStream::for_match_rule(sleep_rule.build(), &conn, Some(16)).await
    else {
        return;
    };
    let Ok(mut session_stream) =
        MessageStream::for_match_rule(session_sig_rule.build(), &conn, Some(16)).await
    else {
        return;
    };
    let Ok(mut props_stream) =
        MessageStream::for_match_rule(props_rule.build(), &conn, Some(32)).await
    else {
        return;
    };

    loop {
        tokio::select! {
            Some(Ok(msg)) = sleep_stream.next() => {
                let Ok(going_to_sleep) = msg.body().deserialize::<bool>() else {
                    continue;
                };
                if going_to_sleep {
                    info!("logind PrepareForSleep(true): suspending session");
                    let (done_tx, done_rx) = oneshot::channel();
                    let held_fd = inhibitor_fd.take();
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(INHIBITOR_RELEASE_TIMEOUT, done_rx).await;
                        drop(held_fd);
                        debug!("released systemd-logind sleep delay inhibitor");
                    });
                    if tx.send(HostPowerSignal::Suspend { release_inhibitor: done_tx }).is_err() {
                        break;
                    }
                } else {
                    info!("logind PrepareForSleep(false): resuming session");
                    inhibitor_fd = acquire_sleep_inhibitor(&conn).await;
                    if tx.send(HostPowerSignal::Resume).is_err() {
                        break;
                    }
                }
            }

            Some(Ok(msg)) = session_stream.next() => {
                let sig = match msg.header().member().map(|m| m.as_str()) {
                    Some("Lock") => Some(HostPowerSignal::Locked),
                    Some("Unlock") => Some(HostPowerSignal::Unlocked),
                    _ => None,
                };
                if let Some(s) = sig {
                    if tx.send(s).is_err() {
                        break;
                    }
                }
            }

            Some(Ok(msg)) = props_stream.next() => {
                let Ok((iface, changed, _invalidated)) =
                    msg.body().deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
                else {
                    continue;
                };
                if iface != LOGIN1_SESSION_IFACE {
                    continue;
                }
                let Some(val) = changed.get("LockedHint") else {
                    continue;
                };
                let Ok(locked) = bool::try_from(val) else {
                    continue;
                };
                let sig = if locked {
                    HostPowerSignal::Locked
                } else {
                    HostPowerSignal::Unlocked
                };
                if tx.send(sig).is_err() {
                    break;
                }
            }

            else => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinator_pauses_on_lock_or_sleep_and_resumes_when_both_awake() {
        let mut c = PowerCoordinator::new(false);
        assert!(!c.should_pause_pipeline());

        // Host locks -> pause; duplicate lock signal is ignored.
        assert!(c.on_host_locked(1_000, true));
        assert!(!c.on_host_locked(1_005, true));
        assert!(c.should_pause_pipeline());

        // Host unlocks -> resume.
        assert!(c.on_host_unlocked(2_000));
        assert!(!c.should_pause_pipeline());

        // Host suspends -> both host_sleeping and tablet_sleeping become true.
        assert!(c.on_host_suspend(3_000, true));
        assert!(c.should_pause_pipeline());
        assert!(c.tablet_sleeping);

        // Host resumes onto lock screen -> stays paused until unlocked!
        assert!(c.on_host_resume(4_000, true));
        assert!(!c.host_sleeping);
        assert!(c.host_locked);
        assert!(c.should_pause_pipeline());

        // User unlocks GNOME -> resumes!
        assert!(c.on_host_unlocked(5_000));
        assert!(!c.should_pause_pipeline());

        // With auto-sleep disabled, host lock still pauses pipeline without marking tablet asleep.
        assert!(c.on_host_locked(6_000, false));
        assert!(c.should_pause_pipeline());
        assert!(!c.tablet_sleeping);
    }

    #[test]
    fn tablet_sleep_pauses_pipeline_and_tracks_clock_offset() {
        let mut c = PowerCoordinator::new(false);
        let sleep_ev = PowerEvent {
            unix_time_ms: 10_500,
            monotonic_us: 500_000,
            locked: true,
            sleeping: true,
            allow_sleep: true,
            reason: "screen-off".into(),
        };
        c.on_tablet_event(PowerKind::TabletSleep, &sleep_ev, 10_000);
        assert!(c.should_pause_pipeline());
        assert_eq!(c.clock_offset_ms, 500);
        assert_eq!(c.last_tablet_event_ms, 10_500);

        let wake_ev = PowerEvent {
            unix_time_ms: 12_450,
            monotonic_us: 2_450_000,
            locked: false,
            sleeping: false,
            allow_sleep: true,
            reason: "user-present".into(),
        };
        c.on_tablet_event(PowerKind::TabletUnlocked, &wake_ev, 12_000);
        assert!(!c.should_pause_pipeline());
        assert_eq!(c.clock_offset_ms, 450);

        let json = serde_json::to_vec(&wake_ev).unwrap();
        let decoded: PowerEvent = serde_json::from_slice(&json).unwrap();
        assert_eq!(decoded, wake_ev);
    }
}
