//! The main window, always-accessible Settings tab, live language switching,
//! and system tray lifecycle.
//!
//! Top-level navigation uses an [`adw::ViewStack`] + [`adw::ViewSwitcher`]:
//!
//! * **Display** (`"display"`): shows an [`adw::StatusPage`] while disconnected
//!   and the live display / camera / statistics page once streaming;
//! * **Settings** (`"settings"`): always accessible (even when no USB tablet is
//!   attached) so users can enable Experimental TCP fallback, toggle virtual
//!   monitor placement memory, toggle tablet touch input or auto-sleep, and
//!   switch UI language at any time.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use xs_core::{Command, DisplayMode, EngineHandle, Event, State, Stats};

use crate::config::{scale_index, Config, SCALE_OPTIONS};
use crate::i18n::{LanguagePref, Locale};
use crate::tray::{self, TrayAction, TrayHandle};

pub const APP_ID: &str = "io.github.tymonoman.Extraspace";

struct Widgets {
    window: adw::ApplicationWindow,
    view_stack: adw::ViewStack,
    display_page_meta: adw::ViewStackPage,
    settings_page_meta: adw::ViewStackPage,

    display_stack: gtk::Stack,
    status: adw::StatusPage,
    status_button: gtk::Button,
    spinner: gtk::Spinner,
    menu_button: gtk::MenuButton,
    toasts: adw::ToastOverlay,

    display_group: adw::PreferencesGroup,
    display_switch: adw::SwitchRow,
    mode_row: adw::ComboRow,
    scale_row: adw::ComboRow,

    camera_group: adw::PreferencesGroup,
    camera_switch: adw::SwitchRow,

    stats_group: adw::PreferencesGroup,
    stat_transport: adw::ActionRow,
    stat_resolution: adw::ActionRow,
    stat_bitrate: adw::ActionRow,
    stat_fps: adw::ActionRow,
    stat_latency: adw::ActionRow,
    stat_encoder: adw::ActionRow,

    layout_input_group: adw::PreferencesGroup,
    remember_placement_switch: adw::SwitchRow,
    touch_switch: adw::SwitchRow,

    power_group: adw::PreferencesGroup,
    auto_sleep_switch: adw::SwitchRow,

    tcp_group: adw::PreferencesGroup,
    tcp_switch: adw::SwitchRow,
    tcp_host_row: adw::EntryRow,

    system_group: adw::PreferencesGroup,
    lang_row: adw::ComboRow,
    tray_switch: adw::SwitchRow,

    panel_size: Cell<(u32, u32)>,
    is_streaming: Cell<bool>,
    locale: Cell<Locale>,
    updating_ui: Cell<bool>,
    last_state: RefCell<State>,
    last_latency_ms: Cell<f64>,
}

pub fn build(
    app: &adw::Application,
    engine: EngineHandle,
    config: Rc<RefCell<Config>>,
    start_in_tray: bool,
) {
    let initial_locale = config.borrow().language_pref().resolve();

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Extraspace")
        .default_width(580)
        .default_height(800)
        .width_request(360)
        .height_request(420)
        .build();

    let icon_name = if gtk::IconTheme::for_display(&gtk::prelude::WidgetExt::display(&window))
        .has_icon(APP_ID)
    {
        APP_ID.to_string()
    } else {
        "video-display-symbolic".to_string()
    };
    let (tray, tray_rx) = tray::spawn(icon_name, initial_locale);

    let hold_guard: Rc<RefCell<Option<gtk::gio::ApplicationHoldGuard>>> =
        Rc::new(RefCell::new(Some(app.hold())));
    let quitting = Rc::new(Cell::new(false));

    let t = initial_locale.strings();
    let menu = gio_menu(initial_locale);
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .tooltip_text(t.main_menu_tooltip)
        .build();

    let view_stack = adw::ViewStack::new();
    let view_switcher = adw::ViewSwitcher::builder()
        .stack(&view_stack)
        .policy(adw::ViewSwitcherPolicy::Wide)
        .build();

    let header = adw::HeaderBar::builder()
        .title_widget(&view_switcher)
        .build();
    header.pack_end(&menu_button);

    let widgets = build_content(
        window.clone(),
        &view_stack,
        menu_button,
        initial_locale,
        config.borrow().last_tcp_host.as_deref(),
    );

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&widgets.toasts));
    widgets.toasts.set_child(Some(&view_stack));
    window.set_content(Some(&toolbar));

    let widgets = Rc::new(widgets);
    wire_actions(
        app,
        &window,
        &widgets,
        &config,
        &tray,
        &engine,
        &hold_guard,
        &quitting,
    );
    wire_window_lifecycle(&window, &config, &tray, &engine, &hold_guard, &quitting);
    wire_controls(&widgets, &engine, &config);
    apply_locale(&widgets, &config, &tray);
    listen_to_engine(&widgets, &engine, &config, &tray);
    listen_to_tray(
        app,
        &window,
        &widgets,
        &engine,
        &hold_guard,
        &quitting,
        tray_rx,
    );

    if config.borrow().auto_connect {
        engine.send(Command::Connect);
    }

    if start_in_tray {
        tray.set_window_visible(false);
        window.set_visible(false);
    } else {
        tray.set_window_visible(true);
        window.present();
    }
}

