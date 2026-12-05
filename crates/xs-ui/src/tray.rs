//! System tray integration via `org.kde.StatusNotifierItem` and
//! `com.canonical.dbusmenu` over `zbus`.
//!
//! Implemented directly in Rust rather than linking `libappindicator3` /
//! `libayatana-appindicator3`: those C libraries link against GTK 3, and loading
//! GTK 3 symbols into a GTK 4 process aborts immediately at startup. Speaking
//! the D-Bus protocol directly keeps the binary pure GTK 4 with zero extra
//! runtime packages.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use zbus::object_server::SignalEmitter;
use zbus::{interface, Connection, MatchRule, MessageStream};
use zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::i18n::Locale;

const SNI_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/StatusNotifierItem/Menu";
const WATCHER_DEST: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const WATCHER_IFACE: &str = "org.kde.StatusNotifierWatcher";

const MENU_ID_STATUS: i32 = 1;
const MENU_ID_SEP_TOP: i32 = 2;
const MENU_ID_TOGGLE_WINDOW: i32 = 3;
const MENU_ID_TOGGLE_CONNECT: i32 = 4;
const MENU_ID_SEP_BOTTOM: i32 = 5;
const MENU_ID_QUIT: i32 = 6;

/// Actions triggered by the user from the system tray icon or its menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ToggleWindow,
    ToggleConnect,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TraySnapshot {
    status_label: String,
    window_visible: bool,
    streaming: bool,
    icon_name: String,
    locale: Locale,
}

impl Default for TraySnapshot {
    fn default() -> Self {
        Self {
            status_label: Locale::En.tray_status_idle(),
            window_visible: true,
            streaming: false,
            icon_name: "video-display-symbolic".into(),
            locale: Locale::En,
        }
    }
}

/// Handle held by the GTK UI to update tray state and check whether a tray host
/// is present on the desktop.
#[derive(Clone)]
pub struct TrayHandle {
    state: Arc<Mutex<TraySnapshot>>,
    revision: Arc<AtomicU32>,
    host_available: Arc<AtomicBool>,
    notify_tx: mpsc::UnboundedSender<()>,
}

impl TrayHandle {
    /// Whether a `StatusNotifierWatcher` with an active host is present on the
    /// session bus. If `false`, closing the window should quit rather than hide
    /// into an invisible background process.
    pub fn is_host_available(&self) -> bool {
        self.host_available.load(Ordering::Relaxed)
    }

    pub fn set_window_visible(&self, visible: bool) {
        let mut guard = self.state.lock().unwrap();
        if guard.window_visible != visible {
            guard.window_visible = visible;
            drop(guard);
            self.bump_layout();
        }
    }

    pub fn set_engine_status(&self, streaming: bool, status_label: String) {
        let mut guard = self.state.lock().unwrap();
        if guard.streaming != streaming || guard.status_label != status_label {
            guard.streaming = streaming;
            guard.status_label = status_label;
            drop(guard);
            self.bump_layout();
        }
    }

    pub fn set_locale(&self, locale: Locale, status_label: String) {
        let mut guard = self.state.lock().unwrap();
        if guard.locale != locale || guard.status_label != status_label {
            guard.locale = locale;
            guard.status_label = status_label;
            drop(guard);
            self.bump_layout();
        }
    }

    fn bump_layout(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
        let _ = self.notify_tx.send(());
    }
}

/// Spawns the tray D-Bus service on a background runtime thread and returns a
/// [`TrayHandle`] plus a receiver of [`TrayAction`]s for the GTK main loop.
pub fn spawn(
    icon_name: String,
    locale: Locale,
) -> (TrayHandle, mpsc::UnboundedReceiver<TrayAction>) {
    let state = Arc::new(Mutex::new(TraySnapshot {
        status_label: locale.tray_status_idle(),
        icon_name,
        locale,
        ..TraySnapshot::default()
    }));
    let revision = Arc::new(AtomicU32::new(1));
    let host_available = Arc::new(AtomicBool::new(false));
    let (notify_tx, notify_rx) = mpsc::unbounded_channel();
    let (action_tx, action_rx) = mpsc::unbounded_channel();

    let handle = TrayHandle {
        state: Arc::clone(&state),
        revision: Arc::clone(&revision),
        host_available: Arc::clone(&host_available),
        notify_tx,
    };

    std::thread::Builder::new()
        .name("xs-tray".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                warn!("could not start tray runtime");
                return;
            };
            rt.block_on(run_tray(
                state,
                revision,
                host_available,
                notify_rx,
                action_tx,
            ));
        })
        .expect("spawning tray thread should not fail");

    (handle, action_rx)
}

