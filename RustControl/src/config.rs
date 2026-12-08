//! Persistent application configuration.
//!
//! The original MFC application stored its settings in the registry.  The Rust
//! version keeps everything in a human-readable JSON file in `%APPDATA%` so it
//! can be inspected, backed up and shipped with the portable binary.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const NUM_PRESETS: usize = 8;
pub const NUM_CAMERAS: usize = 3;

pub const DEFAULT_DEVICE_TOKENS: &[&str] = &[
    "PTZ Pro",
    "Logi Rally",
    "ConferenceCam",
    "Logi Group Camera",
];

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PresetMode {
    #[default]
    Auto,
    Software,
    Hardware,
    Hybrid,
}

impl PresetMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Automatique (recommandé)",
            Self::Software => "Logiciel (isolé dans config.json)",
            Self::Hardware => "Matériel Logitech (XU)",
            Self::Hybrid => "Hybride (Pan/Tilt XU + Zoom/Focus/Image logiciel)",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PresetData {
    pub label: String,
    pub saved: bool,
    pub pan: Option<i32>,
    pub tilt: Option<i32>,
    pub zoom: Option<i32>,
    pub focus: Option<i32>,
    pub focus_auto: Option<bool>,
    pub brightness: Option<i32>,
    pub contrast: Option<i32>,
    pub saturation: Option<i32>,
    pub exposure: Option<i32>,
    pub exposure_auto: Option<bool>,
    pub white_balance: Option<i32>,
    pub white_balance_auto: Option<bool>,
    pub gain: Option<i32>,
    pub sharpness: Option<i32>,
    pub backlight: Option<i32>,
    pub power_line_freq: Option<i32>,
    pub gamma: Option<i32>,
    pub hue: Option<i32>,
}

impl PresetData {
    pub fn has_data(&self) -> bool {
        self.saved
            || self.pan.is_some()
            || self.tilt.is_some()
            || self.zoom.is_some()
            || self.focus.is_some()
    }