fn build_content(
    window: adw::ApplicationWindow,
    view_stack: &adw::ViewStack,
    menu_button: gtk::MenuButton,
    initial_locale: Locale,
    learned_ip: Option<&str>,
) -> Widgets {
    let t = initial_locale.strings();
    let toasts = adw::ToastOverlay::new();

    // ==================== TAB 1: Display ====================
    let display_stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .transition_duration(200)
        .build();

    let status_button = gtk::Button::builder()
        .label(t.btn_check_again)
        .halign(gtk::Align::Center)
        .build();
    status_button.add_css_class("pill");
    status_button.add_css_class("suggested-action");

    let spinner = gtk::Spinner::builder()
        .width_request(32)
        .height_request(32)
        .halign(gtk::Align::Center)
        .build();

    let status_extra = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .halign(gtk::Align::Center)
        .build();
    status_extra.append(&spinner);
    status_extra.append(&status_button);

    let status = adw::StatusPage::builder()
        .icon_name("computer-symbolic")
        .title(t.ready_title)
        .child(&status_extra)
        .build();
    display_stack.add_named(&status, Some("status"));

    let live_page = adw::PreferencesPage::new();

    let display_group = adw::PreferencesGroup::builder()
        .title(t.display_group_title)
        .description(t.display_group_desc)
        .build();

    let display_switch = adw::SwitchRow::builder()
        .title(t.extra_display_title)
        .subtitle(t.extra_display_subtitle)
        .build();
    display_group.add(&display_switch);

    let mode_model = gtk::StringList::new(&[t.mode_extend, t.mode_mirror]);
    let mode_row = adw::ComboRow::builder()
        .title(t.mode_title)
        .subtitle(t.mode_subtitle)
        .model(&mode_model)
        .build();
    display_group.add(&mode_row);

    let scale_labels: Vec<String> = SCALE_OPTIONS.iter().map(|s| format!("{s}×")).collect();
    let scale_refs: Vec<&str> = scale_labels.iter().map(String::as_str).collect();
    let scale_row = adw::ComboRow::builder()
        .title(t.scale_title)
        .model(&gtk::StringList::new(&scale_refs))
        .build();
    display_group.add(&scale_row);
    live_page.add(&display_group);

    let camera_group = adw::PreferencesGroup::builder()
        .title(t.camera_group_title)
        .description(t.camera_group_desc)
        .build();
    let camera_switch = adw::SwitchRow::builder()
        .title(t.tablet_camera_title)
        .subtitle(t.tablet_camera_subtitle)
        .build();
    camera_group.add(&camera_switch);
    live_page.add(&camera_group);

    let stats_group = adw::PreferencesGroup::builder()
        .title(t.stats_group_title)
        .build();
    let stat_transport = stat_row(t.stat_transport, "network-wired-symbolic");
    let stat_resolution = stat_row(t.stat_resolution, "video-display-symbolic");
    let stat_bitrate = stat_row(t.stat_bitrate, "network-transmit-symbolic");
    let stat_fps = stat_row(t.stat_fps, "preferences-system-time-symbolic");
    let stat_latency = stat_row(t.stat_latency, "network-wireless-symbolic");
    let stat_encoder = stat_row(t.stat_encoder, "applications-multimedia-symbolic");
    for row in [
        &stat_transport,
        &stat_resolution,
        &stat_bitrate,
        &stat_fps,
        &stat_latency,
        &stat_encoder,
    ] {
        stats_group.add(row);
    }
    live_page.add(&stats_group);

    display_stack.add_named(&live_page, Some("running"));
    display_stack.set_visible_child_name("status");

    let display_page_meta = view_stack.add_titled_with_icon(
        &display_stack,
        Some("display"),
        t.tab_display,
        "video-display-symbolic",
    );

    // ==================== TAB 2: Settings ====================
    let settings_page = adw::PreferencesPage::new();

    let layout_input_group = adw::PreferencesGroup::builder()
        .title(t.layout_input_group_title)
        .build();
    let remember_placement_switch = adw::SwitchRow::builder()
        .title(t.remember_placement_title)
        .subtitle(t.remember_placement_subtitle)
        .build();
    let touch_switch = adw::SwitchRow::builder()
        .title(t.touch_title)
        .subtitle(t.touch_subtitle)
        .build();
    layout_input_group.add(&remember_placement_switch);
    layout_input_group.add(&touch_switch);
    settings_page.add(&layout_input_group);

    let power_group = adw::PreferencesGroup::builder()
        .title(t.power_group_title)
        .build();
    let auto_sleep_switch = adw::SwitchRow::builder()
        .title(t.auto_sleep_title)
        .subtitle(t.auto_sleep_subtitle)
        .build();
    power_group.add(&auto_sleep_switch);
    settings_page.add(&power_group);

    let tcp_group = adw::PreferencesGroup::builder()
        .title(t.tcp_group_title)
        .description(initial_locale.tcp_group_description(learned_ip))
        .build();
    let tcp_switch = adw::SwitchRow::builder()
        .title(t.tcp_switch_title)
        .subtitle(t.tcp_switch_subtitle)
        .build();
    let tcp_host_row = adw::EntryRow::builder()
        .title(t.tcp_host_title)
        .show_apply_button(true)
        .build();
    tcp_group.add(&tcp_switch);
    tcp_group.add(&tcp_host_row);
    settings_page.add(&tcp_group);

    let system_group = adw::PreferencesGroup::builder()
        .title(t.background_group_title)
        .build();
    let lang_labels: Vec<&str> = LanguagePref::ALL
        .iter()
        .map(|p| p.label_in(initial_locale))
        .collect();
    let lang_row = adw::ComboRow::builder()
        .title(t.language_row_title)
        .subtitle(t.language_row_subtitle)
        .model(&gtk::StringList::new(&lang_labels))
        .build();
    system_group.add(&lang_row);

    let tray_switch = adw::SwitchRow::builder()
        .title(t.stay_in_tray_title)
        .subtitle(t.stay_in_tray_subtitle)
        .build();
    system_group.add(&tray_switch);
    settings_page.add(&system_group);

    let settings_page_meta = view_stack.add_titled_with_icon(
        &settings_page,
        Some("settings"),
        t.tab_settings,
        "emblem-system-symbolic",
    );

    Widgets {
        window,
        view_stack: view_stack.clone(),
        display_page_meta,
        settings_page_meta,
        display_stack,
        status,
        status_button,
        spinner,
        menu_button,
        toasts,
        display_group,
        display_switch,
        mode_row,
        scale_row,
        camera_group,
        camera_switch,
        stats_group,
        stat_transport,
        stat_resolution,
        stat_bitrate,
        stat_fps,
        stat_latency,
        stat_encoder,
        layout_input_group,
        remember_placement_switch,
        touch_switch,
        power_group,
        auto_sleep_switch,
        tcp_group,
        tcp_switch,
        tcp_host_row,
        system_group,
        lang_row,
        tray_switch,
        panel_size: Cell::new((2000, 1200)),
        is_streaming: Cell::new(false),
        locale: Cell::new(initial_locale),
        updating_ui: Cell::new(false),
        last_state: RefCell::new(State::Idle),
        last_latency_ms: Cell::new(0.0),
    }
}

