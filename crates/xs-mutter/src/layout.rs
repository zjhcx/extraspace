//! Reading, persisting, and restoring virtual monitor placement via
//! `org.gnome.Mutter.DisplayConfig`.
//!
//! Mutter assigns a fresh incrementing serial (`0x000001`, `0x000002`, …) to
//! every `RecordVirtual` monitor, so GNOME's own `~/.config/monitors.xml` never
//! recognises a recreated virtual display as the same output and always drops it
//! to the right of the primary screen.
//!
//! We bridge that gap by recording which physical monitor (`anchor`) the virtual
//! output touches, on which `side`, and at what signed `offset` along that edge
//! (plus any rotation/scale chosen in GNOME Settings → Displays). Storing edge
//! attachment rather than raw `(x, y)` coordinates handles two mutter invariants
//! automatically:
//!
//! 1. Mutter requires the global bounding box to have `min_x == 0 && min_y == 0`
//!    (placing a monitor on the *left* gives the virtual monitor `x = 0` and
//!    shifts the physical monitor rightwards).
//! 2. Changing Extraspace's `Scale` changes the virtual monitor's pixel size;
//!    anchoring to the shared edge keeps the two outputs flush with zero gap and
//!    zero overlap across resolution changes.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use zbus::{Connection, MatchRule, MessageStream};
use zvariant::{OwnedValue, Value};

use crate::Result;

const DISPLAY_CONFIG_DEST: &str = "org.gnome.Mutter.DisplayConfig";
const DISPLAY_CONFIG_PATH: &str = "/org/gnome/Mutter/DisplayConfig";
const DISPLAY_CONFIG_IFACE: &str = "org.gnome.Mutter.DisplayConfig";

/// `ApplyMonitorsConfig` method values (`MetaMonitorsConfigMethod`).
const METHOD_VERIFY: u32 = 0;
/// Applies immediately without popping GNOME Shell's "Keep changes?" dialog.
const METHOD_TEMPORARY: u32 = 1;

/// `MetaLogicalMonitorLayoutMode`: 1 = logical (`size / scale`), 2 = physical (`size`).
const LAYOUT_MODE_LOGICAL: u32 = 1;
const LAYOUT_MODE_PHYSICAL: u32 = 2;

/// Which edge of the anchor monitor the virtual monitor is attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttachSide {
    Left,
    Right,
    Above,
    Below,
}

/// Saved relative placement of the virtual monitor in the GNOME display layout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorPlacement {
    /// Connector name of the physical monitor it sits against (e.g. `"DP-1"`).
    pub anchor: String,
    /// Which side of `anchor` the virtual monitor touches.
    pub side: AttachSide,
    /// Signed offset along the shared edge (`vy - ay` for `Left`/`Right`;
    /// `vx - ax` for `Above`/`Below`).
    pub offset: i32,
    /// Mutter rotation/flip transform (`0` = normal, odd values swap width/height).
    #[serde(default)]
    pub transform: u32,
    /// Optional mutter HiDPI scale selected in GNOME Settings → Displays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutter_scale: Option<f64>,
}

#[derive(Debug, Clone)]
pub(crate) struct MonitorModeInfo {
    pub id: String,
    pub width: i32,
    pub height: i32,
    pub supported_scales: Vec<f64>,
}

#[derive(Debug, Clone)]
pub(crate) struct PhysicalMonitorInfo {
    pub connector: String,
    pub vendor: String,
    pub product: String,
    pub serial: String,
    pub current_mode: Option<MonitorModeInfo>,
    pub underscanning: bool,
}

