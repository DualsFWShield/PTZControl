//! Modern, always-on-top PTZ control surface.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Frame, Layout, Margin, Pos2, Rect, RichText, Sense,
    Shape, Stroke, Vec2,
};

use crate::camera::{self, Camera, DeviceInfo, Range, NUM_PRESETS};
use crate::cli::{RemoteAction, RemoteCommand};
use crate::config::{self, Config, Hotkey, HotkeyAction, HotkeyId, PresetMode, NUM_CAMERAS};
use crate::hotkeys;
use crate::platform::{self, HttpApiServer, Platform, PlatformEvent, StatusSnapshot};

const BG: Color32 = Color32::from_rgb(11, 15, 21);
const PANEL: Color32 = Color32::from_rgb(20, 26, 35);
const CARD: Color32 = Color32::from_rgb(29, 37, 48);
const CARD_HOVER: Color32 = Color32::from_rgb(38, 48, 62);
const BORDER: Color32 = Color32::from_rgb(49, 61, 77);
const TEXT: Color32 = Color32::from_rgb(230, 237, 243);
const MUTED: Color32 = Color32::from_rgb(139, 151, 168);
const ACCENT: Color32 = Color32::from_rgb(56, 189, 248);
const ACCENT_SOFT: Color32 = Color32::from_rgb(14, 116, 144);
const GREEN: Color32 = Color32::from_rgb(52, 211, 153);
const RED: Color32 = Color32::from_rgb(248, 113, 113);
const ORANGE: Color32 = Color32::from_rgb(251, 146, 60);

const SETTINGS_TITLE: &str = "PTZ Control — Paramètres";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsTab {
    General,
    Image,
    Presets,
    Hotkeys,
    Axes,
}

impl SettingsTab {
    fn label(self) -> &'static str {
        match self {
            Self::General => "Général",
            Self::Image => "Image",
            Self::Presets => "Préréglages",
            Self::Hotkeys => "Raccourcis",
            Self::Axes => "Axes",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum HoldAction {
    PanLeft,
    PanRight,
    PanUp,
    PanDown,
    ZoomIn,
    ZoomOut,
}

#[derive(Clone, Copy, Debug)]
struct HoldState {
    active: bool,
    continuous: bool,
    next: Instant,
}

struct DraftHotkey {
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
    key: String,
    listening: bool,
}

impl DraftHotkey {
    fn from_hotkey(hotkey: Option<&Hotkey>) -> Self {
        match hotkey {
            Some(hotkey) => Self {
                ctrl: hotkey.ctrl,
                alt: hotkey.alt,
                shift: hotkey.shift,
                win: hotkey.win,
                key: hotkey.key.clone(),
                listening: true,
            },
            None => Self {
                ctrl: true,
                alt: false,
                shift: false,
                win: false,
                key: "F1".to_string(),
                listening: true,
            },
        }
    }

    fn to_hotkey(&self) -> Hotkey {
        Hotkey::new(self.ctrl, self.alt, self.shift, self.win, &self.key)
    }
}

pub struct PtzApp {
    config: Config,
    devices: Vec<DeviceInfo>,
    cameras: Vec<Camera>,
    current: usize,

    status: String,
    status_kind: Color32,
    status_at: Instant,

    platform: Option<Platform>,
    platform_rx: Option<Receiver<PlatformEvent>>,
    hotkey_errors: HashMap<HotkeyId, String>,

    show_settings: bool,
    settings_tab: SettingsTab,
    editing_binding: Option<usize>,
    draft: DraftHotkey,
    capture_error: Option<String>,

    memory_armed: bool,
    memory_deadline: Option<Instant>,
    active_presets: HashMap<String, usize>,
    last_preset_times: HashMap<String, Instant>,
    holding: HashMap<HoldAction, HoldState>,

    focus: i32,
    focus_auto: bool,
    focus_changed_at: Option<Instant>,
    camera_zoom: Option<i32>,
    brightness: i32,
    contrast: i32,
    saturation: i32,
    exposure: i32,
    exposure_auto: bool,
    white_balance: i32,
    white_balance_auto: bool,
    gain: i32,
    sharpness: i32,
    backlight: i32,
    power_line_freq: i32,
    gamma: i32,
    hue: i32,
    last_poll: Instant,

    reset_on_start: bool,
    guard_on: bool,
    watchdog_stop: Option<Arc<AtomicBool>>,
    watchdog_thread: Option<JoinHandle<()>>,
    main_hwnd: Option<isize>,

    dirty: bool,
    last_save: Instant,
    frames_since_start: u64,
    position_applied: bool,
    applied_always_on_top: Option<bool>,
    last_applied_inner_size: Option<[f32; 2]>,
    applied_alpha_byte: Option<u8>,
    window_hidden: bool,
    pending_hotplug_at: Option<Instant>,
    prev_numpad_key: Option<&'static str>,
    focus_slider_rect: Option<Rect>,
    renaming_preset: Option<(usize, String)>,
    settings_drag_origin: Option<((i32, i32), Pos2)>,
    http_server: Option<HttpApiServer>,
    http_status: Arc<Mutex<StatusSnapshot>>,
    http_error: Option<String>,
    pending_command: Option<RemoteCommand>,
}

impl PtzApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        mut config: Config,
        options: crate::cli::Options,
        pending_command: Option<RemoteCommand>,
    ) -> Self {
        configure_style(&cc.egui_ctx);

        // Command-line device selectors are additive and session-only.
        if let Some(device) = &options.device {
            if !device.trim().is_empty()
                && !config
                    .general
                    .device_tokens
                    .iter()
                    .any(|token| token.eq_ignore_ascii_case(device))
            {
                config.general.device_tokens.push(device.clone());
            }
        }

        let reset_on_start = config.general.reset_on_start && !options.no_reset;
        let guard_on = config.general.guard && !options.no_guard;

        let (platform, platform_rx) = match Platform::start() {
            Ok((platform, rx)) => (Some(platform), Some(rx)),
            Err(err) => {
                eprintln!("PTZControl: {err}");
                (None, None)
            }
        };
        if let Some(platform) = &platform {
            platform.set_egui_ctx(cc.egui_ctx.clone());
            platform.reload_hotkeys(config.hotkeys.clone());
        }

        let mut app = Self {
            config,
            devices: Vec::new(),
            cameras: Vec::new(),
            current: 0,
            status: "Recherche des caméras…".to_string(),
            status_kind: MUTED,
            status_at: Instant::now(),
            platform,
            platform_rx,
            hotkey_errors: HashMap::new(),
            show_settings: options.show_devices,
            settings_tab: SettingsTab::General,
            editing_binding: None,
            draft: DraftHotkey::from_hotkey(None),
            capture_error: None,
            memory_armed: false,
            memory_deadline: None,
            active_presets: HashMap::new(),
            last_preset_times: HashMap::new(),
            holding: HashMap::new(),
            focus: 0,
            focus_auto: false,
            focus_changed_at: None,
            camera_zoom: None,
            brightness: 0,
            contrast: 0,
            saturation: 0,
            exposure: 0,
            exposure_auto: true,
            white_balance: 4600,
            white_balance_auto: true,
            gain: 0,
            sharpness: 0,
            backlight: 0,
            power_line_freq: 0,
            gamma: 0,
            hue: 0,
            last_poll: Instant::now(),
            reset_on_start,
            guard_on,
            watchdog_stop: None,
            watchdog_thread: None,
            main_hwnd: None,
            dirty: false,
            last_save: Instant::now(),
            frames_since_start: 0,
            position_applied: false,
            applied_always_on_top: None,
            last_applied_inner_size: None,
            applied_alpha_byte: None,
            window_hidden: false,
            pending_hotplug_at: None,
            prev_numpad_key: None,
            focus_slider_rect: None,
            renaming_preset: None,
            settings_drag_origin: None,
            http_server: None,
            http_status: Arc::new(Mutex::new(StatusSnapshot::default())),
            http_error: None,
            pending_command,
        };

        app.sync_http_server();
        app.rescan(reset_on_start);
        app.refresh_image();

        if let Some(command) = app.pending_command.take() {
            app.apply_remote(command);
        }
        app
    }

    fn sync_http_server(&mut self) {
        if !self.config.general.http_api_enabled {
            self.http_server = None;
            self.http_error = None;
            return;
        }
        let wanted_port = self.config.general.http_api_port;
        if let Some(server) = &self.http_server {
            if server.port() == wanted_port {
                return;
            }
        }
        self.http_server = None;
        if let Some(platform) = &self.platform {
            match HttpApiServer::start(
                wanted_port,
                platform.event_sender(),
                platform.egui_ctx_handle(),
                self.http_status.clone(),
            ) {
                Ok(server) => {
                    self.http_server = Some(server);
                    self.http_error = None;
                }
                Err(err) => {
                    self.http_error = Some(err);
                }
            }
        }
    }

    fn current_camera_key(&self) -> Option<String> {
        self.cameras.get(self.current).map(Camera::device_key)
    }

    fn active_preset_for_current(&self) -> Option<usize> {
        self.current_camera_key()
            .and_then(|key| self.active_presets.get(&key).copied())
    }

    fn clear_active_preset_for_current(&mut self) {
        if let Some(key) = self.current_camera_key() {
            self.active_presets.remove(&key);
        }
    }

    fn set_status(&mut self, message: impl Into<String>, kind: Color32) {
        self.status = message.into();
        self.status_kind = kind;
        self.status_at = Instant::now();
    }

