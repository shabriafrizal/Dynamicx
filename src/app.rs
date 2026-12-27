use std::num::NonZeroU32;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Window, WindowId};

use crate::audio::{DeviceInfo, DeviceList, EngineStatus};
use crate::canvas::{draw_icon, Canvas, FontEngine, Icon, Rect};
use crate::config::{
    BandType, DeviceProfile, EqBand, EqMode, NoiseMethod, Preset, Settings, Sound,
    DEFAULT_DEVICE_ID, MAX_EQ_POINTS,
};
use crate::controller::{builtin_presets, lock, PresetId, Shared};
use crate::dsp::biquad::eq_response_db;
use crate::dsp::dynamics::GATE_OFF_DB;
use crate::dsp::{DspShared, FFT_SIZE, SAMPLE_RATE};
use crate::platform;
use crate::theme::{tokens_for, Color, ThemeId, ThemeTokens, EQ_POINT_PALETTE};
use crate::tray::{self, format_db};
use crate::update::{self, UpdateState};

const SIDEBAR_W: f32 = 228.0;
const TOPBAR_H: f32 = 66.0;
const DOCK_H: f32 = 62.0;
const F_MIN: f32 = 20.0;
const F_MAX: f32 = 20_000.0;
const BAND_GAIN_LIMIT: f32 = 24.0;
const Q_MIN: f32 = 0.1;
const Q_MAX: f32 = 12.0;

#[derive(Clone, Debug)]
pub enum AppUserEvent {
    StateChanged,
    ShowWindow,
    TrayToggleWindow,
    TrayQuit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DropdownKind {
    InputDevice,
    OutputDevice,
    Theme,
}

#[derive(Clone, Debug)]
enum Modal {
    Settings,
    SavePresetAs {
        name: String,
        error: Option<String>,
    },
    RenamePreset {
        old: String,
        name: String,
        error: Option<String>,
    },
    DeletePreset(String),
    SwitchPreset(PresetId),
    SaveProfile {
        name: String,
        error: Option<String>,
    },
    DeleteProfile(String),
}

#[derive(Clone, Debug)]
enum HitAction {
    ToggleBoost,
    OpenDropdown(DropdownKind, Rect),
    SelectInput(String),
    SelectOutput(String),
    SelectTheme(ThemeId),
    RefreshDevices,
    OpenUpdateUrl,
    OpenSettings,
    CloseModal,
    ApplyPreset(PresetId),
    RevertPreset,
    OpenSavePreset,
    OpenRenamePreset(String),
    OpenDeletePreset(String),
    ApplyProfile(String),
    OpenSaveProfile,
    OpenDeleteProfile(String),
    SubmitModal,
    ConfirmSwitchPreset(PresetId),
    ConfirmDeletePreset(String),
    ConfirmDeleteProfile(String),
    SetEqMode(EqMode),
    SetQuickGain(f32),
    AddEqPoint,
    ClearEqPoints,
    DeleteEqPoint(usize),
    SetBandType(usize, BandType),
    ToggleNoiseSuppression,
    SetNoiseMethod(NoiseMethod),
    ToggleGate,
    ToggleCompressor,
    ToggleUnlockLimit,
    ToggleAutostart,
    ToggleStartMinimized,
    ToggleCloseToTray,
    ToggleCheckUpdates,
    OpenConfigFolder,
    CheckUpdatesNow,
    QuitApp,
    DismissToast(usize),
}

#[derive(Clone, Debug)]
struct HitZone {
    rect: Rect,
    action: HitAction,
}

#[derive(Clone, Debug, PartialEq)]
enum SliderKind {
    MasterGain,
    SuppressionStrength,
    GateThreshold,
    CompressorAmount,
    LimiterCeiling,
    BandFreq(usize),
    BandGain(usize),
    BandQ(usize),
}

#[derive(Clone, Debug)]
struct SliderZone {
    rect: Rect,
    kind: SliderKind,
}

#[derive(Clone, Debug)]
enum ActiveDrag {
    Slider {
        kind: SliderKind,
        rect: Rect,
    },
    EqGainHandle {
        plot: Rect,
        lo: f32,
        hi: f32,
    },
    EqPoint {
        idx: usize,
        plot: Rect,
        lo: f32,
        hi: f32,
    },
}

struct Toast {
    message: String,
    is_error: bool,
    expires_at: Instant,
}

#[derive(Default)]
struct Meters {
    input: f32,
    input_hold: f32,
    input_db: f32,
    output: f32,
    output_hold: f32,
    output_db: f32,
    hold_time: [f32; 2],
    limiter_db: f32,
    vad: f32,
    gate_db: f32,
    gate_open: bool,
    compressor_db: f32,
}

impl Meters {
    fn update(&mut self, dsp: &DspShared, dt: f32) {
        let m = &dsp.meters;
        let fall = |v: &mut f32, new: f32, rate: f32| *v = new.max(*v - rate * dt);
        let in_lin = m.input_peak.take();
        let out_lin = m.output_peak.take();
        self.input_db = lin_to_db(in_lin);
        self.output_db = lin_to_db(out_lin);
        let input = lin_to_meter(in_lin);
        let output = lin_to_meter(out_lin);
        fall(&mut self.input, input, 1.6);
        fall(&mut self.output, output, 1.6);
        for (i, (hold, v)) in [
            (&mut self.input_hold, input),
            (&mut self.output_hold, output),
        ]
        .into_iter()
        .enumerate()
        {
            if v >= *hold {
                *hold = v;
                self.hold_time[i] = 1.2;
            } else {
                self.hold_time[i] -= dt;
                if self.hold_time[i] <= 0.0 {
                    *hold = (*hold - 0.6 * dt).max(v);
                }
            }
        }
        let gr = -20.0 * m.limiter_gain.take_min().max(1e-6).log10();
        self.limiter_db = gr.max(self.limiter_db - 12.0 * dt);
        self.vad += (m.vad.load() - self.vad) * (dt * 10.0).min(1.0);
        self.gate_db = m.gate_level_db.load();
        self.gate_open = m.gate_open.load(Ordering::Relaxed);
        self.compressor_db = m.compressor_db.take().max(self.compressor_db - 12.0 * dt);
    }

    fn reset(&mut self) {
        *self = Meters {
            input_db: -120.0,
            output_db: -120.0,
            gate_db: -120.0,
            ..Meters::default()
        };
    }

    fn active(&self) -> bool {
        self.input > 0.008
            || self.output > 0.008
            || self.input_hold > 0.008
            || self.output_hold > 0.008
            || self.vad > 0.015
            || self.compressor_db > 0.05
            || self.limiter_db > 0.05
    }
}

struct Snapshot {
    settings: Settings,
    presets: Vec<Preset>,
    profiles: Vec<DeviceProfile>,
    status: EngineStatus,
    devices: DeviceList,
    current_preset: Option<PresetId>,
    modified: bool,
    active_profile: Option<String>,
}

struct GraphAxes {
    plot: Rect,
    lo: f32,
    hi: f32,
}

impl GraphAxes {
    fn x(&self, f: f32) -> f32 {
        let t = (f.clamp(F_MIN, F_MAX) / F_MIN).log10() / (F_MAX / F_MIN).log10();
        self.plot.left_edge() + t * self.plot.w
    }

    fn freq(&self, x: f32) -> f32 {
        let t = ((x - self.plot.left_edge()) / self.plot.w.max(1.0)).clamp(0.0, 1.0);
        F_MIN * (F_MAX / F_MIN).powf(t)
    }

    fn y(&self, db: f32) -> f32 {
        let t = (self.hi - db) / (self.hi - self.lo).max(1.0);
        self.plot.y + t * self.plot.h
    }

    fn db(&self, y: f32) -> f32 {
        self.hi - (y - self.plot.y) / self.plot.h.max(1.0) * (self.hi - self.lo)
    }
}

trait RectExt {
    fn left_edge(self) -> f32;
}

impl RectExt for Rect {
    fn left_edge(self) -> f32 {
        self.x
    }
}

fn lin_to_db(lin: f32) -> f32 {
    if lin <= 1e-6 {
        -120.0
    } else {
        20.0 * lin.log10()
    }
}

fn format_meter_db(db: f32) -> String {
    if db <= -60.0 {
        "-inf".into()
    } else {
        format!("{db:.1} dB")
    }
}

fn lin_to_meter(lin: f32) -> f32 {
    if lin <= 1e-6 {
        return 0.0;
    }
    let db = 20.0 * lin.log10();
    ((db + 60.0) / 60.0).clamp(0.0, 1.0)
}

fn format_freq(f: f32) -> String {
    if f >= 1000.0 {
        let k = f / 1000.0;
        if k >= 10.0 {
            format!("{k:.1} kHz")
        } else {
            format!("{k:.2} kHz")
        }
    } else {
        format!("{f:.0} Hz")
    }
}

fn band_type_short(t: BandType) -> &'static str {
    match t {
        BandType::Peaking => "Peak",
        BandType::LowShelf => "Low Shelf",
        BandType::HighShelf => "High Shelf",
        BandType::HighPass => "HPF",
        BandType::LowPass => "LPF",
    }
}

fn device_label(
    list: &[DeviceInfo],
    default: Option<&str>,
    id: &str,
    fallback_name: &str,
) -> String {
    if id == DEFAULT_DEVICE_ID {
        return match default.and_then(|d| list.iter().find(|x| x.id == d)) {
            Some(dev) => format!("Default ({})", dev.name),
            None => "System Default".into(),
        };
    }
    if id.is_empty() {
        return "Select device...".into();
    }
    list.iter()
        .find(|d| d.id == id)
        .map(|d| d.name.clone())
        .unwrap_or_else(|| {
            if !fallback_name.is_empty() {
                format!("{fallback_name} (unplugged)")
            } else {
                "Disconnected device".into()
            }
        })
}