fn stat_row(title: &str, icon: &str) -> adw::ActionRow {
    let row = adw::ActionRow::builder().title(title).subtitle("—").build();
    row.add_prefix(&gtk::Image::from_icon_name(icon));
    row.set_subtitle_selectable(true);
    row
}

fn gio_menu(locale: Locale) -> gtk::gio::Menu {
    let t = locale.strings();
    let menu = gtk::gio::Menu::new();

    menu.append(Some(t.menu_settings), Some("win.open-settings"));

    let lang_menu = gtk::gio::Menu::new();
    for pref in LanguagePref::ALL {
        let item = gtk::gio::MenuItem::new(Some(pref.label_in(locale)), None);
        item.set_action_and_target_value(Some("app.language"), Some(&pref.code().to_variant()));
        lang_menu.append_item(&item);
    }
    menu.append_submenu(Some(t.menu_language), &lang_menu);
    menu.append(Some(t.menu_stay_in_tray), Some("app.close-to-tray"));
    menu.append(Some(t.menu_shortcuts), Some("win.shortcuts"));
    menu.append(Some(t.menu_about), Some("app.about"));
    menu.append(Some(t.menu_quit), Some("app.quit"));
    menu
}

fn present_shortcuts_window(parent: &adw::ApplicationWindow, locale: Locale) {
    let t = locale.strings();
    let section_title = glib::markup_escape_text(t.shortcuts_section_general);
    let settings_title = glib::markup_escape_text(t.shortcuts_settings);
    let quit_title = glib::markup_escape_text(t.shortcuts_quit);
    let ui = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<interface>
  <object class="GtkShortcutsWindow" id="shortcuts">
    <property name="modal">true</property>
    <child>
      <object class="GtkShortcutsSection">
        <property name="section-name">shortcuts</property>
        <child>
          <object class="GtkShortcutsGroup">
            <property name="title">{section_title}</property>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="title">{settings_title}</property>
                <property name="accelerator">&lt;Primary&gt;comma</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="title">{quit_title}</property>
                <property name="accelerator">&lt;Primary&gt;q</property>
              </object>
            </child>
          </object>
        </child>
      </object>
    </child>
  </object>
</interface>"#
    );
    let builder = gtk::Builder::from_string(&ui);
    if let Some(win) = builder.object::<gtk::Window>("shortcuts") {
        win.set_transient_for(Some(parent));
        win.present();
    }
}

fn perform_quit(
    app: &adw::Application,
    engine: &EngineHandle,
    hold_guard: &Rc<RefCell<Option<gtk::gio::ApplicationHoldGuard>>>,
    quitting: &Rc<Cell<bool>>,
) {
    if quitting.replace(true) {
        return;
    }
    engine.send(Command::Shutdown);
    let _ = hold_guard.borrow_mut().take();
    app.quit();
}