    fn persist(&mut self) {
        if let Err(err) = config::save(&self.config) {
            eprintln!("PTZControl: impossible d'enregistrer la configuration: {err}");
        }
        self.dirty = false;
        self.last_save = Instant::now();
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    fn rescan(&mut self, reset_to_home: bool) {
        match camera::list_devices() {
            Ok(devices) => self.devices = devices,
            Err(err) => {
                self.devices.clear();
                self.set_status(format!("Impossible de lister les caméras: {err}"), RED);
            }
        }

        // Ensure a persistent profile exists for every discovered device.
        for device in &self.devices {
            let key = config::camera_key(&device.name, &device.path, device.vid, device.pid);
            self.config.profile_mut(&key, &device.name);
        }

        let tokens: Vec<String> = self
            .config
            .general
            .device_tokens
            .iter()
            .map(|token| token.trim().to_lowercase())
            .filter(|token| !token.is_empty())
            .collect();

        let visible_devices: Vec<DeviceInfo> = self
            .devices
            .iter()
            .filter(|device| {
                let key = config::camera_key(&device.name, &device.path, device.vid, device.pid);
                !self.config.profile(&key).map(|p| p.hidden).unwrap_or(false)
            })
            .cloned()
            .collect();

        let mut selected: Vec<DeviceInfo> = visible_devices
            .iter()
            .filter(|device| {
                let name = device.name.to_lowercase();
                tokens.is_empty() || tokens.iter().any(|token| token == "*" || name.contains(token))
            })
            .cloned()
            .collect();
        if selected.is_empty() {
            selected = visible_devices;
        }

        // Deterministic ordering: pinned cameras first, then alphabetical by (name, key).
        let pinned = &self.config.general.pinned_cameras;
        selected.sort_by_key(|device| {
            let key = config::camera_key(&device.name, &device.path, device.vid, device.pid);
            let pin_rank = pinned
                .iter()
                .position(|k| k == &key)
                .unwrap_or(usize::MAX);
            (pin_rank, device.name.to_ascii_lowercase(), key)
        });
        selected.truncate(NUM_CAMERAS);

        let prev_key = self.current_camera_key();
        let mut errors = Vec::new();
        self.cameras.clear();
        for (idx, device) in selected.into_iter().enumerate() {
            match Camera::open(
                &device,
                self.config.general.use_logitech_motion,
                self.config.general.motor_interval_ms,
            ) {
                Ok(camera) => {
                    let key = camera.device_key();
                    self.config.migrate_legacy_labels(&key, idx, &device.name);
                    if let Some(profile) = self.config.profile(&key) {
                        if profile.restore_image_on_start {
                            camera.apply_image_settings(&profile.saved_image);
                        }
                    }
                    self.cameras.push(camera);
                }
                Err(err) => errors.push(format!("{}: {err}", device.name)),
            }
        }

        if let Some(prev) = prev_key {
            if let Some(pos) = self.cameras.iter().position(|c| c.device_key() == prev) {
                self.current = pos;
            } else if self.current >= self.cameras.len() {
                self.current = 0;
            }
        } else if self.current >= self.cameras.len() {
            self.current = 0;
        }

        self.memory_armed = false;
        self.memory_deadline = None;

        if reset_to_home {
            for camera in &self.cameras {
                let _ = camera.home();
            }
        }

        if self.cameras.is_empty() {
            if errors.is_empty() {
                self.set_status(
                    "Aucune caméra détectée. Vérifiez la connexion USB puis actualisez.",
                    RED,
                );
            } else {
                self.set_status(format!("Aucune caméra accessible — {}", errors.join(" · ")), RED);
            }
        } else if errors.is_empty() {
            self.set_status(
                format!(
                    "{} caméra{} prête{}",
                    self.cameras.len(),
                    if self.cameras.len() > 1 { "s" } else { "" },
                    if self.cameras.len() > 1 { "s" } else { "" }
                ),
                GREEN,
            );
        } else {
            self.set_status(
                format!(
                    "{} caméra(s) active(s), {} inaccessible(s)",
                    self.cameras.len(),
                    errors.len()
                ),
                ORANGE,
            );
        }
        self.refresh_image();
    }

    fn refresh_image(&mut self) {
        self.focus_auto = false;
        self.exposure_auto = true;
        self.white_balance_auto = true;
        if let Some(camera) = self.cameras.get(self.current) {
            if let Some((value, auto)) = camera.focus() {
                self.focus = value;
                self.focus_auto = auto;
            } else if let Some(range) = camera.focus_range {
                self.focus = range.midpoint();
            }
            self.camera_zoom = camera.zoom_abs();
            self.brightness = camera
                .brightness()
                .or(camera.brightness_range.map(|r| r.default))
                .unwrap_or(0);
            self.contrast = camera
                .contrast()
                .or(camera.contrast_range.map(|r| r.default))
                .unwrap_or(0);
            self.saturation = camera
                .saturation()
                .or(camera.saturation_range.map(|r| r.default))
                .unwrap_or(0);
            if let Some((v, auto)) = camera.exposure() {
                self.exposure = v;
                self.exposure_auto = auto;
            } else if let Some(r) = camera.exposure_range {
                self.exposure = r.default;
            }
            if let Some((v, auto)) = camera.white_balance() {
                self.white_balance = v;
                self.white_balance_auto = auto;
            } else if let Some(r) = camera.white_balance_range {
                self.white_balance = r.default;
            }
            self.gain = camera.gain().or(camera.gain_range.map(|r| r.default)).unwrap_or(0);
            self.sharpness = camera.sharpness().or(camera.sharpness_range.map(|r| r.default)).unwrap_or(0);
            self.backlight = camera.backlight().or(camera.backlight_range.map(|r| r.default)).unwrap_or(0);
            self.power_line_freq = camera.power_line_freq().or(camera.power_line_freq_range.map(|r| r.default)).unwrap_or(0);
            self.gamma = camera.gamma().or(camera.gamma_range.map(|r| r.default)).unwrap_or(0);
            self.hue = camera.hue().or(camera.hue_range.map(|r| r.default)).unwrap_or(0);
        } else {
            self.focus = 0;
            self.camera_zoom = None;
            self.brightness = 0;
            self.contrast = 0;
            self.saturation = 0;
            self.exposure = 0;
            self.white_balance = 4600;
            self.gain = 0;
            self.sharpness = 0;
            self.backlight = 0;
            self.power_line_freq = 0;
            self.gamma = 0;
            self.hue = 0;
        }
        self.last_poll = Instant::now();
    }

    fn sync_saved_image_profile(&mut self) {
        let Some(camera) = self.cameras.get(self.current) else {
            return;
        };
        let key = camera.device_key();
        let name = camera.info().name.clone();
        let snap = camera.capture_image_settings();
        let profile = self.config.profile_mut(&key, &name);
        profile.saved_image = snap;
        self.mark_dirty();
    }

    fn select_camera(&mut self, index: usize) {
        if index < self.cameras.len() && index != self.current {
            self.current = index;
            self.memory_armed = false;
            self.memory_deadline = None;
            self.renaming_preset = None;
            self.refresh_image();
            if let Some(camera) = self.cameras.get(index) {
                self.set_status(
                    format!("Caméra {} · {}", index + 1, camera.info().name),
                    MUTED,
                );
            }
        }
    }

    fn focus_range(&self) -> Option<Range> {
        self.cameras.get(self.current).and_then(|c| c.focus_range)
    }

    fn focus_display(&self) -> i32 {
        match self.focus_range() {
            Some(range) if self.config.axes.invert_focus => range.min + range.max - self.focus,
            _ => self.focus,
        }
    }

    fn set_focus_display(&mut self, display: i32) {
        let Some(range) = self.focus_range() else {
            return;
        };
        let actual = if self.config.axes.invert_focus {
            range.min + range.max - display
        } else {
            display
        };
        self.focus = range.clamp(actual);
        self.focus_auto = false;
        self.focus_changed_at = Some(Instant::now());
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.set_focus(self.focus, false) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn set_auto_focus(&mut self, auto: bool) {
        self.focus_auto = auto;
        self.focus_changed_at = Some(Instant::now());
        if let Some(camera) = self.cameras.get(self.current) {
            let result = if auto {
                camera.set_focus(0, true)
            } else {
                camera.set_focus(self.focus, false)
            };
            if let Err(err) = result {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn toggle_auto_focus(&mut self) {
        self.set_auto_focus(!self.focus_auto);
    }

    fn set_brightness(&mut self, value: i32) {
        self.brightness = value;
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.set_brightness(value) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn set_contrast(&mut self, value: i32) {
        self.contrast = value;
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.set_contrast(value) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn set_saturation(&mut self, value: i32) {
        self.saturation = value;
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.set_saturation(value) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn set_exposure(&mut self, value: i32, auto: bool) {
        self.exposure = value;
        self.exposure_auto = auto;
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.set_exposure(value, auto) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn set_white_balance(&mut self, value: i32, auto: bool) {
        self.white_balance = value;
        self.white_balance_auto = auto;
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.set_white_balance(value, auto) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn set_gain(&mut self, value: i32) {
        self.gain = value;
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.set_gain(value) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn set_sharpness(&mut self, value: i32) {
        self.sharpness = value;
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.set_sharpness(value) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn set_backlight(&mut self, value: i32) {
        self.backlight = value;
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.set_backlight(value) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn set_power_line_freq(&mut self, value: i32) {
        self.power_line_freq = value;
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.set_power_line_freq(value) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn set_gamma(&mut self, value: i32) {
        self.gamma = value;
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.set_gamma(value) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn set_hue(&mut self, value: i32) {
        self.hue = value;
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.set_hue(value) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.sync_saved_image_profile();
    }

    fn reset_image(&mut self) {
        if let Some(camera) = self.cameras.get(self.current) {
            if let Some(range) = camera.focus_range {
                self.focus_auto = true;
                self.focus = range.default;
                let _ = camera.set_focus(range.default, true);
            }
            if let Some(range) = camera.exposure_range {
                self.exposure_auto = true;
                self.exposure = range.default;
                let _ = camera.set_exposure(range.default, true);
            }
            if let Some(range) = camera.brightness_range {
                self.brightness = range.default;
                let _ = camera.set_brightness(range.default);
            }
            if let Some(range) = camera.contrast_range {
                self.contrast = range.default;
                let _ = camera.set_contrast(range.default);
            }
            if let Some(range) = camera.saturation_range {
                self.saturation = range.default;
                let _ = camera.set_saturation(range.default);
            }
            if let Some(range) = camera.white_balance_range {
                self.white_balance_auto = true;
                self.white_balance = range.default;
                let _ = camera.set_white_balance(range.default, true);
            }
            if let Some(range) = camera.gain_range {
                self.gain = range.default;
                let _ = camera.set_gain(range.default);
            }
            if let Some(range) = camera.sharpness_range {
                self.sharpness = range.default;
                let _ = camera.set_sharpness(range.default);
            }
            if let Some(range) = camera.backlight_range {
                self.backlight = range.default;
                let _ = camera.set_backlight(range.default);
            }
            if let Some(range) = camera.power_line_freq_range {
                self.power_line_freq = range.default;
                let _ = camera.set_power_line_freq(range.default);
            }
            if let Some(range) = camera.gamma_range {
                self.gamma = range.default;
                let _ = camera.set_gamma(range.default);
            }
            if let Some(range) = camera.hue_range {
                self.hue = range.default;
                let _ = camera.set_hue(range.default);
            }
        } else {
            return;
        }
        self.focus_changed_at = Some(Instant::now());
        self.sync_saved_image_profile();
        self.set_status("Image et mise au point réinitialisées", GREEN);
    }

    fn pan(&mut self, logical: i32) {
        self.pan_scaled(logical, 1.0);
    }

    fn pan_scaled(&mut self, logical: i32, speed_scale: f32) {
        let direction = if self.config.axes.invert_pan { -logical } else { logical };
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.pan_scaled(direction, speed_scale) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.clear_active_preset_for_current();
    }

    fn pan_start(&mut self, logical: i32) {
        let direction = if self.config.axes.invert_pan { -logical } else { logical };
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.start_pan(direction) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.clear_active_preset_for_current();
    }

    fn tilt(&mut self, logical: i32) {
        self.tilt_scaled(logical, 1.0);
    }

    fn tilt_scaled(&mut self, logical: i32, speed_scale: f32) {
        let direction = if self.config.axes.invert_tilt { -logical } else { logical };
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.tilt_scaled(direction, speed_scale) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.clear_active_preset_for_current();
    }

    fn tilt_start(&mut self, logical: i32) {
        let direction = if self.config.axes.invert_tilt { -logical } else { logical };
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.start_tilt(direction) {
                self.set_status(err.to_string(), RED);
            }
        }
        self.clear_active_preset_for_current();
    }

    fn zoom(&mut self, logical: i32) {
        self.zoom_scaled(logical, 1.0);
    }

    fn zoom_scaled(&mut self, logical: i32, speed_scale: f32) {
        let direction = if self.config.axes.invert_zoom { -logical } else { logical };
        if let Some(camera) = self.cameras.get(self.current) {
            if let Err(err) = camera.zoom_scaled(direction, speed_scale) {
                self.set_status(err.to_string(), RED);
            } else {
                self.camera_zoom = camera.zoom_abs();
            }
        }
        self.clear_active_preset_for_current();
    }

    fn home(&mut self) {
        self.home_for(self.current);
    }

    fn home_for(&mut self, camera_index: usize) {
        if let Some(camera) = self.cameras.get(camera_index) {
            let name = camera.info().name.clone();
            let key = camera.device_key();
            if self
                .last_preset_times
                .get(&key)
                .map(|t| t.elapsed() < Duration::from_millis(1800))
                .unwrap_or(false)
            {
                let _ = camera.cancel_preset_motion();
                std::thread::sleep(Duration::from_millis(50));
            }
            if let Err(err) = camera.home() {
                self.set_status(err.to_string(), RED);
            } else {
                self.last_preset_times.insert(key.clone(), Instant::now());
                self.active_presets.remove(&key);
                self.set_status(format!("Position d'accueil · {name}"), GREEN);
                if camera_index == self.current {
                    self.refresh_image();
                }
            }
        }
    }

    fn toggle_memory(&mut self) {
        if let Some(key) = self.current_camera_key() {
            if self.config.profile(&key).map(|p| p.lock_presets).unwrap_or(false) {
                self.memory_armed = false;
                self.memory_deadline = None;
                self.set_status("Préréglages verrouillés pour cette caméra", ORANGE);
                return;
            }
        }
        self.memory_armed = !self.memory_armed;
        self.memory_deadline = if self.memory_armed {
            Some(Instant::now() + Duration::from_secs(6))
        } else {
            None
        };
        if self.memory_armed {
            self.set_status(
                "Mode mémoire : cliquez 1–8 pour enregistrer",
                ORANGE,
            );
        }
    }

    fn preset(&mut self, slot: usize) {
        self.preset_for(self.current, slot);
    }

    fn preset_for(&mut self, camera_index: usize, slot: usize) {
        // Prevent cross-camera accidental overwrite when M was armed on another camera.
        let store = self.memory_armed && camera_index == self.current;
        if store {
            self.memory_armed = false;
            self.memory_deadline = None;
        }
        self.preset_exec(camera_index, slot, store);
    }

    fn preset_exec(&mut self, camera_index: usize, slot: usize, store: bool) {
        if slot >= NUM_PRESETS {
            return;
        }
        let Some(camera) = self.cameras.get(camera_index) else {
            return;
        };
        let key = camera.device_key();
        let cam_name = camera.info().name.clone();
        let profile = self.config.profile_mut(&key, &cam_name).clone();
        let mode = camera.effective_preset_mode(profile.preset_mode);

        if store {
            if profile.lock_presets {
                self.set_status("Préréglages verrouillés pour cette caméra", ORANGE);
                return;
            }
            let result = match mode {
                PresetMode::Software => {
                    let mut snap = camera.capture_preset(profile.include_image_in_presets);
                    snap.label = profile.presets[slot].label.clone();
                    self.config.profile_mut(&key, &cam_name).presets[slot] = snap;
                    self.mark_dirty();
                    self.persist();
                    Ok(())
                }
                PresetMode::Hardware => {
                    let res = camera.save_hardware_preset(slot, profile.hw_slot_offset);
                    if res.is_ok() {
                        self.config.profile_mut(&key, &cam_name).presets[slot].saved = true;
                        self.mark_dirty();
                        self.persist();
                    }
                    res
                }
                PresetMode::Hybrid | PresetMode::Auto => {
                    let res = camera.save_hardware_preset(slot, profile.hw_slot_offset);
                    if res.is_ok() {
                        let mut snap = camera.capture_preset(profile.include_image_in_presets);
                        snap.pan = None;
                        snap.tilt = None;
                        snap.label = profile.presets[slot].label.clone();
                        self.config.profile_mut(&key, &cam_name).presets[slot] = snap;
                        self.mark_dirty();
                        self.persist();
                    }
                    res
                }
            };
            match result {
                Ok(()) => {
                    self.active_presets.insert(key, slot);
                    self.set_status(format!("P{} mémorisé", slot + 1), GREEN);
                }
                Err(err) => self.set_status(err.to_string(), RED),
            }
            return;
        }

        // Recall path
        if matches!(mode, PresetMode::Hardware | PresetMode::Hybrid) {
            if self.active_presets.get(&key).copied() == Some(slot)
                && self
                    .last_preset_times
                    .get(&key)
                    .map(|t| t.elapsed() < Duration::from_millis(800))
                    .unwrap_or(false)
            {
                return;
            }
            if self
                .last_preset_times
                .get(&key)
                .map(|t| t.elapsed() < Duration::from_millis(1800))
                .unwrap_or(false)
            {
                let _ = camera.cancel_preset_motion();
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        let stored = profile.presets[slot].clone();
        let result = match mode {
            PresetMode::Software => {
                camera.apply_software_preset(&stored, profile.include_image_in_presets)
            }
            PresetMode::Hardware => camera.recall_hardware_preset(slot, profile.hw_slot_offset),
            PresetMode::Hybrid | PresetMode::Auto => {
                let res = camera.recall_hardware_preset(slot, profile.hw_slot_offset);
                if res.is_ok() {
                    let mut extra = stored.clone();
                    extra.pan = None;
                    extra.tilt = None;
                    if extra.zoom.is_some() || extra.focus.is_some() || profile.include_image_in_presets {
                        let _ = camera.apply_software_preset(&extra, profile.include_image_in_presets);
                    }
                }
                res
            }
        };

        match result {
            Ok(()) => {
                self.last_preset_times.insert(key.clone(), Instant::now());
                self.active_presets.insert(key, slot);
                self.set_status(format!("P{} rappelé", slot + 1), GREEN);
                if camera_index == self.current {
                    self.refresh_image();
                }
            }
            Err(err) => self.set_status(err.to_string(), RED),
        }
    }

    fn stop_motion(&mut self) {
        if let Some(camera) = self.cameras.get(self.current) {
            let _ = camera.stop_motion();
        }
    }

    fn execute_action(&mut self, action: HotkeyAction, camera: Option<usize>) {
        let target = camera.filter(|index| *index < self.cameras.len());
        match action {
            HotkeyAction::Camera1 => self.select_camera(0),
            HotkeyAction::Camera2 => self.select_camera(1),
            HotkeyAction::Camera3 => self.select_camera(2),
            HotkeyAction::Home => match target {
                Some(index) => self.home_for(index),
                None => self.home(),
            },
            HotkeyAction::Preset1
            | HotkeyAction::Preset2
            | HotkeyAction::Preset3
            | HotkeyAction::Preset4
            | HotkeyAction::Preset5
            | HotkeyAction::Preset6
            | HotkeyAction::Preset7
            | HotkeyAction::Preset8 => {
                if let Some(slot) = action.preset_slot() {
                    match target {
                        Some(index) => self.preset_for(index, slot),
                        None => self.preset(slot),
                    }
                }
            }
            HotkeyAction::Memory => self.toggle_memory(),
            HotkeyAction::PanLeft => self.pan(-1),
            HotkeyAction::PanRight => self.pan(1),
            HotkeyAction::PanUp => self.tilt(1),
            HotkeyAction::PanDown => self.tilt(-1),
            HotkeyAction::ZoomIn => self.zoom(1),
            HotkeyAction::ZoomOut => self.zoom(-1),
            HotkeyAction::ToggleAutoFocus => self.toggle_auto_focus(),
            HotkeyAction::OpenSettings => {
                self.show_settings = !self.show_settings;
            }
        }
    }

    fn apply_remote(&mut self, command: RemoteCommand) {
        if command.camera >= self.cameras.len() {
            self.set_status("Commande vers une caméra non connectée", RED);
            return;
        }
        let steps = command.steps.clamp(1, 10);
        for action in command.actions {
            match action {
                RemoteAction::SelectCamera => {
                    self.select_camera(command.camera);
                }
                RemoteAction::Home => {
                    self.home_for(command.camera);
                }
                RemoteAction::Pan(direction) => {
                    let direction = if self.config.axes.invert_pan {
                        -direction
                    } else {
                        direction
                    };
                    let mut err_msg = None;
                    if let Some(camera) = self.cameras.get(command.camera) {
                        let key = camera.device_key();
                        for _ in 0..steps {
                            if let Err(err) = camera.pan(direction) {
                                err_msg = Some(err.to_string());
                                break;
                            }
                        }
                        self.active_presets.remove(&key);
                    }
                    if let Some(msg) = err_msg {
                        self.set_status(msg, RED);
                    }
                }
                RemoteAction::Tilt(direction) => {
                    let direction = if self.config.axes.invert_tilt {
                        -direction
                    } else {
                        direction
                    };
                    let mut err_msg = None;
                    if let Some(camera) = self.cameras.get(command.camera) {
                        let key = camera.device_key();
                        for _ in 0..steps {
                            if let Err(err) = camera.tilt(direction) {
                                err_msg = Some(err.to_string());
                                break;
                            }
                        }
                        self.active_presets.remove(&key);
                    }
                    if let Some(msg) = err_msg {
                        self.set_status(msg, RED);
                    }
                }
                RemoteAction::Zoom(direction) => {
                    let direction = if self.config.axes.invert_zoom {
                        -direction
                    } else {
                        direction
                    };
                    let mut err_msg = None;
                    let mut new_zoom = None;
                    if let Some(camera) = self.cameras.get(command.camera) {
                        let key = camera.device_key();
                        for _ in 0..steps {
                            if let Err(err) = camera.zoom(direction) {
                                err_msg = Some(err.to_string());
                                break;
                            }
                        }
                        if command.camera == self.current {
                            new_zoom = camera.zoom_abs();
                        }
                        self.active_presets.remove(&key);
                    }
                    if let Some(z) = new_zoom {
                        self.camera_zoom = Some(z);
                    }
                    if let Some(msg) = err_msg {
                        self.set_status(msg, RED);
                    }
                }
                RemoteAction::FocusAuto(auto) => {
                    let mut err_msg = None;
                    let mut updated = false;
                    if let Some(camera) = self.cameras.get(command.camera) {
                        if let Err(err) = camera.set_focus(self.focus, auto) {
                            err_msg = Some(err.to_string());
                        } else if command.camera == self.current {
                            updated = true;
                        }
                    }
                    if updated {
                        self.focus_auto = auto;
                        self.focus_changed_at = Some(Instant::now());
                    }
                    if let Some(msg) = err_msg {
                        self.set_status(msg, RED);
                    }
                }
                RemoteAction::Focus(val) => {
                    let mut err_msg = None;
                    let mut updated = false;
                    if let Some(camera) = self.cameras.get(command.camera) {
                        if let Err(err) = camera.set_focus(val, false) {
                            err_msg = Some(err.to_string());
                        } else if command.camera == self.current {
                            updated = true;
                        }
                    }
                    if updated {
                        self.focus = val;
                        self.focus_auto = false;
                        self.focus_changed_at = Some(Instant::now());
                    }
                    if let Some(msg) = err_msg {
                        self.set_status(msg, RED);
                    }
                }
                RemoteAction::Restore(slot) => {
                    self.preset_exec(command.camera, slot, false);
                }
                RemoteAction::Store(slot) => {
                    self.preset_exec(command.camera, slot, true);
                }
            }
        }
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        let mut events = Vec::new();
        if let Some(rx) = &self.platform_rx {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            match event {
                PlatformEvent::Hotkey((action, camera)) => self.execute_action(action, camera),
                PlatformEvent::Message(message) => {
                    if message.activate && message.command.is_none() {
                        self.show_settings = false;
                        self.set_window_visible_state(ctx, true);
                    }
                    if let Some(command) = message.command {
                        self.apply_remote(command);
                    }
                }
                PlatformEvent::HotkeyError { target, message } => {
                    self.hotkey_errors.insert(target, message);
                }
                PlatformEvent::DeviceChanged => {
                    self.pending_hotplug_at = Some(Instant::now() + Duration::from_millis(600));
                }
                PlatformEvent::TrayShow => {
                    self.set_window_visible_state(ctx, true);
                }
                PlatformEvent::TrayHide => {
                    self.set_window_visible_state(ctx, false);
                }
                PlatformEvent::TraySettings => {
                    self.set_window_visible_state(ctx, true);
                    self.show_settings = true;
                }
                PlatformEvent::TrayRescan => {
                    self.rescan(false);
                }
                PlatformEvent::TrayQuit => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    fn set_window_visible_state(&mut self, ctx: &egui::Context, visible: bool) {
        self.window_hidden = !visible;
        if let Some(platform) = &self.platform {
            platform.set_tray_hidden(!visible, self.config.general.always_on_top);
        }
        if visible {
            self.applied_alpha_byte = None;
            self.applied_always_on_top = None;
            self.last_applied_inner_size = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn start_watchdog(&mut self, hwnd: isize) {
        self.stop_watchdog();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        self.watchdog_thread = Some(thread::spawn(move || {
            // Mirrors the original MFC guard thread: ask the window to process
            // a harmless message. If a blocking USB/driver call freezes the UI
            // thread, terminate the process so the operator can relaunch.
            while !stop_thread.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(1));
                if stop_thread.load(Ordering::Relaxed) {
                    break;
                }
                let mut result = 0usize;
                let ok = unsafe {
                    windows::Win32::UI::WindowsAndMessaging::SendMessageTimeoutW(
                        windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void),
                        windows::Win32::UI::WindowsAndMessaging::WM_NULL,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                        windows::Win32::UI::WindowsAndMessaging::SMTO_ABORTIFHUNG
                            | windows::Win32::UI::WindowsAndMessaging::SMTO_NORMAL,
                        1000,
                        Some(&mut result),
                    )
                };
                if ok.0 == 0 {
                    std::process::exit(10);
                }
            }
        }));
        self.watchdog_stop = Some(stop);
    }

    fn stop_watchdog(&mut self) {
        if let Some(stop) = self.watchdog_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(thread) = self.watchdog_thread.take() {
            let _ = thread.join();
        }
    }

    fn reload_hotkeys(&mut self) {
        self.hotkey_errors.clear();
        if let Some(platform) = &self.platform {
            platform.reload_hotkeys(self.config.hotkeys.clone());
        }
    }

    fn start_hotkey_edit(&mut self, index: usize) {
        let Some(binding) = self.config.binding(index) else {
            return;
        };
        self.editing_binding = Some(index);
        self.draft = DraftHotkey::from_hotkey(binding.hotkey.as_ref());
        self.capture_error = None;
        if let Some(platform) = &self.platform {
            platform.reload_hotkeys(Vec::new());
        }
    }

    fn cancel_hotkey_edit(&mut self) {
        self.editing_binding = None;
        self.capture_error = None;
        self.reload_hotkeys();
    }

    fn commit_hotkey_edit(&mut self) {
        let Some(index) = self.editing_binding else {
            return;
        };
        let hotkey = self.draft.to_hotkey();
        if hotkeys::key_to_vk(&hotkey.key).is_none() {
            self.capture_error = Some("Touche invalide".into());
            return;
        }
        if !hotkey.has_modifier() && !hotkey.key.starts_with('F') {
            self.capture_error =
                Some("Ajoutez au moins Ctrl, Alt, Maj ou Win (ou utilisez une touche F).".into());
            return;
        }
        if let Some(binding) = self.config.hotkeys.get_mut(index) {
            binding.hotkey = Some(hotkey);
        }
        self.editing_binding = None;
        self.capture_error = None;
        self.mark_dirty();
        self.persist();
        self.reload_hotkeys();
        self.set_status("Raccourci enregistré", GREEN);
    }

    fn clear_hotkey(&mut self, index: usize) {
        if let Some(binding) = self.config.hotkeys.get_mut(index) {
            binding.hotkey = None;
        }
        self.editing_binding = None;
        self.capture_error = None;
        self.mark_dirty();
        self.persist();
        self.reload_hotkeys();
    }

    fn reset_hotkeys(&mut self) {
        self.config.hotkeys = config::default_hotkeys();
        self.editing_binding = None;
        self.capture_error = None;
        self.mark_dirty();
        self.persist();
        self.reload_hotkeys();
    }

    fn process_hotkey_capture(&mut self, ctx: &egui::Context) {
        if self.editing_binding.is_none() || !self.draft.listening {
            return;
        }
        let numpad = hotkeys::poll_pressed_numpad_key();
        let numpad_edge = if numpad != self.prev_numpad_key {
            self.prev_numpad_key = numpad;
            numpad
        } else {
            None
        };
        let pressed = numpad_edge.or_else(|| {
            ctx.input(|input| {
                input.events.iter().find_map(|event| {
                    if let egui::Event::Key {
                        key,
                        pressed: true,
                        ..
                    } = event
                    {
                        hotkeys::key_from_egui(*key)
                    } else {
                        None
                    }
                })
            })
        });
        if let Some(key) = pressed {
            if key == "Escape" {
                self.cancel_hotkey_edit();
                return;
            }
            self.draft.key = key.to_string();
            let modifiers = hotkeys::current_modifiers();
            if modifiers.ctrl || modifiers.alt || modifiers.shift || modifiers.win {
                self.draft.ctrl = modifiers.ctrl;
                self.draft.alt = modifiers.alt;
                self.draft.shift = modifiers.shift;
                self.draft.win = modifiers.win;
            }
            self.draft.listening = false;
            self.capture_error = None;
        }
    }

    fn current_speed_scale(&self, ctx: &egui::Context) -> f32 {
        ctx.input(|i| {
            if i.modifiers.shift {
                0.45
            } else if i.modifiers.ctrl {
                2.2
            } else {
                1.0
            }
        })
    }

    fn process_local_input(&mut self, ctx: &egui::Context) {
        if self.show_settings || self.editing_binding.is_some() {
            self.prev_numpad_key = None;
            return;
        }
        let focused = ctx.input(|i| i.focused) && !ctx.wants_keyboard_input();
        let speed = self.current_speed_scale(ctx);

        // Mouse wheel over toolbar: Focus slider if hovered, else Zoom
        let scroll_y = ctx.input(|i| i.smooth_scroll_delta.y);
        if scroll_y.abs() > 0.5 {
            let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
            let over_focus = pointer_pos
                .and_then(|p| self.focus_slider_rect.map(|r| r.expand(6.0).contains(p)))
                .unwrap_or(false);
            if over_focus {
                if let Some(range) = self.focus_range() {
                    let step = ((range.max - range.min) / 40).max(range.step.max(1));
                    let scaled = ((step as f32) * speed).round().max(1.0) as i32;
                    let dir = if scroll_y > 0.0 { 1 } else { -1 };
                    let next = range.clamp(self.focus_display() + dir * scaled);
                    self.set_focus_display(next);
                }
            } else if focused || pointer_pos.is_some() {
                let dir = if scroll_y > 0.0 { 1 } else { -1 };
                self.zoom_scaled(dir, speed);
            }
        }

        if !focused {
            self.prev_numpad_key = None;
            return;
        }

        // Edge-detected Numpad keys (0..9, +, -, /, *)
        let numpad = hotkeys::poll_pressed_numpad_key();
        let numpad_edge = if numpad != self.prev_numpad_key {
            self.prev_numpad_key = numpad;
            numpad
        } else {
            None
        };
        if let Some(nk) = numpad_edge {
            let alt = ctx.input(|i| i.modifiers.alt);
            match nk {
                "Numpad0" => self.home(),
                "Numpad1" if alt => self.select_camera(0),
                "Numpad2" if alt => self.select_camera(1),
                "Numpad3" if alt => self.select_camera(2),
                "Numpad1" => self.preset(0),
                "Numpad2" => self.preset(1),
                "Numpad3" => self.preset(2),
                "Numpad4" => self.preset(3),
                "Numpad5" => self.preset(4),
                "Numpad6" => self.preset(5),
                "Numpad7" => self.preset(6),
                "Numpad8" => self.preset(7),
                "NumpadAdd" => self.zoom_scaled(1, speed),
                "NumpadSubtract" => self.zoom_scaled(-1, speed),
                "NumpadDivide" | "NumpadMultiply" => {
                    self.show_settings = !self.show_settings;
                }
                _ => {}
            }
            return;
        }
        if numpad.is_some() {
            return;
        }

        // Standard egui keys (when not handled as numpad above)
        let actions: Vec<egui::Event> = ctx.input(|i| i.events.clone());
        let mut alt_handled = false;
        let mut zoomed_in = false;
        let mut zoomed_out = false;
        let mut toggled_settings = false;
        for ev in &actions {
            match ev {
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    use egui::Key;
                    if modifiers.alt {
                        match key {
                            Key::Num1 => {
                                self.select_camera(0);
                                alt_handled = true;
                            }
                            Key::Num2 => {
                                self.select_camera(1);
                                alt_handled = true;
                            }
                            Key::Num3 => {
                                self.select_camera(2);
                                alt_handled = true;
                            }
                            Key::PageUp => {
                                self.select_camera(0);
                                alt_handled = true;
                            }
                            Key::PageDown => {
                                self.select_camera(1);
                                alt_handled = true;
                            }
                            _ => {}
                        }
                        if alt_handled {
                            continue;
                        }
                    }
                    let no_ctrl = !modifiers.ctrl && !modifiers.command;
                    match key {
                        Key::ArrowLeft => self.pan_scaled(-1, speed),
                        Key::ArrowRight => self.pan_scaled(1, speed),
                        Key::ArrowUp => self.tilt_scaled(1, speed),
                        Key::ArrowDown => self.tilt_scaled(-1, speed),
                        Key::Home => self.home(),
                        Key::PageUp | Key::Plus | Key::Equals if !zoomed_in => {
                            self.zoom_scaled(1, speed);
                            zoomed_in = true;
                        }
                        Key::PageDown | Key::Minus if !zoomed_out => {
                            self.zoom_scaled(-1, speed);
                            zoomed_out = true;
                        }
                        Key::M if no_ctrl => self.toggle_memory(),
                        Key::F if no_ctrl => self.toggle_auto_focus(),
                        Key::Slash if no_ctrl && !toggled_settings => {
                            self.show_settings = !self.show_settings;
                            toggled_settings = true;
                        }
                        Key::Num0 if no_ctrl => self.home(),
                        Key::Num1 if no_ctrl => self.preset(0),
                        Key::Num2 if no_ctrl => self.preset(1),
                        Key::Num3 if no_ctrl => self.preset(2),
                        Key::Num4 if no_ctrl => self.preset(3),
                        Key::Num5 if no_ctrl => self.preset(4),
                        Key::Num6 if no_ctrl => self.preset(5),
                        Key::Num7 if no_ctrl => self.preset(6),
                        Key::Num8 if no_ctrl => self.preset(7),
                        _ => {}
                    }
                }
                egui::Event::Text(txt) => {
                    if txt == "+" && !zoomed_in {
                        self.zoom_scaled(1, speed);
                        zoomed_in = true;
                    } else if txt == "-" && !zoomed_out {
                        self.zoom_scaled(-1, speed);
                        zoomed_out = true;
                    } else if (txt == "*" || txt == "/") && !toggled_settings {
                        self.show_settings = !self.show_settings;
                        toggled_settings = true;
                    }
                }
                _ => {}
            }
        }
    }

    fn process_hold(&mut self, action: HoldAction, down: bool, now: Instant, speed_scale: f32) {
        if !down {
            if let Some(state) = self.holding.get_mut(&action) {
                if state.active {
                    let was_continuous = state.continuous;
                    state.active = false;
                    state.continuous = false;
                    if was_continuous
                        && matches!(
                            action,
                            HoldAction::PanLeft
                                | HoldAction::PanRight
                                | HoldAction::PanUp
                                | HoldAction::PanDown
                        )
                    {
                        self.stop_motion();
                    }
                }
            }
            return;
        }

        let abs_only = self
            .cameras
            .get(self.current)
            .map(Camera::is_absolute_only_pt)
            .unwrap_or(false);

        let state = self.holding.entry(action).or_insert(HoldState {
            active: false,
            continuous: false,
            next: now,
        });

        if !state.active {
            state.active = true;
            state.continuous = false;
            state.next = now + Duration::from_millis(320);
            match action {
                HoldAction::PanLeft => self.pan_scaled(-1, speed_scale),
                HoldAction::PanRight => self.pan_scaled(1, speed_scale),
                HoldAction::PanUp => self.tilt_scaled(1, speed_scale),
                HoldAction::PanDown => self.tilt_scaled(-1, speed_scale),
                HoldAction::ZoomIn => self.zoom_scaled(1, speed_scale),
                HoldAction::ZoomOut => self.zoom_scaled(-1, speed_scale),
            }
        } else if now >= state.next {
            match action {
                HoldAction::PanLeft => {
                    if abs_only {
                        state.next = now + Duration::from_millis(90);
                        self.pan_scaled(-1, speed_scale);
                    } else if !state.continuous {
                        state.continuous = true;
                        self.pan_start(-1);
                    }
                }
                HoldAction::PanRight => {
                    if abs_only {
                        state.next = now + Duration::from_millis(90);
                        self.pan_scaled(1, speed_scale);
                    } else if !state.continuous {
                        state.continuous = true;
                        self.pan_start(1);
                    }
                }
                HoldAction::PanUp => {
                    if abs_only {
                        state.next = now + Duration::from_millis(90);
                        self.tilt_scaled(1, speed_scale);
                    } else if !state.continuous {
                        state.continuous = true;
                        self.tilt_start(1);
                    }
                }
                HoldAction::PanDown => {
                    if abs_only {
                        state.next = now + Duration::from_millis(90);
                        self.tilt_scaled(-1, speed_scale);
                    } else if !state.continuous {
                        state.continuous = true;
                        self.tilt_start(-1);
                    }
                }
                HoldAction::ZoomIn => {
                    state.next = now + Duration::from_millis(140);
                    self.zoom_scaled(1, speed_scale);
                }
                HoldAction::ZoomOut => {
                    state.next = now + Duration::from_millis(140);
                    self.zoom_scaled(-1, speed_scale);
                }
            }
        }
    }

    fn apply_always_on_top(&mut self, ctx: &egui::Context) {
        let wanted = self.config.general.always_on_top;
        if self.applied_always_on_top != Some(wanted) {
            let level = if wanted {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
            self.applied_always_on_top = Some(wanted);
        }
    }

    fn apply_saved_position(&mut self, ctx: &egui::Context) {
        if self.position_applied {
            return;
        }
        if let (Some(x), Some(y)) = (self.config.window.x, self.config.window.y) {
            let [w, h] = self.target_inner_size();
            let (cx, cy) = platform::clamp_to_monitor(x, y, w, h, ctx.pixels_per_point());
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(cx, cy)));
        }
        self.position_applied = true;
    }

    fn target_inner_size(&self) -> [f32; 2] {
        if self.cameras.is_empty() {
            return [260.0, 102.0];
        }
        let multi = self.cameras.len() > 1;
        let w = match (self.config.general.ultra_compact, multi) {
            (true, false) => 235.0,
            (true, true) => 266.0,
            (false, false) => 266.0,
            (false, true) => 297.0,
        };
        [w, 102.0]
    }

    fn apply_dynamic_size(&mut self, ctx: &egui::Context) {
        let target = self.target_inner_size();
        if self.last_applied_inner_size != Some(target) {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(target[0], target[1])));
            self.last_applied_inner_size = Some(target);
        }
    }

    fn track_window_position(&mut self, ctx: &egui::Context) {
        if self.frames_since_start < 3 || self.window_hidden {
            return;
        }
        if let Some(rect) = ctx.input(|input| input.viewport().outer_rect) {
            if rect.min.x < -10000.0 || rect.min.y < -10000.0 {
                return;
            }
            let x = Some(rect.min.x);
            let y = Some(rect.min.y);
            if self.config.window.x != x || self.config.window.y != y {
                self.config.window.x = x;
                self.config.window.y = y;
                self.dirty = true;
            }
        }
    }

    fn refresh_from_hardware(&mut self) {
        let Some(camera) = self.cameras.get(self.current) else {
            return;
        };
        let now = Instant::now();
        if self
            .focus_changed_at
            .map(|at| now.duration_since(at) < Duration::from_millis(900))
            .unwrap_or(false)
        {
            return;
        }
        if let Some((value, auto)) = camera.focus() {
            self.focus = value;
            self.focus_auto = auto;
        }
        self.camera_zoom = camera.zoom_abs();
        if let Some(value) = camera.brightness() {
            self.brightness = value;
        }
        if let Some(value) = camera.contrast() {
            self.contrast = value;
        }
        if let Some(value) = camera.saturation() {
            self.saturation = value;
        }
        if let Some((v, auto)) = camera.exposure() {
            self.exposure = v;
            self.exposure_auto = auto;
        }
        if let Some((v, auto)) = camera.white_balance() {
            self.white_balance = v;
            self.white_balance_auto = auto;
        }
        if let Some(v) = camera.gain() { self.gain = v; }
        if let Some(v) = camera.sharpness() { self.sharpness = v; }
        if let Some(v) = camera.backlight() { self.backlight = v; }
        if let Some(v) = camera.power_line_freq() { self.power_line_freq = v; }
        if let Some(v) = camera.gamma() { self.gamma = v; }
        if let Some(v) = camera.hue() { self.hue = v; }
        self.last_poll = now;
    }

    fn draw_title_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            // Status dot with tooltip
            let dot_color = self.status_kind;
            let (rect, dot_resp) = ui.allocate_exact_size(Vec2::new(7.0, 14.0), Sense::hover());
            ui.painter().circle_filled(rect.center(), 3.2, dot_color);
            dot_resp.on_hover_text(&self.status);

            let show_flash = self.status_kind == RED
                || (self.status_at.elapsed() < Duration::from_secs(3) && self.status_kind != MUTED);

            let (title_text, title_color) = if show_flash {
                let mut s = self.status.clone();
                if s.chars().count() > 24 {
                    s = format!("{}…", s.chars().take(23).collect::<String>());
                }
                (s, self.status_kind)
            } else if let Some(cam) = self.cameras.get(self.current) {
                let key = cam.device_key();
                let locked = self.config.profile(&key).map(|p| p.lock_presets).unwrap_or(false);
                let name = &cam.info().name;
                let max_chars = if self.config.general.ultra_compact { 13 } else { 18 };
                let short = if name.chars().count() > max_chars {
                    format!("{}…", name.chars().take(max_chars - 1).collect::<String>())
                } else {
                    name.clone()
                };
                let prefix = if locked { "[VERR] " } else { "" };
                (format!("{prefix}PTZ · {short}"), TEXT)
            } else {
                ("PTZ Control".to_string(), TEXT)
            };

            let title_lbl = ui.add(
                egui::Label::new(RichText::new(title_text).size(10.5).color(title_color).strong())
                    .selectable(false)
                    .sense(Sense::click_and_drag()),
            );
            if title_lbl.drag_started() {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            if let Some(cam) = self.cameras.get(self.current) {
                title_lbl.on_hover_text(format!(
                    "{} ({})\n{}",
                    cam.info().name,
                    cam.motion_mode_label(),
                    cam.capabilities_summary()
                ));
            }

            // Right controls
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;

                let (close_rect, close_resp) =
                    ui.allocate_exact_size(Vec2::new(16.0, 16.0), Sense::click());
                let close_hover = close_resp.hovered();
                if close_hover {
                    ui.painter()
                        .rect_filled(close_rect, CornerRadius::same(4), RED);
                }
                ui.painter().text(
                    close_rect.center(),
                    Align2::CENTER_CENTER,
                    "×",
                    FontId::proportional(13.0),
                    if close_hover { TEXT } else { MUTED },
                );
                if close_resp.on_hover_text("Fermer").clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }

                let (min_rect, min_resp) =
                    ui.allocate_exact_size(Vec2::new(16.0, 16.0), Sense::click());
                let min_hover = min_resp.hovered();
                if min_hover {
                    ui.painter()
                        .rect_filled(min_rect, CornerRadius::same(4), CARD_HOVER);
                }
                ui.painter().text(
                    min_rect.center(),
                    Align2::CENTER_CENTER,
                    "−",
                    FontId::proportional(12.5),
                    if min_hover { TEXT } else { MUTED },
                );
                let min_tip = if self.config.general.minimize_to_tray {
                    "Réduire dans la zone de notification"
                } else {
                    "Réduire"
                };
                if min_resp.on_hover_text(min_tip).clicked() {
                    if self.config.general.minimize_to_tray {
                        self.set_window_visible_state(ctx, false);
                    } else {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                }

                if self.config.general.ultra_compact {
                    let (set_rect, set_resp) =
                        ui.allocate_exact_size(Vec2::new(16.0, 16.0), Sense::click());
                    let set_hover = set_resp.hovered();
                    if self.show_settings || set_hover {
                        ui.painter().rect_filled(
                            set_rect,
                            CornerRadius::same(4),
                            if self.show_settings { ACCENT_SOFT } else { CARD_HOVER },
                        );
                    }
                    ui.painter().text(
                        set_rect.center(),
                        Align2::CENTER_CENTER,
                        "⚙",
                        FontId::proportional(11.0),
                        if self.show_settings || set_hover { TEXT } else { MUTED },
                    );
                    if set_resp.on_hover_text("Paramètres").clicked() {
                        self.show_settings = !self.show_settings;
                    }

                    let (res_rect, res_resp) =
                        ui.allocate_exact_size(Vec2::new(16.0, 16.0), Sense::click());
                    if res_resp.hovered() {
                        ui.painter()
                            .rect_filled(res_rect, CornerRadius::same(4), CARD_HOVER);
                    }
                    ui.painter().text(
                        res_rect.center(),
                        Align2::CENTER_CENTER,
                        "⟳",
                        FontId::proportional(11.0),
                        if res_resp.hovered() { TEXT } else { MUTED },
                    );
                    if res_resp.on_hover_text("Actualiser les caméras").clicked() {
                        self.rescan(false);
                    }

                    let pinned = self.config.general.always_on_top;
                    let (pin_rect, pin_resp) =
                        ui.allocate_exact_size(Vec2::new(16.0, 16.0), Sense::click());
                    if pinned || pin_resp.hovered() {
                        ui.painter().rect_filled(
                            pin_rect,
                            CornerRadius::same(4),
                            if pinned { ACCENT_SOFT } else { CARD_HOVER },
                        );
                    }
                    let pin_color = if pinned { ACCENT } else { MUTED };
                    let c = pin_rect.center();
                    ui.painter().circle_filled(c + Vec2::new(0.0, -2.5), 2.5, pin_color);
                    ui.painter().line_segment(
                        [c + Vec2::new(-3.0, 0.5), c + Vec2::new(3.0, 0.5)],
                        Stroke::new(1.5_f32, pin_color),
                    );
                    ui.painter().line_segment(
                        [c + Vec2::new(0.0, 0.5), c + Vec2::new(0.0, 4.5)],
                        Stroke::new(1.4_f32, pin_color),
                    );
                    if pin_resp
                        .on_hover_text(if pinned {
                            "Toujours au-dessus : actif"
                        } else {
                            "Toujours au-dessus : inactif"
                        })
                        .clicked()
                    {
                        self.config.general.always_on_top = !pinned;
                        self.mark_dirty();
                    }
                }

                if !self.hotkey_errors.is_empty() {
                    let warn_txt = format!("⚠{}", self.hotkey_errors.len());
                    let (warn_rect, warn_resp) =
                        ui.allocate_exact_size(Vec2::new(24.0, 16.0), Sense::click());
                    ui.painter().rect_filled(
                        warn_rect,
                        CornerRadius::same(4),
                        Color32::from_rgb(60, 35, 20),
                    );
                    ui.painter().text(
                        warn_rect.center(),
                        Align2::CENTER_CENTER,
                        &warn_txt,
                        FontId::proportional(10.0),
                        ORANGE,
                    );
                    let warn_resp = warn_resp.on_hover_text(format!(
                        "{} raccourci(s) indisponible(s). Cliquez pour configurer.",
                        self.hotkey_errors.len()
                    ));
                    if warn_resp.clicked() {
                        self.show_settings = true;
                        self.settings_tab = SettingsTab::Hotkeys;
                    }
                }

                // Middle area is draggable
                let avail = ui.available_size_before_wrap();
                if avail.x > 4.0 {
                    let (_, drag) = ui.allocate_exact_size(
                        Vec2::new(avail.x, 16.0),
                        Sense::click_and_drag(),
                    );
                    if drag.drag_started() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                }
            });
        });
    }

    fn draw_main(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .inner_margin(Margin::symmetric(5, 4)),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);
                ui.spacing_mut().button_padding = Vec2::new(1.0, 1.0);

                self.draw_title_row(ui, ctx);

                if self.cameras.is_empty() {
                    self.draw_empty_state(ui);
                } else {
                    self.draw_toolbar(ui);
                }
            });
    }

    fn draw_empty_state(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(4.0);
            ui.label(
                RichText::new("Aucune caméra détectée")
                    .size(11.5)
                    .color(TEXT)
                    .strong(),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let avail = ui.available_width();
                if avail > 186.0 {
                    ui.add_space((avail - 186.0) / 2.0);
                }
                if compact_button(ui, "⟳ Actualiser", Vec2::new(90.0, 24.0), ACCENT_SOFT, TEXT)
                    .clicked()
                {
                    self.rescan(false);
                }
                if compact_button(ui, "⚙ Paramètres", Vec2::new(90.0, 24.0), CARD, MUTED).clicked()
                {
                    self.show_settings = true;
                    self.settings_tab = SettingsTab::General;
                }
            });
        });
    }

    fn draw_toolbar(&mut self, ui: &mut egui::Ui) {
        let btn_size = Vec2::new(27.0, 24.0);
        let spacing = 2.0;
        let total_h = btn_size.y * 3.0 + spacing * 2.0;
        let speed = self.current_speed_scale(ui.ctx());
        self.focus_slider_rect = None;

        let zoom_tip = |prefix: &str, zoom: Option<i32>, range: Option<Range>| -> String {
            match (zoom, range) {
                (Some(z), Some(r)) if r.max > r.min => {
                    let pct = (((z - r.min) as f32 / (r.max - r.min) as f32) * 100.0).round() as i32;
                    format!("{prefix} ({z} · {pct}%)")
                }
                _ => prefix.to_string(),
            }
        };
        let zoom_range = self.cameras.get(self.current).and_then(|c| c.zoom_range);

        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;

            // 1. Zoom column (ZoomIn, AF, ZoomOut)
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(spacing, spacing);
                let zoom_in = zoom_button(
                    ui,
                    "+",
                    btn_size,
                    &zoom_tip("Zoom avant", self.camera_zoom, zoom_range),
                );

                // AF button
                let (af_rect, af_resp) = ui.allocate_exact_size(btn_size, Sense::click());
                let af_hover = af_resp.hovered();
                let af_fill = if self.focus_auto {
                    ACCENT_SOFT
                } else if af_hover {
                    CARD_HOVER
                } else {
                    CARD
                };
                let af_border = if self.focus_auto || af_hover {
                    ACCENT
                } else {
                    BORDER
                };
                let af_text = if self.focus_auto { TEXT } else { MUTED };

                ui.painter().rect(
                    af_rect,
                    CornerRadius::same(5),
                    af_fill,
                    Stroke::new(1.0_f32, af_border),
                    egui::StrokeKind::Inside,
                );
                ui.painter().text(
                    af_rect.center(),
                    Align2::CENTER_CENTER,
                    "AF",
                    FontId::proportional(11.0),
                    af_text,
                );
                let af_resp = af_resp.on_hover_text(if self.focus_auto {
                    "Autofocus actif (cliquez pour manuel)"
                } else {
                    "Autofocus désactivé (cliquez pour auto)"
                });
                if af_resp.clicked() {
                    self.toggle_auto_focus();
                }

                let zoom_out = zoom_button(
                    ui,
                    "−",
                    btn_size,
                    &zoom_tip("Zoom arrière", self.camera_zoom, zoom_range),
                );

                let now = Instant::now();
                self.process_hold(
                    HoldAction::ZoomIn,
                    zoom_in.is_pointer_button_down_on(),
                    now,
                    speed,
                );
                self.process_hold(
                    HoldAction::ZoomOut,
                    zoom_out.is_pointer_button_down_on(),
                    now,
                    speed,
                );
            });

            // 2. Focus Vertical Slider
            if let Some(range) = self.focus_range() {
                let mut display = self.focus_display();
                let resp = custom_focus_slider(
                    ui,
                    &mut display,
                    range.min,
                    range.max,
                    !self.focus_auto,
                    total_h,
                );
                self.focus_slider_rect = Some(resp.rect);
                if resp.changed() {
                    self.set_focus_display(display);
                }
                if self.focus_auto {
                    resp.on_hover_text("Mise au point: Auto (cliquez sur AF pour manuel)");
                } else {
                    resp.on_hover_text(format!("Mise au point: {}", display));
                }
            } else {
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(12.0, total_h), Sense::hover());
                let rail_x = rect.center().x;
                let rail_rect = Rect::from_min_max(
                    Pos2::new(rail_x - 1.5, rect.top() + 3.0),
                    Pos2::new(rail_x + 1.5, rect.bottom() - 3.0),
                );
                ui.painter().rect_filled(rail_rect, CornerRadius::same(1), BORDER);
                resp.on_hover_text("Mise au point non prise en charge");
            }

            // 3. D-Pad 3x3 direction cross (min_col_width(0.0) removes egui's 40px default!)
            let mut left = None;
            let mut right = None;
            let mut up = None;
            let mut down = None;
            let mut home_clicked = false;

            egui::Grid::new("dpad")
                .min_col_width(0.0)
                .spacing([spacing, spacing])
                .show(ui, |ui| {
                    ui.allocate_exact_size(btn_size, Sense::hover());
                    let b_up = dpad_button(ui, DpadIcon::Up, btn_size, "Inclinaison haut");
                    up = Some(b_up);
                    ui.allocate_exact_size(btn_size, Sense::hover());
                    ui.end_row();

                    let b_left = dpad_button(ui, DpadIcon::Left, btn_size, "Panoramique gauche");
                    left = Some(b_left);

                    let home = dpad_button(ui, DpadIcon::Home, btn_size, "Position d'accueil (Home)");
                    if home.clicked() {
                        home_clicked = true;
                    }

                    let b_right = dpad_button(ui, DpadIcon::Right, btn_size, "Panoramique droite");
                    right = Some(b_right);
                    ui.end_row();

                    ui.allocate_exact_size(btn_size, Sense::hover());
                    let b_down = dpad_button(ui, DpadIcon::Down, btn_size, "Inclinaison bas");
                    down = Some(b_down);
                    ui.allocate_exact_size(btn_size, Sense::hover());
                    ui.end_row();
                });

            if home_clicked {
                self.home();
            }
            let now = Instant::now();
            self.process_hold(
                HoldAction::PanLeft,
                left.map(|r| r.is_pointer_button_down_on()).unwrap_or(false),
                now,
                speed,
            );
            self.process_hold(
                HoldAction::PanRight,
                right.map(|r| r.is_pointer_button_down_on()).unwrap_or(false),
                now,
                speed,
            );
            self.process_hold(
                HoldAction::PanUp,
                up.map(|r| r.is_pointer_button_down_on()).unwrap_or(false),
                now,
                speed,
            );
            self.process_hold(
                HoldAction::PanDown,
                down.map(|r| r.is_pointer_button_down_on()).unwrap_or(false),
                now,
                speed,
            );

            // 4. Presets 3x3 (1..8 + M)
            let mut clicked_preset = None;
            let mut ctx_store = None;
            let mut ctx_clear = None;
            let current_key = self.current_camera_key();
            let mut ctx_rename: Option<(usize, String)> = None;
            let current_cam_name = self
                .cameras
                .get(self.current)
                .map(|c| c.info().name.clone())
                .unwrap_or_default();
            let mut rename_draft = self
                .renaming_preset
                .as_ref()
                .map(|(s, l)| (*s, l.clone()));
            let active_slot = self.active_preset_for_current();
            let effective_mode = self
                .cameras
                .get(self.current)
                .map(|c| {
                    let configured = current_key
                        .as_deref()
                        .and_then(|k| self.config.profile(k))
                        .map(|p| p.preset_mode)
                        .unwrap_or_default();
                    c.effective_preset_mode(configured)
                })
                .unwrap_or(PresetMode::Software);

            egui::Grid::new("presets")
                .min_col_width(0.0)
                .spacing([spacing, spacing])
                .show(ui, |ui| {
                    for slot in 0..NUM_PRESETS {
                        let active = active_slot == Some(slot);
                        let armed = self.memory_armed;
                        let preset_data = current_key
                            .as_deref()
                            .and_then(|k| self.config.profile(k))
                            .and_then(|p| p.presets.get(slot))
                            .cloned()
                            .unwrap_or_default();
                        let has_data = if effective_mode == PresetMode::Hardware {
                            true
                        } else {
                            preset_data.has_data()
                        };
                        let label = if !preset_data.label.is_empty() {
                            preset_data.label.clone()
                        } else {
                            self.config.preset_label(self.current, slot).to_string()
                        };
                        let tip = if !label.is_empty() {
                            format!("P{}: {}", slot + 1, label)
                        } else if !has_data {
                            format!("Préréglage {} (vide — M puis {} ou clic droit)", slot + 1, slot + 1)
                        } else {
                            format!("Préréglage {}", slot + 1)
                        };

                        let resp = preset_button(
                            ui,
                            &format!("{}", slot + 1),
                            btn_size,
                            active,
                            armed,
                            preset_data.has_data(),
                            &tip,
                        );
                        if resp.clicked() {
                            clicked_preset = Some(slot);
                        }
                        if resp.secondary_clicked() {
                            self.renaming_preset = Some((slot, label.clone()));
                        }
                        resp.context_menu(|ui| {
                            ui.set_min_width(150.0);
                            if ui.button(format!("Mémoriser en P{}", slot + 1)).clicked() {
                                ctx_store = Some(slot);
                                ui.close_menu();
                            }
                            if let Some((r_slot, ref mut draft_label)) = rename_draft {
                                if r_slot == slot {
                                    ui.horizontal(|ui| {
                                        let edit = ui.add(
                                            egui::TextEdit::singleline(draft_label)
                                                .desired_width(105.0)
                                                .hint_text("Libellé…"),
                                        );
                                        if edit.lost_focus()
                                            && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                        {
                                            ctx_rename = Some((slot, draft_label.clone()));
                                            ui.close_menu();
                                        }
                                        if ui.button("OK").clicked() {
                                            ctx_rename = Some((slot, draft_label.clone()));
                                            ui.close_menu();
                                        }
                                    });
                                }
                            }
                            if preset_data.has_data()
                                && ui.button("Effacer le préréglage").clicked()
                            {
                                ctx_clear = Some(slot);
                                ui.close_menu();
                            }
                        });

                        if slot % 3 == 2 {
                            ui.end_row();
                        }
                    }

                    // 9th slot in 3x3 grid is Memory button "M"
                    let m_btn = memory_button(
                        ui,
                        btn_size,
                        self.memory_armed,
                        "Mémoriser: cliquez M puis un bouton 1-8",
                    );
                    if m_btn.clicked() {
                        self.toggle_memory();
                    }
                    ui.end_row();
                });

            if let Some(draft) = rename_draft {
                self.renaming_preset = Some(draft);
            }
            if let Some((slot, new_label)) = ctx_rename {
                if let Some(key) = current_key.as_deref() {
                    self.config.profile_mut(key, &current_cam_name).presets[slot].label = new_label;
                    self.mark_dirty();
                    self.persist();
                }
            }
            if let Some(slot) = clicked_preset {
                self.preset(slot);
            }
            if let Some(slot) = ctx_store {
                self.preset_exec(self.current, slot, true);
            }
            if let Some(slot) = ctx_clear {
                if let Some(key) = current_key.as_deref() {
                    let name = self
                        .cameras
                        .get(self.current)
                        .map(|c| c.info().name.clone())
                        .unwrap_or_default();
                    self.config.profile_mut(key, &name).presets[slot].clear_position();
                    if self.active_presets.get(key).copied() == Some(slot) {
                        self.active_presets.remove(key);
                    }
                    self.mark_dirty();
                    self.persist();
                    self.set_status(format!("P{} effacé", slot + 1), MUTED);
                }
            }

            // 5. Camera selector (if multi-camera)
            if self.cameras.len() > 1 {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(spacing, spacing);
                    for index in 0..self.cameras.len().min(3) {
                        let active = index == self.current;
                        let cam_name = self
                            .cameras
                            .get(index)
                            .map(|c| c.info().name.as_str())
                            .unwrap_or("");
                        let tip = format!("Caméra {}: {}", index + 1, cam_name);
                        let resp = icon_tool_button(
                            ui,
                            &format!("C{}", index + 1),
                            btn_size,
                            active,
                            &tip,
                        );
                        if resp.clicked() {
                            self.select_camera(index);
                        }
                    }
                });
            }

