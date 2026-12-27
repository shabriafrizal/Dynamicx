//! Tray icon with quick controls. Rebuilds the context menu from controller
//! state whenever it changes so full control works while the main window is destroyed.

use std::cell::RefCell;
use std::sync::OnceLock;

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::audio::EngineStatus;
use crate::config::{EqMode, DEFAULT_DEVICE_ID};
use crate::controller::{builtin_presets, lock, PresetId, Shared};

pub struct TrayHooks {
    pub controller: Shared,
    pub toggle_window: Box<dyn Fn() + Send + Sync>,
    pub show_window: Box<dyn Fn() + Send + Sync>,
    pub exit: Box<dyn Fn() + Send + Sync>,
}

static HOOKS: OnceLock<TrayHooks> = OnceLock::new();

#[derive(Clone)]
enum Action {
    Boost(bool),
    NoiseSuppression(bool),
    Gain(f32),
    GainStep(f32),
    Mode(EqMode),
    Preset(PresetId),
    Profile(String),
    Input(String),
    Output(String),
    Toggle,
    Exit,
}

struct TrayState {
    tray: TrayIcon,
    actions: Vec<Action>,
    built_version: u64,
    icon_on: Icon,
    icon_off: Icon,
    icon_is_on: Option<bool>,
}

thread_local! {
    static STATE: RefCell<Option<TrayState>> = const { RefCell::new(None) };
}

fn load_icons() -> (Icon, Icon) {
    let img = image::load_from_memory(include_bytes!("../res/icon.png"))
        .map(|i| {
            i.resize_exact(32, 32, image::imageops::FilterType::Lanczos3)
                .to_rgba8()
        })
        .unwrap_or_else(|_| image::RgbaImage::from_pixel(32, 32, image::Rgba([16, 185, 129, 255])));
    let (w, h) = img.dimensions();
    let on = img.clone().into_raw();
    let off: Vec<u8> = on
        .chunks_exact(4)
        .flat_map(|p| {
            let l = (0.3 * p[0] as f32 + 0.59 * p[1] as f32 + 0.11 * p[2] as f32) as u8;
            [l, l, l, (p[3] as f32 * 0.55) as u8]
        })
        .collect();
    (
        Icon::from_rgba(on, w, h).expect("icon"),
        Icon::from_rgba(off, w, h).expect("icon"),
    )
}

/// Creates the tray on the current thread. Must be called once.
pub fn create(hooks: TrayHooks) {
    let _ = HOOKS.set(hooks);
    let (icon_on, icon_off) = load_icons();
    let tray = match TrayIconBuilder::new()
        .with_icon(icon_on.clone())
        .with_tooltip("Dynamicx")
        .with_menu_on_left_click(false)
        .build()
    {
        Ok(t) => t,
        Err(e) => {
            eprintln!("tray icon unavailable: {e}");
            return;
        }
    };
    STATE.with(|s| {
        *s.borrow_mut() = Some(TrayState {
            tray,
            actions: Vec::new(),
            built_version: 0,
            icon_on,
            icon_off,
            icon_is_on: None,
        })
    });
    refresh();

    MenuEvent::set_event_handler(Some(|e: MenuEvent| {
        let action = STATE.with(|s| {
            let s = s.try_borrow().ok()?;
            let idx: usize = e.id.0.strip_prefix('a')?.parse().ok()?;
            s.as_ref()?.actions.get(idx).cloned()
        });
        if let Some(a) = action {
            run(a);
        }
        refresh();
    }));
    TrayIconEvent::set_event_handler(Some(|e: TrayIconEvent| match e {
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } => {
            if let Some(h) = HOOKS.get() {
                (h.toggle_window)();
            }
        }
        TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } => {
            if let Some(h) = HOOKS.get() {
                (h.show_window)();
            }
        }
        TrayIconEvent::Enter { .. } | TrayIconEvent::Move { .. } => refresh(),
        _ => {}
    }));
}