impl PhysicalMonitorInfo {
    pub fn is_virtual(&self) -> bool {
        self.vendor == "MetaVendor"
            || self.product == "Virtual remote monitor"
            || self.connector.starts_with("Meta-")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LogicalMonitorInfo {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    pub connectors: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct DisplayState {
    pub serial: u32,
    pub layout_mode: u32,
    pub monitors: HashMap<String, PhysicalMonitorInfo>,
    pub logical_monitors: Vec<LogicalMonitorInfo>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ApplyLogicalMonitor {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    pub members: Vec<(String, String, bool)>, // (connector, mode_id, underscanning)
}

/// Snapshots the serials of any virtual monitors already present before our
/// session opens, so we never mistake a pre-existing virtual output for our own.
pub async fn snapshot_virtual_serials(conn: &Connection) -> HashSet<String> {
    match fetch_state(conn).await {
        Ok(state) => state
            .monitors
            .values()
            .filter(|m| m.is_virtual())
            .map(|m| m.serial.clone())
            .collect(),
        Err(_) => HashSet::new(),
    }
}

/// Waits for our newly-created virtual monitor to register in `DisplayConfig`
/// (which happens once `pipewiresrc` negotiates caps), then applies `placement`
/// if provided. Returns the virtual monitor's connector name (e.g. `"Meta-0"`).
pub async fn resolve_and_restore_placement(
    conn: &Connection,
    pre_existing_serials: &HashSet<String>,
    placement: Option<&MonitorPlacement>,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
    let mut state_and_conn = None;

    while tokio::time::Instant::now() < deadline {
        if let Ok(state) = fetch_state(conn).await {
            if let Some(virt_conn) = find_our_virtual_connector(&state, pre_existing_serials, None)
            {
                if state
                    .monitors
                    .get(&virt_conn)
                    .and_then(|m| m.current_mode.as_ref())
                    .is_some()
                {
                    state_and_conn = Some((state, virt_conn));
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (state, virt_conn) = state_and_conn?;

    if let Some(target) = placement {
        if let Some(plan) = compute_target_layout(&state, &virt_conn, target) {
            match apply_layout(conn, state.serial, &plan).await {
                Ok(()) => {
                    info!(
                        connector = %virt_conn,
                        anchor = %target.anchor,
                        side = ?target.side,
                        offset = target.offset,
                        "restored virtual monitor position"
                    );
                }
                Err(e) => {
                    warn!(error = %e, "could not restore virtual monitor position; keeping default");
                }
            }
        } else {
            debug!(connector = %virt_conn, "virtual monitor already at saved placement");
        }
    }

    Some(virt_conn)
}

/// Subscribes to `MonitorsChanged` and emits updated [`MonitorPlacement`]s
/// whenever the user rearranges displays in GNOME Settings → Displays.
pub async fn watch_placement_changes(
    conn: Connection,
    virt_connector: Option<String>,
    pre_existing_serials: HashSet<String>,
    mut last_known: Option<MonitorPlacement>,
    on_change: tokio::sync::mpsc::UnboundedSender<MonitorPlacement>,
) {
    // Brief settle window so our own initial `ApplyMonitorsConfig` signal does not
    // bounce straight back as a redundant save.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Also capture the initial placement if none was ever saved before, so even a
    // user who keeps the default side gets deterministic restoration later.
    if last_known.is_none() {
        if let Ok(state) = fetch_state(&conn).await {
            if let Some(vc) =
                find_our_virtual_connector(&state, &pre_existing_serials, virt_connector.as_deref())
            {
                if let Some(p) = extract_placement(&state, &vc) {
                    last_known = Some(p.clone());
                    let _ = on_change.send(p);
                }
            }
        }
    }

    let rule = match MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(DISPLAY_CONFIG_IFACE)
        .and_then(|b| b.path(DISPLAY_CONFIG_PATH))
        .and_then(|b| b.member("MonitorsChanged"))
    {
        Ok(b) => b.build(),
        Err(e) => {
            warn!(error = %e, "could not build MonitorsChanged match rule");
            return;
        }
    };

    let mut stream = match MessageStream::for_match_rule(rule, &conn, Some(16)).await {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "could not subscribe to MonitorsChanged");
            return;
        }
    };

    while stream.next().await.is_some() {
        let Ok(state) = fetch_state(&conn).await else {
            continue;
        };
        let Some(vc) =
            find_our_virtual_connector(&state, &pre_existing_serials, virt_connector.as_deref())
        else {
            continue;
        };
        if let Some(placement) = extract_placement(&state, &vc) {
            if last_known.as_ref() != Some(&placement) {
                debug!(
                    anchor = %placement.anchor,
                    side = ?placement.side,
                    offset = placement.offset,
                    transform = placement.transform,
                    "virtual monitor placement updated"
                );
                last_known = Some(placement.clone());
                if on_change.send(placement).is_err() {
                    break;
                }
            }
        }
    }
}

pub(crate) async fn fetch_state(conn: &Connection) -> Result<DisplayState> {
    let reply = conn
        .call_method(
            Some(DISPLAY_CONFIG_DEST),
            DISPLAY_CONFIG_PATH,
            Some(DISPLAY_CONFIG_IFACE),
            "GetCurrentState",
            &(),
        )
        .await?;

    type MonitorSpec = (String, String, String, String);
    type Mode = (
        String,
        i32,
        i32,
        f64,
        f64,
        Vec<f64>,
        HashMap<String, OwnedValue>,
    );
    type Monitor = (MonitorSpec, Vec<Mode>, HashMap<String, OwnedValue>);
    type LogicalMonitor = (
        i32,
        i32,
        f64,
        u32,
        bool,
        Vec<MonitorSpec>,
        HashMap<String, OwnedValue>,
    );

    let (serial, raw_monitors, raw_logical, props): (
        u32,
        Vec<Monitor>,
        Vec<LogicalMonitor>,
        HashMap<String, OwnedValue>,
    ) = reply.body().deserialize()?;

    let layout_mode = props
        .get("layout-mode")
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(LAYOUT_MODE_PHYSICAL);

    let mut monitors = HashMap::with_capacity(raw_monitors.len());
    for ((connector, vendor, product, mon_serial), modes, mon_props) in raw_monitors {
        let underscanning = mon_props
            .get("is-underscanning")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);

        let current_mode = modes.into_iter().find_map(
            |(id, width, height, _rr, _pref_scale, supported_scales, mprops)| {
                let is_current = mprops
                    .get("is-current")
                    .and_then(|v| bool::try_from(v).ok())
                    .unwrap_or(false);
                is_current.then_some(MonitorModeInfo {
                    id,
                    width,
                    height,
                    supported_scales,
                })
            },
        );

        monitors.insert(
            connector.clone(),
            PhysicalMonitorInfo {
                connector,
                vendor,
                product,
                serial: mon_serial,
                current_mode,
                underscanning,
            },
        );
    }

    let logical_monitors = raw_logical
        .into_iter()
        .map(
            |(x, y, scale, transform, primary, specs, _)| LogicalMonitorInfo {
                x,
                y,
                scale,
                transform,
                primary,
                connectors: specs.into_iter().map(|(c, ..)| c).collect(),
            },
        )
        .collect();

    Ok(DisplayState {
        serial,
        layout_mode,
        monitors,
        logical_monitors,
    })
}

async fn apply_layout(conn: &Connection, serial: u32, plan: &[ApplyLogicalMonitor]) -> Result<()> {
    type Member<'a> = (&'a str, &'a str, HashMap<&'a str, Value<'a>>);
    type LogicalArg<'a> = (i32, i32, f64, u32, bool, Vec<Member<'a>>);

    let build_args = || -> Vec<LogicalArg<'_>> {
        plan.iter()
            .map(|lm| {
                let members: Vec<Member<'_>> = lm
                    .members
                    .iter()
                    .map(|(c, mode_id, underscan)| {
                        let mut mprops = HashMap::new();
                        if *underscan {
                            mprops.insert("underscanning", Value::from(true));
                        }
                        (c.as_str(), mode_id.as_str(), mprops)
                    })
                    .collect();
                (lm.x, lm.y, lm.scale, lm.transform, lm.primary, members)
            })
            .collect()
    };

    let empty_props: HashMap<&str, Value<'_>> = HashMap::new();

    // Dry-run validate with Mutter first (`METHOD_VERIFY = 0`) so an impossible
    // geometry fails cleanly without touching any physical CRTC.
    conn.call_method(
        Some(DISPLAY_CONFIG_DEST),
        DISPLAY_CONFIG_PATH,
        Some(DISPLAY_CONFIG_IFACE),
        "ApplyMonitorsConfig",
        &(serial, METHOD_VERIFY, build_args(), &empty_props),
    )
    .await?;

    conn.call_method(
        Some(DISPLAY_CONFIG_DEST),
        DISPLAY_CONFIG_PATH,
        Some(DISPLAY_CONFIG_IFACE),
        "ApplyMonitorsConfig",
        &(serial, METHOD_TEMPORARY, build_args(), &empty_props),
    )
    .await?;

    Ok(())
}

fn find_our_virtual_connector(
    state: &DisplayState,
    pre_existing_serials: &HashSet<String>,
    preferred: Option<&str>,
) -> Option<String> {
    if let Some(pref) = preferred {
        if state.monitors.contains_key(pref) {
            return Some(pref.to_string());
        }
    }
    state
        .monitors
        .values()
        .find(|m| m.is_virtual() && !pre_existing_serials.contains(&m.serial))
        .or_else(|| state.monitors.values().find(|m| m.is_virtual()))
        .map(|m| m.connector.clone())
}

fn logical_dimensions(
    mode_w: i32,
    mode_h: i32,
    transform: u32,
    scale: f64,
    layout_mode: u32,
) -> (i32, i32) {
    // Odd Mutter transforms (90°, 270°, flipped-90°, flipped-270°) swap axes.
    let (rw, rh) = if transform % 2 == 1 {
        (mode_h, mode_w)
    } else {
        (mode_w, mode_h)
    };
    if layout_mode == LAYOUT_MODE_LOGICAL && scale > 0.0 {
        (
            (rw as f64 / scale).round().max(1.0) as i32,
            (rh as f64 / scale).round().max(1.0) as i32,
        )
    } else {
        (rw.max(1), rh.max(1))
    }
}

fn logical_rect(state: &DisplayState, lm: &LogicalMonitorInfo) -> Option<(i32, i32, i32, i32)> {
    let first_conn = lm.connectors.first()?;
    let mode = state.monitors.get(first_conn)?.current_mode.as_ref()?;
    let (w, h) = logical_dimensions(
        mode.width,
        mode.height,
        lm.transform,
        lm.scale,
        state.layout_mode,
    );
    Some((lm.x, lm.y, w, h))
}

/// Extracts the virtual monitor's placement relative to its touching physical
/// monitor in `state`.
pub(crate) fn extract_placement(state: &DisplayState, virt_conn: &str) -> Option<MonitorPlacement> {
    let virt_lm = state
        .logical_monitors
        .iter()
        .find(|lm| lm.connectors.iter().any(|c| c == virt_conn))?;
    let (vx, vy, vw, vh) = logical_rect(state, virt_lm)?;

    // Candidate physical monitors (everything except the virtual monitor itself).
    let mut best: Option<(i32, bool, String, AttachSide, i32)> = None;

    for lm in &state.logical_monitors {
        if lm.connectors.iter().any(|c| c == virt_conn) {
            continue;
        }
        let Some(anchor_conn) = lm.connectors.first() else {
            continue;
        };
        let Some((ax, ay, aw, ah)) = logical_rect(state, lm) else {
            continue;
        };

        let y_overlap = (vy < ay + ah) && (vy + vh > ay);
        let x_overlap = (vx < ax + aw) && (vx + vw > ax);

        let candidates = [
            (AttachSide::Left, (vx + vw - ax).abs(), y_overlap, vy - ay),
            (
                AttachSide::Right,
                (vx - (ax + aw)).abs(),
                y_overlap,
                vy - ay,
            ),
            (AttachSide::Above, (vy + vh - ay).abs(), x_overlap, vx - ax),
            (
                AttachSide::Below,
                (vy - (ay + ah)).abs(),
                x_overlap,
                vx - ax,
            ),
        ];

        for (side, dist, overlaps_orth, offset) in candidates {
            // Prefer edges with orthogonal overlap and minimal edge distance; break
            // ties in favour of the primary monitor.
            let penalty = if overlaps_orth { dist } else { dist + 100_000 };
            let replace = match &best {
                None => true,
                Some((best_pen, best_pri, ..)) => {
                    penalty < *best_pen || (penalty == *best_pen && lm.primary && !*best_pri)
                }
            };
            if replace {
                best = Some((penalty, lm.primary, anchor_conn.clone(), side, offset));
            }
        }
    }

    let (_, _, anchor, side, offset) = best?;
    Some(MonitorPlacement {
        anchor,
        side,
        offset,
        transform: virt_lm.transform,
        mutter_scale: Some(virt_lm.scale),
    })
}

/// Computes the normalized `ApplyMonitorsConfig` plan to move `virt_conn` to
/// `target`, returning `None` if `virt_conn` is already in that exact layout or
/// if the layout cannot be satisfied without overlapping another monitor.
pub(crate) fn compute_target_layout(
    state: &DisplayState,
    virt_conn: &str,
    target: &MonitorPlacement,
) -> Option<Vec<ApplyLogicalMonitor>> {
    let virt_idx = state
        .logical_monitors
        .iter()
        .position(|lm| lm.connectors.iter().any(|c| c == virt_conn))?;

    // Locate the anchor logical monitor by connector name, falling back to the
    // primary physical monitor or the first non-virtual monitor.
    let anchor_idx = state
        .logical_monitors
        .iter()
        .position(|lm| lm.connectors.iter().any(|c| c == &target.anchor))
        .or_else(|| {
            state
                .logical_monitors
                .iter()
                .position(|lm| lm.primary && !lm.connectors.iter().any(|c| c == virt_conn))
        })
        .or_else(|| {
            state
                .logical_monitors
                .iter()
                .position(|lm| !lm.connectors.iter().any(|c| c == virt_conn))
        })?;

    if anchor_idx == virt_idx {
        return None;
    }

    let virt_phys = state.monitors.get(virt_conn)?;
    let virt_mode = virt_phys.current_mode.as_ref()?;
    let cur_virt_lm = &state.logical_monitors[virt_idx];

    let target_transform = target.transform % 8;
    let target_scale = target
        .mutter_scale
        .filter(|want| {
            virt_mode
                .supported_scales
                .iter()
                .any(|s| (*s - *want).abs() < 0.01)
        })
        .unwrap_or(cur_virt_lm.scale);

    let (vw, vh) = logical_dimensions(
        virt_mode.width,
        virt_mode.height,
        target_transform,
        target_scale,
        state.layout_mode,
    );

    let (ax, ay, aw, ah) = logical_rect(state, &state.logical_monitors[anchor_idx])?;

    // Clamp offset so the two monitors always share at least 1 pixel of edge
    // contact (Mutter rejects disconnected islands).
    let (new_vx, new_vy) = match target.side {
        AttachSide::Left => {
            let off = target.offset.clamp(1 - vh, ah - 1);
            (ax - vw, ay + off)
        }
        AttachSide::Right => {
            let off = target.offset.clamp(1 - vh, ah - 1);
            (ax + aw, ay + off)
        }
        AttachSide::Above => {
            let off = target.offset.clamp(1 - vw, aw - 1);
            (ax + off, ay - vh)
        }
        AttachSide::Below => {
            let off = target.offset.clamp(1 - vw, aw - 1);
            (ax + off, ay + ah)
        }
    };

    let mut rects: Vec<(i32, i32, i32, i32)> = Vec::with_capacity(state.logical_monitors.len());
    let mut plan: Vec<ApplyLogicalMonitor> = Vec::with_capacity(state.logical_monitors.len());

    for (idx, lm) in state.logical_monitors.iter().enumerate() {
        let mut members = Vec::with_capacity(lm.connectors.len());
        for c in &lm.connectors {
            let phys = state.monitors.get(c)?;
            let mode = phys.current_mode.as_ref()?;
            members.push((c.clone(), mode.id.clone(), phys.underscanning));
        }

        if idx == virt_idx {
            rects.push((new_vx, new_vy, vw, vh));
            plan.push(ApplyLogicalMonitor {
                x: new_vx,
                y: new_vy,
                scale: target_scale,
                transform: target_transform,
                primary: lm.primary,
                members,
            });
        } else {
            let (lx, ly, lw, lh) = logical_rect(state, lm)?;
            rects.push((lx, ly, lw, lh));
            plan.push(ApplyLogicalMonitor {
                x: lx,
                y: ly,
                scale: lm.scale,
                transform: lm.transform,
                primary: lm.primary,
                members,
            });
        }
    }

    // Normalize global bounding box so `min_x == 0 && min_y == 0`.
    let min_x = rects.iter().map(|r| r.0).min()?;
    let min_y = rects.iter().map(|r| r.1).min()?;
    for r in &mut rects {
        r.0 -= min_x;
        r.1 -= min_y;
    }
    for lm in &mut plan {
        lm.x -= min_x;
        lm.y -= min_y;
    }

    // Reject if any two logical monitors overlap.
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            if rects_overlap(rects[i], rects[j]) {
                return None;
            }
        }
    }

    // Skip D-Bus call if every logical monitor already matches the current state.
    let unchanged = plan
        .iter()
        .zip(state.logical_monitors.iter())
        .all(|(next, cur)| {
            next.x == cur.x
                && next.y == cur.y
                && (next.scale - cur.scale).abs() < 0.001
                && next.transform == cur.transform
        });
    if unchanged {
        return None;
    }

    Some(plan)
}

fn rects_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    a.0 < b.0 + b.2 && a.0 + a.2 > b.0 && a.1 < b.1 + b.3 && a.1 + a.3 > b.1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state(
        dp_pos: (i32, i32),
        meta_pos: (i32, i32),
        meta_size: (i32, i32),
    ) -> DisplayState {
        let mut monitors = HashMap::new();
        monitors.insert(
            "DP-1".into(),
            PhysicalMonitorInfo {
                connector: "DP-1".into(),
                vendor: "HWV".into(),
                product: "Display".into(),
                serial: "0x01".into(),
                current_mode: Some(MonitorModeInfo {
                    id: "2560x1440@165".into(),
                    width: 2560,
                    height: 1440,
                    supported_scales: vec![1.0, 2.0],
                }),
                underscanning: false,
            },
        );
        monitors.insert(
            "Meta-0".into(),
            PhysicalMonitorInfo {
                connector: "Meta-0".into(),
                vendor: "MetaVendor".into(),
                product: "Virtual remote monitor".into(),
                serial: "0x000032".into(),
                current_mode: Some(MonitorModeInfo {
                    id: format!("{}x{}@60.000", meta_size.0, meta_size.1),
                    width: meta_size.0,
                    height: meta_size.1,
                    supported_scales: vec![1.0, 2.0],
                }),
                underscanning: false,
            },
        );

        DisplayState {
            serial: 7,
            layout_mode: LAYOUT_MODE_PHYSICAL,
            monitors,
            logical_monitors: vec![
                LogicalMonitorInfo {
                    x: dp_pos.0,
                    y: dp_pos.1,
                    scale: 1.0,
                    transform: 0,
                    primary: true,
                    connectors: vec!["DP-1".into()],
                },
                LogicalMonitorInfo {
                    x: meta_pos.0,
                    y: meta_pos.1,
                    scale: 1.0,
                    transform: 0,
                    primary: false,
                    connectors: vec!["Meta-0".into()],
                },
            ],
        }
    }