            // 6. Utility column (shown only when ultra_compact is false)
            if !self.config.general.ultra_compact {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(spacing, spacing);
                    let settings = icon_tool_button(
                        ui,
                        "⚙",
                        btn_size,
                        self.show_settings,
                        "Paramètres",
                    );
                    if settings.clicked() {
                        self.show_settings = !self.show_settings;
                    }

                    let rescan = icon_tool_button(
                        ui,
                        "⟳",
                        btn_size,
                        false,
                        "Actualiser les caméras",
                    );
                    if rescan.clicked() {
                        self.rescan(false);
                    }

                    let p_label = active_slot
                        .map(|p| format!("P{}", p + 1))
                        .unwrap_or_else(|| "—".into());
                    let (rect, resp) = ui.allocate_exact_size(btn_size, Sense::hover());
                    ui.painter().rect_filled(rect, CornerRadius::same(5), CARD);
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        p_label,
                        FontId::proportional(11.0),
                        MUTED,
                    );
                    resp.on_hover_text("Préréglage actif");
                });
            }

            // Remaining space can be dragged
            let avail = ui.available_size_before_wrap();
            if avail.x > 4.0 {
                let (_, drag) = ui.allocate_exact_size(
                    Vec2::new(avail.x, total_h),
                    Sense::click_and_drag(),
                );
                if drag.drag_started() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
            }
        });
    }

    fn settings_viewport(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            self.settings_drag_origin = None;
            return;
        }
        let builder = egui::ViewportBuilder::default()
            .with_title(SETTINGS_TITLE)
            .with_decorations(false)
            .with_inner_size([780.0, 640.0])
            .with_min_inner_size([660.0, 520.0])
            .with_resizable(true)
            .with_always_on_top();
        let mut close_requested = false;
        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("ptz-settings"),
            builder,
            |ctx, _class| {
                close_requested = ctx.input(|input| input.viewport().close_requested());
                self.settings_ui(ctx);
            },
        );
        if close_requested {
            self.show_settings = false;
            self.settings_drag_origin = None;
        }
        if !self.show_settings && self.editing_binding.is_some() {
            self.cancel_hotkey_edit();
        }
    }

    fn settings_ui(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) && self.editing_binding.is_none() {
            self.show_settings = false;
        }

        egui::TopBottomPanel::top("settings-titlebar")
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .inner_margin(Margin::symmetric(14, 10)),
            )
            .show(ctx, |ui| {
                let mut close_rect = Rect::NOTHING;
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new("Paramètres").size(20.0).color(TEXT).strong(),
                        )
                        .selectable(false),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new("PTZ Control · Rust Edition")
                                .size(11.0)
                                .color(MUTED),
                        )
                        .selectable(false),
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let close_resp =
                            compact_button(ui, "Fermer", Vec2::new(78.0, 28.0), CARD, MUTED);
                        close_rect = close_resp.rect;
                        if close_resp.clicked() {
                            self.show_settings = false;
                        }
                    });
                });

                let max_rect = ui.max_rect();
                let right_limit = if close_rect != Rect::NOTHING {
                    (close_rect.left() - 8.0).max(max_rect.min.x)
                } else {
                    max_rect.max.x
                };
                let drag_rect = Rect::from_min_max(
                    max_rect.min,
                    Pos2::new(right_limit, max_rect.max.y),
                );
                let drag_resp = ui.interact(
                    drag_rect,
                    ui.id().with("settings-title-drag"),
                    Sense::click_and_drag(),
                );
                if drag_resp.dragged_by(egui::PointerButton::Primary) {
                    ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                } else if drag_resp.hovered() {
                    ctx.set_cursor_icon(egui::CursorIcon::Grab);
                }

                if drag_resp.is_pointer_button_down_on()
                    && ctx.input(|i| i.pointer.primary_pressed())
                {
                    if platform::start_native_window_drag(SETTINGS_TITLE) {
                        self.settings_drag_origin = None;
                    } else {
                        self.settings_drag_origin = platform::cursor_pos().and_then(|cur| {
                            ctx.input(|i| i.viewport().outer_rect.map(|r| (cur, r.min)))
                        });
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                } else if drag_resp.dragged_by(egui::PointerButton::Primary) {
                    if let Some((start_cur, start_win)) = self.settings_drag_origin {
                        if let Some(cur) = platform::cursor_pos() {
                            let ppp = ctx.pixels_per_point().max(0.5);
                            let dx = (cur.0 - start_cur.0) as f32 / ppp;
                            let dy = (cur.1 - start_cur.1) as f32 / ppp;
                            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(
                                Pos2::new(start_win.x + dx, start_win.y + dy),
                            ));
                            ctx.request_repaint();
                        }
                    }
                } else if !ctx.input(|i| i.pointer.primary_down()) {
                    self.settings_drag_origin = None;
                }
            });

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .inner_margin(Margin::symmetric(16, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    for tab in [
                        SettingsTab::General,
                        SettingsTab::Image,
                        SettingsTab::Presets,
                        SettingsTab::Hotkeys,
                        SettingsTab::Axes,
                    ] {
                        let selected = self.settings_tab == tab;
                        let text = RichText::new(tab.label())
                            .size(12.5)
                            .color(if selected { TEXT } else { MUTED });
                        if ui
                            .add(
                                egui::Button::new(text)
                                    .fill(if selected { ACCENT_SOFT } else { Color32::TRANSPARENT })
                                    .stroke(Stroke::NONE)
                                    .corner_radius(CornerRadius::same(8))
                                    .min_size(Vec2::new(96.0, 30.0)),
                            )
                            .clicked()
                        {
                            self.settings_tab = tab;
                        }
                    }
                });
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.settings_tab {
                        SettingsTab::General => self.settings_general(ui),
                        SettingsTab::Image => self.settings_image(ui),
                        SettingsTab::Presets => self.settings_presets(ui),
                        SettingsTab::Hotkeys => self.settings_hotkeys(ui),
                        SettingsTab::Axes => self.settings_axes(ui),
                    });
            });
    }

    fn settings_general(&mut self, ui: &mut egui::Ui) {
        section_title(ui, "Caméras détectées & ordre (C1 / C2 / C3)");
        ui.label(
            RichText::new("L'ordre ci-dessous détermine C1, C2, C3 même après un redémarrage USB.")
                .size(10.5)
                .color(MUTED),
        );
        ui.add_space(4.0);

        if self.devices.is_empty() {
            ui.label(RichText::new("Aucun périphérique vidéo détecté.").size(12.0).color(MUTED));
        } else {
            // Build ordered list of (key, DeviceInfo) matching rescan's pinning order
            let mut ordered: Vec<(String, DeviceInfo)> = self
                .devices
                .iter()
                .map(|d| (config::camera_key(&d.name, &d.path, d.vid, d.pid), d.clone()))
                .collect();
            let pinned = &self.config.general.pinned_cameras;
            ordered.sort_by_key(|(key, d)| {
                let rank = pinned.iter().position(|k| k == key).unwrap_or(usize::MAX);
                (rank, d.name.to_ascii_lowercase(), key.clone())
            });

            let mut move_up: Option<usize> = None;
            let mut move_down: Option<usize> = None;
            let mut need_rescan = false;

            for (idx, (key, device)) in ordered.iter().enumerate() {
                let mut hidden = self.config.profile(key).map(|p| p.hidden).unwrap_or(false);
                Frame::new()
                    .fill(CARD)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&device.name).size(12.5).color(TEXT).strong());
                            ui.label(
                                RichText::new(format!("VID {:04X}:{:04X}", device.vid, device.pid))
                                    .size(10.0)
                                    .color(MUTED),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.checkbox(&mut hidden, "Masquer").changed() {
                                    self.config.profile_mut(key, &device.name).hidden = hidden;
                                    self.mark_dirty();
                                    need_rescan = true;
                                }
                                if idx + 1 < ordered.len()
                                    && ui.small_button("↓").on_hover_text("Descendre").clicked()
                                {
                                    move_down = Some(idx);
                                }
                                if idx > 0
                                    && ui.small_button("↑").on_hover_text("Monter").clicked()
                                {
                                    move_up = Some(idx);
                                }
                            });
                        });
                        ui.label(
                            RichText::new(&device.path)
                                .size(9.5)
                                .color(Color32::from_rgb(100, 112, 128)),
                        );
                    });
                ui.add_space(4.0);
            }

            if let Some(i) = move_up {
                let mut keys: Vec<String> = ordered.into_iter().map(|(k, _)| k).collect();
                keys.swap(i, i - 1);
                self.config.general.pinned_cameras = keys;
                self.mark_dirty();
                need_rescan = true;
            } else if let Some(i) = move_down {
                let mut keys: Vec<String> = ordered.into_iter().map(|(k, _)| k).collect();
                keys.swap(i, i + 1);
                self.config.general.pinned_cameras = keys;
                self.mark_dirty();
                need_rescan = true;
            }
            if need_rescan {
                self.rescan(false);
            }
        }
        ui.add_space(4.0);
        if accent_button(ui, "Rechercher les caméras", Vec2::new(180.0, 30.0)).clicked() {
            self.rescan(false);
        }

        ui.add_space(12.0);
        section_title(ui, "Démarrage, fenêtre & affichage");
        let mut always = self.config.general.always_on_top;
        if ui.checkbox(&mut always, "Toujours au-dessus des autres fenêtres").changed() {
            self.config.general.always_on_top = always;
            self.mark_dirty();
        }
        let mut ultra = self.config.general.ultra_compact;
        if ui
            .checkbox(&mut ultra, "Barre d'outils ultra-compacte (⚙ ⟳ 📌 dans le titre)")
            .changed()
        {
            self.config.general.ultra_compact = ultra;
            self.last_applied_inner_size = None;
            self.mark_dirty();
        }
        let mut tray = self.config.general.minimize_to_tray;
        if ui
            .checkbox(&mut tray, "Réduire dans la zone de notification (System Tray)")
            .changed()
        {
            self.config.general.minimize_to_tray = tray;
            self.mark_dirty();
        }
        let mut startup = platform::is_start_with_windows();
        if ui
            .checkbox(&mut startup, "Lancer PTZControl au démarrage de Windows")
            .changed()
        {
            match platform::set_start_with_windows(startup) {
                Ok(()) => {
                    self.config.general.start_with_windows = startup;
                    self.mark_dirty();
                }
                Err(err) => self.set_status(format!("Démarrage Windows: {err}"), RED),
            }
        }
        let mut reset = self.reset_on_start;
        if ui
            .checkbox(&mut reset, "Ramener les caméras à la position d'accueil au démarrage")
            .changed()
        {
            self.reset_on_start = reset;
            self.config.general.reset_on_start = reset;
            self.mark_dirty();
        }
        let mut guard = self.guard_on;
        if ui
            .checkbox(
                &mut guard,
                "Gardien USB (quitte l'application si un pilote se bloque)",
            )
            .changed()
        {
            self.guard_on = guard;
            self.config.general.guard = guard;
            self.stop_watchdog();
            self.mark_dirty();
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Opacité active :").size(11.5).color(TEXT));
            let mut op = (self.config.general.opacity * 100.0).round() as i32;
            if ui.add(egui::Slider::new(&mut op, 35..=100).suffix(" %")).changed() {
                self.config.general.opacity = (op as f32 / 100.0).clamp(0.35, 1.0);
                self.mark_dirty();
            }
            ui.label(RichText::new("Hors survol :").size(11.5).color(TEXT));
            let mut uo = (self.config.general.unfocused_opacity * 100.0).round() as i32;
            if ui.add(egui::Slider::new(&mut uo, 25..=100).suffix(" %")).changed() {
                self.config.general.unfocused_opacity = (uo as f32 / 100.0).clamp(0.25, 1.0);
                self.mark_dirty();
            }
        });

        ui.add_space(12.0);
        section_title(ui, "Moteurs & compatibilité");
        let mut logitech = self.config.general.use_logitech_motion;
        if ui
            .checkbox(&mut logitech, "Utiliser le contrôle moteur Logitech (extension XU)")
            .changed()
        {
            self.config.general.use_logitech_motion = logitech;
            for camera in &mut self.cameras {
                camera.set_motion_options(logitech, self.config.general.motor_interval_ms);
            }
            self.mark_dirty();
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Durée du pas moteur (précision des flèches) :").size(12.0).color(TEXT));
            let mut interval = self.config.general.motor_interval_ms as i32;
            if ui
                .add(
                    egui::Slider::new(&mut interval, 10..=250)
                        .suffix(" ms")
                        .show_value(true),
                )
                .changed()
            {
                self.config.general.motor_interval_ms = interval.clamp(10, 1000) as u32;
                for camera in &mut self.cameras {
                    camera.set_motion_options(
                        self.config.general.use_logitech_motion,
                        self.config.general.motor_interval_ms,
                    );
                }
                self.mark_dirty();
            }
        });
        ui.label(
            RichText::new(
                "Un pas court (20–40 ms) permet un cadrage très précis au clic unitaire sur les flèches. Maintenez Shift (fin) ou Ctrl (rapide).",
            )
            .size(10.5)
            .color(MUTED),
        );

        ui.add_space(12.0);
        section_title(ui, "API HTTP locale (Stream Deck / Companion / Scripts)");
        ui.horizontal(|ui| {
            let mut api_on = self.config.general.http_api_enabled;
            if ui.checkbox(&mut api_on, "Activer sur 127.0.0.1 :").changed() {
                self.config.general.http_api_enabled = api_on;
                self.sync_http_server();
                self.mark_dirty();
            }
            let mut port = self.config.general.http_api_port as i32;
            if ui
                .add(egui::DragValue::new(&mut port).range(1024..=65535))
                .changed()
            {
                self.config.general.http_api_port = port.clamp(1024, 65535) as u16;
                self.sync_http_server();
                self.mark_dirty();
            }
            if let Some(err) = &self.http_error {
                ui.label(RichText::new(err).size(10.5).color(RED));
            } else if self.config.general.http_api_enabled {
                ui.label(
                    RichText::new(format!(
                        "Actif (ex. http://127.0.0.1:{}/preset/1)",
                        self.config.general.http_api_port
                    ))
                    .size(10.5)
                    .color(GREEN),
                );
            }
        });

        ui.add_space(12.0);
        section_title(ui, "Profil & sauvegarde JSON");
        ui.horizontal(|ui| {
            if compact_button(ui, "Exporter JSON…", Vec2::new(130.0, 28.0), CARD, TEXT).clicked()
            {
                if let Some(path) = platform::pick_export_json_path() {
                    match config::export_to_path(&self.config, &path) {
                        Ok(()) => self.set_status("Configuration exportée", GREEN),
                        Err(e) => self.set_status(format!("Export: {e}"), RED),
                    }
                }
            }
            if compact_button(ui, "Importer JSON…", Vec2::new(130.0, 28.0), CARD, TEXT).clicked()
            {
                if let Some(path) = platform::pick_import_json_path() {
                    match config::import_from_path(&path) {
                        Ok(imported) => {
                            self.config = imported;
                            self.reload_hotkeys();
                            self.sync_http_server();
                            self.rescan(false);
                            self.persist();
                            self.set_status("Configuration importée", GREEN);
                        }
                        Err(e) => self.set_status(format!("Import: {e}"), RED),
                    }
                }
            }
        });

        ui.add_space(12.0);
        section_title(ui, "Filtres de noms de périphériques");
        ui.label(
            RichText::new("Un nom par ligne. « * » accepte toutes les caméras. Les filtres par défaut couvrent PTZ Pro, Rally et ConferenceCam.")
                .size(10.5)
                .color(MUTED),
        );
        let mut tokens = self.config.general.device_tokens.join("\n");
        if ui
            .add(
                egui::TextEdit::multiline(&mut tokens)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .hint_text("PTZ Pro\nLogi Rally\n*"),
            )
            .changed()
        {
            self.config.general.device_tokens = tokens
                .lines()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())
                .collect();
            self.mark_dirty();
        }
    }

    fn settings_image(&mut self, ui: &mut egui::Ui) {
        let Some(camera) = self.cameras.get(self.current) else {
            ui.label(RichText::new("Aucune caméra active.").size(12.0).color(MUTED));
            return;
        };
        let camera_name = camera.info().name.clone();
        let cam_key = camera.device_key();
        let focus_range = camera.focus_range;
        let exposure_range = camera.exposure_range;
        let brightness_range = camera.brightness_range;
        let contrast_range = camera.contrast_range;
        let saturation_range = camera.saturation_range;
        let white_balance_range = camera.white_balance_range;
        let gain_range = camera.gain_range;
        let sharpness_range = camera.sharpness_range;
        let backlight_range = camera.backlight_range;
        let power_line_freq_range = camera.power_line_freq_range;
        let gamma_range = camera.gamma_range;
        let hue_range = camera.hue_range;

        ui.horizontal(|ui| {
            ui.label(RichText::new(&camera_name).size(13.0).color(TEXT).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let mut restore = self
                    .config
                    .profile(&cam_key)
                    .map(|p| p.restore_image_on_start)
                    .unwrap_or(false);
                if ui
                    .checkbox(&mut restore, "Restaurer ces réglages au démarrage")
                    .changed()
                {
                    let snap = self
                        .cameras
                        .get(self.current)
                        .map(Camera::capture_image_settings)
                        .unwrap_or_default();
                    let p = self.config.profile_mut(&cam_key, &camera_name);
                    p.restore_image_on_start = restore;
                    p.saved_image = snap;
                    self.mark_dirty();
                }
            });
        });
        ui.add_space(6.0);

        section_title(ui, "Mise au point & Exposition");
        if let Some(range) = focus_range {
            let mut auto = self.focus_auto;
            if ui.checkbox(&mut auto, "Autofocus continu (AF)").changed() {
                self.set_auto_focus(auto);
            }
            let mut display = self.focus_display();
            if ui
                .add_enabled(
                    !self.focus_auto,
                    egui::Slider::new(&mut display, range.min..=range.max)
                        .text("Mise au point")
                        .show_value(true),
                )
                .changed()
            {
                self.set_focus_display(display);
            }
        } else {
            ui.label(
                RichText::new("La mise au point n'est pas exposée par cette caméra.")
                    .size(11.0)
                    .color(MUTED),
            );
        }

        if let Some(range) = exposure_range {
            let mut auto = self.exposure_auto;
            if ui.checkbox(&mut auto, "Exposition automatique").changed() {
                self.set_exposure(self.exposure, auto);
            }
            let mut val = self.exposure;
            if ui
                .add_enabled(
                    !self.exposure_auto,
                    egui::Slider::new(&mut val, range.min..=range.max).text("Exposition"),
                )
                .changed()
            {
                self.set_exposure(val, false);
            }
        }

        ui.add_space(8.0);
        section_title(ui, "Couleur, luminosité & optique");
        if let Some(range) = brightness_range {
            let mut value = self.brightness;
            if ui.add(egui::Slider::new(&mut value, range.min..=range.max).text("Luminosité")).changed() {
                self.set_brightness(value);
            }
        }
        if let Some(range) = contrast_range {
            let mut value = self.contrast;
            if ui.add(egui::Slider::new(&mut value, range.min..=range.max).text("Contraste")).changed() {
                self.set_contrast(value);
            }
        }
        if let Some(range) = saturation_range {
            let mut value = self.saturation;
            if ui.add(egui::Slider::new(&mut value, range.min..=range.max).text("Saturation")).changed() {
                self.set_saturation(value);
            }
        }
        if let Some(range) = white_balance_range {
            let mut auto = self.white_balance_auto;
            if ui.checkbox(&mut auto, "Balance des blancs auto").changed() {
                self.set_white_balance(self.white_balance, auto);
            }
            let mut value = self.white_balance;
            if ui
                .add_enabled(
                    !self.white_balance_auto,
                    egui::Slider::new(&mut value, range.min..=range.max).text("Balance des blancs (K)"),
                )
                .changed()
            {
                self.set_white_balance(value, false);
            }
        }
        if let Some(range) = gain_range {
            let mut value = self.gain;
            if ui.add(egui::Slider::new(&mut value, range.min..=range.max).text("Gain")).changed() {
                self.set_gain(value);
            }
        }
        if let Some(range) = sharpness_range {
            let mut value = self.sharpness;
            if ui.add(egui::Slider::new(&mut value, range.min..=range.max).text("Netteté")).changed() {
                self.set_sharpness(value);
            }
        }
        if let Some(range) = backlight_range {
            let mut value = self.backlight;
            if ui.add(egui::Slider::new(&mut value, range.min..=range.max).text("Compensation contre-jour")).changed() {
                self.set_backlight(value);
            }
        }
        if let Some(range) = power_line_freq_range {
            let mut value = self.power_line_freq;
            ui.horizontal(|ui| {
                ui.label("Anti-scintillement :");
                if ui.selectable_value(&mut value, 0, "Off").changed()
                    || ui.selectable_value(&mut value, 1, "50 Hz").changed()
                    || ui.selectable_value(&mut value, 2, "60 Hz").changed()
                {
                    self.set_power_line_freq(range.clamp(value));
                }
            });
        }
        if let Some(range) = gamma_range {
            let mut value = self.gamma;
            if ui.add(egui::Slider::new(&mut value, range.min..=range.max).text("Gamma")).changed() {
                self.set_gamma(value);
            }
        }
        if let Some(range) = hue_range {
            let mut value = self.hue;
            if ui.add(egui::Slider::new(&mut value, range.min..=range.max).text("Teinte (Hue)")).changed() {
                self.set_hue(value);
            }
        }

        ui.add_space(10.0);
        if accent_button(ui, "Réinitialiser image & mise au point", Vec2::new(250.0, 32.0))
            .clicked()
        {
            self.reset_image();
        }
    }

    fn settings_presets(&mut self, ui: &mut egui::Ui) {
        section_title(ui, "Préréglages isolés par caméra");
        ui.label(
            RichText::new(
                "En mode Logiciel, vos préréglages sont enregistrés dans config.json par identifiant matériel : aucune autre application ne peut les écraser ou les mélanger.",
            )
            .size(10.5)
            .color(MUTED),
        );
        ui.add_space(6.0);

        if self.cameras.len() > 1 {
            let mut selected = self.current;
            egui::ComboBox::from_id_salt("preset-camera")
                .selected_text(format!(
                    "Caméra {} — {}",
                    self.current + 1,
                    self.cameras[self.current].info().name
                ))
                .show_ui(ui, |ui| {
                    for index in 0..self.cameras.len() {
                        ui.selectable_value(
                            &mut selected,
                            index,
                            format!("Caméra {} — {}", index + 1, self.cameras[index].info().name),
                        );
                    }
                });
            if selected != self.current {
                self.select_camera(selected);
            }
            ui.add_space(4.0);
        }

        let Some(cam) = self.cameras.get(self.current) else {
            ui.label(RichText::new("Aucune caméra active.").size(12.0).color(MUTED));
            return;
        };
        let key = cam.device_key();
        let cam_name = cam.info().name.clone();
        let caps = cam.capabilities_summary();
        let has_hw = cam.has_hardware_presets();
        let effective = cam.effective_preset_mode(
            self.config.profile(&key).map(|p| p.preset_mode).unwrap_or_default(),
        );

        let mut profile = self.config.profile_mut(&key, &cam_name).clone();

        ui.horizontal(|ui| {
            ui.label("Mode de stockage :");
            egui::ComboBox::from_id_salt("preset-mode")
                .selected_text(profile.preset_mode.label())
                .width(340.0)
                .show_ui(ui, |ui| {
                    for mode in [
                        PresetMode::Auto,
                        PresetMode::Software,
                        PresetMode::Hybrid,
                        PresetMode::Hardware,
                    ] {
                        ui.selectable_value(&mut profile.preset_mode, mode, mode.label());
                    }
                });
        });

        ui.label(
            RichText::new(format!("Capacités : {caps} · Mode actif : {}", effective.label()))
                .size(10.0)
                .color(if effective == PresetMode::Software { GREEN } else { ACCENT }),
        );

        if matches!(effective, PresetMode::Hardware | PresetMode::Hybrid) && has_hw {
            ui.horizontal(|ui| {
                ui.label("Décalage de slot matériel (anti-conflit IR/Logi Tune) :");
                let mut offset = profile.hw_slot_offset as i32;
                if ui.add(egui::DragValue::new(&mut offset).range(0..=7)).changed() {
                    profile.hw_slot_offset = offset.clamp(0, 7) as u8;
                }
                ui.label(
                    RichText::new(format!(
                        "(P1 → slot matériel {})",
                        Camera::hardware_slot_for(0, profile.hw_slot_offset) + 1
                    ))
                    .size(10.0)
                    .color(MUTED),
                );
            });
        }

        ui.checkbox(
            &mut profile.include_image_in_presets,
            "Inclure les réglages d'image (luminosité, exposition, WB…) dans les préréglages",
        );
        ui.checkbox(
            &mut profile.lock_presets,
            "Verrouiller les préréglages (empêche toute modification accidentelle)",
        );

        ui.add_space(6.0);
        let mut action_store: Option<usize> = None;
        let mut action_recall: Option<usize> = None;
        let mut action_clear: Option<usize> = None;

        for slot in 0..NUM_PRESETS {
            let p = &mut profile.presets[slot];
            let has_data = p.has_data();
            ui.horizontal(|ui| {
                ui.add_sized(
                    Vec2::new(26.0, 24.0),
                    egui::Label::new(
                        RichText::new(format!("P{}", slot + 1))
                            .size(12.5)
                            .color(if has_data { GREEN } else { MUTED })
                            .strong(),
                    ),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut p.label)
                        .desired_width(250.0)
                        .hint_text(format!("Libellé P{}", slot + 1)),
                );
                if ui.button("Rappeler").clicked() {
                    action_recall = Some(slot);
                }
                if ui.button("Mémoriser").clicked() {
                    action_store = Some(slot);
                }
                if has_data && ui.button("Effacer").clicked() {
                    action_clear = Some(slot);
                }
            });
        }

        let stored_profile = self.config.profile_mut(&key, &cam_name);
        let changed = stored_profile.preset_mode != profile.preset_mode
            || stored_profile.hw_slot_offset != profile.hw_slot_offset
            || stored_profile.include_image_in_presets != profile.include_image_in_presets
            || stored_profile.lock_presets != profile.lock_presets
            || stored_profile
                .presets
                .iter()
                .zip(profile.presets.iter())
                .any(|(a, b)| a.label != b.label);
        if changed {
            *stored_profile = profile;
            self.mark_dirty();
        }

        if let Some(slot) = action_recall {
            self.preset_exec(self.current, slot, false);
        }
        if let Some(slot) = action_store {
            self.preset_exec(self.current, slot, true);
        }
        if let Some(slot) = action_clear {
            self.config.profile_mut(&key, &cam_name).presets[slot].clear_position();
            if self.active_presets.get(&key).copied() == Some(slot) {
                self.active_presets.remove(&key);
            }
            self.mark_dirty();
            self.persist();
        }
    }

    fn settings_hotkeys(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                section_title(ui, "Raccourcis globaux");
                ui.label(
                    RichText::new(
                        "Ils sont interceptés par Windows même quand PTZ Control n'a pas le focus. Cliquez sur Modifier puis appuyez sur une combinaison.",
                    )
                    .size(10.5)
                    .color(MUTED),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Réinitialiser").clicked() {
                    self.reset_hotkeys();
                }
            });
        });
        ui.add_space(6.0);
        Frame::new()
            .fill(CARD)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(
                        "Raccourcis locaux (fenêtre active) : Pavé num. 1–8 / 1–8 = Préréglages · 0 / Début = Accueil · Flèches = Pan/Tilt · + / − / Molette = Zoom (sur curseur = Focus) · M = Mémoire · F = AF · Alt+1..3 = Caméra · Maj = Précis · Ctrl = Rapide",
                    )
                    .size(10.0)
                    .color(MUTED),
                );
            });
        ui.add_space(8.0);

        let mut last_group = String::new();
        for index in 0..self.config.hotkeys.len() {
            let group = self.config.hotkeys[index].group();
            if group != last_group {
                last_group = group;
                ui.add_space(8.0);
                ui.label(RichText::new(last_group.to_uppercase()).size(9.5).color(ACCENT));
                ui.add_space(2.0);
            }

            let hotkey = self.config.hotkeys[index].hotkey.clone();
            let id = self.config.hotkeys[index].id();
            let label = self.config.hotkeys[index].label();
            let error = self.hotkey_errors.get(&id).cloned();
            let editing = self.editing_binding == Some(index);

            ui.horizontal(|ui| {
                ui.add_sized(
                    Vec2::new(235.0, 26.0),
                    egui::Label::new(RichText::new(label).size(11.5).color(TEXT)),
                );

                if editing {
                    // The editor below owns the row's controls.
                } else {
                    let text = hotkey
                        .as_ref()
                        .map(|hotkey| hotkey.label())
                        .unwrap_or_else(|| "Non assigné".to_string());
                    let fill = if hotkey.is_some() { CARD } else { Color32::TRANSPARENT };
                    ui.add_sized(
                        Vec2::new(150.0, 26.0),
                        egui::Button::new(
                            RichText::new(text)
                                .size(11.0)
                                .color(if hotkey.is_some() { TEXT } else { MUTED }),
                        )
                        .fill(fill)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .corner_radius(CornerRadius::same(7)),
                    );
                    if ui.button("Modifier").clicked() {
                        self.start_hotkey_edit(index);
                    }
                    if hotkey.is_some() && ui.button("Effacer").clicked() {
                        self.clear_hotkey(index);
                    }
                }
                if let Some(error) = error {
                    ui.label(RichText::new(error).size(10.0).color(RED));
                }
            });

            if editing {
                Frame::new()
                    .fill(CARD)
                    .corner_radius(CornerRadius::same(9))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            modifier_chip(ui, &mut self.draft.ctrl, "Ctrl");
                            modifier_chip(ui, &mut self.draft.alt, "Alt");
                            modifier_chip(ui, &mut self.draft.shift, "Maj");
                            modifier_chip(ui, &mut self.draft.win, "Win");
                            ui.add_space(8.0);
                            if self.draft.listening {
                                ui.label(
                                    RichText::new("Appuyez sur une touche…")
                                        .size(11.0)
                                        .color(ACCENT),
                                );
                            } else {
                                ui.label(
                                    RichText::new("Combinaison prête")
                                        .size(11.0)
                                        .color(GREEN),
                                );
                            }
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Touche").size(11.0).color(MUTED));
                            let mut key = self.draft.key.clone();
                            egui::ComboBox::from_id_salt(("hotkey-key", index))
                                .selected_text(hotkeys::key_label(&key))
                                .width(180.0)
                                .show_ui(ui, |ui| {
                                    egui::ScrollArea::vertical().max_height(260.0).show(
                                        ui,
                                        |ui| {
                                            for (canonical, label) in hotkeys::KEY_OPTIONS {
                                                ui.selectable_value(
                                                    &mut key,
                                                    canonical.to_string(),
                                                    *label,
                                                );
                                            }
                                        },
                                    );
                                });
                            if key != self.draft.key {
                                self.draft.key = key;
                            }
                            if ui.button("Réécouter").clicked() {
                                self.draft.listening = true;
                                self.capture_error = None;
                            }
                        });
                        if let Some(error) = &self.capture_error {
                            ui.label(RichText::new(error).size(10.5).color(RED));
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if accent_button(ui, "Enregistrer", Vec2::new(110.0, 28.0)).clicked() {
                                self.commit_hotkey_edit();
                            }
                            if ui.button("Désactiver").clicked() {
                                self.clear_hotkey(index);
                            }
                            if ui.button("Annuler").clicked() {
                                self.cancel_hotkey_edit();
                            }
                        });
                    });
                ui.add_space(4.0);
            }
        }
    }

    fn settings_axes(&mut self, ui: &mut egui::Ui) {
        section_title(ui, "Inversion des axes");
        ui.label(
            RichText::new(
                "Utile quand la caméra est installée à l'envers, derrière une vitre ou que le opérateur préfère une orientation inversée. L'inversion s'applique aux boutons, aux raccourcis et aux commandes externes.",
            )
            .size(10.5)
            .color(MUTED),
        );
        ui.add_space(10.0);

        let mut changed = false;
        changed |= ui
            .checkbox(
                &mut self.config.axes.invert_pan,
                "Inverser le panoramique (gauche ↔ droite)",
            )
            .changed();
        changed |= ui
            .checkbox(
                &mut self.config.axes.invert_tilt,
                "Inverser l'inclinaison (haut ↔ bas)",
            )
            .changed();
        changed |= ui
            .checkbox(
                &mut self.config.axes.invert_zoom,
                "Inverser le zoom (+ ↔ −)",
            )
            .changed();
        changed |= ui
            .checkbox(
                &mut self.config.axes.invert_focus,
                "Inverser la mise au point (proche ↔ loin)",
            )
            .changed();
        if changed {
            self.mark_dirty();
        }

        ui.add_space(14.0);
        Frame::new()
            .fill(CARD)
            .corner_radius(CornerRadius::same(9))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.label(RichText::new("Aperçu de la configuration").size(11.0).color(MUTED));
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Pan {} · Tilt {} · Zoom {} · Focus {}",
                        if self.config.axes.invert_pan { "inversé" } else { "normal" },
                        if self.config.axes.invert_tilt { "inversé" } else { "normal" },
                        if self.config.axes.invert_zoom { "inversé" } else { "normal" },
                        if self.config.axes.invert_focus { "inversé" } else { "normal" },
                    ))
                    .size(12.0)
                    .color(TEXT),
                );
            });

        ui.add_space(10.0);
        if ui.button("Réinitialiser les axes").clicked() {
            self.config.axes = config::Axes::default();
            self.mark_dirty();
        }
    }
}