fn load_window_icon() -> Option<winit::window::Icon> {
    let img = image::load_from_memory(include_bytes!("../res/icon.png"))
        .ok()?
        .resize_exact(32, 32, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    let (w, h) = img.dimensions();
    winit::window::Icon::from_rgba(img.into_raw(), w, h).ok()
}

pub struct DynamicxApp {
    proxy: EventLoopProxy<AppUserEvent>,
    ctrl: Shared,
    dsp: Arc<DspShared>,
    window: Option<Arc<Window>>,
    context: Option<softbuffer::Context<Arc<Window>>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    fonts: FontEngine,
    theme_id: ThemeId,
    tokens: ThemeTokens,
    start_hidden: bool,
    initial_trim_done: bool,
    was_animating: bool,
    tray_dirty: bool,
    quit_requested: bool,
    meters: Meters,
    spectrum: Vec<f32>,
    spectrum_smooth: Vec<f32>,
    spectrum_version: u64,
    last_meter_tick: Instant,
    next_anim_redraw: Option<Instant>,
    update: Arc<Mutex<UpdateState>>,
    startup_update_checked: bool,
    autostart: bool,
    last_gate_db: f32,
    selected_band: Option<usize>,
    graph_axes: Option<GraphAxes>,
    point_hits: Vec<(usize, f32, f32)>,
    gain_handle_hit: Option<Rect>,
    last_plot_click: Option<(Instant, f32, f32)>,
    last_slider_click: Option<(Instant, f32, f32, SliderKind)>,
    modal_card_rect: Option<Rect>,
    last_cursor: CursorIcon,
    dropdown: Option<(DropdownKind, Rect)>,
    modal: Option<Modal>,
    active_drag: Option<ActiveDrag>,
    hits: Vec<HitZone>,
    sliders: Vec<SliderZone>,
    toasts: Vec<Toast>,
    mouse_x: f32,
    mouse_y: f32,
    modifiers: ModifiersState,
    sidebar_scroll: f32,
    sidebar_max_scroll: f32,
}

impl DynamicxApp {
    pub fn new(proxy: EventLoopProxy<AppUserEvent>, ctrl: Shared, start_hidden: bool) -> Self {
        let (dsp, theme_id) = {
            let c = lock(&ctrl);
            (c.dsp().clone(), ThemeId::from_id(&c.settings.theme))
        };
        let update = Arc::new(Mutex::new(UpdateState::Idle));
        Self {
            proxy,
            ctrl,
            dsp,
            window: None,
            context: None,
            surface: None,
            fonts: FontEngine::new(),
            theme_id,
            tokens: tokens_for(theme_id),
            start_hidden,
            initial_trim_done: false,
            was_animating: false,
            tray_dirty: true,
            quit_requested: false,
            meters: Meters {
                input_db: -120.0,
                output_db: -120.0,
                gate_db: -120.0,
                ..Meters::default()
            },
            spectrum: vec![-120.0; FFT_SIZE / 2],
            spectrum_smooth: vec![-120.0; FFT_SIZE / 2],
            spectrum_version: 0,
            last_meter_tick: Instant::now(),
            next_anim_redraw: None,
            update,
            startup_update_checked: false,
            autostart: platform::autostart_enabled(),
            last_gate_db: -45.0,
            selected_band: None,
            graph_axes: None,
            point_hits: Vec::new(),
            gain_handle_hit: None,
            last_plot_click: None,
            last_slider_click: None,
            modal_card_rect: None,
            last_cursor: CursorIcon::Default,
            dropdown: None,
            modal: None,
            active_drag: None,
            hits: Vec::new(),
            sliders: Vec::new(),
            toasts: Vec::new(),
            mouse_x: -1.0,
            mouse_y: -1.0,
            modifiers: ModifiersState::empty(),
            sidebar_scroll: 0.0,
            sidebar_max_scroll: 0.0,
        }
    }

    fn snapshot(&self) -> Snapshot {
        let c = lock(&self.ctrl);
        Snapshot {
            settings: c.settings.clone(),
            presets: c.presets.clone(),
            profiles: c.profiles.clone(),
            status: c.status(),
            devices: c.devices(),
            current_preset: c.current_preset(),
            modified: c.preset_modified(),
            active_profile: c.active_profile().map(|p| p.name.clone()),
        }
    }

    fn push_toast(&mut self, message: String, is_error: bool) {
        let secs = if is_error { 6 } else { 4 };
        self.toasts.push(Toast {
            message,
            is_error,
            expires_at: Instant::now() + Duration::from_secs(secs),
        });
        if self.toasts.len() > 3 {
            self.toasts.remove(0);
        }
        self.request_redraw();
    }

    fn request_redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn create_window(&mut self, event_loop: &ActiveEventLoop) {
        if !self.startup_update_checked {
            self.startup_update_checked = true;
            if lock(&self.ctrl).settings.check_updates {
                let p = self.proxy.clone();
                update::check(
                    self.update.clone(),
                    Arc::new(move || {
                        let _ = p.send_event(AppUserEvent::StateChanged);
                    }),
                );
            }
        }
        if let Some(w) = &self.window {
            w.set_visible(true);
            w.set_minimized(false);
            w.focus_window();
            self.dsp.ui_visible.store(true, Ordering::Relaxed);
            w.request_redraw();
            return;
        }
        let mut attrs = Window::default_attributes()
            .with_title("Dynamicx")
            .with_inner_size(LogicalSize::new(1080.0_f64, 700.0_f64))
            .with_min_inner_size(LogicalSize::new(860.0_f64, 580.0_f64));
        if let Some(icon) = load_window_icon() {
            attrs = attrs.with_window_icon(Some(icon));
        }
        if let Ok(win) = event_loop.create_window(attrs) {
            let arc = Arc::new(win);
            if let Ok(ctx) = softbuffer::Context::new(Arc::clone(&arc)) {
                if let Ok(surf) = softbuffer::Surface::new(&ctx, Arc::clone(&arc)) {
                    self.context = Some(ctx);
                    self.surface = Some(surf);
                    self.window = Some(arc);
                    self.initial_trim_done = false;
                    self.last_meter_tick = Instant::now();
                    self.dsp.ui_visible.store(true, Ordering::Relaxed);
                    self.request_redraw();
                }
            }
        }
    }

    /// Destroys the OS window + framebuffer, drops cached fonts, and trims working-set RAM.
    fn hide_to_tray(&mut self) {
        self.dsp.ui_visible.store(false, Ordering::Relaxed);
        self.dropdown = None;
        self.active_drag = None;
        self.modal = None;
        self.modal_card_rect = None;
        self.next_anim_redraw = None;
        self.graph_axes = None;
        self.point_hits.clear();
        self.gain_handle_hit = None;
        self.meters.reset();
        self.set_cursor(CursorIcon::Default);
        self.surface = None;
        self.context = None;
        self.window = None;
        self.fonts.clear_cache();
        platform::trim_working_set();
    }

    fn quit_app(&mut self, event_loop: &ActiveEventLoop) {
        self.dsp.ui_visible.store(false, Ordering::Relaxed);
        self.surface = None;
        self.context = None;
        self.window = None;
        lock(&self.ctrl).shutdown();
        event_loop.exit();
    }

    fn set_theme(&mut self, id: ThemeId) {
        self.theme_id = id;
        self.tokens = tokens_for(id);
        lock(&self.ctrl).edit_settings(|s| s.theme = id.id().to_string());
        self.tray_dirty = true;
    }

    fn set_cursor(&mut self, icon: CursorIcon) {
        if self.last_cursor != icon {
            self.last_cursor = icon;
            if let Some(w) = &self.window {
                w.set_cursor(icon);
            }
        }
    }

    fn update_hover_cursor(&mut self) {
        let icon = match &self.active_drag {
            Some(ActiveDrag::Slider { .. }) => CursorIcon::EwResize,
            Some(ActiveDrag::EqGainHandle { .. }) => CursorIcon::NsResize,
            Some(ActiveDrag::EqPoint { .. }) => CursorIcon::Grabbing,
            None => {
                let (px, py) = (self.mouse_x, self.mouse_y);
                if self.modal.is_none()
                    && self.dropdown.is_none()
                    && self
                        .gain_handle_hit
                        .is_some_and(|r| r.expand(4.0).contains(px, py))
                {
                    CursorIcon::NsResize
                } else if self.modal.is_none()
                    && self.dropdown.is_none()
                    && self
                        .point_hits
                        .iter()
                        .any(|(_, cx, cy)| (px - cx).hypot(py - cy) <= 12.0)
                {
                    CursorIcon::Grab
                } else if self
                    .sliders
                    .iter()
                    .any(|s| s.rect.expand(2.0).contains(px, py))
                {
                    CursorIcon::EwResize
                } else if self.hits.iter().any(|z| z.rect.contains(px, py)) {
                    CursorIcon::Pointer
                } else {
                    CursorIcon::Default
                }
            }
        };
        self.set_cursor(icon);
    }

    fn refresh_live_audio(&mut self, running: bool) {
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_meter_tick)
            .as_secs_f32()
            .clamp(0.0, 0.2);
        self.last_meter_tick = now;
        if running {
            self.meters.update(&self.dsp, dt);
            let sv = self.dsp.spectrum_version.load(Ordering::Relaxed);
            if sv != self.spectrum_version {
                if let Ok(spec) = self.dsp.spectrum.try_lock() {
                    self.spectrum.copy_from_slice(&spec);
                    self.spectrum_version = sv;
                }
            }
            let decay = 48.0 * dt;
            for (sm, &raw) in self.spectrum_smooth.iter_mut().zip(&self.spectrum) {
                if raw >= *sm {
                    *sm = *sm + (raw - *sm) * (dt * 28.0).min(1.0);
                } else {
                    *sm = (*sm - decay).max(raw).max(-120.0);
                }
            }
        } else {
            self.meters.reset();
            self.spectrum.fill(-120.0);
            self.spectrum_smooth.fill(-120.0);
        }
    }

    fn prune_toasts(&mut self) {
        let now = Instant::now();
        self.toasts.retain(|t| t.expires_at > now);
    }

    fn compute_graph_range(sound: &Sound) -> (f32, f32) {
        let bands = sound.active_bands();
        let max_b = bands
            .iter()
            .filter(|b| b.band_type.has_gain())
            .map(|b| b.gain)
            .fold(0.0f32, f32::max);
        let min_b = bands
            .iter()
            .filter(|b| b.band_type.has_gain())
            .map(|b| b.gain)
            .fold(0.0f32, f32::min);
        let hi = ((sound.gain_db + max_b).max(0.0) + 8.0) / 6.0;
        let lo = ((sound.gain_db + min_b).min(0.0) - 8.0) / 6.0;
        ((lo.floor() * 6.0).min(-18.0), (hi.ceil() * 6.0).max(18.0))
    }

    fn execute_action(&mut self, action: HitAction) {
        match action {
            HitAction::ToggleBoost => {
                let on = !lock(&self.ctrl).settings.boost_enabled;
                lock(&self.ctrl).set_boost(on);
                self.tray_dirty = true;
            }
            HitAction::OpenDropdown(kind, rect) => {
                if self.dropdown.as_ref().is_some_and(|(k, _)| k == &kind) {
                    self.dropdown = None;
                } else {
                    self.dropdown = Some((kind, rect));
                }
            }
            HitAction::SelectInput(id) => {
                lock(&self.ctrl).set_input(&id);
                self.dropdown = None;
                self.tray_dirty = true;
            }
            HitAction::SelectOutput(id) => {
                lock(&self.ctrl).set_output(&id);
                self.dropdown = None;
                self.tray_dirty = true;
            }
            HitAction::SelectTheme(id) => {
                self.set_theme(id);
                self.dropdown = None;
            }
            HitAction::RefreshDevices => {
                lock(&self.ctrl).engine.refresh_devices();
                self.push_toast("Refreshing audio devices...".into(), false);
            }
            HitAction::OpenUpdateUrl => {
                platform::open_url(update::RELEASES_URL);
            }
            HitAction::OpenSettings => {
                self.autostart = platform::autostart_enabled();
                self.modal = Some(Modal::Settings);
            }
            HitAction::CloseModal => {
                self.modal = None;
            }
            HitAction::ApplyPreset(id) => {
                let (modified, is_same) = {
                    let c = lock(&self.ctrl);
                    (
                        c.preset_modified(),
                        c.current_preset().as_ref() == Some(&id),
                    )
                };
                if !is_same {
                    if modified {
                        self.modal = Some(Modal::SwitchPreset(id));
                    } else {
                        lock(&self.ctrl).apply_preset(&id);
                        self.selected_band = None;
                        self.tray_dirty = true;
                    }
                }
            }
            HitAction::ConfirmSwitchPreset(id) => {
                lock(&self.ctrl).apply_preset(&id);
                self.selected_band = None;
                self.modal = None;
                self.tray_dirty = true;
            }
            HitAction::RevertPreset => {
                lock(&self.ctrl).revert_preset();
                self.selected_band = None;
                self.tray_dirty = true;
            }
            HitAction::OpenSavePreset => {
                self.modal = Some(Modal::SavePresetAs {
                    name: String::new(),
                    error: None,
                });
            }
            HitAction::OpenRenamePreset(old) => {
                self.modal = Some(Modal::RenamePreset {
                    name: old.clone(),
                    old,
                    error: None,
                });
            }
            HitAction::OpenDeletePreset(name) => {
                self.modal = Some(Modal::DeletePreset(name));
            }
            HitAction::ConfirmDeletePreset(name) => {
                lock(&self.ctrl).delete_preset(&name);
                self.modal = None;
                self.tray_dirty = true;
            }
            HitAction::ApplyProfile(name) => {
                lock(&self.ctrl).apply_profile(&name);
                self.tray_dirty = true;
            }
            HitAction::OpenSaveProfile => {
                self.modal = Some(Modal::SaveProfile {
                    name: String::new(),
                    error: None,
                });
            }
            HitAction::OpenDeleteProfile(name) => {
                self.modal = Some(Modal::DeleteProfile(name));
            }
            HitAction::ConfirmDeleteProfile(name) => {
                lock(&self.ctrl).delete_profile(&name);
                self.modal = None;
                self.tray_dirty = true;
            }
            HitAction::SubmitModal => self.submit_modal(),
            HitAction::SetEqMode(mode) => {
                lock(&self.ctrl).set_mode(mode);
                if mode == EqMode::Simple {
                    self.selected_band = None;
                }
                self.tray_dirty = true;
            }
            HitAction::SetQuickGain(db) => {
                let max_gain = lock(&self.ctrl).settings.max_gain_db();
                lock(&self.ctrl).edit_sound(|s| s.gain_db = db.clamp(-30.0, max_gain));
                self.tray_dirty = true;
            }
            HitAction::AddEqPoint => {
                let mut added = None;
                lock(&self.ctrl).edit_sound(|s| {
                    if s.bands.len() < MAX_EQ_POINTS {
                        s.mode = EqMode::Equalizer;
                        let freqs = [120.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0];
                        let f = freqs
                            .into_iter()
                            .find(|cand| {
                                s.bands
                                    .iter()
                                    .all(|b| (b.frequency / cand - 1.0).abs() > 0.25)
                            })
                            .unwrap_or(1000.0);
                        s.bands.push(EqBand::peaking(f, 0.0, 1.0));
                        added = Some(s.bands.len() - 1);
                    }
                });
                if let Some(i) = added {
                    self.selected_band = Some(i);
                }
                self.tray_dirty = true;
            }
            HitAction::ClearEqPoints => {
                lock(&self.ctrl).edit_sound(|s| {
                    s.bands.clear();
                });
                self.selected_band = None;
                self.tray_dirty = true;
            }
            HitAction::DeleteEqPoint(idx) => {
                lock(&self.ctrl).edit_sound(|s| {
                    if idx < s.bands.len() {
                        s.bands.remove(idx);
                    }
                });
                self.selected_band = None;
                self.tray_dirty = true;
            }
            HitAction::SetBandType(idx, bt) => {
                lock(&self.ctrl).edit_sound(|s| {
                    if let Some(b) = s.bands.get_mut(idx) {
                        b.band_type = bt;
                        if !bt.has_gain() {
                            b.gain = 0.0;
                        }
                    }
                });
                self.tray_dirty = true;
            }
            HitAction::ToggleNoiseSuppression => {
                lock(&self.ctrl).edit_sound(|s| s.noise_suppression = !s.noise_suppression);
                self.tray_dirty = true;
            }
            HitAction::SetNoiseMethod(m) => {
                if m.available() {
                    lock(&self.ctrl).edit_sound(|s| s.suppression_method = m);
                    self.tray_dirty = true;
                }
            }
            HitAction::ToggleGate => {
                let mut saved_last = self.last_gate_db;
                lock(&self.ctrl).edit_sound(|s| {
                    if s.noise_gate_db > GATE_OFF_DB + 0.05 {
                        saved_last = s.noise_gate_db;
                        s.noise_gate_db = GATE_OFF_DB;
                    } else {
                        s.noise_gate_db = if saved_last > GATE_OFF_DB + 1.0 {
                            saved_last
                        } else {
                            -45.0
                        };
                    }
                });
                self.last_gate_db = saved_last;
                self.tray_dirty = true;
            }
            HitAction::ToggleCompressor => {
                lock(&self.ctrl).edit_sound(|s| s.compressor = !s.compressor);
                self.tray_dirty = true;
            }
            HitAction::ToggleUnlockLimit => {
                lock(&self.ctrl).edit_settings(|s| s.unlock_limit = !s.unlock_limit);
                self.tray_dirty = true;
            }
            HitAction::ToggleAutostart => {
                let target = !self.autostart;
                let minimized = lock(&self.ctrl).settings.start_minimized;
                match platform::set_autostart(target, minimized) {
                    Ok(()) => self.autostart = target,
                    Err(e) => self.push_toast(e, true),
                }
            }
            HitAction::ToggleStartMinimized => {
                let minimized = {
                    let mut c = lock(&self.ctrl);
                    let next = !c.settings.start_minimized;
                    c.edit_settings(|s| s.start_minimized = next);
                    next
                };
                if self.autostart {
                    let _ = platform::set_autostart(true, minimized);
                }
            }
            HitAction::ToggleCloseToTray => {
                lock(&self.ctrl).edit_settings(|s| s.close_to_tray = !s.close_to_tray);
            }
            HitAction::ToggleCheckUpdates => {
                lock(&self.ctrl).edit_settings(|s| s.check_updates = !s.check_updates);
            }
            HitAction::OpenConfigFolder => {
                let dir = lock(&self.ctrl).store.dir().to_path_buf();
                platform::open_path(&dir);
            }
            HitAction::CheckUpdatesNow => {
                let p = self.proxy.clone();
                update::check(
                    self.update.clone(),
                    Arc::new(move || {
                        let _ = p.send_event(AppUserEvent::StateChanged);
                    }),
                );
            }
            HitAction::QuitApp => {
                self.quit_requested = true;
            }
            HitAction::DismissToast(idx) => {
                if idx < self.toasts.len() {
                    self.toasts.remove(idx);
                }
            }
        }
        self.request_redraw();
    }

    fn submit_modal(&mut self) {
        let Some(modal) = self.modal.take() else {
            return;
        };
        match modal {
            Modal::SavePresetAs { name, .. } => {
                let res = lock(&self.ctrl).save_preset_as(&name);
                match res {
                    Ok(()) => {
                        self.push_toast(format!("Saved preset \"{}\".", name.trim()), false);
                        self.tray_dirty = true;
                    }
                    Err(error) => {
                        self.modal = Some(Modal::SavePresetAs {
                            name,
                            error: Some(error),
                        });
                    }
                }
            }
            Modal::RenamePreset { old, name, .. } => {
                let res = lock(&self.ctrl).rename_preset(&old, &name);
                match res {
                    Ok(()) => {
                        self.push_toast(format!("Renamed preset to \"{}\".", name.trim()), false);
                        self.tray_dirty = true;
                    }
                    Err(error) => {
                        self.modal = Some(Modal::RenamePreset {
                            old,
                            name,
                            error: Some(error),
                        });
                    }
                }
            }
            Modal::SaveProfile { name, .. } => {
                let res = lock(&self.ctrl).save_profile_as(&name);
                match res {
                    Ok(()) => {
                        self.push_toast(format!("Saved profile \"{}\".", name.trim()), false);
                        self.tray_dirty = true;
                    }
                    Err(error) => {
                        self.modal = Some(Modal::SaveProfile {
                            name,
                            error: Some(error),
                        });
                    }
                }
            }
            Modal::DeletePreset(name) => {
                lock(&self.ctrl).delete_preset(&name);
                self.tray_dirty = true;
            }
            Modal::DeleteProfile(name) => {
                lock(&self.ctrl).delete_profile(&name);
                self.tray_dirty = true;
            }
            Modal::SwitchPreset(id) => {
                lock(&self.ctrl).apply_preset(&id);
                self.selected_band = None;
                self.tray_dirty = true;
            }
            Modal::Settings => {}
        }
    }

    fn active_modal_input_mut(&mut self) -> Option<&mut String> {
        match self.modal.as_mut()? {
            Modal::SavePresetAs { name, error }
            | Modal::RenamePreset { name, error, .. }
            | Modal::SaveProfile { name, error } => {
                *error = None;
                Some(name)
            }
            _ => None,
        }
    }

    fn reset_slider(&mut self, kind: &SliderKind) {
        match *kind {
            SliderKind::MasterGain => lock(&self.ctrl).edit_sound(|s| s.gain_db = 0.0),
            SliderKind::SuppressionStrength => {
                lock(&self.ctrl).edit_sound(|s| s.suppression_strength = 1.0)
            }
            SliderKind::GateThreshold => {
                lock(&self.ctrl).edit_sound(|s| s.noise_gate_db = GATE_OFF_DB)
            }
            SliderKind::CompressorAmount => {
                lock(&self.ctrl).edit_sound(|s| s.compressor_amount = 0.5)
            }
            SliderKind::LimiterCeiling => {
                lock(&self.ctrl).edit_settings(|s| s.limiter_ceiling_db = -1.0)
            }
            SliderKind::BandFreq(idx) => lock(&self.ctrl).edit_sound(|s| {
                if let Some(b) = s.bands.get_mut(idx) {
                    b.frequency = 1000.0;
                }
            }),
            SliderKind::BandGain(idx) => lock(&self.ctrl).edit_sound(|s| {
                if let Some(b) = s.bands.get_mut(idx) {
                    b.gain = 0.0;
                }
            }),
            SliderKind::BandQ(idx) => lock(&self.ctrl).edit_sound(|s| {
                if let Some(b) = s.bands.get_mut(idx) {
                    b.q = 1.0;
                }
            }),
        }
        self.tray_dirty = true;
        self.request_redraw();
    }

    fn apply_drag(&mut self, px: f32, py: f32) {
        let Some(drag) = self.active_drag.clone() else {
            return;
        };
        match drag {
            ActiveDrag::Slider { kind, rect } => {
                let t = ((px - rect.x) / rect.w.max(1.0)).clamp(0.0, 1.0);
                let max_gain = lock(&self.ctrl).settings.max_gain_db();
                match kind {
                    SliderKind::MasterGain => {
                        let v = (-30.0 + t * (max_gain + 30.0)).round();
                        lock(&self.ctrl).edit_sound(|s| s.gain_db = v);
                    }
                    SliderKind::SuppressionStrength => {
                        lock(&self.ctrl)
                            .edit_sound(|s| s.suppression_strength = (t * 100.0).round() / 100.0);
                    }
                    SliderKind::GateThreshold => {
                        let v = (GATE_OFF_DB + t * (0.0 - GATE_OFF_DB)).round();
                        if v > GATE_OFF_DB + 0.05 {
                            self.last_gate_db = v;
                        }
                        lock(&self.ctrl).edit_sound(|s| s.noise_gate_db = v);
                    }
                    SliderKind::CompressorAmount => {
                        lock(&self.ctrl)
                            .edit_sound(|s| s.compressor_amount = (t * 100.0).round() / 100.0);
                    }
                    SliderKind::LimiterCeiling => {
                        let v = ((-12.0 + t * 11.9) * 10.0).round() / 10.0;
                        lock(&self.ctrl)
                            .edit_settings(|s| s.limiter_ceiling_db = v.clamp(-12.0, -0.1));
                    }
                    SliderKind::BandFreq(idx) => {
                        let f = F_MIN * (F_MAX / F_MIN).powf(t);
                        lock(&self.ctrl).edit_sound(|s| {
                            if let Some(b) = s.bands.get_mut(idx) {
                                b.frequency = f.clamp(F_MIN, F_MAX);
                            }
                        });
                    }
                    SliderKind::BandGain(idx) => {
                        let g =
                            ((-BAND_GAIN_LIMIT + t * BAND_GAIN_LIMIT * 2.0) * 2.0).round() / 2.0;
                        lock(&self.ctrl).edit_sound(|s| {
                            if let Some(b) = s.bands.get_mut(idx) {
                                b.gain = g.clamp(-BAND_GAIN_LIMIT, BAND_GAIN_LIMIT);
                            }
                        });
                    }
                    SliderKind::BandQ(idx) => {
                        let q = Q_MIN * (Q_MAX / Q_MIN).powf(t);
                        lock(&self.ctrl).edit_sound(|s| {
                            if let Some(b) = s.bands.get_mut(idx) {
                                b.q = q.clamp(Q_MIN, Q_MAX);
                            }
                        });
                    }
                }
                self.tray_dirty = true;
            }
            ActiveDrag::EqGainHandle { plot, lo, hi } => {
                let ax = GraphAxes { plot, lo, hi };
                let max_gain = lock(&self.ctrl).settings.max_gain_db();
                let db = (ax.db(py) * 2.0).round() / 2.0;
                lock(&self.ctrl).edit_sound(|s| s.gain_db = db.clamp(-30.0, max_gain));
                self.tray_dirty = true;
            }
            ActiveDrag::EqPoint { idx, plot, lo, hi } => {
                let ax = GraphAxes { plot, lo, hi };
                let freq = ax.freq(px);
                let total_db = ax.db(py);
                lock(&self.ctrl).edit_sound(|s| {
                    let master = s.gain_db;
                    if let Some(b) = s.bands.get_mut(idx) {
                        b.frequency = freq.clamp(F_MIN, F_MAX);
                        if b.band_type.has_gain() {
                            b.gain = ((total_db - master) * 2.0).round() / 2.0;
                            b.gain = b.gain.clamp(-BAND_GAIN_LIMIT, BAND_GAIN_LIMIT);
                        }
                    }
                });
                self.tray_dirty = true;
            }
        }
        self.request_redraw();
    }

    fn render(&mut self) {
        let Some(win) = &self.window else { return };
        let size = win.inner_size();
        let (Some(nw), Some(nh)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return;
        };

        self.prune_toasts();
        let snap = self.snapshot();
        let running = matches!(snap.status, EngineStatus::Running { .. });
        self.refresh_live_audio(running);

        let Some(mut surface) = self.surface.take() else {
            return;
        };
        if surface.resize(nw, nh).is_ok() {
            if let Ok(mut buffer) = surface.buffer_mut() {
                let w = size.width as f32;
                let h = size.height as f32;
                self.hits.clear();
                self.sliders.clear();
                self.point_hits.clear();
                self.gain_handle_hit = None;
                self.graph_axes = None;
                self.modal_card_rect = None;
                let t = self.tokens;

                let mut c = Canvas::new(&mut buffer, size.width as usize, size.height as usize);
                c.clear(t.bg_canvas);

                self.render_sidebar(&mut c, Rect::new(0.0, 0.0, SIDEBAR_W, h), &snap, &t);
                self.render_topbar(
                    &mut c,
                    Rect::new(SIDEBAR_W, 0.0, w - SIDEBAR_W, TOPBAR_H),
                    &snap,
                    &t,
                );

                let content = Rect::new(
                    SIDEBAR_W + 16.0,
                    TOPBAR_H + 10.0,
                    (w - SIDEBAR_W - 32.0).max(200.0),
                    (h - TOPBAR_H - DOCK_H - 20.0).max(200.0),
                );
                self.render_content(&mut c, content, &snap, &t);
                self.render_dock(
                    &mut c,
                    Rect::new(SIDEBAR_W, h - DOCK_H, w - SIDEBAR_W, DOCK_H),
                    &snap,
                    &t,
                );

                if let Some(modal) = self.modal.clone() {
                    self.render_modal(&mut c, w, h, &modal, &snap, &t);
                }
                if let Some((kind, anchor)) = self.dropdown.clone() {
                    self.render_dropdown(&mut c, w, h, &kind, anchor, &snap, &t);
                }
                self.render_toasts(&mut c, w, h, &t);

                let _ = buffer.present();
            }
        }
        self.surface = Some(surface);
        self.update_hover_cursor();

        let animating = running || self.meters.active();
        if !self.initial_trim_done || (self.was_animating && !animating) {
            self.initial_trim_done = true;
            platform::trim_working_set();
        }
        self.was_animating = animating;
    }

    fn render_sidebar(&mut self, c: &mut Canvas<'_>, area: Rect, snap: &Snapshot, t: &ThemeTokens) {
        c.fill_rect(area, t.bg_sidebar);
        c.fill_rect(
            Rect::new(area.right() - 1.0, area.y, 1.0, area.h),
            t.border_default,
        );

        // Brand mark + Dynamicx wordmark + version pill
        let badge = Rect::new(area.x + 14.0, area.y + 14.0, 34.0, 34.0);
        c.fill_rounded_rect(badge, 9.0, t.accent);
        draw_icon(c, badge.shrink(7.0), Icon::BrandWave, t.accent_fg);
        let dx = self.fonts.draw_text_centered_y(
            c,
            badge.right() + 9.0,
            badge.cy(),
            "Dynamic",
            16.0,
            true,
            t.text_primary,
        );
        self.fonts.draw_text_centered_y(
            c,
            badge.right() + 9.0 + dx,
            badge.cy(),
            "x",
            16.0,
            true,
            t.accent,
        );
        let ver = format!("v{}", update::current_version());
        let vw = self.fonts.measure(&ver, 9.5, false) + 10.0;
        let vrect = Rect::new(area.right() - vw - 10.0, badge.cy() - 9.0, vw, 18.0);
        c.fill_rounded_rect(vrect, 9.0, t.bg_control);
        self.fonts
            .draw_text_centered(c, vrect, &ver, 9.5, false, t.text_secondary);

        let footer_h = 52.0;
        let list_area = Rect::new(
            area.x,
            area.y + 64.0,
            area.w - 1.0,
            (area.h - 64.0 - footer_h).max(60.0),
        );
        let mut y = list_area.y - self.sidebar_scroll;

        c.with_clip(list_area, |c| {
            // Presets section header
            self.fonts.draw_text_centered_y(
                c,
                area.x + 14.0,
                y + 10.0,
                "VOICE PRESETS",
                10.0,
                true,
                t.text_secondary,
            );
            let save_btn = Rect::new(area.right() - 56.0, y, 44.0, 20.0);
            let save_hov = save_btn.contains(self.mouse_x, self.mouse_y)
                && list_area.contains(self.mouse_x, self.mouse_y);
            c.fill_rounded_rect(
                save_btn,
                6.0,
                if save_hov {
                    t.bg_control_hover
                } else {
                    t.bg_control
                },
            );
            self.fonts
                .draw_text_centered(c, save_btn, "+ Save", 9.5, true, t.text_primary);
            if list_area.contains(save_btn.cx(), save_btn.cy()) {
                self.hits.push(HitZone {
                    rect: save_btn,
                    action: HitAction::OpenSavePreset,
                });
            }
            y += 26.0;

            if snap.modified && snap.current_preset.is_some() {
                let rev = Rect::new(area.x + 10.0, y, area.w - 22.0, 24.0);
                let hov = rev.contains(self.mouse_x, self.mouse_y);
                c.fill_rounded_rect(rev, 6.0, if hov { t.warning_soft } else { t.bg_control });
                draw_icon(
                    c,
                    Rect::new(rev.x + 8.0, rev.cy() - 6.0, 12.0, 12.0),
                    Icon::Revert,
                    t.warning,
                );
                self.fonts.draw_text_centered_y(
                    c,
                    rev.x + 26.0,
                    rev.cy(),
                    "Revert unsaved changes",
                    10.0,
                    true,
                    t.warning,
                );
                self.hits.push(HitZone {
                    rect: rev,
                    action: HitAction::RevertPreset,
                });
                y += 30.0;
            }

            // Built-in presets
            for (bid, label, _) in builtin_presets() {
                let id = PresetId::Builtin(bid);
                let active = snap.current_preset.as_ref() == Some(&id);
                let row = Rect::new(area.x + 8.0, y, area.w - 18.0, 30.0);
                let display = if active && snap.modified {
                    format!("{label} *")
                } else {
                    label.into()
                };
                self.draw_sidebar_item(c, row, &display, active, Icon::Bookmark, t);
                if row.bottom() > list_area.y && row.y < list_area.bottom() {
                    self.hits.push(HitZone {
                        rect: row,
                        action: HitAction::ApplyPreset(id),
                    });
                }
                y += 32.0;
            }

            // User presets
            for p in &snap.presets {
                let id = PresetId::User(p.name.clone());
                let active = snap.current_preset.as_ref() == Some(&id);
                let row = Rect::new(area.x + 8.0, y, area.w - 18.0, 30.0);
                let hovered = row.contains(self.mouse_x, self.mouse_y)
                    && list_area.contains(self.mouse_x, self.mouse_y);
                let display = if active && snap.modified {
                    format!("{} *", p.name)
                } else {
                    p.name.clone()
                };
                let text_w = if hovered { row.w - 68.0 } else { row.w - 34.0 };
                c.fill_rounded_rect(
                    row,
                    7.0,
                    if active {
                        t.accent_soft
                    } else if hovered {
                        t.bg_elevated
                    } else {
                        Color::TRANSPARENT
                    },
                );
                if active {
                    c.fill_rounded_rect(
                        Rect::new(row.x, row.y + 6.0, 3.0, row.h - 12.0),
                        1.5,
                        t.accent,
                    );
                }
                draw_icon(
                    c,
                    Rect::new(row.x + 10.0, row.cy() - 6.0, 12.0, 12.0),
                    Icon::Sliders,
                    if active { t.accent } else { t.text_secondary },
                );
                self.fonts.draw_text_ellipsis_centered_y(
                    c,
                    row.x + 28.0,
                    row.cy(),
                    text_w,
                    &display,
                    11.5,
                    active,
                    if active {
                        t.text_primary
                    } else {
                        t.text_secondary
                    },
                );
                if row.bottom() > list_area.y && row.y < list_area.bottom() {
                    if hovered {
                        let edit_r = Rect::new(row.right() - 42.0, row.cy() - 9.0, 18.0, 18.0);
                        let del_r = Rect::new(row.right() - 21.0, row.cy() - 9.0, 18.0, 18.0);
                        draw_icon(c, edit_r.shrink(3.5), Icon::Edit, t.text_secondary);
                        draw_icon(c, del_r.shrink(3.5), Icon::Trash, t.danger);
                        self.hits.push(HitZone {
                            rect: Rect::new(row.x, row.y, row.w - 44.0, row.h),
                            action: HitAction::ApplyPreset(id),
                        });
                        self.hits.push(HitZone {
                            rect: edit_r,
                            action: HitAction::OpenRenamePreset(p.name.clone()),
                        });
                        self.hits.push(HitZone {
                            rect: del_r,
                            action: HitAction::OpenDeletePreset(p.name.clone()),
                        });
                    } else {
                        self.hits.push(HitZone {
                            rect: row,
                            action: HitAction::ApplyPreset(id),
                        });
                    }
                }
                y += 32.0;
            }

            // Device profiles section
            y += 14.0;
            self.fonts.draw_text_centered_y(
                c,
                area.x + 14.0,
                y + 10.0,
                "DEVICE PROFILES",
                10.0,
                true,
                t.text_secondary,
            );
            let prof_btn = Rect::new(area.right() - 56.0, y, 44.0, 20.0);
            let prof_hov = prof_btn.contains(self.mouse_x, self.mouse_y)
                && list_area.contains(self.mouse_x, self.mouse_y);
            c.fill_rounded_rect(
                prof_btn,
                6.0,
                if prof_hov {
                    t.bg_control_hover
                } else {
                    t.bg_control
                },
            );
            self.fonts
                .draw_text_centered(c, prof_btn, "+ Save", 9.5, true, t.text_primary);
            if list_area.contains(prof_btn.cx(), prof_btn.cy()) {
                self.hits.push(HitZone {
                    rect: prof_btn,
                    action: HitAction::OpenSaveProfile,
                });
            }
            y += 26.0;

            if snap.profiles.is_empty() {
                self.fonts.draw_text_centered_y(
                    c,
                    area.x + 14.0,
                    y + 10.0,
                    "No saved device pairs",
                    10.5,
                    false,
                    t.text_secondary.with_alpha(150),
                );
                y += 22.0;
            } else {
                for prof in &snap.profiles {
                    let active = snap.active_profile.as_deref() == Some(prof.name.as_str());
                    let row = Rect::new(area.x + 8.0, y, area.w - 18.0, 30.0);
                    let hovered = row.contains(self.mouse_x, self.mouse_y)
                        && list_area.contains(self.mouse_x, self.mouse_y);
                    c.fill_rounded_rect(
                        row,
                        7.0,
                        if active {
                            t.positive_soft
                        } else if hovered {
                            t.bg_elevated
                        } else {
                            Color::TRANSPARENT
                        },
                    );
                    draw_icon(
                        c,
                        Rect::new(row.x + 10.0, row.cy() - 6.0, 12.0, 12.0),
                        Icon::Headphones,
                        if active { t.positive } else { t.text_secondary },
                    );
                    let max_tw = if hovered { row.w - 50.0 } else { row.w - 34.0 };
                    self.fonts.draw_text_ellipsis_centered_y(
                        c,
                        row.x + 28.0,
                        row.cy(),
                        max_tw,
                        &prof.name,
                        11.5,
                        active,
                        if active {
                            t.text_primary
                        } else {
                            t.text_secondary
                        },
                    );
                    if row.bottom() > list_area.y && row.y < list_area.bottom() {
                        if hovered {
                            let del_r = Rect::new(row.right() - 22.0, row.cy() - 9.0, 18.0, 18.0);
                            draw_icon(c, del_r.shrink(3.5), Icon::Trash, t.danger);
                            self.hits.push(HitZone {
                                rect: Rect::new(row.x, row.y, row.w - 24.0, row.h),
                                action: HitAction::ApplyProfile(prof.name.clone()),
                            });
                            self.hits.push(HitZone {
                                rect: del_r,
                                action: HitAction::OpenDeleteProfile(prof.name.clone()),
                            });
                        } else {
                            self.hits.push(HitZone {
                                rect: row,
                                action: HitAction::ApplyProfile(prof.name.clone()),
                            });
                        }
                    }
                    y += 32.0;
                }
            }
        });

        let content_h = (y + self.sidebar_scroll) - list_area.y + 8.0;
        self.sidebar_max_scroll = (content_h - list_area.h).max(0.0);
        self.sidebar_scroll = self.sidebar_scroll.clamp(0.0, self.sidebar_max_scroll);

        // Compact single-row sidebar footer: Theme picker + Settings
        let fy = area.bottom() - footer_h;
        c.fill_rect(Rect::new(area.x, fy, area.w - 1.0, 1.0), t.border_default);

        let gap = 6.0;
        let inner_w = area.w - 22.0 - gap;
        let theme_w = (inner_w * 0.58).round();
        let set_w = inner_w - theme_w;
        let theme_btn = Rect::new(area.x + 10.0, fy + 10.0, theme_w, 32.0);
        let th_hov = theme_btn.contains(self.mouse_x, self.mouse_y);
        c.fill_rounded_rect(
            theme_btn,
            8.0,
            if th_hov {
                t.bg_control_hover
            } else {
                t.bg_control
            },
        );
        c.stroke_rounded_rect(theme_btn, 8.0, 1.0, t.border_default);
        c.fill_circle(theme_btn.x + 13.0, theme_btn.cy(), 4.5, t.accent);
        self.fonts.draw_text_ellipsis_centered_y(
            c,
            theme_btn.x + 23.0,
            theme_btn.cy(),
            theme_btn.w - 38.0,
            self.theme_id.label(),
            10.0,
            false,
            t.text_primary,
        );
        draw_icon(
            c,
            Rect::new(theme_btn.right() - 15.0, theme_btn.cy() - 4.0, 8.0, 8.0),
            Icon::ChevronDown,
            t.text_secondary,
        );
        self.hits.push(HitZone {
            rect: theme_btn,
            action: HitAction::OpenDropdown(DropdownKind::Theme, theme_btn),
        });

        let set_btn = Rect::new(theme_btn.right() + gap, fy + 10.0, set_w, 32.0);
        let s_hov = set_btn.contains(self.mouse_x, self.mouse_y);
        c.fill_rounded_rect(
            set_btn,
            8.0,
            if s_hov {
                t.bg_control_hover
            } else {
                t.bg_control
            },
        );
        c.stroke_rounded_rect(set_btn, 8.0, 1.0, t.border_default);
        draw_icon(
            c,
            Rect::new(set_btn.x + 10.0, set_btn.cy() - 6.0, 12.0, 12.0),
            Icon::Settings,
            t.text_secondary,
        );
        self.fonts.draw_text_centered_y(
            c,
            set_btn.x + 26.0,
            set_btn.cy(),
            "Settings",
            10.5,
            true,
            t.text_primary,
        );
        self.hits.push(HitZone {
            rect: set_btn,
            action: HitAction::OpenSettings,
        });
    }

    fn draw_sidebar_item(
        &mut self,
        c: &mut Canvas<'_>,
        row: Rect,
        label: &str,
        active: bool,
        icon: Icon,
        t: &ThemeTokens,
    ) {
        let hovered = row.contains(self.mouse_x, self.mouse_y);
        c.fill_rounded_rect(
            row,
            7.0,
            if active {
                t.accent_soft
            } else if hovered {
                t.bg_elevated
            } else {
                Color::TRANSPARENT
            },
        );
        if active {
            c.fill_rounded_rect(
                Rect::new(row.x, row.y + 6.0, 3.0, row.h - 12.0),
                1.5,
                t.accent,
            );
        }
        draw_icon(
            c,
            Rect::new(row.x + 10.0, row.cy() - 6.0, 12.0, 12.0),
            icon,
            if active { t.accent } else { t.text_secondary },
        );
        self.fonts.draw_text_ellipsis_centered_y(
            c,
            row.x + 28.0,
            row.cy(),
            row.w - 36.0,
            label,
            11.5,
            active,
            if active {
                t.text_primary
            } else {
                t.text_secondary
            },
        );
    }

    fn render_topbar(&mut self, c: &mut Canvas<'_>, area: Rect, snap: &Snapshot, t: &ThemeTokens) {
        c.fill_rect(area, t.bg_sidebar);
        c.fill_rect(
            Rect::new(area.x, area.bottom() - 1.0, area.w, 1.0),
            t.border_default,
        );

        // Right-side controls: BOOST pill, optional Update pill, Status chip
        let mut right_x = area.right() - 16.0;
        let boost_on = snap.settings.boost_enabled;
        let boost_r = Rect::new(right_x - 108.0, area.cy() - 17.0, 108.0, 34.0);
        if boost_on {
            c.draw_soft_glow(boost_r, 17.0, t.positive.with_alpha(55), 5.0);
        }
        c.fill_rounded_rect(
            boost_r,
            17.0,
            if boost_on { t.positive } else { t.bg_control },
        );
        c.stroke_rounded_rect(
            boost_r,
            17.0,
            1.0,
            if boost_on {
                t.positive
            } else {
                t.border_strong
            },
        );
        let bfg = if boost_on {
            Color::rgb(0x07, 0x1A, 0x0E)
        } else {
            t.text_secondary
        };
        draw_icon(
            c,
            Rect::new(boost_r.x + 13.0, boost_r.cy() - 6.5, 13.0, 13.0),
            Icon::Power,
            bfg,
        );
        self.fonts.draw_text_centered_y(
            c,
            boost_r.x + 31.0,
            boost_r.cy(),
            if boost_on { "BOOST ON" } else { "BOOST OFF" },
            10.5,
            true,
            bfg,
        );
        self.hits.push(HitZone {
            rect: boost_r,
            action: HitAction::ToggleBoost,
        });
        right_x = boost_r.x - 10.0;

        let upd = self.update.lock().unwrap().clone();
        if let UpdateState::Available(ver) = upd {
            let lbl = format!("Update v{ver}");
            let uw = self.fonts.measure(&lbl, 10.0, true) + 28.0;
            let ur = Rect::new(right_x - uw, area.cy() - 14.0, uw, 28.0);
            c.fill_rounded_rect(ur, 14.0, t.accent_soft);
            c.stroke_rounded_rect(ur, 14.0, 1.0, t.accent);
            draw_icon(
                c,
                Rect::new(ur.x + 9.0, ur.cy() - 5.0, 10.0, 10.0),
                Icon::ExternalLink,
                t.accent,
            );
            self.fonts
                .draw_text_centered_y(c, ur.x + 23.0, ur.cy(), &lbl, 10.0, true, t.accent);
            self.hits.push(HitZone {
                rect: ur,
                action: HitAction::OpenUpdateUrl,
            });
            right_x = ur.x - 10.0;
        }

        // Status chip
        let (dot_col, chip_bg, status_txt) = match &snap.status {
            EngineStatus::Running {
                input_rate,
                latency_ms,
                ..
            } if snap.settings.boost_enabled => (
                t.positive,
                t.positive_soft,
                format!("Active · {} kHz · {latency_ms:.0} ms", input_rate / 1000),
            ),
            EngineStatus::Running { .. } => (t.warning, t.warning_soft, "Bypassed".into()),
            EngineStatus::MissingDevice { .. } => {
                (t.danger, t.danger_soft, "Device missing".into())
            }
            EngineStatus::Error(_) => (t.danger, t.danger_soft, "Audio error".into()),
            EngineStatus::Starting => (t.warning, t.warning_soft, "Starting...".into()),
            EngineStatus::Idle => (t.warning, t.warning_soft, "Choose output".into()),
        };
        let chip_w = (self.fonts.measure(&status_txt, 10.0, true) + 28.0).clamp(100.0, 174.0);
        let chip = Rect::new(right_x - chip_w, area.cy() - 14.0, chip_w, 28.0);
        c.fill_rounded_rect(chip, 14.0, chip_bg);
        c.stroke_rounded_rect(chip, 14.0, 1.0, dot_col.with_alpha(65));
        c.fill_circle(chip.x + 12.0, chip.cy(), 3.8, dot_col);
        self.fonts.draw_text_ellipsis_centered_y(
            c,
            chip.x + 22.0,
            chip.cy(),
            chip.w - 30.0,
            &status_txt,
            10.0,
            true,
            dot_col,
        );
        right_x = chip.x - 12.0;

        // Guided MIC -> OUTPUT routing flow on left/center
        let dev_x = area.x + 16.0;
        let refresh_sz = 30.0;
        let arrow_w = 22.0;
        let avail = (right_x - dev_x - refresh_sz - 8.0 - arrow_w).max(160.0);
        let dd_w = (avail * 0.5).clamp(80.0, 210.0);
        let dd_y = area.y + 24.0;
        let dd_h = 30.0;

        let in_r = Rect::new(dev_x, dd_y, dd_w, dd_h);
        let out_r = Rect::new(in_r.right() + arrow_w, dd_y, dd_w, dd_h);
        let refresh_r = Rect::new(out_r.right() + 8.0, dd_y, refresh_sz, dd_h);

        self.fonts.draw_text_centered_y(
            c,
            in_r.x + 2.0,
            area.y + 14.0,
            "MIC",
            8.5,
            true,
            t.text_secondary,
        );
        self.fonts.draw_text_centered_y(
            c,
            out_r.x + 2.0,
            area.y + 14.0,
            "OUTPUT",
            8.5,
            true,
            if snap.settings.output_device_id.is_empty() {
                t.warning
            } else {
                t.text_secondary
            },
        );

        let in_lbl = device_label(
            &snap.devices.inputs,
            snap.devices.default_input.as_deref(),
            &snap.settings.input_device_id,
            &snap.settings.input_device_name,
        );
        let out_missing = snap.settings.output_device_id.is_empty();
        let out_lbl = if out_missing {
            "Select virtual mic (VB-CABLE)...".into()
        } else {
            device_label(
                &snap.devices.outputs,
                snap.devices.default_output.as_deref(),
                &snap.settings.output_device_id,
                &snap.settings.output_device_name,
            )
        };

        self.draw_device_button(c, in_r, Icon::Mic, &in_lbl, false, t);
        self.hits.push(HitZone {
            rect: in_r,
            action: HitAction::OpenDropdown(DropdownKind::InputDevice, in_r),
        });

        // Crisp arrow connecting MIC -> OUTPUT
        let ax = in_r.right() + arrow_w * 0.5;
        let ay = in_r.cy();
        c.draw_line_aa(ax - 5.0, ay, ax + 5.0, ay, 1.4, t.text_secondary);
        c.draw_line_aa(ax + 1.5, ay - 3.5, ax + 5.0, ay, 1.4, t.text_secondary);
        c.draw_line_aa(ax + 1.5, ay + 3.5, ax + 5.0, ay, 1.4, t.text_secondary);

        self.draw_device_button(c, out_r, Icon::Headphones, &out_lbl, out_missing, t);
        self.hits.push(HitZone {
            rect: out_r,
            action: HitAction::OpenDropdown(DropdownKind::OutputDevice, out_r),
        });

        let rhov = refresh_r.contains(self.mouse_x, self.mouse_y);
        c.fill_rounded_rect(
            refresh_r,
            8.0,
            if rhov {
                t.bg_control_hover
            } else {
                t.bg_control
            },
        );
        c.stroke_rounded_rect(refresh_r, 8.0, 1.0, t.border_default);
        draw_icon(
            c,
            refresh_r.shrink(8.5),
            Icon::Refresh,
            if rhov {
                t.text_primary
            } else {
                t.text_secondary
            },
        );
        self.hits.push(HitZone {
            rect: refresh_r,
            action: HitAction::RefreshDevices,
        });
    }

    fn draw_device_button(
        &mut self,
        c: &mut Canvas<'_>,
        rect: Rect,
        icon: Icon,
        label: &str,
        highlight_warn: bool,
        t: &ThemeTokens,
    ) {
        let hov = rect.contains(self.mouse_x, self.mouse_y);
        c.fill_rounded_rect(
            rect,
            8.0,
            if hov {
                t.bg_control_hover
            } else {
                t.bg_control
            },
        );
        c.stroke_rounded_rect(
            rect,
            8.0,
            1.0,
            if highlight_warn {
                t.warning
            } else {
                t.border_default
            },
        );
        draw_icon(
            c,
            Rect::new(rect.x + 9.0, rect.cy() - 5.5, 11.0, 11.0),
            icon,
            if highlight_warn { t.warning } else { t.accent },
        );
        self.fonts.draw_text_ellipsis_centered_y(
            c,
            rect.x + 25.0,
            rect.cy(),
            rect.w - 44.0,
            label,
            10.5,
            false,
            if highlight_warn {
                t.warning
            } else {
                t.text_primary
            },
        );
        draw_icon(
            c,
            Rect::new(rect.right() - 16.0, rect.cy() - 4.0, 8.0, 8.0),
            Icon::ChevronDown,
            t.text_secondary,
        );
    }

    fn render_content(&mut self, c: &mut Canvas<'_>, area: Rect, snap: &Snapshot, t: &ThemeTokens) {
        let cards_h = 162.0;
        let gap = 12.0;
        let eq_h = (area.h - cards_h - gap).max(200.0);
        let eq_card = Rect::new(area.x, area.y, area.w, eq_h);
        self.render_eq_card(c, eq_card, snap, t);

        let row_y = eq_card.bottom() + gap;
        let col_w = (area.w - gap * 2.0) / 3.0;
        self.render_ns_card(c, Rect::new(area.x, row_y, col_w, cards_h), snap, t);
        self.render_gate_card(
            c,
            Rect::new(area.x + col_w + gap, row_y, col_w, cards_h),
            snap,
            t,
        );
        self.render_comp_card(
            c,
            Rect::new(area.x + (col_w + gap) * 2.0, row_y, col_w, cards_h),
            snap,
            t,
        );
    }

    fn render_eq_card(&mut self, c: &mut Canvas<'_>, card: Rect, snap: &Snapshot, t: &ThemeTokens) {
        c.fill_rounded_rect(card, 12.0, t.bg_surface);
        c.stroke_rounded_rect(card, 12.0, 1.0, t.border_default);

        let sound = &snap.settings.sound;
        let eq_mode = sound.mode == EqMode::Equalizer;
        let max_gain = snap.settings.max_gain_db();

        // Header toolbar: title, Simple|Equalizer, gain readout, slider, quick gain chips
        let hy = card.y + 26.0;
        let show_title = card.w >= 760.0;
        let mut x = card.x + 16.0;
        if show_title {
            let tw = self.fonts.draw_text_centered_y(
                c,
                x,
                hy,
                "Mic Volume & Voice Tone",
                13.5,
                true,
                t.text_primary,
            );
            x += tw + 16.0;
        }

        let seg = Rect::new(x, hy - 14.0, 140.0, 28.0);
        c.fill_rounded_rect(seg, 8.0, t.bg_control);
        let s_btn = Rect::new(seg.x + 2.0, seg.y + 2.0, 66.0, 24.0);
        let e_btn = Rect::new(seg.x + 70.0, seg.y + 2.0, 68.0, 24.0);
        let s_hov = s_btn.contains(self.mouse_x, self.mouse_y);
        let e_hov = e_btn.contains(self.mouse_x, self.mouse_y);
        c.fill_rounded_rect(
            s_btn,
            6.0,
            if !eq_mode {
                t.accent
            } else if s_hov {
                t.bg_control_hover
            } else {
                Color::TRANSPARENT
            },
        );
        c.fill_rounded_rect(
            e_btn,
            6.0,
            if eq_mode {
                t.accent
            } else if e_hov {
                t.bg_control_hover
            } else {
                Color::TRANSPARENT
            },
        );
        self.fonts.draw_text_centered(
            c,
            s_btn,
            "Simple",
            10.0,
            true,
            if !eq_mode {
                t.accent_fg
            } else if s_hov {
                t.text_primary
            } else {
                t.text_secondary
            },
        );
        self.fonts.draw_text_centered(
            c,
            e_btn,
            "Equalizer",
            10.0,
            true,
            if eq_mode {
                t.accent_fg
            } else if e_hov {
                t.text_primary
            } else {
                t.text_secondary
            },
        );
        self.hits.push(HitZone {
            rect: s_btn,
            action: HitAction::SetEqMode(EqMode::Simple),
        });
        self.hits.push(HitZone {
            rect: e_btn,
            action: HitAction::SetEqMode(EqMode::Equalizer),
        });

        // Quick gain preset chips on the right
        let chips = [0.0_f32, 6.0, 12.0, 18.0, 24.0];
        let chip_w = 34.0;
        let chip_gap = 4.0;
        let chips_total_w = chips.len() as f32 * chip_w + (chips.len() as f32 - 1.0) * chip_gap;
        let show_chips = card.w >= 640.0;
        let right_limit = if show_chips {
            let mut cx = card.right() - 16.0 - chips_total_w;
            for &g in &chips {
                let cr = Rect::new(cx, hy - 12.0, chip_w, 24.0);
                let active = (sound.gain_db - g).abs() < 0.25;
                let hov = cr.contains(self.mouse_x, self.mouse_y);
                c.fill_rounded_rect(
                    cr,
                    6.0,
                    if active {
                        t.accent_soft
                    } else if hov {
                        t.bg_control_hover
                    } else {
                        t.bg_control
                    },
                );
                if active {
                    c.stroke_rounded_rect(cr, 6.0, 1.0, t.accent);
                }
                let lbl = if g == 0.0 {
                    "0".into()
                } else {
                    format!("+{}", g as i32)
                };
                self.fonts.draw_text_centered(
                    c,
                    cr,
                    &lbl,
                    9.5,
                    true,
                    if active {
                        t.accent
                    } else if hov {
                        t.text_primary
                    } else {
                        t.text_secondary
                    },
                );
                self.hits.push(HitZone {
                    rect: cr,
                    action: HitAction::SetQuickGain(g),
                });
                cx += chip_w + chip_gap;
            }
            card.right() - 28.0 - chips_total_w
        } else {
            card.right() - 16.0
        };

        // Master gain readout & slider between segmented toggle and quick chips
        let val_x = seg.right() + 14.0;
        let val_txt = format_db(sound.gain_db);
        self.fonts.draw_text_centered_y(
            c,
            val_x,
            hy,
            &val_txt,
            13.5,
            true,
            if snap.settings.boost_enabled {
                t.text_primary
            } else {
                t.text_secondary
            },
        );
        let sl_x = val_x + 70.0;
        let sl_w = (right_limit - sl_x).max(52.0);
        let sl_r = Rect::new(sl_x, hy - 10.0, sl_w, 20.0);
        let norm = ((sound.gain_db + 30.0) / (max_gain + 30.0)).clamp(0.0, 1.0);
        self.draw_slider(
            c,
            sl_r,
            norm,
            if snap.settings.boost_enabled {
                t.accent
            } else {
                t.bar_idle
            },
            &SliderKind::MasterGain,
            t,
        );
        self.sliders.push(SliderZone {
            rect: sl_r,
            kind: SliderKind::MasterGain,
        });

        // Inspector strip (visible when in Equalizer mode with a selected point)
        let selected = if eq_mode {
            self.selected_band.filter(|&i| i < sound.bands.len())
        } else {
            None
        };
        let inspector_h = if selected.is_some() { 48.0 } else { 0.0 };

        let graph_rect = Rect::new(
            card.x + 14.0,
            card.y + 52.0,
            card.w - 28.0,
            (card.h - 66.0 - inspector_h).max(100.0),
        );
        self.render_eq_graph(c, graph_rect, snap, selected, t);

        if let Some(idx) = selected {
            let insp = Rect::new(
                card.x + 14.0,
                graph_rect.bottom() + 8.0,
                card.w - 28.0,
                40.0,
            );
            self.render_band_inspector(c, insp, idx, &sound.bands[idx], t);
        }
    }

    fn render_eq_graph(
        &mut self,
        c: &mut Canvas<'_>,
        rect: Rect,
        snap: &Snapshot,
        selected: Option<usize>,
        t: &ThemeTokens,
    ) {
        c.fill_rounded_rect(rect, 9.0, t.bg_canvas);
        c.stroke_rounded_rect(rect, 9.0, 1.0, t.border_default);

        let sound = &snap.settings.sound;
        let eq_mode = sound.mode == EqMode::Equalizer;
        let (lo, hi) = Self::compute_graph_range(sound);
        let ax = GraphAxes {
            plot: Rect::new(
                rect.x + 40.0,
                rect.y + 24.0,
                (rect.w - 54.0).max(60.0),
                (rect.h - 44.0).max(50.0),
            ),
            lo,
            hi,
        };
        self.graph_axes = Some(GraphAxes {
            plot: ax.plot,
            lo,
            hi,
        });

        // Friendly frequency zone labels along the top strip
        for (label, freq) in [
            ("Bass", 50.0_f32),
            ("Warmth", 200.0),
            ("Voice", 800.0),
            ("Presence", 3200.0),
            ("Air", 11_500.0),
        ] {
            let zx = ax.x(freq);
            let zw = self.fonts.measure(label, 9.5, false);
            self.fonts.draw_text_centered_y(
                c,
                (zx - zw * 0.5).clamp(ax.plot.x, ax.plot.right() - zw),
                rect.y + 12.0,
                label,
                9.5,
                false,
                t.text_secondary,
            );
        }

        // Compact + Add / Clear controls inside graph top-right in Equalizer mode
        if eq_mode {
            let clr_r = Rect::new(rect.right() - 56.0, rect.y + 4.0, 46.0, 18.0);
            let add_r = Rect::new(clr_r.x - 56.0, rect.y + 4.0, 52.0, 18.0);
            let ahov = add_r.contains(self.mouse_x, self.mouse_y);
            let chov = clr_r.contains(self.mouse_x, self.mouse_y);
            c.fill_rounded_rect(
                add_r,
                5.0,
                if ahov {
                    t.bg_control_hover
                } else {
                    t.bg_control
                },
            );
            self.fonts
                .draw_text_centered(c, add_r, "+ Add", 9.0, true, t.accent);
            c.fill_rounded_rect(clr_r, 5.0, if chov { t.danger_soft } else { t.bg_control });
            self.fonts.draw_text_centered(
                c,
                clr_r,
                "Clear",
                9.0,
                true,
                if chov { t.danger } else { t.text_secondary },
            );
            self.hits.push(HitZone {
                rect: add_r,
                action: HitAction::AddEqPoint,
            });
            self.hits.push(HitZone {
                rect: clr_r,
                action: HitAction::ClearEqPoints,
            });
        }

        // Frequency grid & labels
        for f in [
            20.0_f32, 50.0, 100.0, 200.0, 500.0, 1000.0, 2000.0, 5000.0, 10_000.0, 20_000.0,
        ] {
            let x = ax.x(f);
            c.fill_rect(
                Rect::new(x.round(), ax.plot.y, 1.0, ax.plot.h),
                t.border_default.with_alpha(130),
            );
            let lbl = if f >= 1000.0 {
                format!("{}k", (f / 1000.0) as i32)
            } else {
                format!("{}", f as i32)
            };
            let lw = self.fonts.measure(&lbl, 9.0, false);
            self.fonts.draw_text_centered_y(
                c,
                (x - lw * 0.5).round(),
                ax.plot.bottom() + 9.0,
                &lbl,
                9.0,
                false,
                t.text_secondary,
            );
        }

        // dB grid & labels
        let step = if hi - lo > 60.0 { 12.0 } else { 6.0 };
        let mut db = (lo / step).ceil() * step;
        while db <= hi + 0.01 {
            let y = ax.y(db);
            let zero = db.abs() < 0.01;
            let col = if zero {
                t.border_strong
            } else {
                t.border_default.with_alpha(120)
            };
            c.fill_rect(Rect::new(ax.plot.x, y.round(), ax.plot.w, 1.0), col);
            let lbl = format!("{db:+.0}");
            self.fonts.draw_text_right_centered_y(
                c,
                ax.plot.x - 6.0,
                y,
                &lbl,
                9.0,
                false,
                if zero {
                    t.text_primary
                } else {
                    t.text_secondary
                },
            );
            db += step;
        }

        c.with_clip(ax.plot, |c| {
            // Clean rounded vertical RTA spectrum bars (-90..0 dBFS)
            if matches!(snap.status, EngineStatus::Running { .. }) {
                let num_bars = (ax.plot.w / 10.0).floor().clamp(32.0, 68.0) as usize;
                let step_w = ax.plot.w / num_bars as f32;
                let bar_w = (step_w - 3.0).max(3.0);
                let spec_len = self.spectrum_smooth.len();
                let bar_col = t.accent.with_alpha(52);
                for bi in 0..num_bars {
                    let x0 = ax.plot.x + bi as f32 * step_w + 1.5;
                    let f0 = ax.freq(x0);
                    let f1 = ax.freq(x0 + bar_w);
                    let i0 = ((f0 / (SAMPLE_RATE as f32 * 0.5)) * spec_len as f32) as usize;
                    let i1 = (((f1 / (SAMPLE_RATE as f32 * 0.5)) * spec_len as f32) as usize)
                        .max(i0 + 1);
                    let mut peak_db = -120.0_f32;
                    for &s in self
                        .spectrum_smooth
                        .iter()
                        .take(i1.min(spec_len))
                        .skip(i0.min(spec_len - 1))
                    {
                        peak_db = peak_db.max(s);
                    }
                    let norm = ((peak_db + 90.0) / 90.0).clamp(0.0, 1.0);
                    if norm > 0.03 {
                        let bh = (norm * ax.plot.h).max(3.0);
                        c.fill_rounded_rect(
                            Rect::new(x0, ax.plot.bottom() - bh, bar_w, bh),
                            2.0,
                            bar_col,
                        );
                    }
                }
            }

            // Subtle dashed horizontal reference line at master gain
            let ref_y = ax
                .y(sound.gain_db)
                .clamp(ax.plot.y + 1.0, ax.plot.bottom() - 1.0);
            c.draw_dashed_hline(
                ax.plot.x,
                ax.plot.right(),
                ref_y,
                5.0,
                4.0,
                t.accent.with_alpha(90),
            );

            // Real biquad response curve
            let bands = sound.active_bands();
            let curve_col = if snap.settings.boost_enabled {
                t.accent
            } else {
                t.text_secondary
            };
            let fill_top = curve_col.with_alpha(if snap.settings.boost_enabled { 64 } else { 22 });
            let fill_bot = curve_col.with_alpha(5);
            let zero_y = ax.y(0.0).clamp(ax.plot.y, ax.plot.bottom()).round() as i32;

            let samples = (ax.plot.w / 3.0).ceil().max(64.0) as usize;
            let mut prev: Option<(f32, f32)> = None;
            for i in 0..=samples {
                let frac = i as f32 / samples as f32;
                let x = ax.plot.x + frac * ax.plot.w;
                let f = F_MIN * (F_MAX / F_MIN).powf(frac);
                let resp_db =
                    sound.gain_db + eq_response_db(bands, f as f64, SAMPLE_RATE as f64) as f32;
                let y = ax.y(resp_db.clamp(lo - 20.0, hi + 20.0));
                if let Some((px, py)) = prev {
                    let ix0 = px.floor() as i32;
                    let ix1 = x.ceil() as i32;
                    let span = (ix1 - ix0).max(1) as f32;
                    for ix in ix0..ix1 {
                        let st = (ix - ix0) as f32 / span;
                        let sy = (py + (y - py) * st)
                            .clamp(ax.plot.y, ax.plot.bottom())
                            .round() as i32;
                        c.fill_vertical_gradient_col(ix, sy, zero_y, fill_top, fill_bot);
                    }
                    c.draw_line_aa(px, py, x, y, 2.3, curve_col);
                }
                prev = Some((x, y));
            }
        });

        let gain_line_y = ax
            .y(sound.gain_db)
            .clamp(ax.plot.y + 9.0, ax.plot.bottom() - 9.0);

        // Calm empty-state prompt when in Equalizer mode with 0 bands
        if eq_mode && sound.bands.is_empty() {
            let hint = "Double-click anywhere on the graph to add a tone point";
            let hw = self.fonts.measure(hint, 10.0, false) + 20.0;
            let pill = Rect::new(ax.plot.cx() - hw * 0.5, ax.plot.bottom() - 28.0, hw, 22.0);
            c.fill_rounded_rect(pill, 11.0, t.bg_elevated.with_alpha(220));
            self.fonts
                .draw_text_centered(c, pill, hint, 10.0, false, t.text_secondary);
        }

        // Draggable left-edge GAIN pill handle
        let handle = Rect::new(ax.plot.x + 6.0, gain_line_y - 9.0, 42.0, 18.0);
        let drag_gain = matches!(self.active_drag, Some(ActiveDrag::EqGainHandle { .. }));
        let h_active = handle.contains(self.mouse_x, self.mouse_y) || drag_gain;
        c.fill_rounded_rect(
            handle,
            9.0,
            if h_active {
                t.accent
            } else {
                t.accent.with_alpha(215)
            },
        );
        self.fonts
            .draw_text_centered(c, handle, "GAIN", 9.0, true, t.accent_fg);
        self.gain_handle_hit = Some(handle);

        // EQ band nodes (Equalizer mode) + floating tooltip pill
        let mut tooltip: Option<(f32, f32, String)> = if drag_gain {
            Some((
                handle.right() + 56.0,
                handle.y - 24.0,
                format!("Master Gain {}", format_db(sound.gain_db)),
            ))
        } else {
            None
        };
        if eq_mode {
            for (i, b) in sound.bands.iter().enumerate() {
                let bdb = if b.band_type.has_gain() {
                    sound.gain_db + b.gain
                } else {
                    sound.gain_db
                };
                let cx = ax.x(b.frequency);
                let cy = ax.y(bdb).clamp(ax.plot.y + 9.0, ax.plot.bottom() - 9.0);
                let col = EQ_POINT_PALETTE[i % EQ_POINT_PALETTE.len()];
                let is_sel = selected == Some(i);
                let is_drag =
                    matches!(self.active_drag, Some(ActiveDrag::EqPoint { idx, .. }) if idx == i);
                let is_hov = (self.mouse_x - cx).hypot(self.mouse_y - cy) <= 12.0;
                let rad = if is_drag || is_hov {
                    9.5
                } else if is_sel {
                    8.5
                } else {
                    7.5
                };
                if is_sel || is_hov || is_drag {
                    c.fill_circle(cx, cy, rad + 4.5, col.with_alpha(65));
                }
                c.fill_circle(cx, cy, rad, col);
                c.stroke_circle(cx, cy, rad, 1.5, t.bg_canvas);
                let num = format!("{}", i + 1);
                self.fonts.draw_text_centered(
                    c,
                    Rect::new(cx - rad, cy - rad, rad * 2.0, rad * 2.0),
                    &num,
                    8.5,
                    true,
                    Color::rgb(0x0D, 0x0F, 0x14),
                );
                if (is_hov || is_drag) && tooltip.is_none() {
                    let info = if b.band_type.has_gain() {
                        format!(
                            "{} · {} · Q {:.2}",
                            format_freq(b.frequency),
                            format_db(b.gain),
                            b.q
                        )
                    } else {
                        format!(
                            "{} · {} · Q {:.2}",
                            band_type_short(b.band_type),
                            format_freq(b.frequency),
                            b.q
                        )
                    };
                    tooltip = Some((cx, cy - rad - 26.0, info));
                }
                self.point_hits.push((i, cx, cy));
            }
        }
        if let Some((tx, ty, txt)) = tooltip {
            let tw = self.fonts.measure(&txt, 9.5, true) + 14.0;
            let px = (tx - tw * 0.5).clamp(ax.plot.x + 2.0, ax.plot.right() - tw - 2.0);
            let py = ty.clamp(ax.plot.y + 2.0, ax.plot.bottom() - 22.0);
            let pill = Rect::new(px, py, tw, 20.0);
            c.fill_rounded_rect(pill, 6.0, t.bg_elevated.with_alpha(245));
            c.stroke_rounded_rect(pill, 6.0, 1.0, t.border_strong);
            self.fonts
                .draw_text_centered(c, pill, &txt, 9.5, true, t.text_primary);
        }
    }

    fn render_band_inspector(
        &mut self,
        c: &mut Canvas<'_>,
        rect: Rect,
        idx: usize,
        band: &EqBand,
        t: &ThemeTokens,
    ) {
        c.fill_rounded_rect(rect, 8.0, t.bg_elevated);
        c.stroke_rounded_rect(rect, 8.0, 1.0, t.border_default);
        let cy = rect.cy();
        let col = EQ_POINT_PALETTE[idx % EQ_POINT_PALETTE.len()];
        c.fill_circle(rect.x + 14.0, cy, 5.0, col);

        // Band type pills
        let mut x = rect.x + 26.0;
        for bt in BandType::ALL {
            let lbl = band_type_short(bt);
            let w = self.fonts.measure(lbl, 9.5, true) + 14.0;
            let r = Rect::new(x, cy - 11.0, w, 22.0);
            let active = band.band_type == bt;
            let hov = r.contains(self.mouse_x, self.mouse_y);
            c.fill_rounded_rect(
                r,
                6.0,
                if active {
                    col
                } else if hov {
                    t.bg_control_hover
                } else {
                    t.bg_control
                },
            );
            self.fonts.draw_text_centered(
                c,
                r,
                lbl,
                9.5,
                true,
                if active {
                    Color::rgb(0x0D, 0x0F, 0x14)
                } else if hov {
                    t.text_primary
                } else {
                    t.text_secondary
                },
            );
            self.hits.push(HitZone {
                rect: r,
                action: HitAction::SetBandType(idx, bt),
            });
            x = r.right() + 4.0;
        }

        // Delete button on far right
        let del_r = Rect::new(rect.right() - 28.0, cy - 11.0, 22.0, 22.0);
        let dhov = del_r.contains(self.mouse_x, self.mouse_y);
        c.fill_rounded_rect(del_r, 6.0, if dhov { t.danger_soft } else { t.bg_control });
        draw_icon(c, del_r.shrink(5.5), Icon::Trash, t.danger);
        self.hits.push(HitZone {
            rect: del_r,
            action: HitAction::DeleteEqPoint(idx),
        });

        // Compact Freq / Gain / Q sliders
        let avail = (del_r.x - x - 14.0).max(120.0);
        let part_w = avail / 3.0;
        let sx = x + 8.0;

        // Frequency
        let ft = (band.frequency.clamp(F_MIN, F_MAX) / F_MIN).log10() / (F_MAX / F_MIN).log10();
        self.fonts.draw_text_centered_y(
            c,
            sx,
            cy - 8.0,
            &format_freq(band.frequency),
            9.5,
            true,
            t.text_primary,
        );
        let f_sl = Rect::new(sx, cy + 2.0, (part_w - 14.0).max(40.0), 12.0);
        self.draw_slider(c, f_sl, ft, col, &SliderKind::BandFreq(idx), t);
        self.sliders.push(SliderZone {
            rect: f_sl,
            kind: SliderKind::BandFreq(idx),
        });

        // Gain
        let gx = sx + part_w;
        if band.band_type.has_gain() {
            let gt = ((band.gain + BAND_GAIN_LIMIT) / (BAND_GAIN_LIMIT * 2.0)).clamp(0.0, 1.0);
            self.fonts.draw_text_centered_y(
                c,
                gx,
                cy - 8.0,
                &format_db(band.gain),
                9.5,
                true,
                t.text_primary,
            );
            let g_sl = Rect::new(gx, cy + 2.0, (part_w - 14.0).max(40.0), 12.0);
            self.draw_slider(c, g_sl, gt, col, &SliderKind::BandGain(idx), t);
            self.sliders.push(SliderZone {
                rect: g_sl,
                kind: SliderKind::BandGain(idx),
            });
        } else {
            self.fonts
                .draw_text_centered_y(c, gx, cy, "Gain N/A", 9.5, false, t.text_secondary);
        }

        // Q
        let qx = gx + part_w;
        if band.band_type.has_q() {
            let qt = (band.q.clamp(Q_MIN, Q_MAX) / Q_MIN).log10() / (Q_MAX / Q_MIN).log10();
            self.fonts.draw_text_centered_y(
                c,
                qx,
                cy - 8.0,
                &format!("Q {:.2}", band.q),
                9.5,
                true,
                t.text_primary,
            );
            let q_sl = Rect::new(qx, cy + 2.0, (part_w - 14.0).max(40.0), 12.0);
            self.draw_slider(c, q_sl, qt, col, &SliderKind::BandQ(idx), t);
            self.sliders.push(SliderZone {
                rect: q_sl,
                kind: SliderKind::BandQ(idx),
            });
        } else {
            self.fonts
                .draw_text_centered_y(c, qx, cy, "Q N/A", 9.5, false, t.text_secondary);
        }
    }

    fn render_ns_card(&mut self, c: &mut Canvas<'_>, card: Rect, snap: &Snapshot, t: &ThemeTokens) {
        c.fill_rounded_rect(card, 12.0, t.bg_surface);
        c.stroke_rounded_rect(card, 12.0, 1.0, t.border_default);

        let sound = &snap.settings.sound;
        let on = sound.noise_suppression;

        let ib = Rect::new(card.x + 14.0, card.y + 13.0, 30.0, 30.0);
        c.fill_rounded_rect(ib, 8.0, if on { t.accent_soft } else { t.bg_control });
        draw_icon(
            c,
            ib.shrink(8.0),
            Icon::Sparkles,
            if on { t.accent } else { t.text_secondary },
        );
        let tog = Rect::new(card.right() - 50.0, card.y + 18.0, 36.0, 20.0);
        let title_w = (tog.x - ib.right() - 14.0).max(40.0);
        self.fonts.draw_text_ellipsis_centered_y(
            c,
            ib.right() + 9.0,
            card.y + 21.0,
            title_w,
            "Noise Removal",
            11.5,
            true,
            t.text_primary,
        );
        self.fonts.draw_text_ellipsis_centered_y(
            c,
            ib.right() + 9.0,
            card.y + 36.0,
            title_w,
            "Blocks fans & keyboard noise",
            9.0,
            false,
            t.text_secondary,
        );
        self.draw_switch(c, tog, on, t);
        self.hits.push(HitZone {
            rect: tog,
            action: HitAction::ToggleNoiseSuppression,
        });

        // Method pills
        let mut mx = card.x + 14.0;
        let my = card.y + 56.0;
        let avail_m = card.w - 28.0;
        let methods: Vec<NoiseMethod> = NoiseMethod::ALL
            .into_iter()
            .filter(|m| m.available())
            .collect();
        let mw = (avail_m - (methods.len() as f32 - 1.0) * 6.0) / methods.len() as f32;
        for m in methods {
            let lbl = match m {
                NoiseMethod::Light => "Light",
                NoiseMethod::Standard => "Balanced",
                NoiseMethod::HighQuality => "Studio AI",
            };
            let r = Rect::new(mx, my, mw, 24.0);
            let active = sound.suppression_method == m;
            let hov = r.contains(self.mouse_x, self.mouse_y);
            c.fill_rounded_rect(
                r,
                6.0,
                if active {
                    t.accent
                } else if hov {
                    t.bg_control_hover
                } else {
                    t.bg_control
                },
            );
            self.fonts.draw_text_centered(
                c,
                r,
                lbl,
                9.5,
                true,
                if active {
                    t.accent_fg
                } else if hov {
                    t.text_primary
                } else {
                    t.text_secondary
                },
            );
            self.hits.push(HitZone {
                rect: r,
                action: HitAction::SetNoiseMethod(m),
            });
            mx += mw + 6.0;
        }

        // Strength slider
        let sy = card.y + 96.0;
        self.fonts.draw_text_centered_y(
            c,
            card.x + 14.0,
            sy,
            "Strength",
            10.0,
            false,
            t.text_secondary,
        );
        self.fonts.draw_text_right_centered_y(
            c,
            card.right() - 14.0,
            sy,
            &format!("{}%", (sound.suppression_strength * 100.0).round() as i32),
            10.0,
            true,
            t.text_primary,
        );
        let sl_r = Rect::new(card.x + 14.0, sy + 11.0, card.w - 28.0, 14.0);
        self.draw_slider(
            c,
            sl_r,
            sound.suppression_strength,
            if on { t.accent } else { t.bar_idle },
            &SliderKind::SuppressionStrength,
            t,
        );
        self.sliders.push(SliderZone {
            rect: sl_r,
            kind: SliderKind::SuppressionStrength,
        });

        // Live Voice Detected bar
        let bar_y = card.y + 132.0;
        let bar = Rect::new(card.x + 14.0, bar_y, card.w - 28.0, 6.0);
        c.fill_rounded_rect(bar, 3.0, t.bar_trimmed);
        let fill_w = (bar.w * self.meters.vad.clamp(0.0, 1.0)).round();
        if fill_w > 1.0 {
            c.fill_rounded_rect(
                Rect::new(bar.x, bar.y, fill_w, bar.h),
                3.0,
                if on { t.positive } else { t.bar_idle },
            );
        }
        let voice_on = on && self.meters.vad > 0.25;
        c.fill_circle(
            card.x + 18.0,
            card.y + 148.0,
            3.0,
            if voice_on { t.positive } else { t.bar_idle },
        );
        self.fonts.draw_text_centered_y(
            c,
            card.x + 26.0,
            card.y + 148.0,
            if voice_on {
                "Voice Detected"
            } else {
                "Listening for voice"
            },
            9.0,
            false,
            if voice_on {
                t.positive
            } else {
                t.text_secondary
            },
        );
    }

    fn render_gate_card(
        &mut self,
        c: &mut Canvas<'_>,
        card: Rect,
        snap: &Snapshot,
        t: &ThemeTokens,
    ) {
        c.fill_rounded_rect(card, 12.0, t.bg_surface);
        c.stroke_rounded_rect(card, 12.0, 1.0, t.border_default);

        let thr = snap.settings.sound.noise_gate_db;
        let enabled = thr > GATE_OFF_DB + 0.05;
        let open = !enabled || self.meters.gate_open;

        let ib = Rect::new(card.x + 14.0, card.y + 13.0, 30.0, 30.0);
        c.fill_rounded_rect(ib, 8.0, if enabled { t.accent_soft } else { t.bg_control });
        draw_icon(
            c,
            ib.shrink(8.0),
            Icon::Shield,
            if enabled { t.accent } else { t.text_secondary },
        );

        let tog = Rect::new(card.right() - 50.0, card.y + 18.0, 36.0, 20.0);
        self.draw_switch(c, tog, enabled, t);
        self.hits.push(HitZone {
            rect: tog,
            action: HitAction::ToggleGate,
        });

        let title_w = (tog.x - ib.right() - 14.0).max(40.0);
        self.fonts.draw_text_ellipsis_centered_y(
            c,
            ib.right() + 9.0,
            card.y + 21.0,
            title_w,
            "Silence Gate",
            11.5,
            true,
            t.text_primary,
        );
        self.fonts.draw_text_ellipsis_centered_y(
            c,
            ib.right() + 9.0,
            card.y + 36.0,
            title_w,
            "Mutes mic when not speaking",
            9.0,
            false,
            t.text_secondary,
        );

        // Threshold readout & slider
        let ty = card.y + 72.0;
        let t_txt = if enabled {
            format!("{thr:.0} dB")
        } else {
            "Off".into()
        };
        self.fonts.draw_text_centered_y(
            c,
            card.x + 14.0,
            ty,
            "Threshold",
            10.0,
            false,
            t.text_secondary,
        );
        self.fonts.draw_text_right_centered_y(
            c,
            card.right() - 14.0,
            ty,
            &t_txt,
            10.5,
            true,
            t.text_primary,
        );
        let norm = ((thr - GATE_OFF_DB) / (0.0 - GATE_OFF_DB)).clamp(0.0, 1.0);
        let sl_r = Rect::new(card.x + 14.0, ty + 14.0, card.w - 28.0, 14.0);
        self.draw_slider(
            c,
            sl_r,
            norm,
            if enabled { t.accent } else { t.bar_idle },
            &SliderKind::GateThreshold,
            t,
        );
        self.sliders.push(SliderZone {
            rect: sl_r,
            kind: SliderKind::GateThreshold,
        });

        // Live post-gain detector level bar with white threshold marker
        let bar = Rect::new(card.x + 14.0, card.y + 122.0, card.w - 28.0, 9.0);
        let lvl = ((self.meters.gate_db + 80.0) / 80.0).clamp(0.0, 1.0);
        c.fill_rounded_rect(bar, 4.5, t.bar_trimmed);
        let fw = (bar.w * lvl).round();
        if fw > 1.0 {
            c.fill_rounded_rect(
                Rect::new(bar.x, bar.y, fw, bar.h),
                4.5,
                if open { t.positive } else { t.warning },
            );
        }
        if enabled {
            let tx = bar.x + bar.w * norm;
            c.fill_rect(
                Rect::new(tx.round() - 1.0, bar.y - 3.0, 2.0, bar.h + 6.0),
                Color::WHITE,
            );
        }

        // Open / Closed status pill aligned below level bar
        let (bbg, bfg, btxt) = if !enabled {
            (t.bg_control, t.text_secondary, "OFF")
        } else if open {
            (t.positive_soft, t.positive, "OPEN")
        } else {
            (t.warning_soft, t.warning, "CLOSED")
        };
        let badge = Rect::new(card.x + 14.0, card.y + 138.0, 52.0, 17.0);
        c.fill_rounded_rect(badge, 8.5, bbg);
        self.fonts
            .draw_text_centered(c, badge, btxt, 8.5, true, bfg);
    }

    fn render_comp_card(
        &mut self,
        c: &mut Canvas<'_>,
        card: Rect,
        snap: &Snapshot,
        t: &ThemeTokens,
    ) {
        c.fill_rounded_rect(card, 12.0, t.bg_surface);
        c.stroke_rounded_rect(card, 12.0, 1.0, t.border_default);

        let sound = &snap.settings.sound;
        let on = sound.compressor;

        let ib = Rect::new(card.x + 14.0, card.y + 13.0, 30.0, 30.0);
        c.fill_rounded_rect(ib, 8.0, if on { t.accent_soft } else { t.bg_control });
        draw_icon(
            c,
            ib.shrink(8.0),
            Icon::Gauge,
            if on { t.accent } else { t.text_secondary },
        );

        let tog = Rect::new(card.right() - 50.0, card.y + 18.0, 36.0, 20.0);
        self.draw_switch(c, tog, on, t);
        self.hits.push(HitZone {
            rect: tog,
            action: HitAction::ToggleCompressor,
        });

        let title_w = (tog.x - ib.right() - 14.0).max(40.0);
        self.fonts.draw_text_ellipsis_centered_y(
            c,
            ib.right() + 9.0,
            card.y + 21.0,
            title_w,
            "Voice Leveler",
            11.5,
            true,
            t.text_primary,
        );
        self.fonts.draw_text_ellipsis_centered_y(
            c,
            ib.right() + 9.0,
            card.y + 36.0,
            title_w,
            "Balances quiet & loud speech",
            9.0,
            false,
            t.text_secondary,
        );

        // Amount slider
        let ay = card.y + 72.0;
        self.fonts.draw_text_centered_y(
            c,
            card.x + 14.0,
            ay,
            "Amount",
            10.0,
            false,
            t.text_secondary,
        );
        self.fonts.draw_text_right_centered_y(
            c,
            card.right() - 14.0,
            ay,
            &format!("{}%", (sound.compressor_amount * 100.0).round() as i32),
            10.5,
            true,
            t.text_primary,
        );
        let sl_r = Rect::new(card.x + 14.0, ay + 14.0, card.w - 28.0, 14.0);
        self.draw_slider(
            c,
            sl_r,
            sound.compressor_amount,
            if on { t.accent } else { t.bar_idle },
            &SliderKind::CompressorAmount,
            t,
        );
        self.sliders.push(SliderZone {
            rect: sl_r,
            kind: SliderKind::CompressorAmount,
        });

        // Live leveling reduction bar & readout
        let gr = self.meters.compressor_db;
        let bar = Rect::new(card.x + 14.0, card.y + 122.0, card.w - 28.0, 9.0);
        c.fill_rounded_rect(bar, 4.5, t.bar_trimmed);
        let frac = (gr / 18.0).clamp(0.0, 1.0);
        let fw = (bar.w * frac).round();
        if fw > 1.0 {
            c.fill_rounded_rect(Rect::new(bar.x, bar.y, fw, bar.h), 4.5, t.warning);
        }
        self.fonts.draw_text_centered_y(
            c,
            card.x + 14.0,
            card.y + 147.0,
            &format!("Leveling -{gr:.1} dB"),
            9.5,
            true,
            if gr > 0.3 {
                t.warning
            } else {
                t.text_secondary
            },
        );
    }

    fn render_dock(&mut self, c: &mut Canvas<'_>, area: Rect, snap: &Snapshot, t: &ThemeTokens) {
        c.fill_rect(area, t.bg_surface);
        c.fill_rect(Rect::new(area.x, area.y, area.w, 1.0), t.border_default);

        // Compact DSP signal chain pill box in center
        let sound = &snap.settings.sound;
        let eq_on = sound.mode == EqMode::Equalizer && !sound.bands.is_empty();
        let gate_on = sound.noise_gate_db > GATE_OFF_DB + 0.05;
        let lim_active = self.meters.limiter_db > 0.1;
        let chain = [
            ("Noise", sound.noise_suppression, t.accent),
            ("Tone", eq_on && snap.settings.boost_enabled, t.accent),
            (
                "Gain",
                snap.settings.boost_enabled && sound.gain_db.abs() > 0.05,
                t.positive,
            ),
            ("Gate", gate_on, t.accent),
            ("Level", sound.compressor, t.accent),
            ("Limit", lim_active, t.danger),
        ];
        let pill_w = 40.0;
        let arrow_w = 10.0;
        let chain_w = chain.len() as f32 * pill_w + (chain.len() as f32 - 1.0) * arrow_w + 16.0;
        let gap = chain_w + 36.0;
        let show_chain = area.w > chain_w + 310.0;
        let meter_w = if show_chain {
            ((area.w - 36.0 - gap) * 0.5).max(110.0)
        } else {
            ((area.w - 36.0 - 28.0) * 0.5).max(110.0)
        };
        let my = area.cy();

        let in_x = area.x + 18.0;
        self.draw_peak_meter(
            c,
            Rect::new(in_x, my - 15.0, meter_w, 30.0),
            "MIC IN",
            self.meters.input,
            self.meters.input_hold,
            &format_meter_db(self.meters.input_db),
            None,
            t,
        );

        if show_chain {
            let box_x = in_x + meter_w + 18.0;
            let box_r = Rect::new(box_x, my - 13.0, chain_w, 26.0);
            c.fill_rounded_rect(box_r, 8.0, t.bg_canvas);
            c.stroke_rounded_rect(box_r, 8.0, 1.0, t.border_default);
            let mut cx = box_r.x + 8.0;
            for (i, (lbl, active, col)) in chain.into_iter().enumerate() {
                let pr = Rect::new(cx, my - 9.0, pill_w, 18.0);
                self.fonts.draw_text_centered(
                    c,
                    pr,
                    lbl,
                    9.0,
                    true,
                    if active {
                        col
                    } else {
                        t.text_secondary.with_alpha(140)
                    },
                );
                cx += pill_w;
                if i + 1 < chain.len() {
                    self.fonts.draw_text_centered(
                        c,
                        Rect::new(cx, my - 9.0, arrow_w, 18.0),
                        ">",
                        8.5,
                        false,
                        t.text_secondary.with_alpha(110),
                    );
                    cx += arrow_w;
                }
            }
        }

        let out_x = if show_chain {
            in_x + meter_w + gap
        } else {
            in_x + meter_w + 28.0
        };
        let lim = if lim_active {
            Some(format!("LIM -{:.1}", self.meters.limiter_db))
        } else {
            None
        };
        self.draw_peak_meter(
            c,
            Rect::new(out_x, my - 15.0, meter_w, 30.0),
            "CLEAN OUT",
            self.meters.output,
            self.meters.output_hold,
            &format_meter_db(self.meters.output_db),
            lim.as_deref(),
            t,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_peak_meter(
        &mut self,
        c: &mut Canvas<'_>,
        rect: Rect,
        label: &str,
        level: f32,
        hold: f32,
        db_text: &str,
        badge: Option<&str>,
        t: &ThemeTokens,
    ) {
        self.fonts.draw_text_centered_y(
            c,
            rect.x,
            rect.y + 6.0,
            label,
            9.5,
            true,
            t.text_secondary,
        );
        self.fonts.draw_text_right_centered_y(
            c,
            rect.right(),
            rect.y + 6.0,
            db_text,
            9.5,
            true,
            t.text_primary,
        );
        if let Some(b) = badge {
            let bw = self.fonts.measure(b, 8.5, true) + 10.0;
            let br = Rect::new(rect.right() - bw - 54.0, rect.y - 2.0, bw, 16.0);
            c.fill_rounded_rect(br, 8.0, t.danger_soft);
            self.fonts.draw_text_centered(c, br, b, 8.5, true, t.danger);
        }
        let track = Rect::new(rect.x, rect.y + 18.0, rect.w, 10.0);
        c.fill_rounded_rect(track, 5.0, t.bar_trimmed);
        let fw = (track.w * level.clamp(0.0, 1.0)).round();
        if fw > 1.0 {
            let col = if level > 0.92 {
                t.danger
            } else if level > 0.72 {
                t.warning
            } else {
                t.positive
            };
            c.fill_rounded_rect(Rect::new(track.x, track.y, fw, track.h), 5.0, col);
        }
        // Subtle -12 dB and -6 dB reference ticks
        for tick_db in [-12.0_f32, -6.0] {
            let frac = ((tick_db + 60.0) / 60.0).clamp(0.0, 1.0);
            let tx = (track.x + track.w * frac).round();
            c.fill_rect(
                Rect::new(tx, track.y, 1.0, track.h),
                t.bg_surface.with_alpha(130),
            );
        }
        if hold > 0.01 {
            let hx = (track.x + track.w * hold.clamp(0.0, 1.0)).round();
            c.fill_rect(
                Rect::new(hx - 1.0, track.y - 1.0, 2.0, track.h + 2.0),
                t.text_primary,
            );
        }
    }

    fn draw_slider(
        &self,
        c: &mut Canvas<'_>,
        rect: Rect,
        norm: f32,
        color: Color,
        kind: &SliderKind,
        t: &ThemeTokens,
    ) {
        let cy = rect.cy();
        let hovered = rect.expand(2.0).contains(self.mouse_x, self.mouse_y);
        let dragging =
            matches!(&self.active_drag, Some(ActiveDrag::Slider { kind: k, .. }) if k == kind);
        let track = Rect::new(rect.x, cy - 2.5, rect.w, 5.0);
        c.fill_rounded_rect(track, 2.5, t.bar_trimmed);
        let fill_w = (track.w * norm.clamp(0.0, 1.0)).max(0.0);
        if fill_w > 1.0 {
            c.fill_rounded_rect(Rect::new(track.x, track.y, fill_w, track.h), 2.5, color);
        }
        let kx = track.x + fill_w;
        let kr = if dragging || hovered { 7.8 } else { 6.5 };
        if dragging || hovered {
            c.fill_circle(kx, cy, kr + 3.5, color.with_alpha(55));
        }
        c.fill_circle(kx, cy, kr, color);
        c.stroke_circle(kx, cy, kr, 1.5, t.bg_surface);
    }

    fn draw_switch(&self, c: &mut Canvas<'_>, rect: Rect, on: bool, t: &ThemeTokens) {
        c.fill_rounded_rect(
            rect,
            rect.h * 0.5,
            if on { t.positive } else { t.bg_control },
        );
        if !on {
            c.stroke_rounded_rect(rect, rect.h * 0.5, 1.0, t.border_strong);
        }
        let kx = if on {
            rect.right() - rect.h * 0.5
        } else {
            rect.x + rect.h * 0.5
        };
        c.fill_circle(kx, rect.cy(), rect.h * 0.5 - 3.0, Color::WHITE);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_dropdown(
        &mut self,
        c: &mut Canvas<'_>,
        w: f32,
        h: f32,
        kind: &DropdownKind,
        anchor: Rect,
        snap: &Snapshot,
        t: &ThemeTokens,
    ) {
        let item_h = 30.0;
        let items: Vec<(String, bool, HitAction)> = match kind {
            DropdownKind::InputDevice => {
                let mut v = vec![(
                    device_label(
                        &snap.devices.inputs,
                        snap.devices.default_input.as_deref(),
                        DEFAULT_DEVICE_ID,
                        "",
                    ),
                    snap.settings.input_device_id == DEFAULT_DEVICE_ID,
                    HitAction::SelectInput(DEFAULT_DEVICE_ID.into()),
                )];
                for d in &snap.devices.inputs {
                    v.push((
                        d.name.clone(),
                        snap.settings.input_device_id == d.id,
                        HitAction::SelectInput(d.id.clone()),
                    ));
                }
                v
            }
            DropdownKind::OutputDevice => {
                let mut v = vec![(
                    device_label(
                        &snap.devices.outputs,
                        snap.devices.default_output.as_deref(),
                        DEFAULT_DEVICE_ID,
                        "",
                    ),
                    snap.settings.output_device_id == DEFAULT_DEVICE_ID,
                    HitAction::SelectOutput(DEFAULT_DEVICE_ID.into()),
                )];
                for d in &snap.devices.outputs {
                    v.push((
                        d.name.clone(),
                        snap.settings.output_device_id == d.id,
                        HitAction::SelectOutput(d.id.clone()),
                    ));
                }
                v
            }
            DropdownKind::Theme => ThemeId::ALL
                .iter()
                .map(|&tid| {
                    (
                        tid.label().into(),
                        tid == self.theme_id,
                        HitAction::SelectTheme(tid),
                    )
                })
                .collect(),
        };

        let menu_w = anchor.w.max(220.0).min(w - 20.0);
        let menu_h = (items.len() as f32 * item_h + 10.0).min(h - 20.0);
        let mx = anchor.x.min(w - menu_w - 8.0).max(8.0);
        let my = if anchor.bottom() + 4.0 + menu_h <= h {
            anchor.bottom() + 4.0
        } else {
            (anchor.y - menu_h - 4.0).max(8.0)
        };
        let box_r = Rect::new(mx, my, menu_w, menu_h);
        c.fill_rounded_rect(box_r.expand(2.0), 10.0, Color::rgba(0, 0, 0, 90));
        c.fill_rounded_rect(box_r, 9.0, t.bg_elevated);
        c.stroke_rounded_rect(box_r, 9.0, 1.0, t.border_strong);

        let mut iy = box_r.y + 5.0;
        for (lbl, selected, act) in items {
            if iy + item_h > box_r.bottom() {
                break;
            }
            let row = Rect::new(box_r.x + 5.0, iy, box_r.w - 10.0, item_h - 2.0);
            let hov = row.contains(self.mouse_x, self.mouse_y);
            c.fill_rounded_rect(
                row,
                6.0,
                if hov {
                    t.bg_control_hover
                } else if selected {
                    t.accent_soft
                } else {
                    Color::TRANSPARENT
                },
            );
            if selected {
                draw_icon(
                    c,
                    Rect::new(row.x + 8.0, row.cy() - 5.5, 11.0, 11.0),
                    Icon::Check,
                    t.accent,
                );
            }
            self.fonts.draw_text_ellipsis_centered_y(
                c,
                row.x + 25.0,
                row.cy(),
                row.w - 32.0,
                &lbl,
                11.0,
                selected,
                t.text_primary,
            );
            self.hits.push(HitZone {
                rect: row,
                action: act,
            });
            iy += item_h;
        }
    }

    fn render_modal(
        &mut self,
        c: &mut Canvas<'_>,
        w: f32,
        h: f32,
        modal: &Modal,
        snap: &Snapshot,
        t: &ThemeTokens,
    ) {
        c.fill_rect(Rect::new(0.0, 0.0, w, h), Color::rgba(0, 0, 0, 150));
        match modal {
            Modal::Settings => self.render_settings_modal(c, w, h, snap, t),
            Modal::SavePresetAs { name, error } => {
                let warn = (!name.trim().is_empty()
                    && error.is_none()
                    && lock(&self.ctrl).preset_exists(name))
                .then_some("Will overwrite existing preset");
                self.render_input_modal(
                    c,
                    w,
                    h,
                    "Save Preset",
                    "Enter a name for this preset",
                    name,
                    error.as_deref(),
                    warn,
                    "Save",
                    t,
                );
            }
            Modal::RenamePreset { old, name, error } => {
                let warn = (!name.trim().is_empty()
                    && !name.trim().eq_ignore_ascii_case(old)
                    && error.is_none()
                    && lock(&self.ctrl).preset_exists(name))
                .then_some("Will overwrite existing preset");
                self.render_input_modal(
                    c,
                    w,
                    h,
                    "Rename Preset",
                    "Enter a new name",
                    name,
                    error.as_deref(),
                    warn,
                    "Rename",
                    t,
                );
            }
            Modal::SaveProfile { name, error } => {
                let warn = (!name.trim().is_empty()
                    && error.is_none()
                    && lock(&self.ctrl).profile_exists(name))
                .then_some("Will overwrite existing profile");
                self.render_input_modal(
                    c,
                    w,
                    h,
                    "Save Device Profile",
                    "Name this input/output device pair",
                    name,
                    error.as_deref(),
                    warn,
                    "Save",
                    t,
                );
            }
            Modal::DeletePreset(name) => {
                self.render_confirm_modal(
                    c,
                    w,
                    h,
                    "Delete Preset",
                    &format!("Delete preset \"{name}\"? This cannot be undone."),
                    "Delete",
                    true,
                    HitAction::ConfirmDeletePreset(name.clone()),
                    t,
                );
            }
            Modal::DeleteProfile(name) => {
                self.render_confirm_modal(
                    c,
                    w,
                    h,
                    "Delete Profile",
                    &format!("Delete device profile \"{name}\"?"),
                    "Delete",
                    true,
                    HitAction::ConfirmDeleteProfile(name.clone()),
                    t,
                );
            }
            Modal::SwitchPreset(id) => {
                self.render_confirm_modal(
                    c,
                    w,
                    h,
                    "Unsaved Changes",
                    "Discard unsaved edits to the current preset?",
                    "Discard & Switch",
                    true,
                    HitAction::ConfirmSwitchPreset(id.clone()),
                    t,
                );
            }
        }
    }

    fn render_settings_modal(
        &mut self,
        c: &mut Canvas<'_>,
        w: f32,
        h: f32,
        snap: &Snapshot,
        t: &ThemeTokens,
    ) {
        let mw = 460.0_f32.min(w - 40.0);
        let mh = 492.0_f32.min(h - 40.0);
        let card = Rect::new((w - mw) * 0.5, (h - mh) * 0.5, mw, mh);
        self.modal_card_rect = Some(card);
        c.fill_rounded_rect(card, 14.0, t.bg_surface);
        c.stroke_rounded_rect(card, 14.0, 1.0, t.border_strong);

        self.fonts.draw_text_centered_y(
            c,
            card.x + 20.0,
            card.y + 28.0,
            "Settings",
            16.0,
            true,
            t.text_primary,
        );
        let close_r = Rect::new(card.right() - 40.0, card.y + 14.0, 26.0, 26.0);
        let chov = close_r.contains(self.mouse_x, self.mouse_y);
        if chov {
            c.fill_rounded_rect(close_r, 6.0, t.bg_control_hover);
        }
        draw_icon(
            c,
            close_r.shrink(7.0),
            Icon::Close,
            if chov {
                t.text_primary
            } else {
                t.text_secondary
            },
        );
        self.hits.push(HitZone {
            rect: close_r,
            action: HitAction::CloseModal,
        });
        c.fill_rect(
            Rect::new(card.x + 16.0, card.y + 52.0, card.w - 32.0, 1.0),
            t.border_default,
        );

        let mut y = card.y + 68.0;
        let lx = card.x + 20.0;
        let rx = card.right() - 20.0;

        // Theme pills
        self.fonts
            .draw_text_centered_y(c, lx, y + 12.0, "Theme", 11.5, true, t.text_primary);
        y += 28.0;
        let mut tx = lx;
        let tw = (card.w - 40.0 - 4.0 * 6.0) / 5.0;
        for &tid in ThemeId::ALL {
            let short = match tid {
                ThemeId::NeutralDark => "Dark",
                ThemeId::NeutralLight => "Light",
                ThemeId::Gothic => "Gothic",
                ThemeId::Matcha => "Matcha",
                ThemeId::WarmStone => "Stone",
            };
            let r = Rect::new(tx, y, tw, 26.0);
            let active = self.theme_id == tid;
            c.fill_rounded_rect(r, 7.0, if active { t.accent } else { t.bg_control });
            self.fonts.draw_text_centered(
                c,
                r,
                short,
                10.0,
                true,
                if active {
                    t.accent_fg
                } else {
                    t.text_secondary
                },
            );
            self.hits.push(HitZone {
                rect: r,
                action: HitAction::SelectTheme(tid),
            });
            tx += tw + 6.0;
        }
        y += 42.0;

        // Limiter ceiling slider
        self.fonts.draw_text_centered_y(
            c,
            lx,
            y + 6.0,
            "Limiter Ceiling",
            11.5,
            true,
            t.text_primary,
        );
        self.fonts.draw_text_right_centered_y(
            c,
            rx,
            y + 6.0,
            &format!("{:.1} dB", snap.settings.limiter_ceiling_db),
            11.0,
            true,
            t.accent,
        );
        let lim_norm = ((snap.settings.limiter_ceiling_db + 12.0) / 11.9).clamp(0.0, 1.0);
        let lim_sl = Rect::new(lx, y + 18.0, card.w - 40.0, 14.0);
        self.draw_slider(
            c,
            lim_sl,
            lim_norm,
            t.accent,
            &SliderKind::LimiterCeiling,
            t,
        );
        self.sliders.push(SliderZone {
            rect: lim_sl,
            kind: SliderKind::LimiterCeiling,
        });
        y += 46.0;

        // Toggle rows
        let toggles = [
            (
                "Unlock +100 dB gain limit",
                snap.settings.unlock_limit,
                HitAction::ToggleUnlockLimit,
            ),
            (
                "Start with system",
                self.autostart,
                HitAction::ToggleAutostart,
            ),
            (
                "Start minimized to tray",
                snap.settings.start_minimized,
                HitAction::ToggleStartMinimized,
            ),
            (
                "Close button hides to tray",
                snap.settings.close_to_tray,
                HitAction::ToggleCloseToTray,
            ),
            (
                "Check for updates on startup",
                snap.settings.check_updates,
                HitAction::ToggleCheckUpdates,
            ),
        ];
        for (label, on, act) in toggles {
            self.fonts
                .draw_text_centered_y(c, lx, y + 12.0, label, 11.5, false, t.text_primary);
            let sw = Rect::new(rx - 36.0, y + 2.0, 36.0, 20.0);
            self.draw_switch(c, sw, on, t);
            self.hits.push(HitZone {
                rect: Rect::new(lx, y, card.w - 40.0, 26.0),
                action: act,
            });
            y += 34.0;
        }

        // Update status line + action buttons
        y += 8.0;
        let upd = self.update.lock().unwrap().clone();
        let upd_txt = match &upd {
            UpdateState::Idle => format!("Dynamicx v{}", update::current_version()),
            UpdateState::Checking => "Checking for updates...".into(),
            UpdateState::UpToDate => format!("Up to date (v{})", update::current_version()),
            UpdateState::Available(v) => format!("Update available: v{v}"),
            UpdateState::Failed => "Update check failed".into(),
        };
        self.fonts
            .draw_text_centered_y(c, lx, y + 12.0, &upd_txt, 10.5, false, t.text_secondary);
        y += 30.0;

        let bw = (card.w - 40.0 - 16.0) / 3.0;
        let cfg_r = Rect::new(lx, y, bw, 32.0);
        let chk_r = Rect::new(cfg_r.right() + 8.0, y, bw, 32.0);
        let quit_r = Rect::new(chk_r.right() + 8.0, y, bw, 32.0);

        c.fill_rounded_rect(cfg_r, 8.0, t.bg_control);
        draw_icon(
            c,
            Rect::new(cfg_r.x + 10.0, cfg_r.cy() - 6.0, 12.0, 12.0),
            Icon::Folder,
            t.text_secondary,
        );
        self.fonts.draw_text_centered_y(
            c,
            cfg_r.x + 28.0,
            cfg_r.cy(),
            "Config Dir",
            10.5,
            true,
            t.text_primary,
        );
        self.hits.push(HitZone {
            rect: cfg_r,
            action: HitAction::OpenConfigFolder,
        });

        let chk_act = if matches!(upd, UpdateState::Available(_)) {
            HitAction::OpenUpdateUrl
        } else {
            HitAction::CheckUpdatesNow
        };
        let chk_lbl = if matches!(upd, UpdateState::Available(_)) {
            "Download"
        } else {
            "Check Updates"
        };
        c.fill_rounded_rect(chk_r, 8.0, t.accent_soft);
        self.fonts
            .draw_text_centered(c, chk_r, chk_lbl, 10.5, true, t.accent);
        self.hits.push(HitZone {
            rect: chk_r,
            action: chk_act,
        });

        c.fill_rounded_rect(quit_r, 8.0, t.danger_soft);
        self.fonts
            .draw_text_centered(c, quit_r, "Quit App", 10.5, true, t.danger);
        self.hits.push(HitZone {
            rect: quit_r,
            action: HitAction::QuitApp,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn render_input_modal(
        &mut self,
        c: &mut Canvas<'_>,
        w: f32,
        h: f32,
        title: &str,
        placeholder: &str,
        value: &str,
        error: Option<&str>,
        warning: Option<&str>,
        ok_label: &str,
        t: &ThemeTokens,
    ) {
        let mw = 380.0_f32.min(w - 40.0);
        let mh = 180.0;
        let card = Rect::new((w - mw) * 0.5, (h - mh) * 0.5, mw, mh);
        self.modal_card_rect = Some(card);
        c.fill_rounded_rect(card, 14.0, t.bg_surface);
        c.stroke_rounded_rect(card, 14.0, 1.0, t.border_strong);

        self.fonts.draw_text_centered_y(
            c,
            card.x + 20.0,
            card.y + 28.0,
            title,
            15.0,
            true,
            t.text_primary,
        );
        let input_r = Rect::new(card.x + 20.0, card.y + 58.0, card.w - 40.0, 36.0);
        c.fill_rounded_rect(input_r, 8.0, t.bg_canvas);
        c.stroke_rounded_rect(input_r, 8.0, 1.5, t.accent);
        if value.is_empty() {
            self.fonts.draw_text_centered_y(
                c,
                input_r.x + 11.0,
                input_r.cy(),
                "|",
                12.0,
                false,
                t.accent,
            );
            self.fonts.draw_text_ellipsis_centered_y(
                c,
                input_r.x + 18.0,
                input_r.cy(),
                input_r.w - 30.0,
                placeholder,
                11.5,
                false,
                t.text_secondary.with_alpha(150),
            );
        } else {
            let display = format!("{value}|");
            self.fonts.draw_text_ellipsis_centered_y(
                c,
                input_r.x + 12.0,
                input_r.cy(),
                input_r.w - 24.0,
                &display,
                11.5,
                false,
                t.text_primary,
            );
        }
        if let Some(err) = error {
            self.fonts.draw_text_ellipsis_centered_y(
                c,
                card.x + 20.0,
                input_r.bottom() + 14.0,
                card.w - 40.0,
                err,
                10.0,
                false,
                t.danger,
            );
        } else if let Some(warn) = warning {
            self.fonts.draw_text_ellipsis_centered_y(
                c,
                card.x + 20.0,
                input_r.bottom() + 14.0,
                card.w - 40.0,
                warn,
                10.0,
                false,
                t.warning,
            );
        }

        let cancel_r = Rect::new(card.right() - 188.0, card.bottom() - 48.0, 80.0, 32.0);
        let ok_r = Rect::new(card.right() - 100.0, card.bottom() - 48.0, 80.0, 32.0);
        let chov = cancel_r.contains(self.mouse_x, self.mouse_y);
        let ohov = ok_r.contains(self.mouse_x, self.mouse_y);
        c.fill_rounded_rect(
            cancel_r,
            8.0,
            if chov {
                t.bg_control_hover
            } else {
                t.bg_control
            },
        );
        self.fonts.draw_text_centered(
            c,
            cancel_r,
            "Cancel",
            11.0,
            true,
            if chov {
                t.text_primary
            } else {
                t.text_secondary
            },
        );
        c.fill_rounded_rect(
            ok_r,
            8.0,
            if ohov {
                t.accent.lerp(Color::WHITE, 0.12)
            } else {
                t.accent
            },
        );
        self.fonts
            .draw_text_centered(c, ok_r, ok_label, 11.0, true, t.accent_fg);
        self.hits.push(HitZone {
            rect: cancel_r,
            action: HitAction::CloseModal,
        });
        self.hits.push(HitZone {
            rect: ok_r,
            action: HitAction::SubmitModal,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn render_confirm_modal(
        &mut self,
        c: &mut Canvas<'_>,
        w: f32,
        h: f32,
        title: &str,
        body: &str,
        ok_label: &str,
        danger: bool,
        ok_action: HitAction,
        t: &ThemeTokens,
    ) {
        let mw = 390.0_f32.min(w - 40.0);
        let mh = 156.0;
        let card = Rect::new((w - mw) * 0.5, (h - mh) * 0.5, mw, mh);
        self.modal_card_rect = Some(card);
        c.fill_rounded_rect(card, 14.0, t.bg_surface);
        c.stroke_rounded_rect(card, 14.0, 1.0, t.border_strong);

        self.fonts.draw_text_centered_y(
            c,
            card.x + 20.0,
            card.y + 28.0,
            title,
            15.0,
            true,
            t.text_primary,
        );
        self.fonts.draw_text_ellipsis_centered_y(
            c,
            card.x + 20.0,
            card.y + 68.0,
            card.w - 40.0,
            body,
            11.0,
            false,
            t.text_secondary,
        );

        let ok_w = (self.fonts.measure(ok_label, 11.0, true) + 28.0).max(88.0);
        let ok_r = Rect::new(card.right() - ok_w - 20.0, card.bottom() - 48.0, ok_w, 32.0);
        let cancel_r = Rect::new(ok_r.x - 88.0, card.bottom() - 48.0, 80.0, 32.0);
        let chov = cancel_r.contains(self.mouse_x, self.mouse_y);
        let ohov = ok_r.contains(self.mouse_x, self.mouse_y);
        c.fill_rounded_rect(
            cancel_r,
            8.0,
            if chov {
                t.bg_control_hover
            } else {
                t.bg_control
            },
        );
        self.fonts.draw_text_centered(
            c,
            cancel_r,
            "Cancel",
            11.0,
            true,
            if chov {
                t.text_primary
            } else {
                t.text_secondary
            },
        );
        let base_ok = if danger { t.danger } else { t.accent };
        c.fill_rounded_rect(
            ok_r,
            8.0,
            if ohov {
                base_ok.lerp(Color::WHITE, 0.12)
            } else {
                base_ok
            },
        );
        self.fonts
            .draw_text_centered(c, ok_r, ok_label, 11.0, true, Color::WHITE);
        self.hits.push(HitZone {
            rect: cancel_r,
            action: HitAction::CloseModal,
        });
        self.hits.push(HitZone {
            rect: ok_r,
            action: ok_action,
        });
    }

    fn render_toasts(&mut self, c: &mut Canvas<'_>, w: f32, h: f32, t: &ThemeTokens) {
        let mut y = h - DOCK_H - 12.0;
        for (i, toast) in self.toasts.iter().enumerate().rev() {
            let tw = (self.fonts.measure(&toast.message, 11.0, true) + 32.0).clamp(140.0, 420.0);
            let r = Rect::new(w - tw - 16.0, y - 34.0, tw, 34.0);
            c.fill_rounded_rect(
                r,
                9.0,
                if toast.is_error {
                    t.danger_soft
                } else {
                    t.bg_elevated
                },
            );
            c.stroke_rounded_rect(
                r,
                9.0,
                1.0,
                if toast.is_error { t.danger } else { t.accent },
            );
            self.fonts.draw_text_ellipsis_centered_y(
                c,
                r.x + 14.0,
                r.cy(),
                r.w - 28.0,
                &toast.message,
                11.0,
                true,
                if toast.is_error {
                    t.danger
                } else {
                    t.text_primary
                },
            );
            self.hits.push(HitZone {
                rect: r,
                action: HitAction::DismissToast(i),
            });
            y = r.y - 8.0;
        }
    }
}

impl ApplicationHandler<AppUserEvent> for DynamicxApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if !self.start_hidden && self.window.is_none() {
            self.create_window(event_loop);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppUserEvent) {
        match event {
            AppUserEvent::StateChanged => {
                self.tray_dirty = true;
                tray::refresh();
                if self.window.is_none() {
                    platform::trim_working_set();
                } else {
                    self.request_redraw();
                }
            }
            AppUserEvent::ShowWindow => {
                self.start_hidden = false;
                self.create_window(event_loop);
            }
            AppUserEvent::TrayToggleWindow => {
                if self.window.is_some() {
                    self.hide_to_tray();
                } else {
                    self.start_hidden = false;
                    self.create_window(event_loop);
                }
            }
            AppUserEvent::TrayQuit => {
                self.quit_app(event_loop);
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                if lock(&self.ctrl).settings.close_to_tray {
                    self.hide_to_tray();
                } else {
                    self.quit_app(event_loop);
                }
            }
            WindowEvent::Resized(_) => self.request_redraw(),
            WindowEvent::RedrawRequested => self.render(),
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::CursorMoved { position, .. } => {
                self.mouse_x = position.x as f32;
                self.mouse_y = position.y as f32;
                if self.active_drag.is_some() {
                    self.apply_drag(self.mouse_x, self.mouse_y);
                } else {
                    self.request_redraw();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / 24.0,
                };
                if self.modal.is_none() && self.dropdown.is_none() {
                    if self.mouse_x < SIDEBAR_W {
                        self.sidebar_scroll =
                            (self.sidebar_scroll - dy * 36.0).clamp(0.0, self.sidebar_max_scroll);
                        self.request_redraw();
                        return;
                    }
                    // Wheel over a hovered/selected EQ point adjusts Q
                    let target = self
                        .point_hits
                        .iter()
                        .find(|(_, cx, cy)| (self.mouse_x - cx).hypot(self.mouse_y - cy) <= 14.0)
                        .map(|(i, _, _)| *i)
                        .or(self.selected_band);
                    if let Some(idx) = target {
                        let over_plot = self
                            .graph_axes
                            .as_ref()
                            .is_some_and(|a| a.plot.contains(self.mouse_x, self.mouse_y));
                        if over_plot {
                            let factor = if dy > 0.0 { 1.12 } else { 1.0 / 1.12 };
                            lock(&self.ctrl).edit_sound(|s| {
                                if let Some(b) = s.bands.get_mut(idx) {
                                    if b.band_type.has_q() {
                                        b.q = (b.q * factor).clamp(Q_MIN, Q_MAX);
                                    }
                                }
                            });
                            self.request_redraw();
                        }
                    }
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Right,
                ..
            } => {
                if self.modal.is_none() && self.dropdown.is_none() {
                    if let Some((idx, _, _)) = self
                        .point_hits
                        .iter()
                        .rev()
                        .find(|(_, cx, cy)| (self.mouse_x - cx).hypot(self.mouse_y - cy) <= 12.0)
                        .copied()
                    {
                        self.execute_action(HitAction::DeleteEqPoint(idx));
                    }
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                if state == ElementState::Released {
                    self.active_drag = None;
                    return;
                }
                let (px, py) = (self.mouse_x, self.mouse_y);

                // Dropdown intercepts clicks first
                if self.dropdown.is_some() {
                    let clicked = self
                        .hits
                        .iter()
                        .rev()
                        .find(|z| z.rect.contains(px, py))
                        .map(|z| z.action.clone());
                    if let Some(act) = clicked {
                        self.execute_action(act);
                    } else {
                        self.dropdown = None;
                        self.request_redraw();
                    }
                    return;
                }

                // Sliders (works inside modals too); double-click resets to studio default
                if let Some(sz) = self
                    .sliders
                    .iter()
                    .rev()
                    .find(|s| s.rect.expand(2.0).contains(px, py))
                    .cloned()
                {
                    let now = Instant::now();
                    let is_dbl =
                        self.last_slider_click
                            .as_ref()
                            .is_some_and(|(t0, lx, ly, prev_k)| {
                                now.duration_since(*t0) < Duration::from_millis(360)
                                    && (px - lx).hypot(py - ly) < 8.0
                                    && prev_k == &sz.kind
                            });
                    if is_dbl {
                        self.last_slider_click = None;
                        self.reset_slider(&sz.kind);
                    } else {
                        self.last_slider_click = Some((now, px, py, sz.kind.clone()));
                        self.active_drag = Some(ActiveDrag::Slider {
                            kind: sz.kind,
                            rect: sz.rect,
                        });
                        self.apply_drag(px, py);
                    }
                    return;
                }

                // Hit zones (buttons, toggles, sidebar items, modal buttons)
                if let Some(act) = self
                    .hits
                    .iter()
                    .rev()
                    .find(|z| z.rect.contains(px, py))
                    .map(|z| z.action.clone())
                {
                    self.execute_action(act);
                    return;
                }

                // Clicking outside the modal card dismisses it
                if self.modal.is_some() {
                    if self.modal_card_rect.is_some_and(|r| !r.contains(px, py)) {
                        self.modal = None;
                        self.modal_card_rect = None;
                        self.request_redraw();
                    }
                    return;
                }

                // Graph direct manipulation (when no modal is open)
                if self.modal.is_none() {
                    if let (Some(handle), Some(ax)) = (self.gain_handle_hit, &self.graph_axes) {
                        if handle.expand(4.0).contains(px, py) {
                            self.active_drag = Some(ActiveDrag::EqGainHandle {
                                plot: ax.plot,
                                lo: ax.lo,
                                hi: ax.hi,
                            });
                            self.apply_drag(px, py);
                            return;
                        }
                    }
                    if let Some(ax) = &self.graph_axes {
                        if let Some((idx, _, _)) = self
                            .point_hits
                            .iter()
                            .rev()
                            .find(|(_, cx, cy)| (px - cx).hypot(py - cy) <= 12.0)
                            .copied()
                        {
                            self.selected_band = Some(idx);
                            self.active_drag = Some(ActiveDrag::EqPoint {
                                idx,
                                plot: ax.plot,
                                lo: ax.lo,
                                hi: ax.hi,
                            });
                            self.request_redraw();
                            return;
                        }
                        if ax.plot.contains(px, py) {
                            // Double-click empty plot adds a peaking EQ band
                            let now = Instant::now();
                            let is_dbl = self.last_plot_click.is_some_and(|(t0, lx, ly)| {
                                now.duration_since(t0) < Duration::from_millis(380)
                                    && (px - lx).hypot(py - ly) < 10.0
                            });
                            if is_dbl {
                                self.last_plot_click = None;
                                let freq = ax.freq(px);
                                let total_db = ax.db(py);
                                let mut added = None;
                                lock(&self.ctrl).edit_sound(|s| {
                                    if s.bands.len() < MAX_EQ_POINTS {
                                        s.mode = EqMode::Equalizer;
                                        let rel_gain = (total_db - s.gain_db)
                                            .clamp(-BAND_GAIN_LIMIT, BAND_GAIN_LIMIT);
                                        s.bands.push(EqBand::peaking(
                                            freq,
                                            (rel_gain * 2.0).round() / 2.0,
                                            1.0,
                                        ));
                                        added = Some(s.bands.len() - 1);
                                    }
                                });
                                if let Some(i) = added {
                                    self.selected_band = Some(i);
                                }
                                self.tray_dirty = true;
                            } else {
                                self.last_plot_click = Some((now, px, py));
                                self.selected_band = None;
                            }
                            self.request_redraw();
                        }
                    }
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                // Ctrl+V paste into modal text field
                if self.modifiers.control_key()
                    && matches!(&event.logical_key, Key::Character(s) if s.eq_ignore_ascii_case("v"))
                {
                    if let Some(txt) = platform::read_clipboard_text() {
                        let clean = txt.replace(['\r', '\n'], "");
                        if let Some(buf) = self.active_modal_input_mut() {
                            buf.push_str(&clean);
                            self.request_redraw();
                        }
                    }
                    return;
                }
                match &event.logical_key {
                    Key::Named(NamedKey::Escape) => {
                        if self.dropdown.is_some() {
                            self.dropdown = None;
                        } else if self.modal.is_some() {
                            self.modal = None;
                        }
                        self.request_redraw();
                    }
                    Key::Named(NamedKey::Enter) => {
                        if self.modal.is_some() && !matches!(self.modal, Some(Modal::Settings)) {
                            self.submit_modal();
                            self.request_redraw();
                        }
                    }
                    Key::Named(NamedKey::Backspace) => {
                        if let Some(buf) = self.active_modal_input_mut() {
                            buf.pop();
                            self.request_redraw();
                        }
                    }
                    Key::Named(NamedKey::Delete) if self.modal.is_none() => {
                        if let Some(idx) = self.selected_band {
                            self.execute_action(HitAction::DeleteEqPoint(idx));
                        }
                    }
                    _ => {
                        if !self.modifiers.control_key() && !self.modifiers.alt_key() {
                            if let Some(txt) = &event.text {
                                if let Some(buf) = self.active_modal_input_mut() {
                                    for ch in txt.chars().filter(|c| !c.is_control()) {
                                        buf.push(ch);
                                    }
                                    self.request_redraw();
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.quit_requested {
            self.quit_app(event_loop);
            return;
        }
        if self.tray_dirty {
            self.tray_dirty = false;
            tray::refresh();
        }
        let Some(_) = self.window else {
            self.next_anim_redraw = None;
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        };

        let running = matches!(lock(&self.ctrl).status(), EngineStatus::Running { .. });
        let now = Instant::now();
        let toast_due = self.toasts.iter().map(|t| t.expires_at).min();

        if running || self.meters.active() {
            let target = match self.next_anim_redraw {
                Some(t) if now < t => t,
                _ => {
                    self.request_redraw();
                    let next = now + Duration::from_millis(33);
                    self.next_anim_redraw = Some(next);
                    next
                }
            };
            let wake_at = toast_due.map_or(target, |td| target.min(td));
            event_loop.set_control_flow(ControlFlow::WaitUntil(wake_at));
        } else {
            self.next_anim_redraw = None;
            if let Some(due) = toast_due {
                event_loop.set_control_flow(ControlFlow::WaitUntil(due));
            } else {
                event_loop.set_control_flow(ControlFlow::Wait);
            }
        }
    }
}