    #[test]
    fn extracts_and_restores_left_side_placement_with_origin_shift() {
        // User placed Meta-0 (2176x1600) to the LEFT of DP-1 (2560x1440), shifted
        // down by 120px: Meta-0 is at (0, 120), DP-1 is at (2176, 0).
        let arranged = sample_state((2176, 0), (0, 120), (2176, 1600));
        let placement = extract_placement(&arranged, "Meta-0").unwrap();
        assert_eq!(placement.anchor, "DP-1");
        assert_eq!(placement.side, AttachSide::Left);
        assert_eq!(placement.offset, 120);

        // Next session: Mutter spawns Meta-0 on the right at (2560, 0) while DP-1 is at (0, 0).
        let fresh_spawn = sample_state((0, 0), (2560, 0), (2176, 1600));
        let plan = compute_target_layout(&fresh_spawn, "Meta-0", &placement).unwrap();

        // DP-1 must shift right to x=2176, y=0 and Meta-0 must sit at x=0, y=120!
        assert_eq!((plan[0].x, plan[0].y), (2176, 0));
        assert_eq!((plan[1].x, plan[1].y), (0, 120));
    }

    #[test]
    fn left_side_placement_adapts_cleanly_when_virtual_monitor_scale_changes() {
        // Saved while Meta-0 was 2176x1600 on the left, aligned at top (offset = 0).
        let placement = MonitorPlacement {
            anchor: "DP-1".into(),
            side: AttachSide::Left,
            offset: 0,
            transform: 0,
            mutter_scale: Some(1.0),
        };

        // User changes Scale to 1.5x -> Meta-0 is now 1450x1066, spawned on right.
        let resized_spawn = sample_state((0, 0), (2560, 0), (1450, 1066));
        let plan = compute_target_layout(&resized_spawn, "Meta-0", &placement).unwrap();

        // DP-1 shifts by the NEW width (1450), leaving zero gap and zero overlap.
        assert_eq!((plan[0].x, plan[0].y), (1450, 0));
        assert_eq!((plan[1].x, plan[1].y), (0, 0));
    }