impl eframe::App for PtzApp {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.frames_since_start = self.frames_since_start.wrapping_add(1);

        if self.main_hwnd.is_none() {
            if let Ok(handle) = raw_window_handle::HasWindowHandle::window_handle(frame) {
                if let raw_window_handle::RawWindowHandle::Win32(win32) = handle.as_raw() {
                    let hwnd = win32.hwnd.get();
                    self.main_hwnd = Some(hwnd);
                    if let Some(platform) = &self.platform {
                        platform.set_main_hwnd(hwnd);
                    }
                }
            }
        }
        if self.guard_on && self.watchdog_thread.is_none() {
            if let Some(hwnd) = self.main_hwnd {
                self.start_watchdog(hwnd);
            }
        }

        if !self.window_hidden {
            self.apply_saved_position(ctx);
            self.apply_always_on_top(ctx);
            self.apply_dynamic_size(ctx);
            self.track_window_position(ctx);
        }
        self.poll_events(ctx);
        if !self.window_hidden {
            self.process_hotkey_capture(ctx);
            self.process_local_input(ctx);
        }

        if let Some(at) = self.pending_hotplug_at {
            if Instant::now() >= at {
                self.pending_hotplug_at = None;
                self.rescan(false);
            }
        }

        if !self.window_hidden {
            if let Some(hwnd) = self.main_hwnd {
                let hovered_or_settings = self.show_settings
                    || ctx.input(|i| i.focused || i.pointer.hover_pos().is_some());
                let target_alpha = if hovered_or_settings {
                    self.config.general.opacity
                } else {
                    self.config.general.unfocused_opacity
                };
                let byte = (target_alpha.clamp(0.1, 1.0) * 255.0).round() as u8;
                if self.applied_alpha_byte != Some(byte) {
                    platform::set_window_opacity(hwnd, target_alpha);
                    self.applied_alpha_byte = Some(byte);
                }
            }
        }