async fn run_tray(
    state: Arc<Mutex<TraySnapshot>>,
    revision: Arc<AtomicU32>,
    host_available: Arc<AtomicBool>,
    mut notify_rx: mpsc::UnboundedReceiver<()>,
    action_tx: mpsc::UnboundedSender<TrayAction>,
) {
    let conn = match Connection::session().await {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, "could not connect to session bus for tray icon");
            return;
        }
    };

    let item = SniItem {
        state: Arc::clone(&state),
        action_tx: action_tx.clone(),
    };
    let menu = DbusMenu {
        state: Arc::clone(&state),
        revision: Arc::clone(&revision),
        action_tx,
    };

    if let Err(e) = conn.object_server().at(SNI_PATH, item).await {
        warn!(error = %e, "could not export StatusNotifierItem");
        return;
    }
    if let Err(e) = conn.object_server().at(MENU_PATH, menu).await {
        warn!(error = %e, "could not export dbusmenu");
        return;
    }

    register_with_watcher(&conn, &host_available).await;

    // Re-register automatically if the tray extension or StatusNotifierWatcher restarts.
    let watcher_conn = conn.clone();
    let watcher_flag = Arc::clone(&host_available);
    tokio::spawn(async move {
        let Ok(builder) = MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.DBus")
            .and_then(|b| b.member("NameOwnerChanged"))
        else {
            return;
        };
        let Ok(mut stream) =
            MessageStream::for_match_rule(builder.build(), &watcher_conn, Some(16)).await
        else {
            return;
        };
        while let Some(Ok(msg)) = stream.next().await {
            if let Ok((name, _old, new_owner)) =
                msg.body().deserialize::<(String, String, String)>()
            {
                if name == WATCHER_DEST {
                    if new_owner.is_empty() {
                        watcher_flag.store(false, Ordering::Relaxed);
                    } else {
                        register_with_watcher(&watcher_conn, &watcher_flag).await;
                    }
                }
            }
        }
    });

    while notify_rx.recv().await.is_some() {
        // Coalesce rapid state bursts.
        while notify_rx.try_recv().is_ok() {}
        let rev = revision.load(Ordering::SeqCst);
        if let Ok(iface_ref) = conn
            .object_server()
            .interface::<_, DbusMenu>(MENU_PATH)
            .await
        {
            let _ = DbusMenu::layout_updated(iface_ref.signal_emitter(), rev, 0).await;
        }
        if let Ok(iface_ref) = conn.object_server().interface::<_, SniItem>(SNI_PATH).await {
            let _ = SniItem::new_tool_tip(iface_ref.signal_emitter()).await;
            let _ = SniItem::new_title(iface_ref.signal_emitter()).await;
        }
    }
}

async fn register_with_watcher(conn: &Connection, host_available: &Arc<AtomicBool>) {
    let host_registered = conn
        .call_method(
            Some(WATCHER_DEST),
            WATCHER_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(WATCHER_IFACE, "IsStatusNotifierHostRegistered"),
        )
        .await
        .ok()
        .and_then(|reply| reply.body().deserialize::<OwnedValue>().ok())
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false);

    match conn
        .call_method(
            Some(WATCHER_DEST),
            WATCHER_PATH,
            Some(WATCHER_IFACE),
            "RegisterStatusNotifierItem",
            &(SNI_PATH,),
        )
        .await
    {
        Ok(_) => {
            host_available.store(host_registered, Ordering::Relaxed);
            info!(host_registered, "system tray icon registered");
        }
        Err(e) => {
            host_available.store(false, Ordering::Relaxed);
            debug!(error = %e, "StatusNotifierWatcher unavailable; tray icon inactive");
        }
    }
}

struct SniItem {
    state: Arc<Mutex<TraySnapshot>>,
    action_tx: mpsc::UnboundedSender<TrayAction>,
}

type ToolTipImage = (i32, i32, Vec<u8>);
type ToolTip = (String, Vec<ToolTipImage>, String, String);

#[interface(name = "org.kde.StatusNotifierItem")]
impl SniItem {
    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &str {
        "extraspace"
    }

    #[zbus(property)]
    fn title(&self) -> String {
        "Extraspace".into()
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }

    #[zbus(property)]
    fn icon_name(&self) -> String {
        self.state.lock().unwrap().icon_name.clone()
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn icon_accessible_desc(&self) -> String {
        self.state.lock().unwrap().status_label.clone()
    }

    #[zbus(property)]
    fn attention_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn attention_accessible_desc(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn menu(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(MENU_PATH).unwrap()
    }

    #[zbus(property)]
    fn tool_tip(&self) -> ToolTip {
        let snap = self.state.lock().unwrap();
        (
            snap.icon_name.clone(),
            Vec::new(),
            "Extraspace".into(),
            snap.status_label.clone(),
        )
    }

    fn activate(&self, _x: i32, _y: i32) {
        let _ = self.action_tx.send(TrayAction::ToggleWindow);
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {
        let _ = self.action_tx.send(TrayAction::ToggleConnect);
    }

    fn context_menu(&self, _x: i32, _y: i32) {}

    fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

struct DbusMenu {
    state: Arc<Mutex<TraySnapshot>>,
    revision: Arc<AtomicU32>,
    action_tx: mpsc::UnboundedSender<TrayAction>,
}

type MenuProps = HashMap<String, OwnedValue>;
type MenuNode = (i32, MenuProps, Vec<OwnedValue>);

impl DbusMenu {
    fn item_props(snap: &TraySnapshot, id: i32) -> MenuProps {
        let mut p = MenuProps::new();
        let t = snap.locale.strings();
        let str_val = |s: &str| OwnedValue::from(zvariant::Str::from(s));
        match id {
            0 => {
                p.insert("children-display".into(), str_val("submenu"));
            }
            MENU_ID_STATUS => {
                p.insert("label".into(), str_val(&snap.status_label));
                p.insert("enabled".into(), OwnedValue::from(false));
                p.insert("visible".into(), OwnedValue::from(true));
            }
            MENU_ID_SEP_TOP | MENU_ID_SEP_BOTTOM => {
                p.insert("type".into(), str_val("separator"));
                p.insert("visible".into(), OwnedValue::from(true));
            }
            MENU_ID_TOGGLE_WINDOW => {
                let label = if snap.window_visible {
                    t.tray_hide_window
                } else {
                    t.tray_show_window
                };
                p.insert("label".into(), str_val(label));
                p.insert("enabled".into(), OwnedValue::from(true));
                p.insert("visible".into(), OwnedValue::from(true));
            }
            MENU_ID_TOGGLE_CONNECT => {
                let label = if snap.streaming {
                    t.tray_disconnect
                } else {
                    t.tray_connect
                };
                p.insert("label".into(), str_val(label));
                p.insert("enabled".into(), OwnedValue::from(true));
                p.insert("visible".into(), OwnedValue::from(true));
            }
            MENU_ID_QUIT => {
                p.insert("label".into(), str_val(t.tray_quit));
                p.insert("enabled".into(), OwnedValue::from(true));
                p.insert("visible".into(), OwnedValue::from(true));
            }
            _ => {}
        }
        p
    }

    fn dispatch_click(&self, id: i32) {
        let action = match id {
            MENU_ID_TOGGLE_WINDOW => Some(TrayAction::ToggleWindow),
            MENU_ID_TOGGLE_CONNECT => Some(TrayAction::ToggleConnect),
            MENU_ID_QUIT => Some(TrayAction::Quit),
            _ => None,
        };
        if let Some(a) = action {
            let _ = self.action_tx.send(a);
        }
    }
}

const CHILD_IDS: [i32; 6] = [
    MENU_ID_STATUS,
    MENU_ID_SEP_TOP,
    MENU_ID_TOGGLE_WINDOW,
    MENU_ID_TOGGLE_CONNECT,
    MENU_ID_SEP_BOTTOM,
    MENU_ID_QUIT,
];

#[interface(name = "com.canonical.dbusmenu")]
impl DbusMenu {
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        _property_names: Vec<String>,
    ) -> (u32, MenuNode) {
        let rev = self.revision.load(Ordering::SeqCst);
        let snap = self.state.lock().unwrap().clone();

        if parent_id == 0 {
            let children = if recursion_depth == 0 {
                Vec::new()
            } else {
                CHILD_IDS
                    .iter()
                    .filter_map(|&cid| {
                        let node: MenuNode = (cid, Self::item_props(&snap, cid), Vec::new());
                        OwnedValue::try_from(Value::from(node)).ok()
                    })
                    .collect()
            };
            (rev, (0, Self::item_props(&snap, 0), children))
        } else {
            (
                rev,
                (parent_id, Self::item_props(&snap, parent_id), Vec::new()),
            )
        }
    }

    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        _property_names: Vec<String>,
    ) -> Vec<(i32, MenuProps)> {
        let snap = self.state.lock().unwrap().clone();
        ids.into_iter()
            .map(|id| (id, Self::item_props(&snap, id)))
            .collect()
    }

    fn get_property(&self, id: i32, name: String) -> OwnedValue {
        let snap = self.state.lock().unwrap().clone();
        Self::item_props(&snap, id)
            .remove(&name)
            .unwrap_or_else(|| OwnedValue::from(zvariant::Str::from("")))
    }

    fn event(&self, id: i32, event_id: String, _data: Value<'_>, _timestamp: u32) {
        if event_id == "clicked" {
            self.dispatch_click(id);
        }
    }

    fn event_group(&self, events: Vec<(i32, String, Value<'_>, u32)>) -> Vec<i32> {
        for (id, event_id, _, _) in events {
            if event_id == "clicked" {
                self.dispatch_click(id);
            }
        }
        Vec::new()
    }

    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), Vec::new())
    }