#[allow(clippy::too_many_arguments)]
fn wire_actions(
    app: &adw::Application,
    window: &adw::ApplicationWindow,
    widgets: &Rc<Widgets>,
    config: &Rc<RefCell<Config>>,
    tray: &TrayHandle,
    engine: &EngineHandle,
    hold_guard: &Rc<RefCell<Option<gtk::gio::ApplicationHoldGuard>>>,
    quitting: &Rc<Cell<bool>>,
) {
    let open_settings = gtk::gio::SimpleAction::new("open-settings", None);
    {
        let widgets = Rc::clone(widgets);
        open_settings.connect_activate(move |_, _| {
            widgets.view_stack.set_visible_child_name("settings");
        });
    }
    window.add_action(&open_settings);
    app.set_accels_for_action("win.open-settings", &["<Primary>comma"]);

    let close_to_tray_action = gtk::gio::SimpleAction::new_stateful(
        "close-to-tray",
        None,
        &config.borrow().close_to_tray.to_variant(),
    );
    {
        let config = Rc::clone(config);
        let widgets = Rc::clone(widgets);
        close_to_tray_action.connect_activate(move |action, _| {
            let current = action.state().and_then(|v| v.get::<bool>()).unwrap_or(true);
            let next = !current;
            action.set_state(&next.to_variant());
            config.borrow_mut().close_to_tray = next;
            config.borrow().save();
            if widgets.tray_switch.is_active() != next {
                widgets.tray_switch.set_active(next);
            }
        });
    }
    app.add_action(&close_to_tray_action);

    {
        let config = Rc::clone(config);
        let action = close_to_tray_action.clone();
        widgets.tray_switch.connect_active_notify(move |row| {
            let enabled = row.is_active();
            if config.borrow().close_to_tray != enabled {
                config.borrow_mut().close_to_tray = enabled;
                config.borrow().save();
            }
            if action.state().and_then(|v| v.get::<bool>()) != Some(enabled) {
                action.set_state(&enabled.to_variant());
            }
        });
    }

    let initial_lang_code = config.borrow().language_pref().code();
    let language_action = gtk::gio::SimpleAction::new_stateful(
        "language",
        Some(glib::VariantTy::STRING),
        &initial_lang_code.to_variant(),
    );
    {
        let config = Rc::clone(config);
        let widgets = Rc::clone(widgets);
        let tray = tray.clone();
        language_action.connect_activate(move |action, param| {
            let Some(code) = param.and_then(|v| v.get::<String>()) else {
                return;
            };
            let pref = LanguagePref::from_code(&code);
            action.set_state(&pref.code().to_variant());
            if config.borrow().language != pref.code() {
                config.borrow_mut().language = pref.code().into();
                config.borrow().save();
            }
            apply_locale(&widgets, &config, &tray);
        });
    }
    app.add_action(&language_action);

    {
        let config = Rc::clone(config);
        let widgets_ref = Rc::clone(widgets);
        let tray = tray.clone();
        let lang_action = language_action.clone();
        widgets.lang_row.connect_selected_notify(move |row| {
            if widgets_ref.updating_ui.get() {
                return;
            }
            let pref = LanguagePref::from_index(row.selected());
            if config.borrow().language != pref.code() {
                config.borrow_mut().language = pref.code().into();
                config.borrow().save();
            }
            if lang_action
                .state()
                .and_then(|v| v.get::<String>())
                .as_deref()
                != Some(pref.code())
            {
                lang_action.set_state(&pref.code().to_variant());
            }
            apply_locale(&widgets_ref, &config, &tray);
        });
    }

    let shortcuts = gtk::gio::SimpleAction::new("shortcuts", None);
    {
        let parent = window.clone();
        let widgets = Rc::clone(widgets);
        shortcuts.connect_activate(move |_, _| {
            present_shortcuts_window(&parent, widgets.locale.get());
        });
    }
    window.add_action(&shortcuts);

    let about = gtk::gio::SimpleAction::new("about", None);
    {
        let parent = window.clone();
        let widgets = Rc::clone(widgets);
        about.connect_activate(move |_, _| {
            let t = widgets.locale.get().strings();
            adw::AboutDialog::builder()
                .application_name("Extraspace")
                .application_icon(APP_ID)
                .developer_name("Tymonoman")
                .version(env!("CARGO_PKG_VERSION"))
                .website("https://github.com/Tymonoman/extraspace")
                .issue_url("https://github.com/Tymonoman/extraspace/issues")
                .license_type(gtk::License::Gpl30)
                .comments(t.about_comments)
                .build()
                .present(Some(&parent));
        });
    }
    app.add_action(&about);

    let quit = gtk::gio::SimpleAction::new("quit", None);
    let app_clone = app.clone();
    let engine_clone = engine.clone();
    let hold_clone = Rc::clone(hold_guard);
    let quitting_clone = Rc::clone(quitting);
    quit.connect_activate(move |_, _| {
        perform_quit(&app_clone, &engine_clone, &hold_clone, &quitting_clone);
    });
    app.add_action(&quit);
    app.set_accels_for_action("app.quit", &["<Primary>q"]);
}