        if self.memory_armed
            && self
                .memory_deadline
                .map(|deadline| Instant::now() >= deadline)
                .unwrap_or(false)
        {
            self.memory_armed = false;
            self.memory_deadline = None;
            self.set_status("Mode mémoire annulé", MUTED);
        }

        if self.last_poll.elapsed() > Duration::from_secs(2) {
            self.refresh_from_hardware();
        }

        if self.config.general.http_api_enabled {
            if let Ok(mut snap) = self.http_status.lock() {
                snap.current_camera = self.current;
                snap.cameras = self.cameras.iter().map(|c| c.info().name.clone()).collect();
                snap.active_preset = self.active_preset_for_current();
                snap.focus = self.focus;
                snap.focus_auto = self.focus_auto;
                snap.zoom = self.camera_zoom;
                snap.locked = self
                    .current_camera_key()
                    .and_then(|k| self.config.profile(&k))
                    .map(|p| p.lock_presets)
                    .unwrap_or(false);
            }
        }

        self.draw_main(ctx);
        self.settings_viewport(ctx);

        if self.dirty && self.last_save.elapsed() > Duration::from_millis(600) {
            self.persist();
        }

        if self.window_hidden {
            ctx.request_repaint_after(Duration::from_millis(500));
        } else {
            ctx.request_repaint_after(Duration::from_millis(80));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_watchdog();
        self.persist();
    }
}

