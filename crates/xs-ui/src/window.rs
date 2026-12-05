//! The main window, live language switching, and system tray lifecycle.
//!
//! Two faces, switched by a [`gtk::Stack`]:
//!
//! * a full-bleed [`adw::StatusPage`] whenever there is nothing to control --
//!   no tablet, not authorised, connecting, or failed;
//! * an [`adw::PreferencesPage`] once a session is live.
//!
//! Closing the window hides it to the system tray (when a `StatusNotifierWatcher`
//! host is present and `close_to_tray` is enabled) so the virtual display keeps
//! running in the background until the user explicitly quits from the tray menu
//! or main menu (`Ctrl+Q`).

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
    stack: gtk::Stack,
    status: adw::StatusPage,
    status_button: gtk::Button,
    spinner: gtk::Spinner,
    window_title: adw::WindowTitle,
    menu_button: gtk::MenuButton,
    toasts: adw::ToastOverlay,

    display_group: adw::PreferencesGroup,
    display_switch: adw::SwitchRow,
    mode_row: adw::ComboRow,
    scale_row: adw::ComboRow,

    camera_group: adw::PreferencesGroup,
    camera_switch: adw::SwitchRow,

    system_group: adw::PreferencesGroup,
    lang_row: adw::ComboRow,
    tray_switch: adw::SwitchRow,

    stats_group: adw::PreferencesGroup,
    stat_resolution: adw::ActionRow,
    stat_bitrate: adw::ActionRow,
    stat_fps: adw::ActionRow,
    stat_latency: adw::ActionRow,
    stat_encoder: adw::ActionRow,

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
        .default_width(560)
        .default_height(780)
        .width_request(360)
        .height_request(400)
        .build();

    let icon_name = if gtk::IconTheme::for_display(&gtk::prelude::WidgetExt::display(&window))
        .has_icon(APP_ID)
    {
        APP_ID.to_string()
    } else {
        "video-display-symbolic".to_string()
    };
    let (tray, tray_rx) = tray::spawn(icon_name, initial_locale);

    // Keep GApplication alive while the window is hidden in the system tray;
    // dropped only when an explicit Quit is triggered.
    let hold_guard: Rc<RefCell<Option<gtk::gio::ApplicationHoldGuard>>> =
        Rc::new(RefCell::new(Some(app.hold())));
    let quitting = Rc::new(Cell::new(false));

    let t = initial_locale.strings();
    let window_title = adw::WindowTitle::new("Extraspace", t.subtitle_not_connected);

    let menu = gio_menu(initial_locale);
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .tooltip_text(t.main_menu_tooltip)
        .build();

    let header = adw::HeaderBar::builder()
        .title_widget(&window_title)
        .build();
    header.pack_end(&menu_button);

    let (page, widgets) = build_content(window_title.clone(), menu_button, initial_locale);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&widgets.toasts));
    widgets.toasts.set_child(Some(&page));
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
    window_title: adw::WindowTitle,
    menu_button: gtk::MenuButton,
    initial_locale: Locale,
) -> (gtk::Widget, Widgets) {
    let t = initial_locale.strings();
    let toasts = adw::ToastOverlay::new();
    let stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .transition_duration(200)
        .build();

    // ---- the "nothing to control yet" face ----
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
    stack.add_named(&status, Some("status"));

    // ---- the live control face ----
    let prefs = adw::PreferencesPage::new();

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
    prefs.add(&display_group);

    let camera_group = adw::PreferencesGroup::builder()
        .title(t.camera_group_title)
        .description(t.camera_group_desc)
        .build();
    let camera_switch = adw::SwitchRow::builder()
        .title(t.tablet_camera_title)
        .subtitle(t.tablet_camera_subtitle)
        .build();
    camera_group.add(&camera_switch);
    prefs.add(&camera_group);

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
    prefs.add(&system_group);

    let stats_group = adw::PreferencesGroup::builder()
        .title(t.stats_group_title)
        .build();
    let stat_resolution = stat_row(t.stat_resolution, "video-display-symbolic");
    let stat_bitrate = stat_row(t.stat_bitrate, "network-transmit-symbolic");
    let stat_fps = stat_row(t.stat_fps, "preferences-system-time-symbolic");
    let stat_latency = stat_row(t.stat_latency, "network-wireless-symbolic");
    let stat_encoder = stat_row(t.stat_encoder, "applications-multimedia-symbolic");
    for row in [
        &stat_resolution,
        &stat_bitrate,
        &stat_fps,
        &stat_latency,
        &stat_encoder,
    ] {
        stats_group.add(row);
    }
    prefs.add(&stats_group);

    stack.add_named(&prefs, Some("running"));
    stack.set_visible_child_name("status");

    let widgets = Widgets {
        stack: stack.clone(),
        status,
        status_button,
        spinner,
        window_title,
        menu_button,
        toasts,
        display_group,
        display_switch,
        mode_row,
        scale_row,
        camera_group,
        camera_switch,
        system_group,
        lang_row,
        tray_switch,
        stats_group,
        stat_resolution,
        stat_bitrate,
        stat_fps,
        stat_latency,
        stat_encoder,
        panel_size: Cell::new((2000, 1200)),
        is_streaming: Cell::new(false),
        locale: Cell::new(initial_locale),
        updating_ui: Cell::new(false),
        last_state: RefCell::new(State::Idle),
        last_latency_ms: Cell::new(0.0),
    };
    (stack.upcast(), widgets)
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

    widgets.system_group.set_title(t.background_group_title);
    widgets.lang_row.set_title(t.language_row_title);
    widgets.lang_row.set_subtitle(t.language_row_subtitle);
    widgets.tray_switch.set_title(t.stay_in_tray_title);
    widgets.tray_switch.set_subtitle(t.stay_in_tray_subtitle);

    widgets.stats_group.set_title(t.stats_group_title);
    widgets.stat_resolution.set_title(t.stat_resolution);
    widgets.stat_bitrate.set_title(t.stat_bitrate);
    widgets.stat_fps.set_title(t.stat_fps);
    widgets.stat_latency.set_title(t.stat_latency);
    widgets.stat_encoder.set_title(t.stat_encoder);

    // Swap ComboRow string models while guarding against spurious selection signals.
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
                    config.borrow_mut().placement = Some(placement);
                    config.borrow().save();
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
        widgets.stack.set_visible_child_name("status");
    };

    match state {
        State::Idle => {
            widgets.is_streaming.set(false);
            let status_line = locale.tray_status_idle();
            tray.set_locale(locale, status_line.clone());
            tray.set_engine_status(false, status_line);
            widgets.window_title.set_subtitle(t.subtitle_not_connected);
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
            widgets.window_title.set_subtitle(t.subtitle_no_tablet);
            show_status(
                "phone-disconnected-symbolic",
                t.no_tablet_title,
                t.no_tablet_desc,
                Some(t.btn_check_again),
            );
        }

        State::Unauthorized { device } => {
            widgets.is_streaming.set(false);
            let status_line = locale.tray_status_unauthorized(device);
            tray.set_locale(locale, status_line.clone());
            tray.set_engine_status(false, status_line);
            widgets.window_title.set_subtitle(t.subtitle_unauthorized);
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
            widgets.window_title.set_subtitle(t.subtitle_connecting);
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
            widgets.stack.set_visible_child_name("status");
        }

        State::Streaming {
            device,
            width,
            height,
            panel_width,
            panel_height,
            encoder,
            paused,
        } => {
            widgets.is_streaming.set(true);
            let status_line = if *paused {
                format!("Extraspace — {device} ({})", t.stat_paused)
            } else {
                format!("Extraspace — {device} ({width} × {height})")
            };
            tray.set_locale(locale, status_line.clone());
            tray.set_engine_status(true, status_line);
            widgets.window_title.set_subtitle(device);
            widgets.spinner.stop();
            widgets.panel_size.set((*panel_width, *panel_height));
            update_scale_subtitle(widgets, config);
            widgets
                .stat_resolution
                .set_subtitle(&format!("{width} × {height}"));
            widgets.stat_encoder.set_subtitle(encoder);
            if *paused {
                widgets.stat_fps.set_subtitle(t.stat_paused);
            }
            widgets.stack.set_visible_child_name("running");
        }

        State::Failed { message } => {
            widgets.is_streaming.set(false);
            let status_line = locale.tray_status_error();
            tray.set_locale(locale, status_line.clone());
            tray.set_engine_status(false, status_line);
            widgets.window_title.set_subtitle(t.subtitle_error);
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
