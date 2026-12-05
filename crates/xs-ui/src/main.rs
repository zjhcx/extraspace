//! Extraspace: use an Android tablet as an extra display and webcam, over USB.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

mod config;
mod i18n;
mod tray;
mod window;

use config::Config;
use window::APP_ID;

fn main() -> glib::ExitCode {
    let default_filter = if cfg!(debug_assertions) {
        "info,xs_core=debug,xs_mutter=debug"
    } else {
        "info"
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| default_filter.into()),
        )
        .init();

    // Fail here with something readable rather than deep inside the pipeline.
    if let Err(e) = gstreamer::init() {
        eprintln!("Could not initialise GStreamer: {e}");
        eprintln!("Try running ./scripts/setup.sh");
        return glib::ExitCode::FAILURE;
    }

    let start_in_tray = std::env::args().any(|a| a == "--tray" || a == "--minimized");
    let args: Vec<String> = std::env::args()
        .filter(|a| a != "--tray" && a != "--minimized")
        .collect();

    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_activate(move |app| {
        // Re-launching while already resident in the tray wakes the existing window
        // instead of spawning a second engine.
        if let Some(existing) = app.windows().first() {
            existing.set_visible(true);
            existing.present();
            return;
        }
        let config = Rc::new(RefCell::new(Config::load()));
        let engine = xs_core::spawn(session_config(&config.borrow()));
        window::build(app, engine, config, start_in_tray);
    });

    app.run_with_args(&args)
}

fn session_config(config: &Config) -> xs_core::SessionConfig {
    let tcp_host = (!config.tcp_host.trim().is_empty()).then(|| config.tcp_host.trim().to_owned());
    xs_core::SessionConfig {
        mode: config.display_mode(),
        scale: config.scale,
        framerate: config.framerate,
        bounds: config.bounds(),
        mirror_source: config.mirror_source.clone(),
        placement: config.placement.clone(),
        remember_placement: config.remember_placement,
        apk_path: bundled_apk(),
        apk_version: APK_VERSION,
        camera_enabled: config.camera_enabled,
        camera_id: config.camera_id.clone(),
        touch_enabled: config.touch_enabled,
        tablet_auto_sleep: config.tablet_auto_sleep,
        tcp_enabled: config.tcp_enabled,
        tcp_host,
        last_tcp_host: config.last_tcp_host.clone(),
    }
}

/// Must match `versionCode` in `android/app/build.gradle.kts`; the host pushes a
/// new APK whenever the tablet has an older one.
const APK_VERSION: u32 = 8;

/// Finds the companion APK.
///
/// Checked in order of how likely each is to be the one you want: an explicit
/// override, then a local build, then an installed copy. Returning `None` is
/// fine -- the host then assumes the app is already installed.
fn bundled_apk() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("EXTRASPACE_APK") {
        let path = PathBuf::from(path);
        return path.exists().then_some(path);
    }

    let candidates = [
        // A locally built APK, so `cargo run` after a Gradle build picks up your
        // changes with no extra steps.
        PathBuf::from("android/app/build/outputs/apk/release/app-release.apk"),
        PathBuf::from("android/app/build/outputs/apk/debug/app-debug.apk"),
        PathBuf::from("/usr/share/extraspace/extraspace.apk"),
        PathBuf::from("/usr/local/share/extraspace/extraspace.apk"),
    ];
    candidates.into_iter().find(|p| p.exists())
}