impl Drop for PtzApp {
    fn drop(&mut self) {
        self.stop_watchdog();
    }
}

fn configure_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    style.visuals.panel_fill = BG;
    style.visuals.window_fill = PANEL;
    style.visuals.extreme_bg_color = Color32::from_rgb(16, 21, 28);
    style.visuals.faint_bg_color = CARD;
    style.visuals.code_bg_color = CARD;
    style.visuals.selection.bg_fill = ACCENT_SOFT;
    style.visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    style.visuals.widgets.noninteractive.bg_fill = PANEL;
    style.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    style.visuals.widgets.inactive.bg_fill = CARD;
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    style.visuals.widgets.hovered.bg_fill = CARD_HOVER;
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    style.visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT);
    style.visuals.widgets.active.bg_fill = ACCENT_SOFT;
    style.visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    style.visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, TEXT);
    style.visuals.widgets.open.bg_fill = CARD_HOVER;
    style.visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    style.visuals.widgets.inactive.corner_radius = CornerRadius::same(8);
    style.visuals.widgets.hovered.corner_radius = CornerRadius::same(8);
    style.visuals.widgets.active.corner_radius = CornerRadius::same(8);
    style.visuals.window_corner_radius = CornerRadius::same(12);
    style.spacing.item_spacing = Vec2::new(8.0, 7.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    style.text_styles.insert(
        egui::TextStyle::Body,
        FontId::proportional(13.0),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        FontId::proportional(13.0),
    );
    style.text_styles.insert(
        egui::TextStyle::Heading,
        FontId::proportional(20.0),
    );
    ctx.set_style(style);
}

fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(12.0).color(TEXT).strong());
}

fn compact_button(
    ui: &mut egui::Ui,
    text: &str,
    size: Vec2,
    fill: Color32,
    text_color: Color32,
) -> egui::Response {
    ui.add_sized(
        size,
        egui::Button::new(RichText::new(text).size(11.5).color(text_color))
            .fill(fill)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(CornerRadius::same(8)),
    )
}

fn accent_button(ui: &mut egui::Ui, text: &str, size: Vec2) -> egui::Response {
    ui.add_sized(
        size,
        egui::Button::new(RichText::new(text).size(12.0).color(TEXT).strong())
            .fill(ACCENT_SOFT)
            .stroke(Stroke::new(1.0_f32, ACCENT))
            .corner_radius(CornerRadius::same(9)),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DpadIcon {
    Up,
    Down,
    Left,
    Right,
    Home,
}

fn dpad_button(
    ui: &mut egui::Ui,
    icon: DpadIcon,
    size: Vec2,
    hover_text: &str,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
    let is_down = response.is_pointer_button_down_on();
    let is_hover = response.hovered();

    let fill = if is_down {
        ACCENT_SOFT
    } else if is_hover {
        CARD_HOVER
    } else {
        CARD
    };
    let stroke_color = if is_hover { ACCENT } else { BORDER };

    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(5),
        fill,
        Stroke::new(1.0_f32, stroke_color),
        egui::StrokeKind::Inside,
    );

    let center = rect.center();
    let icon_color = if is_down {
        TEXT
    } else if is_hover {
        Color32::WHITE
    } else {
        Color32::from_rgb(220, 230, 240)
    };

    match icon {
        DpadIcon::Up => {
            let pts = vec![
                center + Vec2::new(0.0, -5.0),
                center + Vec2::new(-5.0, 4.0),
                center + Vec2::new(5.0, 4.0),
            ];
            painter.add(Shape::convex_polygon(pts, icon_color, Stroke::NONE));
        }
        DpadIcon::Down => {
            let pts = vec![
                center + Vec2::new(0.0, 5.0),
                center + Vec2::new(-5.0, -4.0),
                center + Vec2::new(5.0, -4.0),
            ];
            painter.add(Shape::convex_polygon(pts, icon_color, Stroke::NONE));
        }
        DpadIcon::Left => {
            let pts = vec![
                center + Vec2::new(-5.0, 0.0),
                center + Vec2::new(4.0, -5.0),
                center + Vec2::new(4.0, 5.0),
            ];
            painter.add(Shape::convex_polygon(pts, icon_color, Stroke::NONE));
        }
        DpadIcon::Right => {
            let pts = vec![
                center + Vec2::new(5.0, 0.0),
                center + Vec2::new(-4.0, -5.0),
                center + Vec2::new(-4.0, 5.0),
            ];
            painter.add(Shape::convex_polygon(pts, icon_color, Stroke::NONE));
        }
        DpadIcon::Home => {
            let roof = vec![
                center + Vec2::new(0.0, -5.5),
                center + Vec2::new(-5.5, -0.5),
                center + Vec2::new(5.5, -0.5),
            ];
            painter.add(Shape::convex_polygon(roof, icon_color, Stroke::NONE));
            let body = egui::Rect::from_min_max(
                center + Vec2::new(-3.5, -0.5),
                center + Vec2::new(3.5, 5.0),
            );
            painter.rect_filled(body, CornerRadius::ZERO, icon_color);
            let door = egui::Rect::from_min_max(
                center + Vec2::new(-1.2, 1.5),
                center + Vec2::new(1.2, 5.0),
            );
            painter.rect_filled(door, CornerRadius::ZERO, fill);
        }
    }

    response.on_hover_text(hover_text)
}

fn zoom_button(
    ui: &mut egui::Ui,
    label: &str,
    size: Vec2,
    hover_text: &str,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click_and_drag());
    let is_down = resp.is_pointer_button_down_on();
    let is_hover = resp.hovered();
    let fill = if is_down { ACCENT_SOFT } else if is_hover { CARD_HOVER } else { CARD };
    let border = if is_hover { ACCENT } else { BORDER };
    let text_color = if is_down { TEXT } else if is_hover { Color32::WHITE } else { TEXT };

    ui.painter().rect(
        rect,
        CornerRadius::same(5),
        fill,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(14.0),
        text_color,
    );
    resp.on_hover_text(hover_text)
}