    pub fn clear_position(&mut self) {
        self.saved = false;
        self.pan = None;
        self.tilt = None;
        self.zoom = None;
        self.focus = None;
        self.focus_auto = None;
        self.brightness = None;
        self.contrast = None;
        self.saturation = None;
        self.exposure = None;
        self.exposure_auto = None;
        self.white_balance = None;
        self.white_balance_auto = None;
        self.gain = None;
        self.sharpness = None;
        self.backlight = None;
        self.power_line_freq = None;
        self.gamma = None;
        self.hue = None;
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ImageSettings {
    pub focus: Option<i32>,
    pub focus_auto: Option<bool>,
    pub brightness: Option<i32>,
    pub contrast: Option<i32>,
    pub saturation: Option<i32>,
    pub exposure: Option<i32>,
    pub exposure_auto: Option<bool>,
    pub white_balance: Option<i32>,
    pub white_balance_auto: Option<bool>,
    pub gain: Option<i32>,
    pub sharpness: Option<i32>,
    pub backlight: Option<i32>,
    pub power_line_freq: Option<i32>,
    pub gamma: Option<i32>,
    pub hue: Option<i32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraProfile {
    pub name: String,
    pub hidden: bool,
    pub preset_mode: PresetMode,
    pub hw_slot_offset: u8,
    pub include_image_in_presets: bool,
    pub lock_presets: bool,
    pub restore_image_on_start: bool,
    pub saved_image: ImageSettings,
    pub presets: Vec<PresetData>,
}

impl Default for CameraProfile {
    fn default() -> Self {
        Self {
            name: String::new(),
            hidden: false,
            preset_mode: PresetMode::Auto,
            hw_slot_offset: 0,
            include_image_in_presets: false,
            lock_presets: false,
            restore_image_on_start: false,
            saved_image: ImageSettings::default(),
            presets: vec![PresetData::default(); NUM_PRESETS],
        }
    }
}

/// Stable identifier for a camera device across reboots/reconnections.
pub fn camera_key(name: &str, path: &str, vid: u16, pid: u16) -> String {
    let trimmed = path.trim().to_ascii_lowercase();
    if !trimmed.is_empty() {
        if let Some((prefix, _)) = trimmed.split_once("#{") {
            if !prefix.is_empty() {
                return prefix.to_string();
            }
        }
        return trimmed;
    }
    format!("{vid:04x}:{pid:04x}:{}", name.trim().to_ascii_lowercase())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: General,
    pub axes: Axes,
    pub presets: Vec<Vec<String>>,
    pub camera_profiles: BTreeMap<String, CameraProfile>,
    pub hotkeys: Vec<HotkeyBinding>,
    pub window: WindowState,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: General::default(),
            axes: Axes::default(),
            presets: vec![vec![String::new(); NUM_PRESETS]; NUM_CAMERAS],
            camera_profiles: BTreeMap::new(),
            hotkeys: default_hotkeys(),
            window: WindowState::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    pub always_on_top: bool,
    pub reset_on_start: bool,
    pub guard: bool,
    pub use_logitech_motion: bool,
    pub motor_interval_ms: u32,
    pub device_tokens: Vec<String>,
    pub pinned_cameras: Vec<String>,
    pub opacity: f32,
    pub unfocused_opacity: f32,
    pub ultra_compact: bool,
    pub minimize_to_tray: bool,
    pub start_with_windows: bool,
    pub http_api_enabled: bool,
    pub http_api_port: u16,
}

impl Default for General {
    fn default() -> Self {
        Self {
            always_on_top: true,
            reset_on_start: true,
            guard: true,
            use_logitech_motion: true,
            motor_interval_ms: 30,
            device_tokens: DEFAULT_DEVICE_TOKENS.iter().map(|s| s.to_string()).collect(),
            pinned_cameras: Vec::new(),
            opacity: 1.0,
            unfocused_opacity: 1.0,
            ultra_compact: true,
            minimize_to_tray: true,
            start_with_windows: false,
            http_api_enabled: false,
            http_api_port: 17890,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Axes {
    pub invert_pan: bool,
    pub invert_tilt: bool,
    pub invert_zoom: bool,
    pub invert_focus: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowState {
    pub x: Option<f32>,
    pub y: Option<f32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    /// Canonical key name. See [`crate::hotkeys::KEY_OPTIONS`].
    pub key: String,
}

impl Hotkey {
    pub fn new(ctrl: bool, alt: bool, shift: bool, win: bool, key: &str) -> Self {
        Self {
            ctrl,
            alt,
            shift,
            win,
            key: key.to_string(),
        }
    }

    pub fn has_modifier(&self) -> bool {
        self.ctrl || self.alt || self.shift || self.win
    }

    pub fn label(&self) -> String {
        crate::hotkeys::describe(self)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyAction {
    Camera1,
    Camera2,
    Camera3,
    Home,
    Preset1,
    Preset2,
    Preset3,
    Preset4,
    Preset5,
    Preset6,
    Preset7,
    Preset8,
    Memory,
    PanLeft,
    PanRight,
    PanUp,
    PanDown,
    ZoomIn,
    ZoomOut,
    ToggleAutoFocus,
    OpenSettings,
}

impl HotkeyAction {
    pub const ALL: [HotkeyAction; 21] = [
        HotkeyAction::Camera1,
        HotkeyAction::Camera2,
        HotkeyAction::Camera3,
        HotkeyAction::Home,
        HotkeyAction::Preset1,
        HotkeyAction::Preset2,
        HotkeyAction::Preset3,
        HotkeyAction::Preset4,
        HotkeyAction::Preset5,
        HotkeyAction::Preset6,
        HotkeyAction::Preset7,
        HotkeyAction::Preset8,
        HotkeyAction::Memory,
        HotkeyAction::PanLeft,
        HotkeyAction::PanRight,
        HotkeyAction::PanUp,
        HotkeyAction::PanDown,
        HotkeyAction::ZoomIn,
        HotkeyAction::ZoomOut,
        HotkeyAction::ToggleAutoFocus,
        HotkeyAction::OpenSettings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            HotkeyAction::Camera1 => "Caméra 1",
            HotkeyAction::Camera2 => "Caméra 2",
            HotkeyAction::Camera3 => "Caméra 3",
            HotkeyAction::Home => "Position d'accueil",
            HotkeyAction::Preset1 => "Préréglage 1",
            HotkeyAction::Preset2 => "Préréglage 2",
            HotkeyAction::Preset3 => "Préréglage 3",
            HotkeyAction::Preset4 => "Préréglage 4",
            HotkeyAction::Preset5 => "Préréglage 5",
            HotkeyAction::Preset6 => "Préréglage 6",
            HotkeyAction::Preset7 => "Préréglage 7",
            HotkeyAction::Preset8 => "Préréglage 8",
            HotkeyAction::Memory => "Mode mémoire (mémoriser)",
            HotkeyAction::PanLeft => "Panoramique à gauche",
            HotkeyAction::PanRight => "Panoramique à droite",
            HotkeyAction::PanUp => "Inclinaison vers le haut",
            HotkeyAction::PanDown => "Inclinaison vers le bas",
            HotkeyAction::ZoomIn => "Zoom avant",
            HotkeyAction::ZoomOut => "Zoom arrière",
            HotkeyAction::ToggleAutoFocus => "Autofocus (AF)",
            HotkeyAction::OpenSettings => "Ouvrir les paramètres",
        }
    }

    pub fn group(self) -> &'static str {
        match self {
            HotkeyAction::Camera1 | HotkeyAction::Camera2 | HotkeyAction::Camera3 => "Caméras",
            HotkeyAction::Home
            | HotkeyAction::Preset1
            | HotkeyAction::Preset2
            | HotkeyAction::Preset3
            | HotkeyAction::Preset4
            | HotkeyAction::Preset5
            | HotkeyAction::Preset6
            | HotkeyAction::Preset7
            | HotkeyAction::Preset8
            | HotkeyAction::Memory => "Préréglages",
            HotkeyAction::PanLeft
            | HotkeyAction::PanRight
            | HotkeyAction::PanUp
            | HotkeyAction::PanDown
            | HotkeyAction::ZoomIn
            | HotkeyAction::ZoomOut
            | HotkeyAction::ToggleAutoFocus => "Contrôle",
            HotkeyAction::OpenSettings => "Application",
        }
    }

    pub fn preset_slot(self) -> Option<usize> {
        match self {
            HotkeyAction::Preset1 => Some(0),
            HotkeyAction::Preset2 => Some(1),
            HotkeyAction::Preset3 => Some(2),
            HotkeyAction::Preset4 => Some(3),
            HotkeyAction::Preset5 => Some(4),
            HotkeyAction::Preset6 => Some(5),
            HotkeyAction::Preset7 => Some(6),
            HotkeyAction::Preset8 => Some(7),
            _ => None,
        }
    }
}

/// Identity of a shortcut. A shortcut may target a specific camera, which is
/// how the original application exposes one global Home/preset set per camera.
pub type HotkeyId = (HotkeyAction, Option<usize>);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HotkeyBinding {
    pub action: HotkeyAction,
    /// `None` acts on the camera currently selected in the UI.
    pub camera: Option<usize>,
    pub hotkey: Option<Hotkey>,
}

impl HotkeyBinding {
    pub fn new(action: HotkeyAction, camera: Option<usize>, hotkey: Option<Hotkey>) -> Self {
        Self {
            action,
            camera,
            hotkey,
        }
    }

    pub fn id(&self) -> HotkeyId {
        (self.action, self.camera)
    }

    pub fn label(&self) -> String {
        match self.camera {
            Some(camera) => format!("Caméra {} · {}", camera + 1, self.action.label()),
            None => self.action.label().to_string(),
        }
    }

    pub fn group(&self) -> String {
        match self.camera {
            Some(camera) => format!("Caméra {}", camera + 1),
            None => self.action.group().to_string(),
        }
    }
}

pub fn default_hotkeys() -> Vec<HotkeyBinding> {
    use HotkeyAction::*;
    let mut out = Vec::with_capacity(40);

    // The original global layout: Win+Numpad for camera 1, Win+Ctrl+Numpad for
    // camera 2 and Win+Alt+Numpad for camera 3.
    for (camera, ctrl, alt) in [(0usize, false, false), (1, true, false), (2, false, true)] {
        out.push(HotkeyBinding::new(
            Home,
            Some(camera),
            Some(Hotkey::new(ctrl, alt, false, true, "Numpad0")),
        ));
        for (slot, action) in [
            Preset1, Preset2, Preset3, Preset4, Preset5, Preset6, Preset7, Preset8,
        ]
        .into_iter()
        .enumerate()
        {
            out.push(HotkeyBinding::new(
                action,
                Some(camera),
                Some(Hotkey::new(
                    ctrl,
                    alt,
                    false,
                    true,
                    &format!("Numpad{}", slot + 1),
                )),
            ));
        }
    }

    for (camera, action, key) in [(0, Camera1, "1"), (1, Camera2, "2"), (2, Camera3, "3")] {
        let _ = camera;
        out.push(HotkeyBinding::new(
            action,
            None,
            Some(Hotkey::new(true, true, false, false, key)),
        ));
    }
    for (action, key) in [
        (PanLeft, "ArrowLeft"),
        (PanRight, "ArrowRight"),
        (PanUp, "ArrowUp"),
        (PanDown, "ArrowDown"),
    ] {
        out.push(HotkeyBinding::new(
            action,
            None,
            Some(Hotkey::new(true, true, false, false, key)),
        ));
    }
    out.push(HotkeyBinding::new(
        ZoomIn,
        None,
        Some(Hotkey::new(true, true, false, false, "PageUp")),
    ));
    out.push(HotkeyBinding::new(
        ZoomOut,
        None,
        Some(Hotkey::new(true, true, false, false, "PageDown")),
    ));
    out.push(HotkeyBinding::new(
        Memory,
        None,
        Some(Hotkey::new(true, true, false, false, "M")),
    ));
    out.push(HotkeyBinding::new(
        ToggleAutoFocus,
        None,
        Some(Hotkey::new(true, true, false, false, "F")),
    ));
    out.push(HotkeyBinding::new(
        OpenSettings,
        None,
        Some(Hotkey::new(true, true, false, false, "P")),
    ));
    out
}

impl Config {
    pub fn normalize(&mut self) {
        self.general.motor_interval_ms = self.general.motor_interval_ms.clamp(10, 1000);
        if self.general.device_tokens.is_empty() {
            self.general.device_tokens = General::default().device_tokens;
        }
        self.general.opacity = if self.general.opacity.is_finite() {
            self.general.opacity.clamp(0.35, 1.0)
        } else {
            1.0
        };
        self.general.unfocused_opacity = if self.general.unfocused_opacity.is_finite() {
            self.general.unfocused_opacity.clamp(0.25, 1.0)
        } else {
            1.0
        };
        if self.general.http_api_port == 0 {
            self.general.http_api_port = 17890;
        }

        self.presets.resize_with(NUM_CAMERAS, Vec::new);
        for camera in &mut self.presets {
            camera.resize_with(NUM_PRESETS, String::new);
        }

        for profile in self.camera_profiles.values_mut() {
            profile.presets.resize_with(NUM_PRESETS, PresetData::default);
            profile.hw_slot_offset = profile.hw_slot_offset.min((NUM_PRESETS - 1) as u8);
        }

        // Migrate conflicting Win+Shift shortcuts (which collide with Windows 10/11 system hotkeys)
        for binding in &mut self.hotkeys {
            if let Some(hotkey) = &mut binding.hotkey {
                if hotkey.win && hotkey.shift {
                    hotkey.win = false;
                    hotkey.shift = false;
                    hotkey.ctrl = true;
                    hotkey.alt = true;
                    if binding.action == HotkeyAction::OpenSettings && hotkey.key == "S" {
                        hotkey.key = "P".to_string();
                    }
                }
            }
        }

        // Fill in shortcuts introduced by later versions without losing a user's
        // explicit choice (including an explicitly disabled hotkey).
        let defaults = default_hotkeys();
        for default in defaults {
            if !self.hotkeys.iter().any(|b| b.id() == default.id()) {
                self.hotkeys.push(default);
            }
        }
        self.hotkeys.retain(|b| {
            HotkeyAction::ALL.contains(&b.action)
                && b.camera.map(|camera| camera < NUM_CAMERAS).unwrap_or(true)
        });
        self.hotkeys.sort_by_key(|b| (b.camera.unwrap_or(usize::MAX), b.action));
        self.hotkeys.dedup_by_key(|b| b.id());

        // Reject nonsensical keys early. The hotkey editor lets the user fix
        // them, and the platform layer only registers known keys.
        for binding in &mut self.hotkeys {
            if let Some(hotkey) = &binding.hotkey {
                if crate::hotkeys::key_to_vk(&hotkey.key).is_none() {
                    binding.hotkey = None;
                }
            }
        }
    }

    pub fn preset_label(&self, camera: usize, slot: usize) -> &str {
        self.presets
            .get(camera)
            .and_then(|c| c.get(slot))
            .map(String::as_str)
            .unwrap_or("")
    }

    pub fn profile(&self, key: &str) -> Option<&CameraProfile> {
        self.camera_profiles.get(key)
    }

    pub fn profile_mut(&mut self, key: &str, name: &str) -> &mut CameraProfile {
        let profile = self
            .camera_profiles
            .entry(key.to_string())
            .or_insert_with(CameraProfile::default);
        if !name.trim().is_empty() {
            profile.name = name.to_string();
        }
        profile.presets.resize_with(NUM_PRESETS, PresetData::default);
        profile
    }

    pub fn migrate_legacy_labels(&mut self, key: &str, camera_index: usize, name: &str) {
        let legacy: Vec<String> = self
            .presets
            .get(camera_index)
            .cloned()
            .unwrap_or_default();
        let profile = self.profile_mut(key, name);
        for (slot, label) in legacy.into_iter().enumerate().take(NUM_PRESETS) {
            if profile.presets[slot].label.is_empty() && !label.trim().is_empty() {
                profile.presets[slot].label = label;
            }
        }
    }

    pub fn binding(&self, index: usize) -> Option<&HotkeyBinding> {
        self.hotkeys.get(index)
    }
}

pub fn config_path() -> PathBuf {
    if let Ok(path) = std::env::var("PTZCONTROL_CONFIG") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("PTZControl").join("config.json")
}

pub fn load() -> Config {
    let path = config_path();
    let backup = path.with_extension("json.bak");
    for candidate in [&path, &backup] {
        if let Ok(text) = fs::read_to_string(candidate) {
            match serde_json::from_str::<Config>(&text) {
                Ok(mut config) => {
                    config.normalize();
                    return config;
                }
                Err(err) => {
                    eprintln!(
                        "PTZControl: configuration invalide dans {} ({err})",
                        candidate.display()
                    );
                }
            }
        }
    }
    Config::default()
}

pub fn save(config: &Config) -> std::io::Result<()> {
    let path = config_path();
    save_atomic(config, &path, true)
}

fn save_atomic(config: &Config, path: &Path, keep_backup: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(config)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err))?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    if keep_backup && path.exists() {
        let _ = fs::copy(path, path.with_extension("json.bak"));
    }
    fs::rename(&tmp, path)
}

pub fn export_to_path(config: &Config, path: &Path) -> std::io::Result<()> {
    save_atomic(config, path, false)
}

pub fn import_from_path(path: &Path) -> std::io::Result<Config> {
    let text = fs::read_to_string(path)?;
    let mut config = serde_json::from_str::<Config>(&text)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    config.normalize();
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_key_strips_interface_guid_and_normalizes_case() {
        let k1 = camera_key(
            "UGREEN camera 2K",
            r"\\?\USB#VID_2B89&PID_0001&MI_00#7&1234ABCD&0&0000#{65E8773D-8F56-11D0-A3B9-00A0C9223196}\GLOBAL",
            0x2B89,
            0x0001,
        );
        let k2 = camera_key(
            "UGREEN camera 2K",
            r"\\?\usb#vid_2b89&pid_0001&mi_00#7&1234abcd&0&0000#{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}\global",
            0x2B89,
            0x0001,
        );
        assert_eq!(k1, k2);
        assert_eq!(k1, r"\\?\usb#vid_2b89&pid_0001&mi_00#7&1234abcd&0&0000");

        let fallback = camera_key("Cam", "", 0x046d, 0x085f);
        assert_eq!(fallback, "046d:085f:cam");
    }

    #[test]
    fn normalize_clamps_and_resizes_profiles() {
        let mut cfg = Config::default();
        cfg.general.opacity = 0.1;
        cfg.general.unfocused_opacity = 2.0;
        cfg.general.http_api_port = 0;
        let profile = cfg.profile_mut("cam1", "Test Cam");
        profile.hw_slot_offset = 42;
        profile.presets.clear();
        cfg.normalize();

        assert_eq!(cfg.general.opacity, 0.35);
        assert_eq!(cfg.general.unfocused_opacity, 1.0);
        assert_eq!(cfg.general.http_api_port, 17890);
        assert_eq!(cfg.camera_profiles["cam1"].presets.len(), NUM_PRESETS);
        assert_eq!(cfg.camera_profiles["cam1"].hw_slot_offset, (NUM_PRESETS - 1) as u8);
    }

    #[test]
    fn migrates_legacy_labels_without_overwriting() {
        let mut cfg = Config::default();
        cfg.presets[0][0] = "Plan large".to_string();
        cfg.presets[0][1] = "Tableau".to_string();
        cfg.profile_mut("k0", "Cam").presets[1].label = "Déjà nommé".to_string();
        cfg.migrate_legacy_labels("k0", 0, "Cam");

        assert_eq!(cfg.camera_profiles["k0"].presets[0].label, "Plan large");
        assert_eq!(cfg.camera_profiles["k0"].presets[1].label, "Déjà nommé");
    }

    #[test]
    fn atomic_export_import_roundtrip() {
        let mut cfg = Config::default();
        cfg.general.ultra_compact = false;
        cfg.profile_mut("k", "UGREEN").presets[0] = PresetData {
            label: "Bureau".into(),
            saved: true,
            pan: Some(10),
            tilt: Some(-5),
            zoom: Some(120),
            ..Default::default()
        };
        let dir = std::env::temp_dir().join("ptzcontrol_test_roundtrip");
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("export.json");
        export_to_path(&cfg, &file).expect("export");
        let loaded = import_from_path(&file).expect("import");
        assert!(!loaded.general.ultra_compact);
        assert_eq!(loaded.camera_profiles["k"].presets[0].pan, Some(10));
        let _ = fs::remove_dir_all(&dir);
    }
}
