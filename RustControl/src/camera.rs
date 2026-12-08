//! DirectShow + Logitech extension-unit camera backend.
//!
//! * `IAMCameraControl` provides pan/tilt/zoom/focus.
//! * `IAMVideoProcAmp` provides brightness/contrast/saturation.
//! * `IKsControl`/`IKsTopologyInfo` gives access to Logitech's CSRK extension
//!   units, used for hardware presets and the smoother motor control.

use std::ffi::c_void;
use std::fmt;
use std::mem::size_of;
use std::thread::sleep;
use std::time::Duration;

use windows::core::{w, GUID, Interface, VARIANT};
use windows::Win32::Foundation::S_OK;
use windows::Win32::Media::DirectShow::{
    CameraControl_Exposure, CameraControl_Flags_Auto, CameraControl_Flags_Manual,
    CameraControl_Focus, CameraControl_Pan, CameraControl_Tilt, CameraControl_Zoom,
    IAMCameraControl, IAMVideoProcAmp, ICreateDevEnum, VideoProcAmp_BacklightCompensation,
    VideoProcAmp_Brightness, VideoProcAmp_Contrast, VideoProcAmp_Flags_Auto,
    VideoProcAmp_Flags_Manual, VideoProcAmp_Gain, VideoProcAmp_Gamma, VideoProcAmp_Hue,
    VideoProcAmp_Saturation, VideoProcAmp_Sharpness, VideoProcAmp_WhiteBalance,
};

const VIDEO_PROC_AMP_POWERLINE_FREQUENCY: i32 = 13;
use windows::Win32::Media::KernelStreaming::{
    IKsControl, IKsTopologyInfo, KSIDENTIFIER, KSIDENTIFIER_0, KSIDENTIFIER_0_0, KSNODETYPE_DEV_SPECIFIC,
    KSPROPERTY_TYPE_SET, KSPROPERTY_TYPE_SETSUPPORT, KSPROPERTY_TYPE_TOPOLOGY,
    KSP_NODE,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_SystemDeviceEnum, CLSID_VideoInputDeviceCategory,
};
use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
use windows::Win32::System::Com::{CoCreateInstance, IEnumMoniker, IMoniker, CLSCTX_INPROC_SERVER};

pub const NUM_PRESETS: usize = 8;

// Logitech CSRK property sets from the original application.
const XU_DEVICE_INFORMATION: GUID = GUID::from_u128(0x69678ee4_410f_40db_a850_7420d7d8240e);
const XU_VIDEOPIPE_CONTROL: GUID = GUID::from_u128(0x49e40215_f434_47fe_b158_0e885023e51b);
const XU_TEST_DEBUG: GUID = GUID::from_u128(0x1f5d4ca9_de11_4487_840d_50933c8ec8d1);
const XU_PERIPHERAL_CONTROL: GUID = GUID::from_u128(0xffe52d21_8030_4e2c_82d9_f587d00540bd);

const XU_VIDEO_FW_ZOOM_CONTROL: u32 = 0x06;
const XU_PERIPHERAL_PANTILT_RELATIVE_CONTROL: u32 = 0x01;
const XU_PERIPHERAL_PANTILT_MODE_CONTROL: u32 = 0x02;

const PANTILT_RESET_NOACTION: u32 = 0;
const PANTILT_SET_PRESET_BASE: u32 = 4;
const PANTILT_GOTO_PRESET_BASE: u32 = 12;
const PANTILT_GOTOHOME: u32 = 3;

const KSPROPERTY_CAMERACONTROL_PAN_RELATIVE: i32 = 10;
const KSPROPERTY_CAMERACONTROL_TILT_RELATIVE: i32 = 11;

#[derive(Clone, Debug)]
pub struct CameraError(pub String);

impl fmt::Display for CameraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for CameraError {}

impl From<windows::core::Error> for CameraError {
    fn from(value: windows::core::Error) -> Self {
        Self(value.to_string())
    }
}

type Result<T> = std::result::Result<T, CameraError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub name: String,
    pub path: String,
    pub vid: u16,
    pub pid: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
}

impl Range {
    pub fn midpoint(self) -> i32 {
        self.min + (self.max - self.min) / 2
    }

    pub fn clamp(self, value: i32) -> i32 {
        value.clamp(self.min, self.max)
    }

    /// The step used by the tiny incremental zoom command.
    pub fn zoom_delta(self) -> i32 {
        let unit = if self.step > 0 { self.step } else { 1 };
        (((self.max - self.min) / 150).max(1)) * unit
    }