fn wire_window_lifecycle(
    window: &adw::ApplicationWindow,
    config: &Rc<RefCell<Config>>,
    tray: &TrayHandle,
    engine: &EngineHandle,
    hold_guard: &Rc<RefCell<Option<gtk::gio::ApplicationHoldGuard>>>,
    quitting: &Rc<Cell<bool>>,
) {
    {
        let tray = tray.clone();
        window.connect_visible_notify(move |win| {
            tray.set_window_visible(win.is_visible());
        });
    }

    {
        let config = Rc::clone(config);
        let tray = tray.clone();
        let engine = engine.clone();
        let hold_guard = Rc::clone(hold_guard);
        let quitting = Rc::clone(quitting);
        window.connect_close_request(move |win| {
            if !quitting.get() && config.borrow().close_to_tray && tray.is_host_available() {
                win.set_visible(false);
                tray.set_window_visible(false);
                return glib::Propagation::Stop;
            }
            quitting.set(true);
            engine.send(Command::Shutdown);
            let _ = hold_guard.borrow_mut().take();
            glib::Propagation::Proceed
        });
    }
}

fn wire_controls(widgets: &Rc<Widgets>, engine: &EngineHandle, config: &Rc<RefCell<Config>>) {
    widgets.updating_ui.set(true);
    {
        let c = config.borrow();
        widgets.scale_row.set_selected(scale_index(c.scale));
        widgets
            .mode_row
            .set_selected(if c.display_mode() == DisplayMode::Mirror {
                1
            } else {
                0
            });
        widgets.lang_row.set_selected(c.language_pref().index());
        widgets.camera_switch.set_active(c.camera_enabled);
        widgets
            .remember_placement_switch
            .set_active(c.remember_placement);
        widgets.touch_switch.set_active(c.touch_enabled);
        widgets.auto_sleep_switch.set_active(c.tablet_auto_sleep);
        widgets.tcp_switch.set_active(c.tcp_enabled);
        widgets.tcp_host_row.set_text(&c.tcp_host);
        widgets.tcp_host_row.set_sensitive(c.tcp_enabled);
        widgets.tray_switch.set_active(c.close_to_tray);
        widgets.display_switch.set_active(true);
    }
    widgets.updating_ui.set(false);
    update_scale_subtitle(widgets, config);

    {
        let engine = engine.clone();
        widgets.display_switch.connect_active_notify(move |row| {
            engine.send(if row.is_active() {
                Command::Connect
            } else {
                Command::Disconnect
            });
        });
    }

    {
        let engine = engine.clone();
        let config = Rc::clone(config);
        let widgets_ref = Rc::clone(widgets);
        widgets.scale_row.connect_selected_notify(move |row| {
            if widgets_ref.updating_ui.get() {
                return;
            }
            let Some(&scale) = SCALE_OPTIONS.get(row.selected() as usize) else {
                return;
            };
            config.borrow_mut().scale = scale;
            config.borrow().save();
            update_scale_subtitle(&widgets_ref, &config);
            engine.send(Command::SetScale(scale));
        });
    }

    {
        let engine = engine.clone();
        let config = Rc::clone(config);
        let widgets_ref = Rc::clone(widgets);
        widgets.mode_row.connect_selected_notify(move |row| {
            if widgets_ref.updating_ui.get() {
                return;
            }
            let mode = if row.selected() == 1 {
                DisplayMode::Mirror
            } else {
                DisplayMode::Extend
            };
            let next_str = if row.selected() == 1 {
                "mirror"
            } else {
                "extend"
            };
            if config.borrow().mode == next_str {
                return;
            }
            config.borrow_mut().mode = next_str.into();
            config.borrow().save();
            engine.send(Command::SetMode(mode));
        });
    }

    {
        let engine = engine.clone();
        let config = Rc::clone(config);
        widgets.camera_switch.connect_active_notify(move |row| {
            let enabled = row.is_active();
            let camera_id = {
                let mut c = config.borrow_mut();
                c.camera_enabled = enabled;
                c.camera_id.clone()
            };
            config.borrow().save();
            engine.send(Command::SetCamera { enabled, camera_id });
        });
    }

    {
        let engine = engine.clone();
        let config = Rc::clone(config);
        widgets
            .remember_placement_switch
            .connect_active_notify(move |row| {
                let enabled = row.is_active();
                config.borrow_mut().remember_placement = enabled;
                config.borrow().save();
                engine.send(Command::SetRememberPlacement(enabled));
            });
    }

    {
        let engine = engine.clone();
        let config = Rc::clone(config);
        widgets.touch_switch.connect_active_notify(move |row| {
            let enabled = row.is_active();
            config.borrow_mut().touch_enabled = enabled;
            config.borrow().save();
            engine.send(Command::SetTouchEnabled(enabled));
        });
    }

    {
        let engine = engine.clone();
        let config = Rc::clone(config);
        widgets.auto_sleep_switch.connect_active_notify(move |row| {
            let enabled = row.is_active();
            config.borrow_mut().tablet_auto_sleep = enabled;
            config.borrow().save();
            engine.send(Command::SetTabletAutoSleep(enabled));
        });
    }

    {
        let engine = engine.clone();
        let config = Rc::clone(config);
        let widgets_ref = Rc::clone(widgets);
        widgets.tcp_switch.connect_active_notify(move |row| {
            if widgets_ref.updating_ui.get() {
                return;
            }
            let enabled = row.is_active();
            widgets_ref.tcp_host_row.set_sensitive(enabled);
            let host = {
                let mut c = config.borrow_mut();
                c.tcp_enabled = enabled;
                (!c.tcp_host.trim().is_empty()).then(|| c.tcp_host.trim().to_owned())
            };
            config.borrow().save();
            if matches!(*widgets_ref.last_state.borrow(), State::NoTablet) {
                let desc = widgets_ref.locale.get().no_tablet_description(enabled);
                widgets_ref.status.set_description(Some(&desc));
            }
            engine.send(Command::SetTcp { enabled, host });
            if enabled && !widgets_ref.is_streaming.get() && config.borrow().auto_connect {
                engine.send(Command::Connect);
            }
        });
    }

    {
        let engine = engine.clone();
        let config = Rc::clone(config);
        let widgets_ref = Rc::clone(widgets);
        widgets.tcp_host_row.connect_apply(move |row| {
            let text = row.text().trim().to_owned();
            let enabled = {
                let mut c = config.borrow_mut();
                c.tcp_host = text.clone();
                c.tcp_enabled
            };
            config.borrow().save();
            let host = (!text.is_empty()).then_some(text);
            engine.send(Command::SetTcp { enabled, host });
            if enabled && !widgets_ref.is_streaming.get() {
                engine.send(Command::Connect);
            }
        });
    }

    {
        let engine = engine.clone();
        let config = Rc::clone(config);
        widgets.tcp_host_row.connect_changed(move |row| {
            let text = row.text().trim().to_owned();
            if config.borrow().tcp_host == text {
                return;
            }
            let enabled = {
                let mut c = config.borrow_mut();
                c.tcp_host = text.clone();
                c.tcp_enabled
            };
            config.borrow().save();
            let host = (!text.is_empty()).then_some(text);
            engine.send(Command::SetTcp { enabled, host });
        });
    }

    {
        let engine = engine.clone();
        widgets.status_button.connect_clicked(move |_| {
            engine.send(Command::Connect);
        });
    }
}