    #[zbus(signal)]
    async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn items_properties_updated(
        emitter: &SignalEmitter<'_>,
        updated_props: Vec<(i32, MenuProps)>,
        removed_props: Vec<(i32, Vec<String>)>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn item_activation_requested(
        emitter: &SignalEmitter<'_>,
        id: i32,
        timestamp: u32,
    ) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_labels_reflect_window_and_streaming_state() {
        let mut snap = TraySnapshot::default();
        let show_props = DbusMenu::item_props(&snap, MENU_ID_TOGGLE_WINDOW);
        assert_eq!(
            <&str>::try_from(show_props.get("label").unwrap()).unwrap(),
            "Hide Window"
        );
        let conn_props = DbusMenu::item_props(&snap, MENU_ID_TOGGLE_CONNECT);
        assert_eq!(
            <&str>::try_from(conn_props.get("label").unwrap()).unwrap(),
            "Connect Tablet"
        );

        snap.window_visible = false;
        snap.streaming = true;
        snap.locale = Locale::ZhCn;
        let show_props = DbusMenu::item_props(&snap, MENU_ID_TOGGLE_WINDOW);
        assert_eq!(
            <&str>::try_from(show_props.get("label").unwrap()).unwrap(),
            "显示主窗口"
        );
        let conn_props = DbusMenu::item_props(&snap, MENU_ID_TOGGLE_CONNECT);
        assert_eq!(
            <&str>::try_from(conn_props.get("label").unwrap()).unwrap(),
            "断开平板连接"
        );
    }

    #[test]
    fn get_layout_populates_all_child_items() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let menu = DbusMenu {
            state: Arc::new(Mutex::new(TraySnapshot::default())),
            revision: Arc::new(AtomicU32::new(7)),
            action_tx: tx,
        };
        let (rev, (root_id, root_props, children)) = menu.get_layout(0, -1, Vec::new());
        assert_eq!(rev, 7);
        assert_eq!(root_id, 0);
        assert_eq!(
            <&str>::try_from(root_props.get("children-display").unwrap()).unwrap(),
            "submenu"
        );
        assert_eq!(children.len(), CHILD_IDS.len());
    }

    #[tokio::test]
    async fn dbus_session_roundtrip_serves_sni_and_menu_when_available() {
        let Ok(client) = Connection::session().await else {
            return;
        };

        let (handle, mut action_rx) = spawn("video-display-symbolic".into(), Locale::ZhCn);
        handle.set_window_visible(false);
        handle.set_engine_status(true, "Extraspace — Streaming".into());

        // Give the background tray thread a moment to export objects & register.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;

        let Ok(reply) = client
            .call_method(
                Some(WATCHER_DEST),
                WATCHER_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(WATCHER_IFACE, "RegisteredStatusNotifierItems"),
            )
            .await
        else {
            return;
        };
        let raw: OwnedValue = reply.body().deserialize().unwrap();
        let items: Vec<String> = raw.try_into().unwrap();
        let Some(entry) = items.iter().rfind(|s| s.ends_with(SNI_PATH)) else {
            panic!("StatusNotifierItem was not registered in watcher: {items:?}");
        };
        let bus_name = entry.split('@').next().unwrap();

        let id_reply = client
            .call_method(
                Some(bus_name),
                SNI_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.kde.StatusNotifierItem", "Id"),
            )
            .await
            .unwrap();
        let id_val: OwnedValue = id_reply.body().deserialize().unwrap();
        assert_eq!(<&str>::try_from(&id_val).unwrap(), "extraspace");

        let layout_reply = client
            .call_method(
                Some(bus_name),
                MENU_PATH,
                Some("com.canonical.dbusmenu"),
                "GetLayout",
                &(0i32, -1i32, Vec::<String>::new()),
            )
            .await
            .unwrap();
        let (_rev, (root_id, _props, children)): (u32, MenuNode) =
            layout_reply.body().deserialize().unwrap();
        assert_eq!(root_id, 0);
        assert_eq!(children.len(), CHILD_IDS.len());

        client
            .call_method(
                Some(bus_name),
                MENU_PATH,
                Some("com.canonical.dbusmenu"),
                "Event",
                &(MENU_ID_QUIT, "clicked", Value::from(0i32), 0u32),
            )
            .await
            .unwrap();

        let action = tokio::time::timeout(std::time::Duration::from_secs(1), action_rx.recv())
            .await
            .expect("timed out waiting for TrayAction")
            .expect("action channel closed");
        assert_eq!(action, TrayAction::Quit);
    }
}