    /// Step size for absolute DirectShow Pan/Tilt movement.
    pub fn pt_step(self, speed_scale: f32) -> i32 {
        let unit = self.step.max(1);
        let span = (self.max - self.min).max(unit);
        let base_units = ((span / 36) / unit).max(1);
        let scaled_units = ((base_units as f32) * speed_scale).round().max(1.0) as i32;
        scaled_units.saturating_mul(unit)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct XuNodes {
    pub device_information: Option<u32>,
    pub video_pipe: Option<u32>,
    pub test_debug: Option<u32>,
    pub peripheral: Option<u32>,
}

pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    unsafe {
        let enumerator: ICreateDevEnum =
            CoCreateInstance(&CLSID_SystemDeviceEnum, None, CLSCTX_INPROC_SERVER)?;
        let mut category: Option<IEnumMoniker> = None;
        enumerator.CreateClassEnumerator(&CLSID_VideoInputDeviceCategory, &mut category, 0)?;
        let Some(category) = category else {
            return Ok(Vec::new());
        };

        let mut devices = Vec::new();
        loop {
            let mut monikers = [None];
            let hr = category.Next(&mut monikers, None);
            if hr != S_OK {
                break;
            }
            let Some(moniker) = monikers[0].take() else {
                break;
            };
            if let Some(device) = device_info(&moniker) {
                devices.push(device);
            }
        }
        Ok(devices)
    }
}

unsafe fn device_info(moniker: &IMoniker) -> Option<DeviceInfo> {
    let bag: IPropertyBag = moniker.BindToStorage(None, None).ok()?;

    let mut name = VARIANT::default();
    bag.Read(w!("FriendlyName"), &mut name, None).ok()?;
    let name = name.to_string();

    let mut path = VARIANT::default();
    bag.Read(w!("DevicePath"), &mut path, None).ok()?;
    let path = path.to_string();
    let (vid, pid) = parse_vid_pid(&path);

    Some(DeviceInfo {
        name,
        path,
        vid,
        pid,
    })
}

fn parse_vid_pid(path: &str) -> (u16, u16) {
    let lower = path.to_ascii_lowercase();
    let parse_after = |needle: &str| -> u16 {
        lower
            .find(needle)
            .and_then(|index| lower.get(index + needle.len()..index + needle.len() + 4))
            .and_then(|hex| u16::from_str_radix(hex, 16).ok())
            .unwrap_or(0)
    };
    (parse_after("vid_"), parse_after("pid_"))
}

fn find_moniker(path: &str) -> Result<IMoniker> {
    unsafe {
        let enumerator: ICreateDevEnum =
            CoCreateInstance(&CLSID_SystemDeviceEnum, None, CLSCTX_INPROC_SERVER)?;
        let mut category: Option<IEnumMoniker> = None;
        enumerator.CreateClassEnumerator(&CLSID_VideoInputDeviceCategory, &mut category, 0)?;
        let Some(category) = category else {
            return Err(CameraError("Aucune caméra détectée".into()));
        };
        loop {
            let mut monikers = [None];
            let hr = category.Next(&mut monikers, None);
            if hr != S_OK {
                break;
            }
            let Some(moniker) = monikers[0].take() else {
                break;
            };
            let bag: IPropertyBag = match moniker.BindToStorage(None, None) {
                Ok(bag) => bag,
                Err(_) => continue,
            };
            let mut variant = VARIANT::default();
            if bag.Read(w!("DevicePath"), &mut variant, None).is_ok() {
                let candidate = variant.to_string();
                if candidate.eq_ignore_ascii_case(path) {
                    return Ok(moniker);
                }
            }
        }
    }
    Err(CameraError(format!(
        "La caméra « {path} » n'est plus disponible"
    )))
}

pub struct Camera {
    info: DeviceInfo,
    ks: IKsControl,
    camera: Option<IAMCameraControl>,
    proc_amp: Option<IAMVideoProcAmp>,
    nodes: XuNodes,
    mechanical_pan_tilt: bool,
    pub abs_pan_tilt_supported: bool,
    use_logitech_motion: bool,
    motor_interval: Duration,
    pub pan_range: Option<Range>,
    pub tilt_range: Option<Range>,
    pub zoom_range: Option<Range>,
    pub focus_range: Option<Range>,
    pub exposure_range: Option<Range>,
    pub brightness_range: Option<Range>,
    pub contrast_range: Option<Range>,
    pub saturation_range: Option<Range>,
    pub white_balance_range: Option<Range>,
    pub gain_range: Option<Range>,
    pub sharpness_range: Option<Range>,
    pub backlight_range: Option<Range>,
    pub power_line_freq_range: Option<Range>,
    pub gamma_range: Option<Range>,
    pub hue_range: Option<Range>,
}

impl Camera {
    pub fn open(
        info: &DeviceInfo,
        use_logitech_motion: bool,
        motor_interval_ms: u32,
    ) -> Result<Self> {
        let moniker = find_moniker(&info.path)?;
        unsafe {
            let ks: IKsControl = moniker.BindToObject(None, None)?;
            let nodes = discover_xu_nodes(&ks);
            let camera = ks.cast::<IAMCameraControl>().ok();
            let proc_amp = ks.cast::<IAMVideoProcAmp>().ok();

            let mechanical_pan_tilt = camera
                .as_ref()
                .map(|cam| {
                    let mut value = 0;
                    let mut flags = 0;
                    cam.Get(KSPROPERTY_CAMERACONTROL_PAN_RELATIVE, &mut value, &mut flags)
                        .is_ok()
                })
                .unwrap_or(false);

            let pan_range = camera.as_ref().and_then(|cam| camera_range(cam, CameraControl_Pan.0));
            let tilt_range =
                camera.as_ref().and_then(|cam| camera_range(cam, CameraControl_Tilt.0));
            let zoom_range =
                camera.as_ref().and_then(|cam| camera_range(cam, CameraControl_Zoom.0));
            let focus_range =
                camera.as_ref().and_then(|cam| camera_range(cam, CameraControl_Focus.0));
            let exposure_range =
                camera.as_ref().and_then(|cam| camera_range(cam, CameraControl_Exposure.0));
            let brightness_range = proc_amp
                .as_ref()
                .and_then(|amp| proc_range(amp, VideoProcAmp_Brightness.0));
            let contrast_range = proc_amp
                .as_ref()
                .and_then(|amp| proc_range(amp, VideoProcAmp_Contrast.0));
            let saturation_range = proc_amp
                .as_ref()
                .and_then(|amp| proc_range(amp, VideoProcAmp_Saturation.0));
            let white_balance_range = proc_amp
                .as_ref()
                .and_then(|amp| proc_range(amp, VideoProcAmp_WhiteBalance.0));
            let gain_range = proc_amp
                .as_ref()
                .and_then(|amp| proc_range(amp, VideoProcAmp_Gain.0));
            let sharpness_range = proc_amp
                .as_ref()
                .and_then(|amp| proc_range(amp, VideoProcAmp_Sharpness.0));
            let backlight_range = proc_amp
                .as_ref()
                .and_then(|amp| proc_range(amp, VideoProcAmp_BacklightCompensation.0));
            let power_line_freq_range = proc_amp
                .as_ref()
                .and_then(|amp| proc_range(amp, VIDEO_PROC_AMP_POWERLINE_FREQUENCY));
            let gamma_range = proc_amp
                .as_ref()
                .and_then(|amp| proc_range(amp, VideoProcAmp_Gamma.0));
            let hue_range = proc_amp
                .as_ref()
                .and_then(|amp| proc_range(amp, VideoProcAmp_Hue.0));

            let abs_pan_ok = pan_range.is_some()
                && camera
                    .as_ref()
                    .map(|cam| {
                        let (mut v, mut f) = (0, 0);
                        cam.Get(CameraControl_Pan.0, &mut v, &mut f).is_ok()
                    })
                    .unwrap_or(false);
            let abs_tilt_ok = tilt_range.is_some()
                && camera
                    .as_ref()
                    .map(|cam| {
                        let (mut v, mut f) = (0, 0);
                        cam.Get(CameraControl_Tilt.0, &mut v, &mut f).is_ok()
                    })
                    .unwrap_or(false);

            Ok(Self {
                info: info.clone(),
                ks,
                camera,
                proc_amp,
                nodes,
                mechanical_pan_tilt,
                abs_pan_tilt_supported: abs_pan_ok || abs_tilt_ok,
                use_logitech_motion,
                motor_interval: Duration::from_millis(motor_interval_ms.clamp(10, 1000) as u64),
                pan_range,
                tilt_range,
                zoom_range,
                focus_range,
                exposure_range,
                brightness_range,
                contrast_range,
                saturation_range,
                white_balance_range,
                gain_range,
                sharpness_range,
                backlight_range,
                power_line_freq_range,
                gamma_range,
                hue_range,
            })
        }
    }

