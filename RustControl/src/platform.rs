//! Windows platform glue: single instance, IPC, system-wide hotkeys,
//! system tray, USB hot-plug, opacity, startup registry, file dialogs, and local HTTP API.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::Serialize;
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, COLORREF, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT,
    POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromRect, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
    OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, ReleaseCapture, UnregisterHotKey, HOT_KEY_MODIFIERS,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, GetWindowLongPtrW, GetWindowLongW,
    GetWindowRect, GetWindowThreadProcessId, LoadIconW, PostMessageW, PostQuitMessage,
    RegisterClassW, SendMessageW, SetForegroundWindow, SetLayeredWindowAttributes,
    SetWindowLongPtrW, SetWindowLongW, SetWindowPos, ShowWindow, TrackPopupMenu, TranslateMessage,
    GWLP_USERDATA, GWL_EXSTYLE, HWND_BOTTOM, HWND_TOP, HWND_TOPMOST, IDI_APPLICATION, LWA_ALPHA,
    MF_STRING, MSG, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_HIDE, SW_RESTORE,
    SW_SHOW, SW_SHOWNA, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WINDOW_EX_STYLE, WM_APP, WM_CLOSE,
    WM_COMMAND, WM_COPYDATA, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP,
    WNDCLASSW, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::cli::{self, RemoteAction, RemoteCommand, RemoteMessage};
use crate::config::{HotkeyBinding, HotkeyId};
use crate::hotkeys::{key_to_vk, modifier_bits};

const WINDOW_CLASS: PCWSTR = w!("PTZControlRustHiddenWindow");
const WINDOW_TITLE: PCWSTR = w!("PTZControlRust");
const WM_RELOAD_HOTKEYS: u32 = WM_APP + 1;
const WM_TRAYICON: u32 = WM_APP + 2;
const WM_DEVICECHANGE: u32 = 0x0219;
const DBT_DEVNODES_CHANGED: usize = 0x0007;
const DBT_DEVICEARRIVAL: usize = 0x8000;
const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;

const TRAY_ICON_ID: u32 = 1;
const ID_TRAY_SHOW: usize = 1001;
const ID_TRAY_SETTINGS: usize = 1002;
const ID_TRAY_RESCAN: usize = 1003;
const ID_TRAY_QUIT: usize = 1004;

#[derive(Debug)]
pub enum PlatformEvent {
    Hotkey(HotkeyId),
    Message(RemoteMessage),
    HotkeyError {
        target: HotkeyId,
        message: String,
    },
    DeviceChanged,
    TrayShow,
    TrayHide,
    TraySettings,
    TrayRescan,
    TrayQuit,
}

struct RegisteredHotkey {
    id: i32,
    target: HotkeyId,
}

struct PlatformState {
    tx: Sender<PlatformEvent>,
    shared: Arc<Mutex<Vec<HotkeyBinding>>>,
    main_hwnd: Arc<AtomicIsize>,
    egui_ctx: Arc<Mutex<Option<egui::Context>>>,
    tray_hidden: Arc<AtomicBool>,
    saved_rect: Arc<Mutex<Option<(i32, i32)>>>,
    registered: Vec<RegisteredHotkey>,
    next_id: i32,
}

pub struct Platform {
    hwnd: isize,
    shared: Arc<Mutex<Vec<HotkeyBinding>>>,
    main_hwnd: Arc<AtomicIsize>,
    egui_ctx: Arc<Mutex<Option<egui::Context>>>,
    tray_hidden: Arc<AtomicBool>,
    saved_rect: Arc<Mutex<Option<(i32, i32)>>>,
    tx: Sender<PlatformEvent>,
    thread: Option<JoinHandle<()>>,
}

fn wake_egui(egui_ctx: &Arc<Mutex<Option<egui::Context>>>) {
    if let Ok(guard) = egui_ctx.lock() {
        if let Some(ctx) = guard.as_ref() {
            ctx.request_repaint();
        }
    }
}