fn apply_locale(widgets: &Rc<Widgets>, config: &Rc<RefCell<Config>>, tray: &TrayHandle) {
    let pref = config.borrow().language_pref();
    let locale = pref.resolve();
    let t = locale.strings();
    widgets.locale.set(locale);

    widgets.display_page_meta.set_title(Some(t.tab_display));
    widgets.settings_page_meta.set_title(Some(t.tab_settings));

    widgets
        .menu_button
        .set_tooltip_text(Some(t.main_menu_tooltip));
    widgets.menu_button.set_menu_model(Some(&gio_menu(locale)));

    widgets.display_group.set_title(t.display_group_title);
    widgets
        .display_group
        .set_description(Some(t.display_group_desc));
    widgets.display_switch.set_title(t.extra_display_title);
    widgets
        .display_switch
        .set_subtitle(t.extra_display_subtitle);
    widgets.mode_row.set_title(t.mode_title);
    widgets.mode_row.set_subtitle(t.mode_subtitle);
    widgets.scale_row.set_title(t.scale_title);

    widgets.camera_group.set_title(t.camera_group_title);
    widgets
        .camera_group
        .set_description(Some(t.camera_group_desc));
    widgets.camera_switch.set_title(t.tablet_camera_title);
    widgets.camera_switch.set_subtitle(t.tablet_camera_subtitle);

    widgets
        .layout_input_group
        .set_title(t.layout_input_group_title);
    widgets
        .remember_placement_switch
        .set_title(t.remember_placement_title);
    widgets
        .remember_placement_switch
        .set_subtitle(t.remember_placement_subtitle);
    widgets.touch_switch.set_title(t.touch_title);
    widgets.touch_switch.set_subtitle(t.touch_subtitle);

    widgets.power_group.set_title(t.power_group_title);
    widgets.auto_sleep_switch.set_title(t.auto_sleep_title);
    widgets
        .auto_sleep_switch
        .set_subtitle(t.auto_sleep_subtitle);

    widgets.tcp_group.set_title(t.tcp_group_title);
    let learned_ip = config.borrow().last_tcp_host.clone();
    widgets
        .tcp_group
        .set_description(Some(&locale.tcp_group_description(learned_ip.as_deref())));
    widgets.tcp_switch.set_title(t.tcp_switch_title);
    widgets.tcp_switch.set_subtitle(t.tcp_switch_subtitle);
    widgets.tcp_host_row.set_title(t.tcp_host_title);

    widgets.system_group.set_title(t.background_group_title);
    widgets.lang_row.set_title(t.language_row_title);
    widgets.lang_row.set_subtitle(t.language_row_subtitle);
    widgets.tray_switch.set_title(t.stay_in_tray_title);
    widgets.tray_switch.set_subtitle(t.stay_in_tray_subtitle);

    widgets.stats_group.set_title(t.stats_group_title);
    widgets.stat_transport.set_title(t.stat_transport);
    widgets.stat_resolution.set_title(t.stat_resolution);
    widgets.stat_bitrate.set_title(t.stat_bitrate);
    widgets.stat_fps.set_title(t.stat_fps);
    widgets.stat_latency.set_title(t.stat_latency);
    widgets.stat_encoder.set_title(t.stat_encoder);

    widgets.updating_ui.set(true);
    let mode_idx = if config.borrow().display_mode() == DisplayMode::Mirror {
        1
    } else {
        0
    };
    widgets
        .mode_row
        .set_model(Some(&gtk::StringList::new(&[t.mode_extend, t.mode_mirror])));
    widgets.mode_row.set_selected(mode_idx);

    let lang_labels: Vec<&str> = LanguagePref::ALL
        .iter()
        .map(|p| p.label_in(locale))
        .collect();
    widgets
        .lang_row
        .set_model(Some(&gtk::StringList::new(&lang_labels)));
    widgets.lang_row.set_selected(pref.index());
    widgets.updating_ui.set(false);

    update_scale_subtitle(widgets, config);
    if widgets.is_streaming.get() && widgets.last_latency_ms.get() <= 0.0 {
        widgets.stat_latency.set_subtitle(t.stat_measuring);
    }

    let state = widgets.last_state.borrow().clone();
    apply_state(widgets, &state, config, tray);
}