fn preset_button(
    ui: &mut egui::Ui,
    label: &str,
    size: Vec2,
    active: bool,
    armed: bool,
    has_data: bool,
    hover_text: &str,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let is_hover = resp.hovered();

    let fill = if active {
        GREEN
    } else if armed {
        if is_hover { Color32::from_rgb(90, 45, 38) } else { Color32::from_rgb(65, 32, 28) }
    } else if is_hover {
        CARD_HOVER
    } else {
        CARD
    };
    let stroke_color = if active {
        GREEN
    } else if armed {
        ORANGE
    } else if is_hover {
        ACCENT
    } else {
        BORDER
    };
    let text_color = if active {
        BG
    } else if has_data || armed {
        TEXT
    } else {
        MUTED
    };

    ui.painter().rect(
        rect,
        CornerRadius::same(5),
        fill,
        Stroke::new(1.0_f32, stroke_color),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(12.0),
        text_color,
    );
    if has_data && !active {
        ui.painter().circle_filled(
            Pos2::new(rect.right() - 4.0, rect.top() + 4.0),
            1.7,
            ACCENT,
        );
    }
    resp.on_hover_text(hover_text)
}

fn memory_button(
    ui: &mut egui::Ui,
    size: Vec2,
    armed: bool,
    hover_text: &str,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let is_hover = resp.hovered();

    let fill = if armed {
        RED
    } else if is_hover {
        CARD_HOVER
    } else {
        CARD
    };
    let stroke_color = if armed { RED } else if is_hover { ACCENT } else { BORDER };
    let text_color = if armed { TEXT } else { MUTED };

    ui.painter().rect(
        rect,
        CornerRadius::same(5),
        fill,
        Stroke::new(1.0_f32, stroke_color),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        "M",
        FontId::proportional(12.0),
        text_color,
    );
    resp.on_hover_text(hover_text)
}

fn icon_tool_button(
    ui: &mut egui::Ui,
    label: &str,
    size: Vec2,
    active: bool,
    hover_text: &str,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let is_hover = resp.hovered();

    let fill = if active { ACCENT_SOFT } else if is_hover { CARD_HOVER } else { CARD };
    let stroke_color = if active { ACCENT } else if is_hover { ACCENT } else { BORDER };
    let text_color = if active { TEXT } else if is_hover { Color32::WHITE } else { MUTED };

    ui.painter().rect(
        rect,
        CornerRadius::same(5),
        fill,
        Stroke::new(1.0_f32, stroke_color),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(12.0),
        text_color,
    );
    resp.on_hover_text(hover_text)
}

fn modifier_chip(ui: &mut egui::Ui, value: &mut bool, label: &str) {
    let response = ui.add(
        egui::Button::new(
            RichText::new(label)
                .size(11.0)
                .color(if *value { TEXT } else { MUTED }),
        )
        .fill(if *value { ACCENT_SOFT } else { Color32::TRANSPARENT })
        .stroke(Stroke::new(1.0_f32, if *value { ACCENT } else { BORDER }))
        .corner_radius(CornerRadius::same(7))
        .min_size(Vec2::new(48.0, 26.0)),
    );
    if response.clicked() {
        *value = !*value;
    }
}

fn custom_focus_slider(
    ui: &mut egui::Ui,
    value: &mut i32,
    min: i32,
    max: i32,
    enabled: bool,
    total_h: f32,
) -> egui::Response {
    let size = Vec2::new(14.0, total_h);
    let (rect, mut resp) = ui.allocate_exact_size(
        size,
        if enabled { Sense::click_and_drag() } else { Sense::hover() },
    );

    let handle_h = 8.0_f32;
    let track_top = rect.top() + handle_h * 0.5 + 2.0;
    let track_bottom = rect.bottom() - handle_h * 0.5 - 2.0;
    let track_range = (track_bottom - track_top).max(1.0);

    let span = (max - min).max(1);

    if enabled && (resp.clicked() || resp.dragged()) {
        if let Some(pos) = resp.interact_pointer_pos() {
            // Top is max, bottom is min
            let t = ((track_bottom - pos.y) / track_range).clamp(0.0, 1.0);
            let new_val = min + (t * span as f32).round() as i32;
            let clamped = new_val.clamp(min, max);
            if clamped != *value {
                *value = clamped;
                resp.mark_changed();
            }
        }
    }

    // Draw background rail
    let rail_x = rect.center().x;
    let rail_rect = Rect::from_min_max(
        Pos2::new(rail_x - 1.5, rect.top() + 3.0),
        Pos2::new(rail_x + 1.5, rect.bottom() - 3.0),
    );
    ui.painter().rect_filled(rail_rect, CornerRadius::same(1), BORDER);

    // Compute handle center Y
    let t = ((*value - min) as f32 / span as f32).clamp(0.0, 1.0);
    let handle_y = track_bottom - t * track_range;

    // Active track fill below handle
    if enabled {
        let active_rail = Rect::from_min_max(
            Pos2::new(rail_x - 1.5, handle_y),
            Pos2::new(rail_x + 1.5, rect.bottom() - 3.0),
        );
        ui.painter().rect_filled(active_rail, CornerRadius::same(1), ACCENT_SOFT);
    }

    // Draw handle
    let handle_rect = Rect::from_center_size(
        Pos2::new(rail_x, handle_y),
        Vec2::new(12.0, handle_h),
    );
    let (fill, border, line_color) = if !enabled {
        (CARD, BORDER, MUTED)
    } else if resp.is_pointer_button_down_on() {
        (ACCENT, ACCENT, TEXT)
    } else if resp.hovered() {
        (CARD_HOVER, ACCENT, TEXT)
    } else {
        (CARD, ACCENT_SOFT, TEXT)
    };

    ui.painter().rect(
        handle_rect,
        CornerRadius::same(3),
        fill,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    // Center notch line
    ui.painter().line_segment(
        [
            Pos2::new(handle_rect.center().x - 3.0, handle_rect.center().y),
            Pos2::new(handle_rect.center().x + 3.0, handle_rect.center().y),
        ],
        Stroke::new(1.0_f32, line_color),
    );

    resp
}