    pub fn info(&self) -> &DeviceInfo {
        &self.info
    }

    pub fn device_key(&self) -> String {
        crate::config::camera_key(&self.info.name, &self.info.path, self.info.vid, self.info.pid)
    }

    pub fn is_absolute_only_pt(&self) -> bool {
        !self.mechanical_pan_tilt && !(self.use_logitech_motion && self.nodes.peripheral.is_some())
    }

    pub fn capabilities_summary(&self) -> String {
        let mut caps = Vec::new();
        if self.nodes.peripheral.is_some() {
            caps.push("XU Logitech");
        }
        if self.abs_pan_tilt_supported {
            caps.push("Pan/Tilt absolu");
        }
        if self.mechanical_pan_tilt {
            caps.push("Pan/Tilt relatif");
        }
        if self.zoom_range.is_some() {
            caps.push("Zoom");
        }
        if self.focus_range.is_some() {
            caps.push("Focus");
        }
        if self.exposure_range.is_some() {
            caps.push("Expo");
        }
        if self.white_balance_range.is_some() {
            caps.push("WB");
        }
        if caps.is_empty() {
            "Aucune capacité PTZ détectée".to_string()
        } else {
            caps.join(" · ")
        }
    }

    pub fn set_motion_options(&mut self, use_logitech_motion: bool, motor_interval_ms: u32) {
        self.use_logitech_motion = use_logitech_motion;
        self.motor_interval = Duration::from_millis(motor_interval_ms.clamp(10, 1000) as u64);
    }

    pub fn has_hardware_presets(&self) -> bool {
        self.nodes.peripheral.is_some()
    }

    pub fn motion_mode_label(&self) -> &'static str {
        if self.use_logitech_motion && self.nodes.peripheral.is_some() {
            "Moteurs Logitech (XU)"
        } else if self.mechanical_pan_tilt {
            "DirectShow relatif"
        } else {
            "DirectShow absolu"
        }
    }

    pub fn pan(&self, direction: i32) -> Result<()> {
        self.pan_scaled(direction, 1.0)
    }

    pub fn pan_scaled(&self, direction: i32, speed_scale: f32) -> Result<()> {
        if direction == 0 {
            return self.stop_motion();
        }
        let direction = direction.signum();
        let pulse = Duration::from_millis(
            ((self.motor_interval.as_millis() as f32) * speed_scale)
                .round()
                .clamp(10.0, 500.0) as u64,
        );
        if self.use_logitech_motion {
            if let Some(node) = self.nodes.peripheral {
                // A short velocity pulse, mirroring the motor interval used by
                // the DirectShow path. Without the trailing zero the Logitech
                // motor would keep moving after a single hotkey press.
                let value = ((direction as i8 as u8) as u32) << 8;
                self.set_xu(
                    XU_PERIPHERAL_CONTROL,
                    node,
                    XU_PERIPHERAL_PANTILT_RELATIVE_CONTROL,
                    value,
                )?;
                sleep(pulse);
                return self.set_xu(
                    XU_PERIPHERAL_CONTROL,
                    node,
                    XU_PERIPHERAL_PANTILT_RELATIVE_CONTROL,
                    0,
                );
            }
        }
        let Some(camera) = &self.camera else {
            return Ok(());
        };
        unsafe {
            if self.mechanical_pan_tilt {
                camera.Set(KSPROPERTY_CAMERACONTROL_PAN_RELATIVE, direction, 0)?;
                sleep(pulse);
                camera.Set(KSPROPERTY_CAMERACONTROL_PAN_RELATIVE, 0, 0)?;
            } else if let Some(range) = self.pan_range {
                let mut value = 0;
                let mut flags = 0;
                if camera.Get(CameraControl_Pan.0, &mut value, &mut flags).is_ok() {
                    let delta = direction * range.pt_step(speed_scale);
                    value = range.clamp(value + delta);
                    camera.Set(CameraControl_Pan.0, value, CameraControl_Flags_Manual.0)?;
                }
            }
        }
        Ok(())
    }