impl Platform {
    pub fn start() -> Result<(Self, Receiver<PlatformEvent>), String> {
        let (tx, rx) = mpsc::channel();
        let tx_clone = tx.clone();
        let shared = Arc::new(Mutex::new(Vec::new()));
        let main_hwnd = Arc::new(AtomicIsize::new(0));
        let egui_ctx = Arc::new(Mutex::new(None));
        let tray_hidden = Arc::new(AtomicBool::new(false));
        let saved_rect = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();
        let thread_shared = shared.clone();
        let thread_main_hwnd = main_hwnd.clone();
        let thread_egui_ctx = egui_ctx.clone();
        let thread_tray_hidden = tray_hidden.clone();
        let thread_saved_rect = saved_rect.clone();

        let join = thread::Builder::new()
            .name("ptzcontrol-platform".into())
            .spawn(move || {
                let state = Box::new(PlatformState {
                    tx: tx_clone,
                    shared: thread_shared,
                    main_hwnd: thread_main_hwnd,
                    egui_ctx: thread_egui_ctx,
                    tray_hidden: thread_tray_hidden,
                    saved_rect: thread_saved_rect,
                    registered: Vec::new(),
                    next_id: 1,
                });
                let state_ptr = Box::into_raw(state);
                unsafe {
                    let hinstance = match GetModuleHandleW(None) {
                        Ok(module) => module,
                        Err(err) => {
                            let _ = ready_tx.send(Err(err.to_string()));
                            drop(Box::from_raw(state_ptr));
                            return;
                        }
                    };
                    let class = WNDCLASSW {
                        style: Default::default(),
                        lpfnWndProc: Some(wnd_proc),
                        cbClsExtra: 0,
                        cbWndExtra: 0,
                        hInstance: windows::Win32::Foundation::HINSTANCE(hinstance.0),
                        hIcon: Default::default(),
                        hCursor: Default::default(),
                        hbrBackground: Default::default(),
                        lpszMenuName: windows::core::PCWSTR::null(),
                        lpszClassName: WINDOW_CLASS,
                    };
                    if RegisterClassW(&class) == 0 {
                        let _ = ready_tx.send(Err("Impossible d'enregistrer la fenêtre d'IPC".into()));
                        drop(Box::from_raw(state_ptr));
                        return;
                    }
                    let hwnd = match CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        WINDOW_CLASS,
                        WINDOW_TITLE,
                        WS_POPUP,
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        windows::Win32::Foundation::HINSTANCE(hinstance.0),
                        None,
                    ) {
                        Ok(hwnd) => hwnd,
                        Err(err) => {
                            let _ = ready_tx.send(Err(format!("Fenêtre IPC: {err}")));
                            drop(Box::from_raw(state_ptr));
                            return;
                        }
                    };
                    set_window_user_data(hwnd, state_ptr);
                    add_tray_icon(hwnd, hinstance.0);
                    let _ = ready_tx.send(Ok(hwnd.0 as isize));

                    let mut msg = MSG::default();
                    loop {
                        let ret = GetMessageW(&mut msg, None, 0, 0);
                        if ret.0 == 0 || ret.0 == -1 {
                            break;
                        }
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    drop(Box::from_raw(state_ptr));
                }
            })
            .map_err(|err| format!("Impossible de démarrer le thread système: {err}"))?;

        let hwnd = match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(hwnd)) => hwnd,
            Ok(Err(err)) => {
                let _ = join.join();
                return Err(err);
            }
            Err(_) => {
                let _ = join.join();
                return Err("La fenêtre système n'a pas répondu".into());
            }
        };

        Ok((
            Self {
                hwnd,
                shared,
                main_hwnd,
                egui_ctx,
                tray_hidden,
                saved_rect,
                tx,
                thread: Some(join),
            },
            rx,
        ))
    }

    pub fn set_main_hwnd(&self, hwnd: isize) {
        self.main_hwnd.store(hwnd, Ordering::Relaxed);
    }

    pub fn set_egui_ctx(&self, ctx: egui::Context) {
        if let Ok(mut guard) = self.egui_ctx.lock() {
            *guard = Some(ctx);
        }
    }

    pub fn egui_ctx_handle(&self) -> Arc<Mutex<Option<egui::Context>>> {
        self.egui_ctx.clone()
    }

    pub fn set_tray_hidden(&self, hidden: bool, always_on_top: bool) {
        let mh = self.main_hwnd.load(Ordering::Relaxed);
        unsafe {
            apply_tray_hidden(mh, hidden, always_on_top, &self.tray_hidden, &self.saved_rect);
        }
    }

    pub fn event_sender(&self) -> Sender<PlatformEvent> {
        self.tx.clone()
    }

    pub fn reload_hotkeys(&self, bindings: Vec<HotkeyBinding>) {
        if let Ok(mut shared) = self.shared.lock() {
            *shared = bindings;
        }
        unsafe {
            let _ = PostMessageW(
                HWND(self.hwnd as *mut core::ffi::c_void),
                WM_RELOAD_HOTKEYS,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

impl Drop for Platform {
    fn drop(&mut self) {
        unsafe {
            let _ = PostMessageW(
                HWND(self.hwnd as *mut core::ffi::c_void),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[inline]
unsafe fn set_window_user_data(hwnd: HWND, ptr: *mut PlatformState) {
    #[cfg(target_pointer_width = "64")]
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
    #[cfg(target_pointer_width = "32")]
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as i32);
}

#[inline]
unsafe fn get_window_user_data(hwnd: HWND) -> *mut PlatformState {
    #[cfg(target_pointer_width = "64")]
    {
        GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PlatformState
    }
    #[cfg(target_pointer_width = "32")]
    {
        GetWindowLongPtrW(hwnd, GWLP_USERDATA) as usize as *mut PlatformState
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            let state_ptr = get_window_user_data(hwnd);
            if !state_ptr.is_null() {
                let state = &*state_ptr;
                let id = wparam.0 as i32;
                if let Some(registered) = state.registered.iter().find(|r| r.id == id) {
                    let _ = state.tx.send(PlatformEvent::Hotkey(registered.target));
                    wake_egui(&state.egui_ctx);
                }
            }
            LRESULT(0)
        }
        WM_COPYDATA => {
            let cds = &*(lparam.0 as *const COPYDATASTRUCT);
            if !cds.lpData.is_null() && cds.cbData > 0 {
                let bytes = std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize);
                if let Some(message) = cli::decode(bytes) {
                    let state_ptr = get_window_user_data(hwnd);
                    if !state_ptr.is_null() {
                        let state = &*state_ptr;
                        if message.activate && message.command.is_none() {
                            let mh = state.main_hwnd.load(Ordering::Relaxed);
                            if mh != 0 {
                                if state.tray_hidden.load(Ordering::Relaxed) {
                                    apply_tray_hidden(
                                        mh,
                                        false,
                                        true,
                                        &state.tray_hidden,
                                        &state.saved_rect,
                                    );
                                } else {
                                    set_window_visible(mh, true);
                                }
                            }
                        }
                        let _ = state.tx.send(PlatformEvent::Message(message));
                        wake_egui(&state.egui_ctx);
                    }
                }
            }
            LRESULT(1)
        }
        WM_RELOAD_HOTKEYS => {
            let state_ptr = get_window_user_data(hwnd);
            if !state_ptr.is_null() {
                reload_hotkeys(&mut *state_ptr, hwnd);
            }
            LRESULT(0)
        }
        WM_TRAYICON => {
            let event = lparam.0 as u32;
            if event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK {
                let state_ptr = get_window_user_data(hwnd);
                if !state_ptr.is_null() {
                    toggle_main_visibility(&*state_ptr);
                }
            } else if event == WM_RBUTTONUP {
                show_tray_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = (wparam.0 & 0xFFFF) as usize;
            let state_ptr = get_window_user_data(hwnd);
            if !state_ptr.is_null() {
                let state = &*state_ptr;
                match cmd {
                    ID_TRAY_SHOW => toggle_main_visibility(state),
                    ID_TRAY_SETTINGS => {
                        let mh = state.main_hwnd.load(Ordering::Relaxed);
                        if mh != 0 && state.tray_hidden.load(Ordering::Relaxed) {
                            apply_tray_hidden(
                                mh,
                                false,
                                true,
                                &state.tray_hidden,
                                &state.saved_rect,
                            );
                        }
                        let _ = state.tx.send(PlatformEvent::TraySettings);
                        wake_egui(&state.egui_ctx);
                    }
                    ID_TRAY_RESCAN => {
                        let _ = state.tx.send(PlatformEvent::TrayRescan);
                        wake_egui(&state.egui_ctx);
                    }
                    ID_TRAY_QUIT => {
                        let mh = state.main_hwnd.load(Ordering::Relaxed);
                        if mh != 0 {
                            let _ = PostMessageW(
                                HWND(mh as *mut core::ffi::c_void),
                                WM_CLOSE,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                        let _ = state.tx.send(PlatformEvent::TrayQuit);
                        wake_egui(&state.egui_ctx);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_DEVICECHANGE => {
            if matches!(
                wparam.0,
                DBT_DEVNODES_CHANGED | DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE
            ) {
                let state_ptr = get_window_user_data(hwnd);
                if !state_ptr.is_null() {
                    let state = &*state_ptr;
                    let _ = state.tx.send(PlatformEvent::DeviceChanged);
                    wake_egui(&state.egui_ctx);
                }
            }
            LRESULT(1)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            remove_tray_icon(hwnd);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn reload_hotkeys(state: &mut PlatformState, hwnd: HWND) {
    for registered in state.registered.iter() {
        let _ = UnregisterHotKey(hwnd, registered.id);
    }
    state.registered.clear();

    let bindings = match state.shared.lock() {
        Ok(shared) => shared.clone(),
        Err(_) => return,
    };

    for binding in bindings {
        let Some(ref hotkey) = binding.hotkey else {
            continue;
        };
        let Some(vk) = key_to_vk(&hotkey.key) else {
            let _ = state.tx.send(PlatformEvent::HotkeyError {
                target: binding.id(),
                message: format!("Touche inconnue: {}", hotkey.key),
            });
            continue;
        };
        let id = state.next_id;
        state.next_id += 1;
        let modifiers = HOT_KEY_MODIFIERS(modifier_bits(&hotkey));
        match RegisterHotKey(hwnd, id, modifiers, vk) {
            Ok(()) => state.registered.push(RegisteredHotkey {
                id,
                target: binding.id(),
            }),
            Err(err) => {
                let _ = state.tx.send(PlatformEvent::HotkeyError {
                    target: binding.id(),
                    message: format!("{} ({})", err, hotkey.label()),
                });
            }
        }
    }
}

pub struct InstanceGuard {
    handle: isize,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(HANDLE(self.handle as *mut core::ffi::c_void));
        }
    }
}

/// Returns `(guard, already_running)`.
pub fn acquire_single_instance() -> Result<(InstanceGuard, bool), String> {
    unsafe {
        let handle = CreateMutexW(None, false, w!("Local\\PTZControlRustInstance"))
            .map_err(|err| err.to_string())?;
        let already_running = GetLastError() == ERROR_ALREADY_EXISTS;
        Ok((
            InstanceGuard {
                handle: handle.0 as isize,
            },
            already_running,
        ))
    }
}

pub fn send_to_running_instance(message: &RemoteMessage) -> bool {
    let bytes = cli::encode(message);
    let data = COPYDATASTRUCT {
        dwData: 1,
        cbData: bytes.len() as u32,
        lpData: bytes.as_ptr() as *mut core::ffi::c_void,
    };
    unsafe {
        let Ok(hwnd) = FindWindowW(WINDOW_CLASS, WINDOW_TITLE) else {
            return false;
        };
        let result = SendMessageW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&data as *const COPYDATASTRUCT as isize),
        );
        result.0 == 1
    }
}

unsafe fn add_tray_icon(hwnd: HWND, hinstance: *mut core::ffi::c_void) {
    let icon = LoadIconW(
        windows::Win32::Foundation::HINSTANCE(hinstance),
        PCWSTR(1 as *const u16),
    )
    .or_else(|_| LoadIconW(None, IDI_APPLICATION))
    .unwrap_or_default();

    let mut sz_tip = [0u16; 128];
    let tip: Vec<u16> = "PTZControl\0".encode_utf16().collect();
    let len = tip.len().min(sz_tip.len());
    sz_tip[..len].copy_from_slice(&tip[..len]);

    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAYICON,
        hIcon: icon,
        szTip: sz_tip,
        ..Default::default()
    };
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let _ = AppendMenuW(menu, MF_STRING, ID_TRAY_SHOW, w!("Afficher / Masquer"));
    let _ = AppendMenuW(menu, MF_STRING, ID_TRAY_SETTINGS, w!("Paramètres"));
    let _ = AppendMenuW(menu, MF_STRING, ID_TRAY_RESCAN, w!("Actualiser les caméras"));
    let _ = AppendMenuW(menu, MF_STRING, ID_TRAY_QUIT, w!("Quitter"));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(
        menu,
        TPM_BOTTOMALIGN | TPM_LEFTALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = DestroyMenu(menu);
}

pub fn focus_existing_main_window() -> bool {
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), w!("PTZ Control")) {
            if !hwnd.0.is_null() {
                set_window_visible(hwnd.0 as isize, true);
                return true;
            }
        }
    }
    false
}

const WM_NCLBUTTONDOWN: u32 = 0x00A1;
const HTCAPTION: usize = 2;

pub fn start_native_window_drag(title: &str) -> bool {
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(wide.as_ptr())) else {
            return false;
        };
        if hwnd.0.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != std::process::id() {
            return false;
        }
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return false;
        }
        let lparam = LPARAM(
            ((((pt.y as i16 as u16) as usize) << 16) | ((pt.x as i16 as u16) as usize)) as isize,
        );
        let _ = ReleaseCapture();
        PostMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION), lparam).is_ok()
    }
}

pub fn cursor_pos() -> Option<(i32, i32)> {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }
}

/// Clamp a window top-left coordinate (in logical points) so the rectangle
/// remains visible on the nearest monitor's work area.
pub fn clamp_to_monitor(
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    pixels_per_point: f32,
) -> (f32, f32) {
    let ppp = pixels_per_point.max(0.5);
    let px = (x * ppp).round() as i32;
    let py = (y * ppp).round() as i32;
    let pw = (width * ppp).round() as i32;
    let ph = (height * ppp).round() as i32;
    unsafe {
        let rc = RECT {
            left: px,
            top: py,
            right: px + pw,
            bottom: py + ph,
        };
        let monitor = MonitorFromRect(&rc, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let work = info.rcWork;
            let max_x = (work.right - pw).max(work.left);
            let max_y = (work.bottom - ph).max(work.top);
            return (
                px.clamp(work.left, max_x) as f32 / ppp,
                py.clamp(work.top, max_y) as f32 / ppp,
            );
        }
    }
    (x, y)
}

unsafe fn toggle_main_visibility(state: &PlatformState) {
    if state.tray_hidden.load(Ordering::Relaxed) {
        let _ = state.tx.send(PlatformEvent::TrayShow);
    } else {
        let _ = state.tx.send(PlatformEvent::TrayHide);
    }
    wake_egui(&state.egui_ctx);
}

unsafe fn apply_tray_hidden(
    hwnd: isize,
    hidden: bool,
    always_on_top: bool,
    tray_hidden: &AtomicBool,
    saved_rect: &Mutex<Option<(i32, i32)>>,
) {
    if hwnd == 0 {
        tray_hidden.store(hidden, Ordering::Relaxed);
        return;
    }
    let h = HWND(hwnd as *mut core::ffi::c_void);
    if hidden {
        if !tray_hidden.load(Ordering::Relaxed) {
            let mut rc = RECT::default();
            if GetWindowRect(h, &mut rc).is_ok() && rc.left > -10000 && rc.top > -10000 {
                if let Ok(mut guard) = saved_rect.lock() {
                    *guard = Some((rc.left, rc.top));
                }
            }
        }
        let _ = ShowWindow(h, SW_HIDE);
        let ex_style = GetWindowLongW(h, GWL_EXSTYLE);
        let add = (WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE).0 as i32;
        let remove = WS_EX_APPWINDOW.0 as i32;
        SetWindowLongW(h, GWL_EXSTYLE, (ex_style & !remove) | add);
        let _ = SetLayeredWindowAttributes(h, COLORREF(0), 0, LWA_ALPHA);
        let _ = SetWindowPos(
            h,
            HWND_BOTTOM,
            -16000,
            -16000,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
        // Keep WS_VISIBLE = true so winit/eframe continues processing hotkey repaints.
        let _ = ShowWindow(h, SW_SHOWNA);
        tray_hidden.store(true, Ordering::Relaxed);
    } else {
        let _ = ShowWindow(h, SW_HIDE);
        let ex_style = GetWindowLongW(h, GWL_EXSTYLE);
        let remove = (WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_LAYERED).0 as i32;
        let add = WS_EX_APPWINDOW.0 as i32;
        SetWindowLongW(h, GWL_EXSTYLE, (ex_style & !remove) | add);
        let insert_after = if always_on_top { HWND_TOPMOST } else { HWND_TOP };
        let restored = saved_rect.lock().ok().and_then(|g| *g);
        if let Some((x, y)) = restored {
            let _ = SetWindowPos(
                h,
                insert_after,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_FRAMECHANGED,
            );
        } else {
            let _ = SetWindowPos(
                h,
                insert_after,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED,
            );
        }
        let _ = ShowWindow(h, SW_RESTORE);
        let _ = ShowWindow(h, SW_SHOW);
        let _ = SetForegroundWindow(h);
        tray_hidden.store(false, Ordering::Relaxed);
    }
}

pub fn set_window_opacity(hwnd: isize, alpha: f32) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(hwnd as *mut core::ffi::c_void);
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
        let layered = WS_EX_LAYERED.0 as i32;
        let byte = (alpha.clamp(0.1, 1.0) * 255.0).round() as u8;
        if byte == 255 {
            if (ex_style & layered) != 0 {
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
                SetWindowLongW(hwnd, GWL_EXSTYLE, ex_style & !layered);
            }
            return;
        }
        if (ex_style & layered) == 0 {
            SetWindowLongW(hwnd, GWL_EXSTYLE, ex_style | layered);
        }
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), byte, LWA_ALPHA);
    }
}