fn run(action: Action) {
    let Some(h) = HOOKS.get() else { return };
    match action {
        Action::Toggle => (h.toggle_window)(),
        Action::Exit => (h.exit)(),
        a => {
            let mut c = lock(&h.controller);
            match a {
                Action::Boost(on) => c.set_boost(on),
                Action::NoiseSuppression(on) => c.edit_sound(|s| s.noise_suppression = on),
                Action::Gain(db) => c.edit_sound(|s| s.gain_db = db),
                Action::GainStep(d) => {
                    c.edit_sound(|s| s.gain_db = ((s.gain_db + d) / 3.0).round() * 3.0)
                }
                Action::Mode(m) => c.set_mode(m),
                Action::Preset(id) => c.apply_preset(&id),
                Action::Profile(n) => c.apply_profile(&n),
                Action::Input(id) => c.set_input(&id),
                Action::Output(id) => c.set_output(&id),
                Action::Toggle | Action::Exit => {}
            }
            c.save_now();
        }
    }
}

/// Rebuilds the menu if controller or audio engine state changed.
pub fn refresh() {
    let Some(h) = HOOKS.get() else { return };
    STATE.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return;
        };
        let Some(st) = guard.as_mut() else { return };
        let c = lock(&h.controller);
        let status = c.status();
        let version =
            c.version + c.engine.version.load(std::sync::atomic::Ordering::Relaxed) * 1_000_000;
        if version == st.built_version {
            return;
        }
        st.built_version = version;

        let mut actions = Vec::new();
        let mut act = |a: Action| -> String {
            actions.push(a);
            format!("a{}", actions.len() - 1)
        };
        let s = &c.settings;
        let running = matches!(status, EngineStatus::Running { .. });
        let menu = Menu::new();

        let status_text = match &status {
            EngineStatus::Running { .. } if s.boost_enabled => {
                format!("Boost {}", format_db(s.sound.gain_db))
            }
            EngineStatus::Running { .. } => "Bypassed".into(),
            EngineStatus::MissingDevice { .. } => "Device missing".into(),
            EngineStatus::Error(_) => "Audio error".into(),
            EngineStatus::Starting => "Starting...".into(),
            EngineStatus::Idle => "Choose output".into(),
        };
        let _ = menu.append(&MenuItem::new(
            format!("Dynamicx — {status_text}"),
            false,
            None,
        ));
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&CheckMenuItem::with_id(
            act(Action::Boost(!s.boost_enabled)),
            "Boost Enabled",
            true,
            s.boost_enabled,
            None,
        ));
        let ns = s.sound.noise_suppression;
        let _ = menu.append(&CheckMenuItem::with_id(
            act(Action::NoiseSuppression(!ns)),
            "Noise Suppression",
            true,
            ns,
            None,
        ));

        let gain = Submenu::new(format!("Gain ({})", format_db(s.sound.gain_db)), true);
        let _ = gain.append(&MenuItem::with_id(
            act(Action::GainStep(3.0)),
            "+3 dB",
            true,
            None,
        ));
        let _ = gain.append(&MenuItem::with_id(
            act(Action::GainStep(-3.0)),
            "-3 dB",
            true,
            None,
        ));
        let _ = gain.append(&PredefinedMenuItem::separator());
        for db in [0.0f32, 6.0, 12.0, 18.0, 24.0, 30.0, 36.0] {
            if db <= s.max_gain_db() {
                let checked = (s.sound.gain_db - db).abs() < 0.05;
                let _ = gain.append(&CheckMenuItem::with_id(
                    act(Action::Gain(db)),
                    format_db(db),
                    true,
                    checked,
                    None,
                ));
            }
        }
        let _ = gain.append(&PredefinedMenuItem::separator());
        let eq_on = s.sound.mode == EqMode::Equalizer;
        let _ = gain.append(&CheckMenuItem::with_id(
            act(Action::Mode(if eq_on {
                EqMode::Simple
            } else {
                EqMode::Equalizer
            })),
            "Use Equalizer",
            !s.sound.bands.is_empty() || eq_on,
            eq_on,
            None,
        ));
        let _ = menu.append(&gain);

        let current = c.current_preset();
        let modified = c.preset_modified();
        let presets = Submenu::new(
            match &current {
                Some(id) => {
                    let mark = if modified { " *" } else { "" };
                    format!("Preset: {}{mark}", c.preset_label(id))
                }
                None => "Presets".into(),
            },
            true,
        );
        for p in &c.presets {
            let id = PresetId::User(p.name.clone());
            let checked = current.as_ref() == Some(&id);
            let _ = presets.append(&CheckMenuItem::with_id(
                act(Action::Preset(id)),
                &p.name,
                true,
                checked,
                None,
            ));
        }
        if !c.presets.is_empty() {
            let _ = presets.append(&PredefinedMenuItem::separator());
        }
        for (bid, label, _) in builtin_presets() {
            let id = PresetId::Builtin(bid);
            let checked = current.as_ref() == Some(&id);
            let _ = presets.append(&CheckMenuItem::with_id(
                act(Action::Preset(id)),
                label,
                true,
                checked,
                None,
            ));
        }
        let _ = menu.append(&presets);

        let _ = menu.append(&PredefinedMenuItem::separator());

        let devices = c.devices();
        if !c.profiles.is_empty() {
            let active = c.active_profile().map(|p| p.name.clone());
            let sub = Submenu::new("Device Profiles", true);
            for p in &c.profiles {
                let checked = active.as_deref() == Some(p.name.as_str());
                let _ = sub.append(&CheckMenuItem::with_id(
                    act(Action::Profile(p.name.clone())),
                    &p.name,
                    true,
                    checked,
                    None,
                ));
            }
            let _ = menu.append(&sub);
        }
        let device_menu = |title: &str,
                           list: &[crate::audio::DeviceInfo],
                           default: Option<&str>,
                           current: &str,
                           input: bool,
                           act: &mut dyn FnMut(Action) -> String| {
            let sub = Submenu::new(title, true);
            let default_name = default
                .and_then(|d| list.iter().find(|x| x.id == d))
                .map(|x| x.name.as_str());
            let label = match default_name {
                Some(n) => format!("Default ({n})"),
                None => "System Default".into(),
            };
            let mk = |id: &str| {
                if input {
                    Action::Input(id.into())
                } else {
                    Action::Output(id.into())
                }
            };
            let _ = sub.append(&CheckMenuItem::with_id(
                act(mk(DEFAULT_DEVICE_ID)),
                label,
                true,
                current == DEFAULT_DEVICE_ID,
                None,
            ));
            let _ = sub.append(&PredefinedMenuItem::separator());
            for d in list {
                let _ = sub.append(&CheckMenuItem::with_id(
                    act(mk(&d.id)),
                    &d.name,
                    true,
                    current == d.id,
                    None,
                ));
            }
            sub
        };
        let input_sub = device_menu(
            "Input Device",
            &devices.inputs,
            devices.default_input.as_deref(),
            &s.input_device_id,
            true,
            &mut act,
        );
        let output_sub = device_menu(
            "Output Device",
            &devices.outputs,
            devices.default_output.as_deref(),
            &s.output_device_id,
            false,
            &mut act,
        );
        let _ = menu.append(&input_sub);
        let _ = menu.append(&output_sub);

        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&MenuItem::with_id(
            act(Action::Toggle),
            "Show / Hide",
            true,
            None,
        ));
        let _ = menu.append(&MenuItem::with_id(
            act(Action::Exit),
            "Quit Dynamicx",
            true,
            None,
        ));

        let tooltip = format!("Dynamicx — {status_text}{}", if ns { " · NS" } else { "" });
        let on = running && s.boost_enabled;
        drop(c);

        st.actions = actions;
        st.tray.set_menu(Some(Box::new(menu)));
        let _ = st.tray.set_tooltip(Some(truncate(&tooltip, 120)));
        if st.icon_is_on != Some(on) {
            st.icon_is_on = Some(on);
            let _ = st.tray.set_icon(Some(if on {
                st.icon_on.clone()
            } else {
                st.icon_off.clone()
            }));
        }
    });
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

pub fn format_db(db: f32) -> String {
    if db.abs() < 0.05 {
        "0 dB".into()
    } else {
        format!("{:+.1} dB", db)
    }
}

/// Linux: tray-icon needs a GTK main loop, which runs on its own thread.
#[cfg(target_os = "linux")]
pub fn spawn_linux(hooks: TrayHooks) {
    std::thread::Builder::new()
        .name("tray-gtk".into())
        .spawn(move || {
            if gtk::init().is_err() {
                eprintln!("GTK unavailable; running without a tray icon");
                return;
            }
            create(hooks);
            gtk::glib::timeout_add_local(std::time::Duration::from_millis(500), || {
                refresh();
                gtk::glib::ControlFlow::Continue
            });
            gtk::main();
        })
        .ok();
}
