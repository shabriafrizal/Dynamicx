#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod canvas;
mod config;
mod controller;
mod dsp;
mod platform;
mod theme;
mod tray;
mod update;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use app::{AppUserEvent, DynamicxApp};
use winit::event_loop::EventLoop;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let start_minimized_arg = args.iter().any(|a| a == "--minimized");
    let config_dir = args
        .iter()
        .position(|a| a == "--config-dir")
        .and_then(|i| args.get(i + 1))
        .map(std::path::PathBuf::from);

    let Ok(event_loop) = EventLoop::<AppUserEvent>::with_user_event().build() else {
        return;
    };
    let proxy = event_loop.create_proxy();

    let show_proxy = proxy.clone();
    let Some(instance) = platform::acquire_single_instance(move || {
        let _ = show_proxy.send_event(AppUserEvent::ShowWindow);
    }) else {
        return;
    };

    let store = match config_dir {
        Some(dir) => config::ConfigStore::at(dir),
        None => config::ConfigStore::open(),
    };
    install_panic_log(store.dir().join("crash.log"));

    let notify_proxy = proxy.clone();
    let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = notify_proxy.send_event(AppUserEvent::StateChanged);
    });
    let devices_dirty = Arc::new(AtomicBool::new(false));
    platform::watch_devices(devices_dirty.clone());
    let ctrl = controller::Controller::new(store, notify, devices_dirty);

    let start_hidden = start_minimized_arg || controller::lock(&ctrl).settings.start_minimized;
    platform::refresh_autostart_path(controller::lock(&ctrl).settings.start_minimized);

    let toggle_proxy = proxy.clone();
    let show_tray_proxy = proxy.clone();
    let quit_proxy = proxy.clone();
    let hooks = tray::TrayHooks {
        controller: ctrl.clone(),
        toggle_window: Box::new(move || {
            let _ = toggle_proxy.send_event(AppUserEvent::TrayToggleWindow);
        }),
        show_window: Box::new(move || {
            let _ = show_tray_proxy.send_event(AppUserEvent::ShowWindow);
        }),
        exit: Box::new(move || {
            let _ = quit_proxy.send_event(AppUserEvent::TrayQuit);
        }),
    };

    #[cfg(target_os = "linux")]
    tray::spawn_linux(hooks);
    #[cfg(not(target_os = "linux"))]
    tray::create(hooks);

    if start_hidden {
        controller::lock(&ctrl)
            .dsp()
            .ui_visible
            .store(false, Ordering::Relaxed);
    }

    let mut app = DynamicxApp::new(proxy, ctrl.clone(), start_hidden);
    if start_hidden {
        platform::trim_working_set();
    }
    let _ = event_loop.run_app(&mut app);
    drop(app);
    controller::lock(&ctrl).shutdown();
    let _ = instance;
    // Guarantee detached background threads (e.g. startup update check) cannot keep the process alive.
    std::process::exit(0);
}

fn install_panic_log(path: std::path::PathBuf) {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = std::fs::write(
            &path,
            format!("Dynamicx v{}\n{info}\n", env!("CARGO_PKG_VERSION")),
        );
        default(info);
    }));
}