    pub fn tilt(&self, direction: i32) -> Result<()> {
        self.tilt_scaled(direction, 1.0)
    }

    pub fn tilt_scaled(&self, direction: i32, speed_scale: f32) -> Result<()> {
        if direction == 0 {
            return self.stop_motion();
        }
        let direction = direction.signum();
        let pulse = Duration::from_millis(
            ((self.motor_interval.as_millis() as f32) * speed_scale)
                .round()
                .clamp(10.0, 500.0) as u64,
        );
        if self.use_logitech_motion {
            if let Some(node) = self.nodes.peripheral {
                // The Logitech tilt axis uses the opposite sign of the
                // DirectShow camera-control value.
                let value = (((-direction as i8 as u8) as u32) << 8) << 16;
                self.set_xu(
                    XU_PERIPHERAL_CONTROL,
                    node,
                    XU_PERIPHERAL_PANTILT_RELATIVE_CONTROL,
                    value,
                )?;
                sleep(pulse);
                return self.set_xu(
                    XU_PERIPHERAL_CONTROL,
                    node,
                    XU_PERIPHERAL_PANTILT_RELATIVE_CONTROL,
                    0,
                );
            }
        }
        let Some(camera) = &self.camera else {
            return Ok(());
        };
        unsafe {
            if self.mechanical_pan_tilt {
                camera.Set(KSPROPERTY_CAMERACONTROL_TILT_RELATIVE, direction, 0)?;
                sleep(pulse);
                camera.Set(KSPROPERTY_CAMERACONTROL_TILT_RELATIVE, 0, 0)?;
            } else if let Some(range) = self.tilt_range {
                let mut value = 0;
                let mut flags = 0;
                if camera.Get(CameraControl_Tilt.0, &mut value, &mut flags).is_ok() {
                    let delta = direction * range.pt_step(speed_scale);
                    value = range.clamp(value + delta);
                    camera.Set(CameraControl_Tilt.0, value, CameraControl_Flags_Manual.0)?;
                }
            }
        }
        Ok(())
    }