fn update_scale_subtitle(widgets: &Rc<Widgets>, config: &Rc<RefCell<Config>>) {
    let scale = config.borrow().scale;
    let (panel_w, panel_h) = widgets.panel_size.get();
    let (w, h) = xs_core::virtual_size_for(panel_w, panel_h, scale);
    widgets
        .scale_row
        .set_subtitle(&widgets.locale.get().scale_subtitle(w, h));
}

fn listen_to_tray(
    app: &adw::Application,
    window: &adw::ApplicationWindow,
    widgets: &Rc<Widgets>,
    engine: &EngineHandle,
    hold_guard: &Rc<RefCell<Option<gtk::gio::ApplicationHoldGuard>>>,
    quitting: &Rc<Cell<bool>>,
    mut tray_rx: tokio::sync::mpsc::UnboundedReceiver<TrayAction>,
) {
    let app = app.clone();
    let window = window.clone();
    let widgets = Rc::clone(widgets);
    let engine = engine.clone();
    let hold_guard = Rc::clone(hold_guard);
    let quitting = Rc::clone(quitting);

    glib::spawn_future_local(async move {
        while let Some(action) = tray_rx.recv().await {
            match action {
                TrayAction::ToggleWindow => {
                    if window.is_visible() {
                        window.set_visible(false);
                    } else {
                        window.set_visible(true);
                        window.present();
                    }
                }
                TrayAction::ToggleConnect => {
                    if widgets.is_streaming.get() {
                        if widgets.display_switch.is_active() {
                            widgets.display_switch.set_active(false);
                        } else {
                            engine.send(Command::Disconnect);
                        }
                    } else if !widgets.display_switch.is_active() {
                        widgets.display_switch.set_active(true);
                    } else {
                        engine.send(Command::Connect);
                    }
                }
                TrayAction::Quit => {
                    perform_quit(&app, &engine, &hold_guard, &quitting);
                    break;
                }
            }
        }
    });
}