    #[test]
    fn extracts_and_restores_below_placement() {
        let arranged = sample_state((0, 0), (300, 1440), (2176, 1600));
        let placement = extract_placement(&arranged, "Meta-0").unwrap();
        assert_eq!(placement.side, AttachSide::Below);
        assert_eq!(placement.offset, 300);

        let fresh_spawn = sample_state((0, 0), (2560, 0), (2176, 1600));
        let plan = compute_target_layout(&fresh_spawn, "Meta-0", &placement).unwrap();
        assert_eq!((plan[0].x, plan[0].y), (0, 0));
        assert_eq!((plan[1].x, plan[1].y), (300, 1440));
    }

    #[test]
    fn returns_none_when_already_at_target_placement() {
        let state = sample_state((0, 0), (2560, 0), (2176, 1600));
        let placement = extract_placement(&state, "Meta-0").unwrap();
        assert_eq!(placement.side, AttachSide::Right);
        assert_eq!(placement.offset, 0);
        assert!(compute_target_layout(&state, "Meta-0", &placement).is_none());
    }

    #[test]
    fn falls_back_to_primary_when_saved_anchor_connector_changed() {
        let placement = MonitorPlacement {
            anchor: "HDMI-9".into(),
            side: AttachSide::Above,
            offset: 200,
            transform: 0,
            mutter_scale: None,
        };
        let fresh_spawn = sample_state((0, 0), (2560, 0), (2176, 1600));
        let plan = compute_target_layout(&fresh_spawn, "Meta-0", &placement).unwrap();
        // Meta-0 (height 1600) placed above DP-1 -> DP-1 shifts down to y=1600, Meta-0 at (200, 0).
        assert_eq!((plan[0].x, plan[0].y), (0, 1600));
        assert_eq!((plan[1].x, plan[1].y), (200, 0));
    }
}