    pub fn start_pan(&self, direction: i32) -> Result<()> {
        if direction == 0 {
            return self.stop_motion();
        }
        let direction = direction.signum();
        if self.use_logitech_motion {
            if let Some(node) = self.nodes.peripheral {
                let value = ((direction as i8 as u8) as u32) << 8;
                return self.set_xu(
                    XU_PERIPHERAL_CONTROL,
                    node,
                    XU_PERIPHERAL_PANTILT_RELATIVE_CONTROL,
                    value,
                );
            }
        }
        if let Some(camera) = &self.camera {
            unsafe {
                if self.mechanical_pan_tilt {
                    camera.Set(KSPROPERTY_CAMERACONTROL_PAN_RELATIVE, direction, 0)?;
                } else if let Some(range) = self.pan_range {
                    let mut value = 0;
                    let mut flags = 0;
                    if camera.Get(CameraControl_Pan.0, &mut value, &mut flags).is_ok() {
                        value = range.clamp(value + direction * range.pt_step(1.0));
                        camera.Set(CameraControl_Pan.0, value, CameraControl_Flags_Manual.0)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn start_tilt(&self, direction: i32) -> Result<()> {
        if direction == 0 {
            return self.stop_motion();
        }
        let direction = direction.signum();
        if self.use_logitech_motion {
            if let Some(node) = self.nodes.peripheral {
                let value = (((-direction as i8 as u8) as u32) << 8) << 16;
                return self.set_xu(
                    XU_PERIPHERAL_CONTROL,
                    node,
                    XU_PERIPHERAL_PANTILT_RELATIVE_CONTROL,
                    value,
                );
            }
        }
        if let Some(camera) = &self.camera {
            unsafe {
                if self.mechanical_pan_tilt {
                    camera.Set(KSPROPERTY_CAMERACONTROL_TILT_RELATIVE, direction, 0)?;
                } else if let Some(range) = self.tilt_range {
                    let mut value = 0;
                    let mut flags = 0;
                    if camera.Get(CameraControl_Tilt.0, &mut value, &mut flags).is_ok() {
                        value = range.clamp(value + direction * range.pt_step(1.0));
                        camera.Set(CameraControl_Tilt.0, value, CameraControl_Flags_Manual.0)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub fn stop_motion(&self) -> Result<()> {
        if self.use_logitech_motion {
            if let Some(node) = self.nodes.peripheral {
                self.set_xu(
                    XU_PERIPHERAL_CONTROL,
                    node,
                    XU_PERIPHERAL_PANTILT_RELATIVE_CONTROL,
                    PANTILT_RESET_NOACTION,
                )?;
            }
        }
        if let Some(camera) = &self.camera {
            unsafe {
                let _ = camera.Set(KSPROPERTY_CAMERACONTROL_PAN_RELATIVE, 0, 0);
                let _ = camera.Set(KSPROPERTY_CAMERACONTROL_TILT_RELATIVE, 0, 0);
            }
        }
        Ok(())
    }

    pub fn cancel_preset_motion(&self) -> Result<()> {
        if let Some(node) = self.nodes.peripheral {
            let _ = self.set_xu(
                XU_PERIPHERAL_CONTROL,
                node,
                XU_PERIPHERAL_PANTILT_MODE_CONTROL,
                PANTILT_RESET_NOACTION,
            );
        }
        self.stop_motion()
    }

    pub fn zoom(&self, direction: i32) -> Result<()> {
        self.zoom_scaled(direction, 1.0)
    }

    pub fn zoom_scaled(&self, direction: i32, speed_scale: f32) -> Result<()> {
        let (Some(camera), Some(range)) = (&self.camera, self.zoom_range) else {
            return Ok(());
        };
        unsafe {
            let mut value = range.default;
            let mut flags = CameraControl_Flags_Manual.0;
            let _ = camera.Get(CameraControl_Zoom.0, &mut value, &mut flags);
            if value < range.min || value > range.max {
                value = range.default;
            }
            let unit = range.step.max(1);
            let step = (((range.zoom_delta() as f32) * speed_scale).round() as i32).max(unit);
            let next = range.clamp(value + direction.signum() * step);
            camera.Set(CameraControl_Zoom.0, next, CameraControl_Flags_Manual.0)?;
        }
        Ok(())
    }

    pub fn pan_abs(&self) -> Option<i32> {
        let camera = self.camera.as_ref()?;
        self.pan_range?;
        unsafe {
            let mut value = 0;
            let mut flags = 0;
            camera.Get(CameraControl_Pan.0, &mut value, &mut flags).ok()?;
            Some(value)
        }
    }

    pub fn set_pan_abs(&self, value: i32) -> Result<()> {
        let Some(camera) = &self.camera else {
            return Ok(());
        };
        let value = self.pan_range.map(|r| r.clamp(value)).unwrap_or(value);
        unsafe { camera.Set(CameraControl_Pan.0, value, CameraControl_Flags_Manual.0)? };
        Ok(())
    }

    pub fn tilt_abs(&self) -> Option<i32> {
        let camera = self.camera.as_ref()?;
        self.tilt_range?;
        unsafe {
            let mut value = 0;
            let mut flags = 0;
            camera.Get(CameraControl_Tilt.0, &mut value, &mut flags).ok()?;
            Some(value)
        }
    }

    pub fn set_tilt_abs(&self, value: i32) -> Result<()> {
        let Some(camera) = &self.camera else {
            return Ok(());
        };
        let value = self.tilt_range.map(|r| r.clamp(value)).unwrap_or(value);
        unsafe { camera.Set(CameraControl_Tilt.0, value, CameraControl_Flags_Manual.0)? };
        Ok(())
    }

    pub fn zoom_abs(&self) -> Option<i32> {
        let camera = self.camera.as_ref()?;
        self.zoom_range?;
        unsafe {
            let mut value = 0;
            let mut flags = 0;
            camera.Get(CameraControl_Zoom.0, &mut value, &mut flags).ok()?;
            Some(value)
        }
    }

    pub fn set_zoom_abs(&self, value: i32) -> Result<()> {
        self.zoom_to(self.zoom_range.map(|r| r.clamp(value)).unwrap_or(value))
    }

    pub fn exposure(&self) -> Option<(i32, bool)> {
        let camera = self.camera.as_ref()?;
        self.exposure_range?;
        unsafe {
            let mut value = 0;
            let mut flags = 0;
            camera.Get(CameraControl_Exposure.0, &mut value, &mut flags).ok()?;
            Some((value, flags & CameraControl_Flags_Auto.0 != 0))
        }
    }

    pub fn set_exposure(&self, value: i32, auto: bool) -> Result<()> {
        let Some(camera) = &self.camera else {
            return Ok(());
        };
        let value = self.exposure_range.map(|r| r.clamp(value)).unwrap_or(value);
        let flags = if auto {
            CameraControl_Flags_Auto.0
        } else {
            CameraControl_Flags_Manual.0
        };
        unsafe { camera.Set(CameraControl_Exposure.0, value, flags)? };
        Ok(())
    }

    pub fn focus(&self) -> Option<(i32, bool)> {
        let camera = self.camera.as_ref()?;
        unsafe {
            let mut value = 0;
            let mut flags = 0;
            camera.Get(CameraControl_Focus.0, &mut value, &mut flags).ok()?;
            Some((value, flags & CameraControl_Flags_Auto.0 != 0))
        }
    }

    pub fn set_focus(&self, value: i32, auto: bool) -> Result<()> {
        let Some(camera) = &self.camera else {
            return Err(CameraError("Cette caméra ne gère pas la mise au point".into()));
        };
        let value = self
            .focus_range
            .map(|range| range.clamp(value))
            .unwrap_or(value);
        let flags = if auto {
            CameraControl_Flags_Auto.0
        } else {
            CameraControl_Flags_Manual.0
        };
        unsafe { camera.Set(CameraControl_Focus.0, value, flags)? };
        Ok(())
    }

    pub fn brightness(&self) -> Option<i32> {
        let amp = self.proc_amp.as_ref()?;
        unsafe {
            let mut value = 0;
            let mut flags = 0;
            amp.Get(VideoProcAmp_Brightness.0, &mut value, &mut flags).ok()?;
            Some(value)
        }
    }

    pub fn set_brightness(&self, value: i32) -> Result<()> {
        let Some(amp) = &self.proc_amp else {
            return Ok(());
        };
        let value = self
            .brightness_range
            .map(|range| range.clamp(value))
            .unwrap_or(value);
        unsafe { amp.Set(VideoProcAmp_Brightness.0, value, VideoProcAmp_Flags_Manual.0)? };
        Ok(())
    }

    pub fn contrast(&self) -> Option<i32> {
        let amp = self.proc_amp.as_ref()?;
        unsafe {
            let mut value = 0;
            let mut flags = 0;
            amp.Get(VideoProcAmp_Contrast.0, &mut value, &mut flags).ok()?;
            Some(value)
        }
    }

    pub fn set_contrast(&self, value: i32) -> Result<()> {
        let Some(amp) = &self.proc_amp else {
            return Ok(());
        };
        let value = self
            .contrast_range
            .map(|range| range.clamp(value))
            .unwrap_or(value);
        unsafe { amp.Set(VideoProcAmp_Contrast.0, value, VideoProcAmp_Flags_Manual.0)? };
        Ok(())
    }

    pub fn saturation(&self) -> Option<i32> {
        let amp = self.proc_amp.as_ref()?;
        unsafe {
            let mut value = 0;
            let mut flags = 0;
            amp.Get(VideoProcAmp_Saturation.0, &mut value, &mut flags).ok()?;
            Some(value)
        }
    }

    pub fn set_saturation(&self, value: i32) -> Result<()> {
        let Some(amp) = &self.proc_amp else {
            return Ok(());
        };
        let value = self
            .saturation_range
            .map(|range| range.clamp(value))
            .unwrap_or(value);
        unsafe { amp.Set(VideoProcAmp_Saturation.0, value, VideoProcAmp_Flags_Manual.0)? };
        Ok(())
    }

    pub fn white_balance(&self) -> Option<(i32, bool)> {
        let amp = self.proc_amp.as_ref()?;
        self.white_balance_range?;
        unsafe {
            let mut value = 0;
            let mut flags = 0;
            amp.Get(VideoProcAmp_WhiteBalance.0, &mut value, &mut flags).ok()?;
            Some((value, flags & VideoProcAmp_Flags_Auto.0 != 0))
        }
    }

    pub fn set_white_balance(&self, value: i32, auto: bool) -> Result<()> {
        let Some(amp) = &self.proc_amp else {
            return Ok(());
        };
        let value = self
            .white_balance_range
            .map(|r| r.clamp(value))
            .unwrap_or(value);
        let flags = if auto {
            VideoProcAmp_Flags_Auto.0
        } else {
            VideoProcAmp_Flags_Manual.0
        };
        unsafe { amp.Set(VideoProcAmp_WhiteBalance.0, value, flags)? };
        Ok(())
    }

    fn get_proc_manual(&self, property: i32, range: Option<Range>) -> Option<i32> {
        let amp = self.proc_amp.as_ref()?;
        range?;
        unsafe {
            let mut value = 0;
            let mut flags = 0;
            amp.Get(property, &mut value, &mut flags).ok()?;
            Some(value)
        }
    }

    fn set_proc_manual(&self, property: i32, range: Option<Range>, value: i32) -> Result<()> {
        let Some(amp) = &self.proc_amp else {
            return Ok(());
        };
        let value = range.map(|r| r.clamp(value)).unwrap_or(value);
        unsafe { amp.Set(property, value, VideoProcAmp_Flags_Manual.0)? };
        Ok(())
    }

    pub fn gain(&self) -> Option<i32> {
        self.get_proc_manual(VideoProcAmp_Gain.0, self.gain_range)
    }

    pub fn set_gain(&self, value: i32) -> Result<()> {
        self.set_proc_manual(VideoProcAmp_Gain.0, self.gain_range, value)
    }

    pub fn sharpness(&self) -> Option<i32> {
        self.get_proc_manual(VideoProcAmp_Sharpness.0, self.sharpness_range)
    }

    pub fn set_sharpness(&self, value: i32) -> Result<()> {
        self.set_proc_manual(VideoProcAmp_Sharpness.0, self.sharpness_range, value)
    }

    pub fn backlight(&self) -> Option<i32> {
        self.get_proc_manual(VideoProcAmp_BacklightCompensation.0, self.backlight_range)
    }

    pub fn set_backlight(&self, value: i32) -> Result<()> {
        self.set_proc_manual(VideoProcAmp_BacklightCompensation.0, self.backlight_range, value)
    }

    pub fn power_line_freq(&self) -> Option<i32> {
        self.get_proc_manual(VIDEO_PROC_AMP_POWERLINE_FREQUENCY, self.power_line_freq_range)
    }

    pub fn set_power_line_freq(&self, value: i32) -> Result<()> {
        self.set_proc_manual(VIDEO_PROC_AMP_POWERLINE_FREQUENCY, self.power_line_freq_range, value)
    }

    pub fn gamma(&self) -> Option<i32> {
        self.get_proc_manual(VideoProcAmp_Gamma.0, self.gamma_range)
    }

    pub fn set_gamma(&self, value: i32) -> Result<()> {
        self.set_proc_manual(VideoProcAmp_Gamma.0, self.gamma_range, value)
    }

    pub fn hue(&self) -> Option<i32> {
        self.get_proc_manual(VideoProcAmp_Hue.0, self.hue_range)
    }

    pub fn set_hue(&self, value: i32) -> Result<()> {
        self.set_proc_manual(VideoProcAmp_Hue.0, self.hue_range, value)
    }

    pub fn home(&self) -> Result<()> {
        if let Some(node) = self.nodes.video_pipe {
            let value: u32 = 0;
            let _ = self.set_xu(XU_VIDEOPIPE_CONTROL, node, XU_VIDEO_FW_ZOOM_CONTROL, value);
        }
        if let Some(node) = self.nodes.peripheral {
            self.set_xu(
                XU_PERIPHERAL_CONTROL,
                node,
                XU_PERIPHERAL_PANTILT_MODE_CONTROL,
                PANTILT_GOTOHOME,
            )?;
        } else {
            if let Some(range) = self.pan_range {
                let _ = self.set_pan_abs(range.default);
            }
            if let Some(range) = self.tilt_range {
                let _ = self.set_tilt_abs(range.default);
            }
            if let Some(range) = self.zoom_range {
                let _ = self.zoom_to(range.default);
            }
        }
        Ok(())
    }

    fn zoom_to(&self, value: i32) -> Result<()> {
        if let Some(camera) = &self.camera {
            unsafe {
                camera.Set(CameraControl_Zoom.0, value, CameraControl_Flags_Manual.0)?;
            }
        }
        Ok(())
    }

    pub fn hardware_slot_for(slot: usize, offset: u8) -> usize {
        (slot + offset as usize) % NUM_PRESETS
    }

    pub fn save_hardware_preset(&self, slot: usize, offset: u8) -> Result<()> {
        if slot >= NUM_PRESETS {
            return Err(CameraError("Numéro de préréglage invalide".into()));
        }
        let Some(node) = self.nodes.peripheral else {
            return Err(CameraError(
                "Cette caméra ne stocke pas les préréglages dans son matériel".into(),
            ));
        };
        let hw_slot = Self::hardware_slot_for(slot, offset);
        self.set_xu(
            XU_PERIPHERAL_CONTROL,
            node,
            XU_PERIPHERAL_PANTILT_MODE_CONTROL,
            PANTILT_SET_PRESET_BASE + hw_slot as u32,
        )
    }

    pub fn recall_hardware_preset(&self, slot: usize, offset: u8) -> Result<()> {
        if slot >= NUM_PRESETS {
            return Err(CameraError("Numéro de préréglage invalide".into()));
        }
        let Some(node) = self.nodes.peripheral else {
            return Err(CameraError(
                "Cette caméra ne gère pas les préréglages matériels".into(),
            ));
        };
        let hw_slot = Self::hardware_slot_for(slot, offset);
        self.set_xu(
            XU_PERIPHERAL_CONTROL,
            node,
            XU_PERIPHERAL_PANTILT_MODE_CONTROL,
            PANTILT_GOTO_PRESET_BASE + hw_slot as u32,
        )
    }

    pub fn effective_preset_mode(&self, configured: crate::config::PresetMode) -> crate::config::PresetMode {
        use crate::config::PresetMode;
        match configured {
            PresetMode::Auto => {
                if self.abs_pan_tilt_supported || !self.has_hardware_presets() {
                    PresetMode::Software
                } else {
                    PresetMode::Hybrid
                }
            }
            PresetMode::Hardware | PresetMode::Hybrid if !self.has_hardware_presets() => {
                PresetMode::Software
            }
            other => other,
        }
    }

    pub fn capture_preset(&self, include_image: bool) -> crate::config::PresetData {
        let mut data = crate::config::PresetData {
            saved: true,
            pan: self.pan_abs(),
            tilt: self.tilt_abs(),
            zoom: self.zoom_abs(),
            ..Default::default()
        };
        if let Some((focus, auto)) = self.focus() {
            data.focus = Some(focus);
            data.focus_auto = Some(auto);
        }
        if include_image {
            data.brightness = self.brightness();
            data.contrast = self.contrast();
            data.saturation = self.saturation();
            if let Some((exp, auto)) = self.exposure() {
                data.exposure = Some(exp);
                data.exposure_auto = Some(auto);
            }
            if let Some((wb, auto)) = self.white_balance() {
                data.white_balance = Some(wb);
                data.white_balance_auto = Some(auto);
            }
            data.gain = self.gain();
            data.sharpness = self.sharpness();
            data.backlight = self.backlight();
            data.power_line_freq = self.power_line_freq();
            data.gamma = self.gamma();
            data.hue = self.hue();
        }
        data
    }

    pub fn apply_software_preset(
        &self,
        data: &crate::config::PresetData,
        include_image: bool,
    ) -> Result<()> {
        if !data.has_data() {
            return Err(CameraError("Préréglage vide — appuyez sur M puis sur ce numéro".into()));
        }
        let mut applied = 0usize;
        if let Some(pan) = data.pan {
            self.set_pan_abs(pan)?;
            applied += 1;
        }
        if let Some(tilt) = data.tilt {
            self.set_tilt_abs(tilt)?;
            applied += 1;
        }
        if let Some(zoom) = data.zoom {
            self.set_zoom_abs(zoom)?;
            applied += 1;
        }
        if let Some(auto) = data.focus_auto {
            let val = data.focus.unwrap_or_else(|| self.focus_range.map(|r| r.default).unwrap_or(0));
            let _ = self.set_focus(val, auto);
            applied += 1;
        } else if let Some(focus) = data.focus {
            let _ = self.set_focus(focus, false);
            applied += 1;
        }
        if include_image {
            if let Some(v) = data.brightness { let _ = self.set_brightness(v); }
            if let Some(v) = data.contrast { let _ = self.set_contrast(v); }
            if let Some(v) = data.saturation { let _ = self.set_saturation(v); }
            if let Some(auto) = data.exposure_auto {
                let v = data.exposure.unwrap_or_else(|| self.exposure_range.map(|r| r.default).unwrap_or(0));
                let _ = self.set_exposure(v, auto);
            } else if let Some(v) = data.exposure {
                let _ = self.set_exposure(v, false);
            }
            if let Some(auto) = data.white_balance_auto {
                let v = data.white_balance.unwrap_or_else(|| self.white_balance_range.map(|r| r.default).unwrap_or(4600));
                let _ = self.set_white_balance(v, auto);
            } else if let Some(v) = data.white_balance {
                let _ = self.set_white_balance(v, false);
            }
            if let Some(v) = data.gain { let _ = self.set_gain(v); }
            if let Some(v) = data.sharpness { let _ = self.set_sharpness(v); }
            if let Some(v) = data.backlight { let _ = self.set_backlight(v); }
            if let Some(v) = data.power_line_freq { let _ = self.set_power_line_freq(v); }
            if let Some(v) = data.gamma { let _ = self.set_gamma(v); }
            if let Some(v) = data.hue { let _ = self.set_hue(v); }
        }
        if applied == 0 && !include_image {
            return Err(CameraError(
                "Cette caméra n'expose pas de coordonnées absolues (Pan/Tilt/Zoom/Focus)".into(),
            ));
        }
        Ok(())
    }

    pub fn capture_image_settings(&self) -> crate::config::ImageSettings {
        let mut s = crate::config::ImageSettings {
            brightness: self.brightness(),
            contrast: self.contrast(),
            saturation: self.saturation(),
            gain: self.gain(),
            sharpness: self.sharpness(),
            backlight: self.backlight(),
            power_line_freq: self.power_line_freq(),
            gamma: self.gamma(),
            hue: self.hue(),
            ..Default::default()
        };
        if let Some((v, auto)) = self.focus() {
            s.focus = Some(v);
            s.focus_auto = Some(auto);
        }
        if let Some((v, auto)) = self.exposure() {
            s.exposure = Some(v);
            s.exposure_auto = Some(auto);
        }
        if let Some((v, auto)) = self.white_balance() {
            s.white_balance = Some(v);
            s.white_balance_auto = Some(auto);
        }
        s
    }

    pub fn apply_image_settings(&self, img: &crate::config::ImageSettings) {
        if let Some(auto) = img.focus_auto {
            let v = img.focus.unwrap_or_else(|| self.focus_range.map(|r| r.default).unwrap_or(0));
            let _ = self.set_focus(v, auto);
        } else if let Some(v) = img.focus {
            let _ = self.set_focus(v, false);
        }
        if let Some(v) = img.brightness { let _ = self.set_brightness(v); }
        if let Some(v) = img.contrast { let _ = self.set_contrast(v); }
        if let Some(v) = img.saturation { let _ = self.set_saturation(v); }
        if let Some(auto) = img.exposure_auto {
            let v = img.exposure.unwrap_or_else(|| self.exposure_range.map(|r| r.default).unwrap_or(0));
            let _ = self.set_exposure(v, auto);
        } else if let Some(v) = img.exposure {
            let _ = self.set_exposure(v, false);
        }
        if let Some(auto) = img.white_balance_auto {
            let v = img.white_balance.unwrap_or_else(|| self.white_balance_range.map(|r| r.default).unwrap_or(4600));
            let _ = self.set_white_balance(v, auto);
        } else if let Some(v) = img.white_balance {
            let _ = self.set_white_balance(v, false);
        }
        if let Some(v) = img.gain { let _ = self.set_gain(v); }
        if let Some(v) = img.sharpness { let _ = self.set_sharpness(v); }
        if let Some(v) = img.backlight { let _ = self.set_backlight(v); }
        if let Some(v) = img.power_line_freq { let _ = self.set_power_line_freq(v); }
        if let Some(v) = img.gamma { let _ = self.set_gamma(v); }
        if let Some(v) = img.hue { let _ = self.set_hue(v); }
    }

    fn set_xu(&self, set: GUID, node: u32, id: u32, value: u32) -> Result<()> {
        unsafe {
            let node = make_node(set, node, id, KSPROPERTY_TYPE_SET | KSPROPERTY_TYPE_TOPOLOGY);
            let mut bytes = 0;
            self.ks.KsProperty(
                &node as *const KSP_NODE as *const KSIDENTIFIER,
                size_of::<KSP_NODE>() as u32,
                &value as *const u32 as *mut c_void,
                size_of::<u32>() as u32,
                &mut bytes,
            )?;
        }
        Ok(())
    }
}

fn camera_range(camera: &IAMCameraControl, property: i32) -> Option<Range> {
    unsafe {
        let mut min = 0;
        let mut max = 0;
        let mut step = 0;
        let mut default = 0;
        let mut flags = 0;
        camera
            .GetRange(property, &mut min, &mut max, &mut step, &mut default, &mut flags)
            .ok()?;
        Some(Range {
            min,
            max,
            step,
            default,
        })
    }
}

fn proc_range(amp: &IAMVideoProcAmp, property: i32) -> Option<Range> {
    unsafe {
        let mut min = 0;
        let mut max = 0;
        let mut step = 0;
        let mut default = 0;
        let mut flags = 0;
        amp.GetRange(property, &mut min, &mut max, &mut step, &mut default, &mut flags)
            .ok()?;
        Some(Range {
            min,
            max,
            step,
            default,
        })
    }
}

fn make_node(set: GUID, node_id: u32, id: u32, flags: u32) -> KSP_NODE {
    KSP_NODE {
        Property: KSIDENTIFIER {
            Anonymous: KSIDENTIFIER_0 {
                Anonymous: KSIDENTIFIER_0_0 { Set: set, Id: id, Flags: flags },
            },
        },
        NodeId: node_id,
        Reserved: 0,
    }
}

fn discover_xu_nodes(ks: &IKsControl) -> XuNodes {
    let mut nodes = XuNodes::default();
    unsafe {
        let Ok(topology) = ks.cast::<IKsTopologyInfo>() else {
            return nodes;
        };
        let Ok(count) = topology.NumNodes() else {
            return nodes;
        };
        for node in 0..count {
            let Ok(kind) = topology.get_NodeType(node) else {
                continue;
            };
            if kind != KSNODETYPE_DEV_SPECIFIC {
                continue;
            }
            if nodes.device_information.is_none() && supports(ks, XU_DEVICE_INFORMATION, node) {
                nodes.device_information = Some(node);
            }
            if nodes.video_pipe.is_none() && supports(ks, XU_VIDEOPIPE_CONTROL, node) {
                nodes.video_pipe = Some(node);
            }
            if nodes.test_debug.is_none() && supports(ks, XU_TEST_DEBUG, node) {
                nodes.test_debug = Some(node);
            }
            if nodes.peripheral.is_none() && supports(ks, XU_PERIPHERAL_CONTROL, node) {
                nodes.peripheral = Some(node);
            }
        }
    }
    nodes
}

fn supports(ks: &IKsControl, set: GUID, node_id: u32) -> bool {
    unsafe {
        let node = make_node(
            set,
            node_id,
            0,
            KSPROPERTY_TYPE_SETSUPPORT | KSPROPERTY_TYPE_TOPOLOGY,
        );
        let mut bytes = 0;
        ks.KsProperty(
            &node as *const KSP_NODE as *const KSIDENTIFIER,
            size_of::<KSP_NODE>() as u32,
            std::ptr::null_mut(),
            0,
            &mut bytes,
        )
        .is_ok()
    }
}