fn listen_to_engine(
    widgets: &Rc<Widgets>,
    engine: &EngineHandle,
    config: &Rc<RefCell<Config>>,
    tray: &TrayHandle,
) {
    let mut events = engine.subscribe();
    let widgets = Rc::clone(widgets);
    let config = Rc::clone(config);
    let tray = tray.clone();

    glib::spawn_future_local(async move {
        loop {
            match events.recv().await {
                Ok(Event::State(state)) => {
                    *widgets.last_state.borrow_mut() = state.clone();
                    apply_state(&widgets, &state, &config, &tray);
                }
                Ok(Event::Stats(stats)) => apply_stats(&widgets, &stats),
                Ok(Event::PlacementChanged(placement)) => {
                    if config.borrow().remember_placement {
                        config.borrow_mut().placement = Some(placement);
                        config.borrow().save();
                    }
                }
                Ok(Event::TcpHostLearned(ip)) => {
                    if config.borrow().last_tcp_host.as_deref() != Some(ip.as_str()) {
                        config.borrow_mut().last_tcp_host = Some(ip.clone());
                        config.borrow().save();
                        let desc = widgets.locale.get().tcp_group_description(Some(&ip));
                        widgets.tcp_group.set_description(Some(&desc));
                    }
                }
                Ok(Event::Warning(message)) => {
                    widgets.toasts.add_toast(adw::Toast::new(&message));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

fn apply_state(
    widgets: &Rc<Widgets>,
    state: &State,
    config: &Rc<RefCell<Config>>,
    tray: &TrayHandle,
) {
    let locale = widgets.locale.get();
    let t = locale.strings();

    let show_status = |icon: &str, title: &str, description: &str, button: Option<&str>| {
        widgets.status.set_icon_name(Some(icon));
        widgets.status.set_title(title);
        widgets.status.set_description(Some(description));
        widgets.spinner.set_visible(false);
        widgets.spinner.stop();
        match button {
            Some(label) => {
                widgets.status_button.set_label(label);
                widgets.status_button.set_visible(true);
            }
            None => widgets.status_button.set_visible(false),
        }
        widgets.display_stack.set_visible_child_name("status");
    };

    let set_win_subtitle = |sub: &str| {
        widgets
            .window
            .set_title(Some(&format!("Extraspace — {sub}")));
    };

    match state {
        State::Idle => {
            widgets.is_streaming.set(false);
            let status_line = locale.tray_status_idle();
            tray.set_locale(locale, status_line.clone());
            tray.set_engine_status(false, status_line);
            set_win_subtitle(t.subtitle_not_connected);
            show_status(
                "video-display-symbolic",
                t.ready_title,
                t.ready_desc,
                Some(t.btn_connect),
            );
        }

        State::NoTablet => {
            widgets.is_streaming.set(false);
            let status_line = locale.tray_status_no_tablet();
            tray.set_locale(locale, status_line.clone());
            tray.set_engine_status(false, status_line);
            set_win_subtitle(t.subtitle_no_tablet);
            let desc = locale.no_tablet_description(config.borrow().tcp_enabled);
            show_status(
                "phone-disconnected-symbolic",
                t.no_tablet_title,
                &desc,
                Some(t.btn_check_again),
            );
        }

        State::Unauthorized { device } => {
            widgets.is_streaming.set(false);
            let status_line = locale.tray_status_unauthorized(device);
            tray.set_locale(locale, status_line.clone());
            tray.set_engine_status(false, status_line);
            set_win_subtitle(t.subtitle_unauthorized);
            let desc = locale.unauth_description(device);
            show_status(
                "dialog-password-symbolic",
                t.unauth_title,
                &desc,
                Some(t.btn_try_again),
            );
        }

        State::Connecting { step } => {
            widgets.is_streaming.set(false);
            let status_line = locale.tray_status_connecting();
            tray.set_locale(locale, status_line.clone());
            tray.set_engine_status(false, status_line);
            set_win_subtitle(t.subtitle_connecting);
            widgets
                .status
                .set_icon_name(Some("content-loading-symbolic"));
            widgets.status.set_title(t.connecting_title);
            widgets
                .status
                .set_description(Some(locale.step_text(*step)));
            widgets.status_button.set_visible(false);
            widgets.spinner.set_visible(true);
            widgets.spinner.start();
            widgets.display_stack.set_visible_child_name("status");
        }

        State::Streaming {
            device,
            transport,
            width,
            height,
            panel_width,
            panel_height,
            encoder,
            paused,
        } => {
            widgets.is_streaming.set(true);
            let transport_text = locale.transport_label(transport);
            let status_line = if *paused {
                format!("Extraspace — {device} ({})", t.stat_paused)
            } else {
                format!("Extraspace — {device} ({width} × {height} · {transport_text})")
            };
            tray.set_locale(locale, status_line.clone());
            tray.set_engine_status(true, status_line);
            set_win_subtitle(device);
            widgets.spinner.stop();
            widgets.panel_size.set((*panel_width, *panel_height));
            update_scale_subtitle(widgets, config);
            widgets.stat_transport.set_subtitle(&transport_text);
            widgets
                .stat_resolution
                .set_subtitle(&format!("{width} × {height}"));
            widgets.stat_encoder.set_subtitle(encoder);
            if *paused {
                widgets.stat_fps.set_subtitle(t.stat_paused);
            }
            widgets.display_stack.set_visible_child_name("running");
        }

        State::Failed { message } => {
            widgets.is_streaming.set(false);
            let status_line = locale.tray_status_error();
            tray.set_locale(locale, status_line.clone());
            tray.set_engine_status(false, status_line);
            set_win_subtitle(t.subtitle_error);
            show_status(
                "dialog-warning-symbolic",
                t.error_title,
                message,
                Some(t.btn_try_again),
            );
        }
    }
}

fn apply_stats(widgets: &Rc<Widgets>, stats: &Stats) {
    widgets.last_latency_ms.set(stats.latency_ms);
    widgets
        .stat_bitrate
        .set_subtitle(&xs_core::format_bitrate(stats.bitrate_kbps));
    widgets
        .stat_fps
        .set_subtitle(&format!("{:.0} fps", stats.fps));
    let latency = if stats.latency_ms > 0.0 {
        format!("{:.0} ms", stats.latency_ms)
    } else {
        widgets.locale.get().strings().stat_measuring.to_owned()
    };
    widgets.stat_latency.set_subtitle(&latency);
}