pub fn set_window_visible(hwnd: isize, visible: bool) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(hwnd as *mut core::ffi::c_void);
        if visible {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        } else {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

const RUN_REG_PATH: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE_NAME: PCWSTR = w!("PTZControl");

pub fn is_start_with_windows() -> bool {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_REG_PATH, 0, KEY_READ, &mut key).0 != 0 {
            return false;
        }
        let res = RegQueryValueExW(key, RUN_VALUE_NAME, None, None, None, None).0 == 0;
        let _ = RegCloseKey(key);
        res
    }
}

pub fn set_start_with_windows(enabled: bool) -> Result<(), String> {
    unsafe {
        let mut key = HKEY::default();
        let err = RegOpenKeyExW(HKEY_CURRENT_USER, RUN_REG_PATH, 0, KEY_WRITE, &mut key);
        if err.0 != 0 {
            return Err(format!("Erreur registre ({})", err.0));
        }
        let res = if enabled {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let quoted = format!("\"{}\"", exe.display());
            let wide: Vec<u16> = quoted.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            let err = RegSetValueExW(key, RUN_VALUE_NAME, 0, REG_SZ, Some(bytes));
            if err.0 == 0 {
                Ok(())
            } else {
                Err(format!("Erreur registre ({})", err.0))
            }
        } else {
            let _ = RegDeleteValueW(key, RUN_VALUE_NAME);
            Ok(())
        };
        let _ = RegCloseKey(key);
        res
    }
}

pub fn pick_export_json_path() -> Option<PathBuf> {
    let mut buf = [0u16; 512];
    let default_name: Vec<u16> = "ptzcontrol-config.json\0".encode_utf16().collect();
    buf[..default_name.len()].copy_from_slice(&default_name);
    let filter: Vec<u16> = "Fichiers JSON (*.json)\0*.json\0Tous (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let def_ext: Vec<u16> = "json\0".encode_utf16().collect();

    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrDefExt: PCWSTR(def_ext.as_ptr()),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    unsafe {
        if GetSaveFileNameW(&mut ofn).as_bool() {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            return Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
        }
    }
    None
}

pub fn pick_import_json_path() -> Option<PathBuf> {
    let mut buf = [0u16; 512];
    let filter: Vec<u16> = "Fichiers JSON (*.json)\0*.json\0Tous (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();

    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    unsafe {
        if GetOpenFileNameW(&mut ofn).as_bool() {
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            return Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])));
        }
    }
    None
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct StatusSnapshot {
    pub current_camera: usize,
    pub cameras: Vec<String>,
    pub active_preset: Option<usize>,
    pub focus: i32,
    pub focus_auto: bool,
    pub zoom: Option<i32>,
    pub locked: bool,
}

pub struct HttpApiServer {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HttpApiServer {
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn start(
        port: u16,
        tx: Sender<PlatformEvent>,
        egui_ctx: Arc<Mutex<Option<egui::Context>>>,
        status: Arc<Mutex<StatusSnapshot>>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .map_err(|e| format!("Port {port} indisponible: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Erreur socket: {e}"))?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let thread = thread::Builder::new()
            .name("ptzcontrol-http".into())
            .spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            handle_http_client(&mut stream, &tx, &egui_ctx, &status);
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(35));
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|e| format!("Thread HTTP: {e}"))?;

        Ok(Self {
            port,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for HttpApiServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_http_client(
    stream: &mut TcpStream,
    tx: &Sender<PlatformEvent>,
    egui_ctx: &Arc<Mutex<Option<egui::Context>>>,
    status: &Arc<Mutex<StatusSnapshot>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut buf = [0u8; 2048];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let first_line = req.lines().next().unwrap_or("");
    let target = first_line.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    let param = |key: &str| -> Option<&str> {
        query
            .split('&')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v)
    };

    let (code, body) = if path == "/status" || path == "/" {
        let snap = status.lock().map(|s| s.clone()).unwrap_or_default();
        let json = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string());
        ("200 OK", json)
    } else {
        let current_cam = status.lock().map(|s| s.current_camera).unwrap_or(0);
        let camera = param("camera")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&c| (1..=3).contains(&c))
            .map(|c| c - 1)
            .unwrap_or(current_cam);
        let steps = param("steps")
            .and_then(|v| v.parse::<u32>().ok())
            .map(|s| s.clamp(1, 10))
            .unwrap_or(1);

        let action = if let Some(slot_str) = path.strip_prefix("/preset/") {
            slot_str
                .parse::<usize>()
                .ok()
                .filter(|s| (1..=8).contains(s))
                .map(|s| {
                    if param("store").map(|v| v == "1" || v == "true").unwrap_or(false) {
                        RemoteAction::Store(s - 1)
                    } else {
                        RemoteAction::Restore(s - 1)
                    }
                })
        } else if path == "/home" {
            Some(RemoteAction::Home)
        } else if path == "/pan/left" {
            Some(RemoteAction::Pan(-1))
        } else if path == "/pan/right" {
            Some(RemoteAction::Pan(1))
        } else if path == "/tilt/up" {
            Some(RemoteAction::Tilt(1))
        } else if path == "/tilt/down" {
            Some(RemoteAction::Tilt(-1))
        } else if path == "/zoom/in" {
            Some(RemoteAction::Zoom(1))
        } else if path == "/zoom/out" {
            Some(RemoteAction::Zoom(-1))
        } else if path == "/focus/auto" {
            let enabled = param("enabled")
                .map(|v| v != "0" && v != "false")
                .unwrap_or(true);
            Some(RemoteAction::FocusAuto(enabled))
        } else if let Some(val_str) = path.strip_prefix("/focus/") {
            val_str.parse::<i32>().ok().map(RemoteAction::Focus)
        } else if path.starts_with("/camera/") {
            Some(RemoteAction::SelectCamera)
        } else {
            None
        };

        let camera = if let Some(cam_str) = path.strip_prefix("/camera/") {
            cam_str
                .parse::<usize>()
                .ok()
                .filter(|c| (1..=3).contains(c))
                .map(|c| c - 1)
                .unwrap_or(camera)
        } else {
            camera
        };

        if let Some(action) = action {
            let _ = tx.send(PlatformEvent::Message(RemoteMessage {
                activate: false,
                command: Some(RemoteCommand {
                    camera,
                    actions: vec![action],
                    steps,
                }),
            }));
            wake_egui(egui_ctx);
            ("200 OK", "{\"ok\":true}".to_string())
        } else {
            ("404 Not Found", "{\"error\":\"unknown route\"}".to_string())
        }
    };

    let response = format!(
        "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}
