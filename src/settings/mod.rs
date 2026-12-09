//! On-demand native Win32 4-tab bilingual (FR / EN) Settings window with Windows 11 Dark Mode
//! polish, keyboard navigation, dynamic theme sync, and a real-time 20 Hz microphone VU meter.
//! Zero RAM in background: the window, controls, timer, GDI fonts, and brushes are created only
//! when opened and completely destroyed in `WM_DESTROY` / `WM_NCDESTROY`.

pub mod theme;
pub mod trim_ui;

pub use trim_ui::open_trim_dialog;

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DeleteObject, EndPaint, FillRect, HDC, HFONT, HGDIOBJ, InvalidateRect, OPAQUE,
    PAINTSTRUCT, RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE, RedrawWindow, SetBkColor, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::DRAWITEMSTRUCT;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, SetFocus, VK_BACK, VK_CONTROL, VK_ESCAPE, VK_LCONTROL, VK_LMENU,
    VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CBN_SELCHANGE, CallWindowProcW, CreateWindowExW,
    DLGC_WANTALLKEYS, DefWindowProcW, DestroyIcon, DestroyWindow, GWLP_USERDATA, GWLP_WNDPROC,
    GetClientRect, GetDlgCtrlID, GetDlgItem, GetParent, GetWindowLongPtrW, HICON, HMENU, IDC_ARROW,
    IsWindow, KillTimer, LoadCursorW, PostMessageW, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN,
    SW_HIDE, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetForegroundWindow,
    SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WM_APP,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORDLG, WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX,
    WM_CTLCOLORSTATIC, WM_DESTROY, WM_DPICHANGED, WM_DRAWITEM, WM_ERASEBKGND, WM_GETDLGCODE,
    WM_KEYDOWN, WM_KILLFOCUS, WM_NCDESTROY, WM_PAINT, WM_SETICON, WM_SETTINGCHANGE, WM_SYSKEYDOWN,
    WM_TIMER, WNDCLASSEXW, WNDPROC, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_OVERLAPPED,
    WS_SYSMENU, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use crate::config::{
    CaptureBackendPref, Config, LanguagePref, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN,
    QualityPreset, RateControlMode, ThemePref, VK_F10, VideoCodecPref,
};
use crate::settings::theme::{
    IDCANCEL_CMD, IDOK_CMD, SS_ENDELLIPSIS, ThemeResources, combo_add, combo_get_sel,
    combo_set_sel_id, create_button, create_checkbox, create_combo, create_edit,
    create_ownerdraw_tab, create_static, create_static_styled, create_ui_fonts, get_check,
    get_edit_text, is_ctrl_enabled, rebuild_combo, rescale_children_for_dpi, scale_px,
    set_check_id, set_text_id,
};
use crate::types::{AudioDeviceInfo, MonitorInfo};
use crate::util::{self, BUILD_GIT_SHA, TrayIconState, UpdateCheckResult};

const SETTINGS_CLASS: PCWSTR = w!("altf10.SettingsWindow");
const VU_METER_CLASS: PCWSTR = w!("altf10.VuMeter");

const CLIENT_W: i32 = 560;
const CLIENT_H: i32 = 540;

const TIMER_VU: usize = 1;
const WM_SETTINGS_UPDATE_RESULT: u32 = WM_APP + 30;
const WM_SETTINGS_UPDATE_DOWNLOAD_DONE: u32 = WM_APP + 31;

// --- Always-visible controls ---
const IDC_STATUS_BANNER: i32 = 1000;
const IDC_TAB_VIDEO: i32 = 1010;
const IDC_TAB_AUDIO: i32 = 1011;
const IDC_TAB_CLIPS: i32 = 1012;
const IDC_TAB_SYSTEM: i32 = 1013;

const IDC_RESET_DEFAULTS: i32 = 1404;
const IDC_CANCEL: i32 = 1402;
const IDC_SAVE: i32 = 1401;

// --- Tab 0: Video ---
const IDC_LBL_MONITOR: i32 = 1150;
const IDC_MONITOR: i32 = 1103;
const IDC_LBL_RESOLUTION: i32 = 1151;
const IDC_RESOLUTION: i32 = 1104;
const IDC_LBL_FPS: i32 = 1152;
const IDC_FPS: i32 = 1105;
const IDC_LBL_CODEC: i32 = 1153;
const IDC_CODEC: i32 = 1106;
const IDC_LBL_RATE_CONTROL: i32 = 1154;
const IDC_RATE_CONTROL: i32 = 1107;
const IDC_LBL_BITRATE: i32 = 1155;
const IDC_BITRATE: i32 = 1108;
const IDC_LBL_QUALITY_LEVEL: i32 = 1156;
const IDC_QUALITY_LEVEL: i32 = 1113;
const IDC_LBL_QUALITY_PRESET: i32 = 1157;
const IDC_QUALITY_PRESET: i32 = 1109;
const IDC_LBL_GOP: i32 = 1158;
const IDC_GOP: i32 = 1114;
const IDC_LBL_BACKEND: i32 = 1159;
const IDC_BACKEND: i32 = 1110;
const IDC_TEN_BIT: i32 = 1115;
const IDC_KEEP_STRETCHED: i32 = 1116;
const IDC_CURSOR: i32 = 1111;
const IDC_IDLE_SKIP: i32 = 1112;
const IDC_RAM_EST: i32 = 1160;

// --- Tab 1: Audio ---
const IDC_SYS_AUDIO: i32 = 1201;
const IDC_LBL_SYS_DEVICE: i32 = 1250;
const IDC_SYS_DEVICE: i32 = 1202;
const IDC_MIC_AUDIO: i32 = 1203;
const IDC_LBL_MIC_DEVICE: i32 = 1251;
const IDC_MIC_DEVICE: i32 = 1204;
const IDC_LBL_MIC_VOL: i32 = 1252;
const IDC_MIC_VOL: i32 = 1205;
const IDC_LBL_MIC_GATE: i32 = 1255;
const IDC_MIC_GATE: i32 = 1209;
const IDC_MIC_HIGHPASS: i32 = 1210;
const IDC_MIC_MUTED: i32 = 1207;
const IDC_SEPARATE_TRACKS: i32 = 1206;
const IDC_LBL_VU_METER: i32 = 1253;
const IDC_VU_METER: i32 = 1208;
const IDC_VU_HINT: i32 = 1254;

// --- Tab 2: Clips ---
const IDC_LBL_HOTKEY: i32 = 1350;
const IDC_HOTKEY_BTN: i32 = 1300;
const IDC_HINT_HOTKEY: i32 = 1351;
const IDC_LBL_REPLAY_LEN: i32 = 1352;
const IDC_REPLAY_LEN: i32 = 1310;
const IDC_LBL_OUTPUT_DIR: i32 = 1353;
const IDC_OUTPUT_DIR: i32 = 1301;
const IDC_BROWSE: i32 = 1302;
const IDC_SORT_GAME_FOLDERS: i32 = 1307;
const IDC_COPY_CLIPBOARD: i32 = 1308;
const IDC_PLAY_SOUND: i32 = 1303;
const IDC_SHOW_NOTIF: i32 = 1304;

// --- Tab 3: System ---
const IDC_GAMES_ONLY: i32 = 1320;
const IDC_GAMES_ONLY_HINT: i32 = 1360;
const IDC_LBL_THEME: i32 = 1361;
const IDC_THEME: i32 = 1305;
const IDC_LBL_LANGUAGE: i32 = 1362;
const IDC_LANGUAGE: i32 = 1321;
const IDC_AUTOSTART: i32 = 1306;
const IDC_HDR_UPDATES: i32 = 1363;
const IDC_VERSION_LBL: i32 = 1364;
const IDC_CHECK_UPDATES: i32 = 1322;
const IDC_INSTALL_UPDATE: i32 = 1323;
const IDC_OPEN_LOG: i32 = 1403;
const IDC_UPDATE_STATUS: i32 = 1365;

const TAB_BUTTON_IDS: [i32; 4] = [
    IDC_TAB_VIDEO,
    IDC_TAB_AUDIO,
    IDC_TAB_CLIPS,
    IDC_TAB_SYSTEM,
];

const TAB_VIDEO_IDS: &[i32] = &[
    IDC_LBL_MONITOR,
    IDC_MONITOR,
    IDC_LBL_RESOLUTION,
    IDC_RESOLUTION,
    IDC_LBL_FPS,
    IDC_FPS,
    IDC_LBL_CODEC,
    IDC_CODEC,
    IDC_LBL_RATE_CONTROL,
    IDC_RATE_CONTROL,
    IDC_LBL_BITRATE,
    IDC_BITRATE,
    IDC_LBL_QUALITY_LEVEL,
    IDC_QUALITY_LEVEL,
    IDC_LBL_QUALITY_PRESET,
    IDC_QUALITY_PRESET,
    IDC_LBL_GOP,
    IDC_GOP,
    IDC_LBL_BACKEND,
    IDC_BACKEND,
    IDC_TEN_BIT,
    IDC_KEEP_STRETCHED,
    IDC_CURSOR,
    IDC_IDLE_SKIP,
    IDC_RAM_EST,
];

const TAB_AUDIO_IDS: &[i32] = &[
    IDC_SYS_AUDIO,
    IDC_LBL_SYS_DEVICE,
    IDC_SYS_DEVICE,
    IDC_MIC_AUDIO,
    IDC_LBL_MIC_DEVICE,
    IDC_MIC_DEVICE,
    IDC_LBL_MIC_VOL,
    IDC_MIC_VOL,
    IDC_LBL_MIC_GATE,
    IDC_MIC_GATE,
    IDC_MIC_HIGHPASS,
    IDC_MIC_MUTED,
    IDC_SEPARATE_TRACKS,
    IDC_LBL_VU_METER,
    IDC_VU_METER,
    IDC_VU_HINT,
];

const TAB_CLIPS_IDS: &[i32] = &[
    IDC_LBL_HOTKEY,
    IDC_HOTKEY_BTN,
    IDC_HINT_HOTKEY,
    IDC_LBL_REPLAY_LEN,
    IDC_REPLAY_LEN,
    IDC_LBL_OUTPUT_DIR,
    IDC_OUTPUT_DIR,
    IDC_BROWSE,
    IDC_SORT_GAME_FOLDERS,
    IDC_COPY_CLIPBOARD,
    IDC_PLAY_SOUND,
    IDC_SHOW_NOTIF,
];

const TAB_SYSTEM_IDS: &[i32] = &[
    IDC_GAMES_ONLY,
    IDC_GAMES_ONLY_HINT,
    IDC_LBL_THEME,
    IDC_THEME,
    IDC_LBL_LANGUAGE,
    IDC_LANGUAGE,
    IDC_AUTOSTART,
    IDC_HDR_UPDATES,
    IDC_VERSION_LBL,
    IDC_CHECK_UPDATES,
    IDC_INSTALL_UPDATE,
    IDC_OPEN_LOG,
    IDC_UPDATE_STATUS,
];

/// All ComboBox control IDs (styled with `DarkMode_CFD` in dark mode).
const COMBO_IDS: &[i32] = &[
    IDC_MONITOR,
    IDC_RESOLUTION,
    IDC_FPS,
    IDC_CODEC,
    IDC_RATE_CONTROL,
    IDC_BITRATE,
    IDC_QUALITY_LEVEL,
    IDC_QUALITY_PRESET,
    IDC_GOP,
    IDC_BACKEND,
    IDC_SYS_DEVICE,
    IDC_MIC_DEVICE,
    IDC_MIC_VOL,
    IDC_MIC_GATE,
    IDC_REPLAY_LEN,
    IDC_THEME,
    IDC_LANGUAGE,
];

/// All Button / Checkbox / Edit control IDs (styled with `DarkMode_Explorer` in dark mode).
const EXPLORER_IDS: &[i32] = &[
    IDC_TEN_BIT,
    IDC_KEEP_STRETCHED,
    IDC_CURSOR,
    IDC_IDLE_SKIP,
    IDC_SYS_AUDIO,
    IDC_MIC_AUDIO,
    IDC_MIC_HIGHPASS,
    IDC_MIC_MUTED,
    IDC_SEPARATE_TRACKS,
    IDC_HOTKEY_BTN,
    IDC_OUTPUT_DIR,
    IDC_BROWSE,
    IDC_SORT_GAME_FOLDERS,
    IDC_COPY_CLIPBOARD,
    IDC_PLAY_SOUND,
    IDC_SHOW_NOTIF,
    IDC_GAMES_ONLY,
    IDC_AUTOSTART,
    IDC_CHECK_UPDATES,
    IDC_INSTALL_UPDATE,
    IDC_OPEN_LOG,
    IDC_RESET_DEFAULTS,
    IDC_CANCEL,
    IDC_SAVE,
];

/// Control IDs that use `font_bold` (used when recreating fonts on `WM_DPICHANGED`).
const BOLD_CTRL_IDS: &[i32] = &[
    IDC_STATUS_BANNER,
    IDC_TAB_VIDEO,
    IDC_TAB_AUDIO,
    IDC_TAB_CLIPS,
    IDC_TAB_SYSTEM,
    IDC_RAM_EST,
    IDC_SYS_AUDIO,
    IDC_MIC_AUDIO,
    IDC_LBL_VU_METER,
    IDC_GAMES_ONLY,
    IDC_HDR_UPDATES,
    IDC_INSTALL_UPDATE,
    IDC_SAVE,
];

static ACTIVE_SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);
static ACTIVE_SETTINGS_GEN: AtomicU64 = AtomicU64::new(0);
static NEXT_SETTINGS_GEN: AtomicU64 = AtomicU64::new(1);
static CLASSES_REGISTERED: OnceLock<()> = OnceLock::new();

struct SettingsUpdateResultPayload {
    generation: u64,
    outcome: UpdateCheckResult,
}

struct SettingsUpdateDownloadPayload {
    generation: u64,
    outcome: Result<PathBuf, String>,
}

struct SettingsState {
    generation: u64,
    owner: HWND,
    base_cfg: Config,
    live_status: String,
    mic_level: Arc<AtomicU32>,
    vu_smoothed: f32,
    vu_timer_active: bool,
    active_tab: usize,
    lang: LanguagePref,
    checking_updates: bool,
    installing_update: bool,
    update_available_sha: Option<String>,
    on_apply: Box<dyn Fn(Config) + Send + 'static>,
    dpi: i32,
    hotkey_mods: u32,
    hotkey_vk: u32,
    capturing_hotkey: bool,
    orig_hotkey_proc: WNDPROC,

    replay_values: Vec<u32>,
    monitors: Vec<MonitorInfo>,
    res_values: Vec<u32>,
    fps_values: Vec<u32>,
    bitrate_values: Vec<u32>,
    quality_values: Vec<u32>,
    gop_values: Vec<u32>,
    output_devices: Vec<AudioDeviceInfo>,
    input_devices: Vec<AudioDeviceInfo>,
    mic_vol_values: Vec<u32>,
    mic_gate_values: Vec<i32>,
    selected_gate_db: i32,

    font_ui: HFONT,
    font_bold: HFONT,
    icon: HICON,
    theme: ThemeResources,
}

impl Drop for SettingsState {
    fn drop(&mut self) {
        unsafe {
            if !self.font_ui.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.font_ui.0));
            }
            if !self.font_bold.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.font_bold.0));
            }
            if !self.icon.is_invalid() {
                let _ = DestroyIcon(self.icon);
            }
        }
    }
}

fn active_settings_hwnd() -> Option<HWND> {
    let raw = ACTIVE_SETTINGS_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        return None;
    }
    let hwnd = HWND(raw as *mut c_void);
    if unsafe { IsWindow(Some(hwnd)).as_bool() } {
        Some(hwnd)
    } else {
        ACTIVE_SETTINGS_GEN.store(0, Ordering::Release);
        ACTIVE_SETTINGS_HWND.store(0, Ordering::Release);
        None
    }
}

/// Return `[settings_hwnd, trim_hwnd]` for any currently live modeless dialog windows so the
/// main Win32 message loop can route keyboard navigation (`Tab`, `Enter`, `Escape`) through
/// `IsDialogMessageW`.
pub fn active_dialog_hwnds() -> [Option<HWND>; 2] {
    [active_settings_hwnd(), trim_ui::active_trim_hwnd()]
}

/// Return `true` when the Settings window is currently open (zero-cost atomic check when closed).
pub fn is_open() -> bool {
    ACTIVE_SETTINGS_HWND.load(Ordering::Relaxed) != 0
}

/// Refresh the top live telemetry banner in the Settings window while it is open.
///
/// # Safety
/// Must be called from the UI thread that owns the Settings window.
pub unsafe fn update_live_status(text: &str) {
    let raw = ACTIVE_SETTINGS_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut c_void);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsState;
            if let Some(st) = ptr.as_mut() {
                if st.live_status == text {
                    return;
                }
                st.live_status = text.to_string();
            }
            set_text_id(hwnd, IDC_STATUS_BANNER, text);
        } else {
            ACTIVE_SETTINGS_HWND.store(0, Ordering::Relaxed);
        }
    }
}

/// Swap the live microphone level atomic handle after a pipeline restart while Settings is open.
///
/// # Safety
/// Must be called from the UI thread that owns the Settings window.
pub unsafe fn update_mic_level_handle(mic_level: Arc<AtomicU32>) {
    let raw = ACTIVE_SETTINGS_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut c_void);
    unsafe {
        if IsWindow(Some(hwnd)).as_bool() {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsState;
            if let Some(st) = ptr.as_mut() {
                st.mic_level = mic_level;
            }
        }
    }
}

/// Open the native Win32 4-tab Settings window, or focus it and refresh its status banner if open.
pub fn open_or_focus(
    owner: HWND,
    current: Config,
    live_status: String,
    mic_level: Arc<AtomicU32>,
    on_apply: Box<dyn Fn(Config) + Send + 'static>,
) {
    unsafe {
        let existing = ACTIVE_SETTINGS_HWND.load(Ordering::Relaxed);
        if existing != 0 {
            let hwnd = HWND(existing as *mut c_void);
            if IsWindow(Some(hwnd)).as_bool() {
                if let Ok(banner) = GetDlgItem(Some(hwnd), IDC_STATUS_BANNER) {
                    let txt = util::wide(&live_status);
                    let _ = SetWindowTextW(banner, PCWSTR(txt.as_ptr()));
                }
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsState;
                if let Some(st) = ptr.as_mut() {
                    st.mic_level = mic_level;
                }
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
                return;
            }
            ACTIVE_SETTINGS_HWND.store(0, Ordering::Relaxed);
        }

        let hinstance = HINSTANCE(GetModuleHandleW(None).unwrap_or_default().0);
        CLASSES_REGISTERED.get_or_init(|| {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(settings_wnd_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: SETTINGS_CLASS,
                ..Default::default()
            };
            RegisterClassExW(&wc);

            let vu_wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(vu_meter_wnd_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: VU_METER_CLASS,
                ..Default::default()
            };
            RegisterClassExW(&vu_wc);
        });

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
        let ex_style = WINDOW_EX_STYLE(0);
        let title_w = if current.language == LanguagePref::Fr {
            w!("altf10 — Paramètres")
        } else {
            w!("altf10 — Settings")
        };

        let Ok(hwnd) = CreateWindowExW(
            ex_style,
            SETTINGS_CLASS,
            title_w,
            style,
            0,
            0,
            CLIENT_W,
            CLIENT_H,
            Some(owner),
            None,
            Some(hinstance),
            None,
        ) else {
            return;
        };

        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let s = |px: i32| -> i32 { scale_px(px, dpi) };

        let mut rect = RECT {
            left: 0,
            top: 0,
            right: s(CLIENT_W),
            bottom: s(CLIENT_H),
        };
        let _ = AdjustWindowRectExForDpi(&mut rect, style, false, ex_style, dpi as u32);
        let win_w = rect.right - rect.left;
        let win_h = rect.bottom - rect.top;
        let screen_w = GetSystemMetricsForDpi(SM_CXSCREEN, dpi as u32);
        let screen_h = GetSystemMetricsForDpi(SM_CYSCREEN, dpi as u32);
        let pos_x = ((screen_w - win_w) / 2).max(0);
        let pos_y = ((screen_h - win_h) / 2).max(0);

        let _ = SetWindowPos(
            hwnd,
            None,
            pos_x,
            pos_y,
            win_w,
            win_h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );

        let (font_ui, font_bold) = create_ui_fonts(dpi);

        let icon = util::create_tray_icon(TrayIconState::Active);
        if !icon.is_invalid() {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(0)),
                Some(LPARAM(icon.0 as isize)),
            );
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(1)),
                Some(LPARAM(icon.0 as isize)),
            );
        }

        // Enumerate devices on demand (never held in background).
        let monitors = crate::capture::list_monitors();
        let output_devices = crate::audio::list_output_devices();
        let input_devices = crate::audio::list_input_devices();

        let mut replay_values = vec![15, 30, 60, 150, 300, 600, 1200];
        if !replay_values.contains(&current.replay_seconds) {
            replay_values.push(current.replay_seconds);
            replay_values.sort_unstable();
        }
        let mut res_values = vec![0, 1440, 1080, 720];
        if !res_values.contains(&current.resolution) {
            res_values.push(current.resolution);
        }
        let mut fps_values = vec![30, 60, 120, 144, 240];
        if !fps_values.contains(&current.fps) {
            fps_values.push(current.fps);
            fps_values.sort_unstable();
        }
        let mut bitrate_values = vec![4, 6, 8, 10, 12, 16, 20, 25, 35, 50];
        if !bitrate_values.contains(&current.bitrate_mbps) {
            bitrate_values.push(current.bitrate_mbps);
            bitrate_values.sort_unstable();
        }
        let mut quality_values = vec![50, 55, 60, 65, 70, 75, 80, 85, 90, 95];
        let clamped_q = current.quality_level.clamp(1, 100);
        if !quality_values.contains(&clamped_q) {
            quality_values.push(clamped_q);
            quality_values.sort_unstable();
        }
        let mut gop_values = vec![1, 2, 3, 4];
        let clamped_gop = current.gop_seconds.clamp(1, 5);
        if !gop_values.contains(&clamped_gop) {
            gop_values.push(clamped_gop);
            gop_values.sort_unstable();
        }
        let mut mic_vol_values = vec![50, 75, 100, 125, 150, 175, 200];
        if !mic_vol_values.contains(&current.mic_volume) {
            mic_vol_values.push(current.mic_volume);
            mic_vol_values.sort_unstable();
        }
        let mut mic_gate_values = vec![-60, -50, -45, -40, -35, -30];
        let clamped_gate = current.mic_noise_gate_db.clamp(-60, -20);
        if !mic_gate_values.contains(&clamped_gate) {
            mic_gate_values.push(clamped_gate);
            mic_gate_values.sort_unstable();
        }

        let dark = util::effective_dark_mode(current.theme);
        let lang = current.language;
        util::apply_window_theme(hwnd, current.theme);

        let generation = NEXT_SETTINGS_GEN.fetch_add(1, Ordering::Relaxed);
        let mut state = Box::new(SettingsState {
            generation,
            owner,
            hotkey_mods: current.hotkey_mods,
            hotkey_vk: current.hotkey_vk,
            capturing_hotkey: false,
            orig_hotkey_proc: None,
            base_cfg: current,
            live_status,
            mic_level,
            vu_smoothed: 0.0,
            vu_timer_active: false,
            active_tab: 0,
            lang,
            checking_updates: false,
            installing_update: false,
            update_available_sha: None,
            on_apply,
            dpi,
            replay_values,
            monitors,
            res_values,
            fps_values,
            bitrate_values,
            quality_values,
            gop_values,
            output_devices,
            input_devices,
            mic_vol_values,
            mic_gate_values,
            selected_gate_db: clamped_gate,
            font_ui,
            font_bold,
            icon,
            theme: ThemeResources::new(dark),
        });

        build_controls(hwnd, hinstance, &mut state, dpi);
        theme::apply_dark_theme_to_controls(hwnd, COMBO_IDS, EXPLORER_IDS, dark);

        let ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        ACTIVE_SETTINGS_HWND.store(hwnd.0 as isize, Ordering::Release);
        ACTIVE_SETTINGS_GEN.store(generation, Ordering::Release);

        if let Some(st) = ptr.as_mut() {
            sync_audio_enabled(hwnd);
            sync_rate_control_enabled(hwnd);
            // Initial tab is 0 (Video) -> `TIMER_VU` stays stopped until user selects Audio tab.
            switch_tab(hwnd, st, 0);
            update_ram_estimate(hwnd, st);
        }

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

unsafe fn build_controls(hwnd: HWND, hinst: HINSTANCE, st: &mut SettingsState, dpi: i32) {
    unsafe {
        let s = |px: i32| -> i32 { scale_px(px, dpi) };
        let font_ui = st.font_ui;
        let font_bold = st.font_bold;

        let pad_x = 18;
        let content_w = CLIENT_W - pad_x * 2; // 524 px
        let label_w = 174;
        let ctrl_x = pad_x + label_w;
        let ctrl_w = content_w - label_w; // 350 px
        let row_h = 26;
        let ctrl_h = 23;
        let combo_drop_h = 220;

        // --- TOP LIVE STATUS BANNER ---
        create_static_styled(
            hwnd,
            hinst,
            &st.live_status,
            pad_x + 8,
            15,
            content_w - 16,
            20,
            IDC_STATUS_BANNER,
            SS_ENDELLIPSIS,
            font_bold,
            s,
        );

        // --- 4 CUSTOM-THEMED OWNER-DRAW TAB BUTTONS ---
        let tab_y = 48;
        let tab_h = 30;
        let tab_gap = 6;
        let tab_w = (content_w - tab_gap * 3) / 4; // 126 px each
        for (idx, &tab_id) in TAB_BUTTON_IDS.iter().enumerate() {
            let x = pad_x + idx as i32 * (tab_w + tab_gap);
            create_ownerdraw_tab(hwnd, hinst, "", x, tab_y, tab_w, tab_h, tab_id, font_bold, s);
        }

        // =========================================================================
        // TAB 0: VIDEO
        // =========================================================================
        let mut y = 94;

        create_static(hwnd, hinst, "", pad_x, y + 3, label_w, 20, IDC_LBL_MONITOR, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, y, ctrl_w, combo_drop_h, IDC_MONITOR, font_ui, s);
        y += row_h;

        create_static(hwnd, hinst, "", pad_x, y + 3, label_w, 20, IDC_LBL_RESOLUTION, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, y, ctrl_w, combo_drop_h, IDC_RESOLUTION, font_ui, s);
        y += row_h;

        create_static(hwnd, hinst, "", pad_x, y + 3, label_w, 20, IDC_LBL_FPS, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, y, ctrl_w, combo_drop_h, IDC_FPS, font_ui, s);
        y += row_h;

        create_static(hwnd, hinst, "", pad_x, y + 3, label_w, 20, IDC_LBL_CODEC, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, y, ctrl_w, combo_drop_h, IDC_CODEC, font_ui, s);
        y += row_h;

        create_static(hwnd, hinst, "", pad_x, y + 3, label_w, 20, IDC_LBL_RATE_CONTROL, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, y, ctrl_w, combo_drop_h, IDC_RATE_CONTROL, font_ui, s);
        y += row_h;

        create_static(hwnd, hinst, "", pad_x, y + 3, label_w, 20, IDC_LBL_BITRATE, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, y, ctrl_w, combo_drop_h, IDC_BITRATE, font_ui, s);
        y += row_h;

        create_static(hwnd, hinst, "", pad_x, y + 3, label_w, 20, IDC_LBL_QUALITY_LEVEL, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, y, ctrl_w, combo_drop_h, IDC_QUALITY_LEVEL, font_ui, s);
        y += row_h;

        create_static(hwnd, hinst, "", pad_x, y + 3, label_w, 20, IDC_LBL_QUALITY_PRESET, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, y, ctrl_w, combo_drop_h, IDC_QUALITY_PRESET, font_ui, s);
        y += row_h;

        create_static(hwnd, hinst, "", pad_x, y + 3, label_w, 20, IDC_LBL_GOP, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, y, ctrl_w, combo_drop_h, IDC_GOP, font_ui, s);
        y += row_h;

        create_static(hwnd, hinst, "", pad_x, y + 3, label_w, 20, IDC_LBL_BACKEND, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, y, ctrl_w, combo_drop_h, IDC_BACKEND, font_ui, s);
        y += row_h + 4;

        create_checkbox(hwnd, hinst, "", pad_x, y, content_w, 20, IDC_TEN_BIT, font_ui, s);
        y += 22;

        create_checkbox(hwnd, hinst, "", pad_x, y, content_w, 20, IDC_KEEP_STRETCHED, font_ui, s);
        y += 22;

        create_checkbox(hwnd, hinst, "", pad_x, y, 224, 20, IDC_CURSOR, font_ui, s);
        create_checkbox(hwnd, hinst, "", pad_x + 234, y, 290, 20, IDC_IDLE_SKIP, font_ui, s);
        y += 26;

        create_static(hwnd, hinst, "", pad_x, y, content_w, 34, IDC_RAM_EST, font_bold, s);

        // =========================================================================
        // TAB 1: AUDIO (with Noise Gate, 80 Hz HPF, and live 20 Hz VU meter)
        // =========================================================================
        let mut ay = 96;

        create_checkbox(hwnd, hinst, "", pad_x, ay, content_w, 22, IDC_SYS_AUDIO, font_bold, s);
        ay += 26;

        create_static(hwnd, hinst, "", pad_x, ay + 3, label_w, 20, IDC_LBL_SYS_DEVICE, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, ay, ctrl_w, combo_drop_h, IDC_SYS_DEVICE, font_ui, s);
        ay += 34;

        create_checkbox(hwnd, hinst, "", pad_x, ay, content_w, 22, IDC_MIC_AUDIO, font_bold, s);
        ay += 26;

        create_static(hwnd, hinst, "", pad_x, ay + 3, label_w, 20, IDC_LBL_MIC_DEVICE, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, ay, ctrl_w, combo_drop_h, IDC_MIC_DEVICE, font_ui, s);
        ay += 28;

        create_static(hwnd, hinst, "", pad_x, ay + 3, label_w, 20, IDC_LBL_MIC_VOL, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, ay, ctrl_w, combo_drop_h, IDC_MIC_VOL, font_ui, s);
        ay += 28;

        create_static(hwnd, hinst, "", pad_x, ay + 3, label_w, 20, IDC_LBL_MIC_GATE, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, ay, ctrl_w, combo_drop_h, IDC_MIC_GATE, font_ui, s);
        ay += 30;

        create_checkbox(hwnd, hinst, "", pad_x, ay, content_w, 22, IDC_MIC_HIGHPASS, font_ui, s);
        ay += 26;

        create_checkbox(hwnd, hinst, "", pad_x, ay, content_w, 22, IDC_MIC_MUTED, font_ui, s);
        ay += 26;

        create_checkbox(hwnd, hinst, "", pad_x, ay, content_w, 22, IDC_SEPARATE_TRACKS, font_ui, s);
        ay += 36;

        create_static(hwnd, hinst, "", pad_x, ay, content_w, 20, IDC_LBL_VU_METER, font_bold, s);
        ay += 24;

        let _ = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            VU_METER_CLASS,
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE,
            s(pad_x),
            s(ay),
            s(content_w),
            s(24),
            Some(hwnd),
            Some(HMENU(IDC_VU_METER as isize as *mut c_void)),
            Some(hinst),
            None,
        );
        ay += 30;

        create_static(hwnd, hinst, "", pad_x, ay, content_w, 36, IDC_VU_HINT, font_ui, s);

        // =========================================================================
        // TAB 2: CLIPS
        // =========================================================================
        let mut cy = 98;

        create_static(hwnd, hinst, "", pad_x, cy + 3, label_w, 20, IDC_LBL_HOTKEY, font_ui, s);
        let hk_label = util::format_hotkey(st.hotkey_mods, st.hotkey_vk);
        let hk_btn = create_button(
            hwnd,
            hinst,
            &hk_label,
            ctrl_x,
            cy,
            ctrl_w,
            ctrl_h,
            IDC_HOTKEY_BTN,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        let prev = SetWindowLongPtrW(
            hk_btn,
            GWLP_WNDPROC,
            hotkey_btn_proc as *const () as usize as isize,
        );
        st.orig_hotkey_proc = std::mem::transmute::<isize, WNDPROC>(prev);
        cy += 27;

        create_static(hwnd, hinst, "", ctrl_x, cy, ctrl_w, 18, IDC_HINT_HOTKEY, font_ui, s);
        cy += 28;

        create_static(hwnd, hinst, "", pad_x, cy + 3, label_w, 20, IDC_LBL_REPLAY_LEN, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, cy, ctrl_w, combo_drop_h, IDC_REPLAY_LEN, font_ui, s);
        cy += 34;

        create_static(hwnd, hinst, "", pad_x, cy + 3, label_w, 20, IDC_LBL_OUTPUT_DIR, font_ui, s);
        create_edit(hwnd, hinst, "", ctrl_x, cy, ctrl_w - 98, ctrl_h, IDC_OUTPUT_DIR, font_ui, s);
        create_button(
            hwnd,
            hinst,
            "",
            ctrl_x + ctrl_w - 92,
            cy,
            92,
            ctrl_h,
            IDC_BROWSE,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        cy += 38;

        create_checkbox(hwnd, hinst, "", pad_x, cy, content_w, 22, IDC_SORT_GAME_FOLDERS, font_ui, s);
        cy += 28;

        create_checkbox(hwnd, hinst, "", pad_x, cy, content_w, 22, IDC_COPY_CLIPBOARD, font_ui, s);
        cy += 28;

        create_checkbox(hwnd, hinst, "", pad_x, cy, content_w, 22, IDC_PLAY_SOUND, font_ui, s);
        cy += 28;

        create_checkbox(hwnd, hinst, "", pad_x, cy, content_w, 22, IDC_SHOW_NOTIF, font_ui, s);

        // =========================================================================
        // TAB 3: SYSTEM
        // =========================================================================
        let mut sy = 98;

        create_checkbox(hwnd, hinst, "", pad_x, sy, content_w, 22, IDC_GAMES_ONLY, font_bold, s);
        sy += 24;

        create_static(hwnd, hinst, "", pad_x + 20, sy, content_w - 20, 32, IDC_GAMES_ONLY_HINT, font_ui, s);
        sy += 42;

        create_static(hwnd, hinst, "", pad_x, sy + 3, label_w, 20, IDC_LBL_THEME, font_ui, s);
        create_combo(hwnd, hinst, ctrl_x, sy, ctrl_w, combo_drop_h, IDC_THEME, font_ui, s);
        sy += 32;

        create_static(hwnd, hinst, "", pad_x, sy + 3, label_w, 20, IDC_LBL_LANGUAGE, font_ui, s);
        let cb_lang = create_combo(hwnd, hinst, ctrl_x, sy, ctrl_w, combo_drop_h, IDC_LANGUAGE, font_ui, s);
        combo_add(cb_lang, "Français");
        combo_add(cb_lang, "English");
        sy += 34;

        create_checkbox(hwnd, hinst, "", pad_x, sy, content_w, 22, IDC_AUTOSTART, font_ui, s);
        sy += 44;

        create_static(hwnd, hinst, "", pad_x, sy, content_w, 20, IDC_HDR_UPDATES, font_bold, s);
        sy += 24;

        let ver_text = format!("altf10 v{} • {BUILD_GIT_SHA}", env!("CARGO_PKG_VERSION"));
        create_static(hwnd, hinst, &ver_text, pad_x, sy, content_w, 20, IDC_VERSION_LBL, font_ui, s);
        sy += 28;

        create_button(
            hwnd,
            hinst,
            "",
            pad_x,
            sy,
            190,
            28,
            IDC_CHECK_UPDATES,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        create_button(
            hwnd,
            hinst,
            "",
            pad_x + 198,
            sy,
            134,
            28,
            IDC_OPEN_LOG,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        create_button(
            hwnd,
            hinst,
            "",
            pad_x + 340,
            sy,
            184,
            28,
            IDC_INSTALL_UPDATE,
            BS_PUSHBUTTON,
            font_bold,
            s,
        );
        sy += 36;

        create_static(hwnd, hinst, "", pad_x, sy, content_w, 36, IDC_UPDATE_STATUS, font_ui, s);

        // =========================================================================
        // BOTTOM ACTION BAR (always visible)
        // =========================================================================
        let bar_y = 500;
        create_button(
            hwnd,
            hinst,
            "",
            pad_x,
            bar_y,
            126,
            30,
            IDC_RESET_DEFAULTS,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        create_button(
            hwnd,
            hinst,
            "",
            CLIENT_W - pad_x - 102 - 8 - 94,
            bar_y,
            94,
            30,
            IDC_CANCEL,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        create_button(
            hwnd,
            hinst,
            "",
            CLIENT_W - pad_x - 102,
            bar_y,
            102,
            30,
            IDC_SAVE,
            BS_DEFPUSHBUTTON,
            font_bold,
            s,
        );

        // Populate localized strings + combo items, then apply config selections.
        let initial_lang = st.lang;
        populate_localized_strings(hwnd, st, initial_lang, false);
        let initial_cfg = st.base_cfg.clone();
        apply_config_to_controls(hwnd, st, &initial_cfg);
    }
}

/// Populate all localized texts & ComboBox items for `lang`.
/// When `preserve_sel` is true, each localized ComboBox retains its currently selected index.
unsafe fn populate_localized_strings(
    hwnd: HWND,
    st: &mut SettingsState,
    lang: LanguagePref,
    preserve_sel: bool,
) {
    st.lang = lang;
    let fr = lang == LanguagePref::Fr;

    unsafe {
        let title_w = if fr {
            w!("altf10 — Paramètres")
        } else {
            w!("altf10 — Settings")
        };
        let _ = SetWindowTextW(hwnd, title_w);

        // Tab buttons
        set_text_id(hwnd, IDC_TAB_VIDEO, if fr { "Vidéo" } else { "Video" });
        set_text_id(hwnd, IDC_TAB_AUDIO, "Audio");
        set_text_id(hwnd, IDC_TAB_CLIPS, "Clips");
        set_text_id(hwnd, IDC_TAB_SYSTEM, if fr { "Système" } else { "System" });

        // Tab 0: Video labels & checkboxes
        set_text_id(hwnd, IDC_LBL_MONITOR, if fr { "Moniteur" } else { "Monitor" });
        set_text_id(hwnd, IDC_LBL_RESOLUTION, if fr { "Résolution" } else { "Resolution" });
        set_text_id(hwnd, IDC_LBL_FPS, if fr { "FPS max" } else { "Max FPS" });
        set_text_id(hwnd, IDC_LBL_CODEC, if fr { "Codec vidéo" } else { "Video Codec" });
        set_text_id(hwnd, IDC_LBL_RATE_CONTROL, if fr { "Mode de débit" } else { "Rate Control" });
        set_text_id(hwnd, IDC_LBL_BITRATE, if fr { "Débit (Mbps)" } else { "Bitrate (Mbps)" });
        set_text_id(hwnd, IDC_LBL_QUALITY_LEVEL, if fr { "Niveau de qualité" } else { "Quality Level" });
        set_text_id(hwnd, IDC_LBL_QUALITY_PRESET, if fr { "Qualité d'encodage" } else { "Encoding Quality" });
        set_text_id(hwnd, IDC_LBL_GOP, if fr { "Intervalle Keyframe" } else { "Keyframe Interval" });
        set_text_id(hwnd, IDC_LBL_BACKEND, if fr { "Backend capture" } else { "Capture Backend" });
        set_text_id(
            hwnd,
            IDC_TEN_BIT,
            if fr {
                "Encodage 10-bit (P010 — anti-banding)"
            } else {
                "10-bit encoding (P010 — anti-banding)"
            },
        );
        set_text_id(
            hwnd,
            IDC_KEEP_STRETCHED,
            if fr {
                "Résolutions étirées (4:3 Stretched)"
            } else {
                "Stretched resolutions (4:3 Stretched)"
            },
        );
        set_text_id(hwnd, IDC_CURSOR, if fr { "Curseur souris" } else { "Mouse cursor" });
        set_text_id(hwnd, IDC_IDLE_SKIP, "Idle frame skip (VFR)");

        // Tab 1: Audio labels & checkboxes
        set_text_id(
            hwnd,
            IDC_SYS_AUDIO,
            if fr { "Enregistrer l'audio système" } else { "Record system audio" },
        );
        set_text_id(
            hwnd,
            IDC_LBL_SYS_DEVICE,
            if fr { "Périphérique de sortie" } else { "Output device" },
        );
        set_text_id(
            hwnd,
            IDC_MIC_AUDIO,
            if fr { "Enregistrer le microphone" } else { "Record microphone" },
        );
        set_text_id(
            hwnd,
            IDC_LBL_MIC_DEVICE,
            if fr { "Périphérique d'entrée" } else { "Input device" },
        );
        set_text_id(hwnd, IDC_LBL_MIC_VOL, if fr { "Volume micro" } else { "Mic volume" });
        set_text_id(hwnd, IDC_LBL_MIC_GATE, "Noise Gate");
        set_text_id(
            hwnd,
            IDC_MIC_HIGHPASS,
            if fr {
                "Filtre passe-haut 80 Hz (coupe grondements)"
            } else {
                "80 Hz high-pass filter (cuts desk/fan rumble)"
            },
        );
        set_text_id(
            hwnd,
            IDC_MIC_MUTED,
            if fr { "Mute micro dans les clips" } else { "Mute mic in clips" },
        );
        set_text_id(
            hwnd,
            IDC_SEPARATE_TRACKS,
            if fr {
                "Pistes audio séparées (Mix / Système / Micro)"
            } else {
                "Separate audio tracks (Mix / System / Mic)"
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_VU_METER,
            if fr { "Vumètre micro en temps réel" } else { "Live microphone level" },
        );
        set_text_id(
            hwnd,
            IDC_VU_HINT,
            if fr {
                "Affiche le niveau micro capturé en direct (ligne verticale = seuil du Noise Gate)."
            } else {
                "Shows live captured microphone level (vertical marker = Noise Gate threshold)."
            },
        );

        // Tab 2: Clips labels & checkboxes
        set_text_id(
            hwnd,
            IDC_LBL_HOTKEY,
            if fr { "Raccourci sauvegarde" } else { "Save hotkey" },
        );
        set_text_id(
            hwnd,
            IDC_HINT_HOTKEY,
            if fr {
                "Cliquez puis appuyez sur la touche (Retour arrière = Alt+F10)."
            } else {
                "Click then press key combo (Backspace resets to Alt+F10)."
            },
        );
        set_text_id(
            hwnd,
            IDC_LBL_REPLAY_LEN,
            if fr { "Durée du replay" } else { "Replay length" },
        );
        set_text_id(
            hwnd,
            IDC_LBL_OUTPUT_DIR,
            if fr { "Dossier de sortie" } else { "Output folder" },
        );
        set_text_id(hwnd, IDC_BROWSE, if fr { "Parcourir..." } else { "Browse..." });
        set_text_id(
            hwnd,
            IDC_SORT_GAME_FOLDERS,
            if fr {
                "Trier par dossier de jeu (ou Bureau)"
            } else {
                "Sort clips into game folders (or Bureau)"
            },
        );
        set_text_id(
            hwnd,
            IDC_COPY_CLIPBOARD,
            if fr {
                "Copier auto dans le presse-papiers (Ctrl+V)"
            } else {
                "Auto-copy clip to clipboard (Ctrl+V)"
            },
        );
        set_text_id(
            hwnd,
            IDC_PLAY_SOUND,
            if fr { "Son à la sauvegarde" } else { "Play sound on save" },
        );
        set_text_id(
            hwnd,
            IDC_SHOW_NOTIF,
            if fr { "Notification Windows" } else { "Windows notification" },
        );

        // Tab 3: System labels & checkboxes
        set_text_id(
            hwnd,
            IDC_GAMES_ONLY,
            if fr {
                "Mode Jeux uniquement (pause auto après 15s sur le bureau)"
            } else {
                "Games Only mode (auto-pause after 15s on desktop)"
            },
        );
        set_text_id(
            hwnd,
            IDC_GAMES_ONLY_HINT,
            if fr {
                "Libère le GPU (0%) et la RAM (~5 Mo) sur le bureau, puis reprend automatiquement en jeu plein écran."
            } else {
                "Frees GPU (0%) and RAM (~5 MB) on desktop, then resumes automatically in fullscreen games."
            },
        );
        set_text_id(hwnd, IDC_LBL_THEME, if fr { "Thème" } else { "Theme" });
        set_text_id(hwnd, IDC_LBL_LANGUAGE, if fr { "Langue" } else { "Language" });
        set_text_id(
            hwnd,
            IDC_AUTOSTART,
            if fr { "Démarrer avec Windows" } else { "Start with Windows" },
        );
        set_text_id(
            hwnd,
            IDC_HDR_UPDATES,
            if fr { "MISES À JOUR & DIAGNOSTIC" } else { "UPDATES & DIAGNOSTICS" },
        );
        set_text_id(
            hwnd,
            IDC_CHECK_UPDATES,
            if st.checking_updates {
                if fr { "Vérification..." } else { "Checking..." }
            } else if fr {
                "Vérifier les mises à jour"
            } else {
                "Check for updates"
            },
        );
        set_text_id(
            hwnd,
            IDC_INSTALL_UPDATE,
            if st.installing_update {
                if fr { "Téléchargement..." } else { "Downloading..." }
            } else if fr {
                "Installer la mise à jour"
            } else {
                "Install update"
            },
        );
        set_text_id(hwnd, IDC_OPEN_LOG, if fr { "Ouvrir les logs" } else { "Open logs" });

        // Bottom bar
        set_text_id(
            hwnd,
            IDC_RESET_DEFAULTS,
            if fr { "Réinitialiser" } else { "Reset Defaults" },
        );
        set_text_id(hwnd, IDC_CANCEL, if fr { "Annuler" } else { "Cancel" });
        set_text_id(hwnd, IDC_SAVE, if fr { "Enregistrer" } else { "Save" });

        // Rebuild localized ComboBoxes (preserving selection when switching language live)
        rebuild_combo(hwnd, IDC_MONITOR, preserve_sel, |cb| {
            combo_add(
                cb,
                if fr {
                    "Moniteur principal (Auto)"
                } else {
                    "Primary monitor (Auto)"
                },
            );
            for m in &st.monitors {
                let tag = if m.primary {
                    if fr { " (Principal)" } else { " (Primary)" }
                } else {
                    ""
                };
                let prefix = if fr { "Moniteur" } else { "Monitor" };
                combo_add(
                    cb,
                    &format!("{prefix} {}: {}x{}{tag}", m.index + 1, m.width, m.height),
                );
            }
        });

        rebuild_combo(hwnd, IDC_RESOLUTION, preserve_sel, |cb| {
            for &h in &st.res_values {
                let label = if h == 0 {
                    "Native".to_string()
                } else {
                    format!("{h}p")
                };
                combo_add(cb, &label);
            }
        });

        rebuild_combo(hwnd, IDC_FPS, preserve_sel, |cb| {
            for &fps in &st.fps_values {
                combo_add(cb, &format!("{fps} FPS"));
            }
        });

        rebuild_combo(hwnd, IDC_CODEC, preserve_sel, |cb| {
            combo_add(cb, "Auto (HEVC -> H.264)");
            combo_add(
                cb,
                if fr {
                    "AV1 (Matériel — RTX 40/RX 7000/Arc)"
                } else {
                    "AV1 (Hardware — RTX 40/RX 7000/Arc)"
                },
            );
            combo_add(cb, "HEVC (H.265)");
            combo_add(cb, "H.264");
        });

        rebuild_combo(hwnd, IDC_RATE_CONTROL, preserve_sel, |cb| {
            combo_add(cb, if fr { "VBR (Recommandé)" } else { "VBR (Recommended)" });
            combo_add(cb, if fr { "Qualité (CQP)" } else { "Quality (CQP)" });
            combo_add(cb, "CBR");
        });

        rebuild_combo(hwnd, IDC_BITRATE, preserve_sel, |cb| {
            for &mbps in &st.bitrate_values {
                combo_add(cb, &format!("{mbps} Mbps"));
            }
        });

        rebuild_combo(hwnd, IDC_QUALITY_LEVEL, preserve_sel, |cb| {
            for &q in &st.quality_values {
                let label = if q == 75 {
                    if fr {
                        "75 (Défaut)".to_string()
                    } else {
                        "75 (Default)".to_string()
                    }
                } else {
                    q.to_string()
                };
                combo_add(cb, &label);
            }
        });

        rebuild_combo(hwnd, IDC_QUALITY_PRESET, preserve_sel, |cb| {
            combo_add(cb, "Performance");
            combo_add(cb, if fr { "Équilibré" } else { "Balanced" });
            combo_add(cb, if fr { "Qualité" } else { "Quality" });
        });

        rebuild_combo(hwnd, IDC_GOP, preserve_sel, |cb| {
            for &g in &st.gop_values {
                let label = if g == 2 {
                    if fr {
                        "2s (Recommandé)".to_string()
                    } else {
                        "2s (Recommended)".to_string()
                    }
                } else {
                    format!("{g}s")
                };
                combo_add(cb, &label);
            }
        });

        rebuild_combo(hwnd, IDC_BACKEND, preserve_sel, |cb| {
            combo_add(cb, "Auto (DXGI -> WGC)");
            combo_add(cb, "DXGI");
            combo_add(cb, "WGC");
        });

        rebuild_combo(hwnd, IDC_SYS_DEVICE, preserve_sel, |cb| {
            combo_add(cb, if fr { "Par défaut" } else { "Default" });
            for dev in &st.output_devices {
                combo_add(cb, &dev.name);
            }
        });

        rebuild_combo(hwnd, IDC_MIC_DEVICE, preserve_sel, |cb| {
            combo_add(cb, if fr { "Par défaut" } else { "Default" });
            for dev in &st.input_devices {
                combo_add(cb, &dev.name);
            }
        });

        rebuild_combo(hwnd, IDC_MIC_VOL, preserve_sel, |cb| {
            for &v in &st.mic_vol_values {
                combo_add(cb, &format!("{v}%"));
            }
        });

        rebuild_combo(hwnd, IDC_MIC_GATE, preserve_sel, |cb| {
            for &db in &st.mic_gate_values {
                let label = if db <= -60 {
                    if fr { "Désactivé".to_string() } else { "Off".to_string() }
                } else {
                    format!("{db} dB")
                };
                combo_add(cb, &label);
            }
        });

        rebuild_combo(hwnd, IDC_REPLAY_LEN, preserve_sel, |cb| {
            for &secs in &st.replay_values {
                let label = match secs {
                    15 => if fr { "15 secondes".to_string() } else { "15 seconds".to_string() },
                    30 => if fr { "30 secondes".to_string() } else { "30 seconds".to_string() },
                    60 => "1 minute (60s)".to_string(),
                    150 => {
                        if fr {
                            "2m30 (150s — Défaut)".to_string()
                        } else {
                            "2m30 (150s — Default)".to_string()
                        }
                    }
                    300 => "5 minutes (300s)".to_string(),
                    600 => "10 minutes (600s)".to_string(),
                    1200 => "20 minutes (1200s)".to_string(),
                    other => format!("{} ({other}s)", util::format_duration_short(other)),
                };
                combo_add(cb, &label);
            }
        });

        rebuild_combo(hwnd, IDC_THEME, preserve_sel, |cb| {
            combo_add(cb, if fr { "Système" } else { "System" });
            combo_add(cb, if fr { "Clair" } else { "Light" });
            combo_add(cb, if fr { "Sombre" } else { "Dark" });
        });

        for &tab_id in &TAB_BUTTON_IDS {
            if let Ok(btn) = GetDlgItem(Some(hwnd), tab_id) {
                let _ = InvalidateRect(Some(btn), None, false);
            }
        }
    }
}

/// Toggle visibility of each tab's child controls and run `TIMER_VU` (50 ms) ONLY on Tab 1 (Audio).
unsafe fn switch_tab(hwnd: HWND, st: &mut SettingsState, tab: usize) {
    st.active_tab = tab.min(3);
    let groups: [&[i32]; 4] = [TAB_VIDEO_IDS, TAB_AUDIO_IDS, TAB_CLIPS_IDS, TAB_SYSTEM_IDS];

    unsafe {
        for (idx, ids) in groups.iter().enumerate() {
            let cmd = if idx == st.active_tab { SW_SHOW } else { SW_HIDE };
            for &id in *ids {
                if id == IDC_INSTALL_UPDATE && st.update_available_sha.is_none() {
                    if let Ok(ctrl) = GetDlgItem(Some(hwnd), id) {
                        let _ = ShowWindow(ctrl, SW_HIDE);
                    }
                    continue;
                }
                if let Ok(ctrl) = GetDlgItem(Some(hwnd), id) {
                    let _ = ShowWindow(ctrl, cmd);
                }
            }
        }

        // Run the 20 Hz VU meter timer ONLY while Tab 1 (Audio) is active.
        if st.active_tab == 1 {
            if !st.vu_timer_active {
                SetTimer(Some(hwnd), TIMER_VU, 50, None);
                st.vu_timer_active = true;
            }
        } else if st.vu_timer_active {
            let _ = KillTimer(Some(hwnd), TIMER_VU);
            st.vu_timer_active = false;
        }

        for &tab_id in &TAB_BUTTON_IDS {
            if let Ok(btn) = GetDlgItem(Some(hwnd), tab_id) {
                let _ = InvalidateRect(Some(btn), None, false);
            }
        }
    }
}

/// Apply all values from `cfg` into the dialog controls without closing the window.
unsafe fn apply_config_to_controls(hwnd: HWND, st: &mut SettingsState, cfg: &Config) {
    unsafe {
        st.hotkey_mods = cfg.hotkey_mods;
        st.hotkey_vk = cfg.hotkey_vk;
        st.capturing_hotkey = false;
        set_text_id(
            hwnd,
            IDC_HOTKEY_BTN,
            &util::format_hotkey(st.hotkey_mods, st.hotkey_vk),
        );

        let len_sel = st
            .replay_values
            .iter()
            .position(|&v| v == cfg.replay_seconds)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_REPLAY_LEN, len_sel);

        let mon_sel = if cfg.follow_primary {
            0
        } else {
            st.monitors
                .iter()
                .position(|m| m.index as u32 == cfg.monitor)
                .map(|pos| pos + 1)
                .unwrap_or(0)
        };
        combo_set_sel_id(hwnd, IDC_MONITOR, mon_sel);

        let res_sel = st
            .res_values
            .iter()
            .position(|&v| v == cfg.resolution)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_RESOLUTION, res_sel);

        let fps_sel = st
            .fps_values
            .iter()
            .position(|&v| v == cfg.fps)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_FPS, fps_sel);

        combo_set_sel_id(
            hwnd,
            IDC_CODEC,
            match cfg.codec {
                VideoCodecPref::Auto => 0,
                VideoCodecPref::Av1 => 1,
                VideoCodecPref::Hevc => 2,
                VideoCodecPref::H264 => 3,
            },
        );

        combo_set_sel_id(
            hwnd,
            IDC_RATE_CONTROL,
            match cfg.rate_control {
                RateControlMode::Vbr => 0,
                RateControlMode::Quality => 1,
                RateControlMode::Cbr => 2,
            },
        );

        let br_sel = st
            .bitrate_values
            .iter()
            .position(|&v| v == cfg.bitrate_mbps)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_BITRATE, br_sel);

        let ql_sel = st
            .quality_values
            .iter()
            .position(|&v| v == cfg.quality_level)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_QUALITY_LEVEL, ql_sel);

        combo_set_sel_id(
            hwnd,
            IDC_QUALITY_PRESET,
            match cfg.quality_preset {
                QualityPreset::Performance => 0,
                QualityPreset::Balanced => 1,
                QualityPreset::Quality => 2,
            },
        );

        let gop_sel = st
            .gop_values
            .iter()
            .position(|&v| v == cfg.gop_seconds)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_GOP, gop_sel);

        combo_set_sel_id(
            hwnd,
            IDC_BACKEND,
            match cfg.capture_backend {
                CaptureBackendPref::Auto => 0,
                CaptureBackendPref::Dxgi => 1,
                CaptureBackendPref::Wgc => 2,
            },
        );

        set_check_id(hwnd, IDC_TEN_BIT, cfg.ten_bit);
        set_check_id(hwnd, IDC_KEEP_STRETCHED, cfg.keep_stretched);
        set_check_id(hwnd, IDC_CURSOR, cfg.capture_cursor);
        set_check_id(hwnd, IDC_IDLE_SKIP, cfg.idle_frame_skip);

        set_check_id(hwnd, IDC_SYS_AUDIO, cfg.record_system_audio);
        let sys_sel = if cfg.system_audio_device.is_empty() {
            0
        } else {
            st.output_devices
                .iter()
                .position(|d| d.id == cfg.system_audio_device)
                .map(|i| i + 1)
                .unwrap_or(0)
        };
        combo_set_sel_id(hwnd, IDC_SYS_DEVICE, sys_sel);

        set_check_id(hwnd, IDC_MIC_AUDIO, cfg.record_mic);
        let mic_sel = if cfg.mic_device.is_empty() {
            0
        } else {
            st.input_devices
                .iter()
                .position(|d| d.id == cfg.mic_device)
                .map(|i| i + 1)
                .unwrap_or(0)
        };
        combo_set_sel_id(hwnd, IDC_MIC_DEVICE, mic_sel);

        let vol_sel = st
            .mic_vol_values
            .iter()
            .position(|&v| v == cfg.mic_volume)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_MIC_VOL, vol_sel);

        let clamped_gate = cfg.mic_noise_gate_db.clamp(-60, -20);
        let gate_sel = st
            .mic_gate_values
            .iter()
            .position(|&v| v == clamped_gate)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_MIC_GATE, gate_sel);
        st.selected_gate_db = st.mic_gate_values.get(gate_sel).copied().unwrap_or(-60);

        set_check_id(hwnd, IDC_MIC_HIGHPASS, cfg.mic_highpass);
        set_check_id(hwnd, IDC_MIC_MUTED, cfg.mic_muted);
        set_check_id(hwnd, IDC_SEPARATE_TRACKS, cfg.separate_audio_tracks);

        let dir_display = if cfg.output_dir.trim().is_empty() {
            util::resolve_output_dir("").to_string_lossy().into_owned()
        } else {
            cfg.output_dir.clone()
        };
        set_text_id(hwnd, IDC_OUTPUT_DIR, &dir_display);

        set_check_id(hwnd, IDC_SORT_GAME_FOLDERS, cfg.sort_by_game_folder);
        set_check_id(hwnd, IDC_COPY_CLIPBOARD, cfg.copy_to_clipboard);
        set_check_id(hwnd, IDC_PLAY_SOUND, cfg.play_sound);
        set_check_id(hwnd, IDC_SHOW_NOTIF, cfg.show_notification);

        set_check_id(hwnd, IDC_GAMES_ONLY, cfg.games_only);
        combo_set_sel_id(
            hwnd,
            IDC_THEME,
            match cfg.theme {
                ThemePref::System => 0,
                ThemePref::Light => 1,
                ThemePref::Dark => 2,
            },
        );
        combo_set_sel_id(
            hwnd,
            IDC_LANGUAGE,
            match cfg.language {
                LanguagePref::Fr => 0,
                LanguagePref::En => 1,
            },
        );
        set_check_id(hwnd, IDC_AUTOSTART, cfg.autostart);
    }
}

unsafe fn apply_live_theme(hwnd: HWND, st: &mut SettingsState, pref: ThemePref) {
    let dark = util::effective_dark_mode(pref);
    util::apply_window_theme(hwnd, pref);
    st.theme = ThemeResources::new(dark);
    unsafe {
        theme::apply_dark_theme_to_controls(hwnd, COMBO_IDS, EXPLORER_IDS, dark);
        let _ = RedrawWindow(
            Some(hwnd),
            None,
            None,
            RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
        );
    }
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsState;

        match msg {
            WM_ERASEBKGND => {
                if let Some(st) = ptr.as_ref() {
                    let hdc = HDC(wparam.0 as *mut c_void);
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    FillRect(hdc, &rc, st.theme.bg_brush);

                    let dpi = st.dpi;
                    let s = |px: i32| -> i32 { scale_px(px, dpi) };

                    // Top live status banner surface
                    let banner_rc = RECT {
                        left: s(18),
                        top: s(10),
                        right: s(CLIENT_W - 18),
                        bottom: s(40),
                    };
                    FillRect(hdc, &banner_rc, st.theme.banner_brush);

                    // 1px divider below tab bar
                    let tab_div_rc = RECT {
                        left: s(18),
                        top: s(82),
                        right: s(CLIENT_W - 18),
                        bottom: s(82) + 1,
                    };
                    FillRect(hdc, &tab_div_rc, st.theme.divider_brush);

                    // 1px divider above bottom action bar
                    let bot_div_rc = RECT {
                        left: s(18),
                        top: s(490),
                        right: s(CLIENT_W - 18),
                        bottom: s(490) + 1,
                    };
                    FillRect(hdc, &bot_div_rc, st.theme.divider_brush);
                    return LRESULT(1);
                }
            }
            WM_SETTINGCHANGE => {
                if let Some(st) = ptr.as_mut()
                    && read_theme(hwnd) == ThemePref::System
                {
                    let new_dark = util::effective_dark_mode(ThemePref::System);
                    if new_dark != st.theme.dark {
                        apply_live_theme(hwnd, st, ThemePref::System);
                    }
                }
            }
            WM_DRAWITEM => {
                if let Some(st) = ptr.as_ref() {
                    let dis = &*(lparam.0 as *const DRAWITEMSTRUCT);
                    let id = dis.CtlID as i32;
                    if let Some(tab_idx) = TAB_BUTTON_IDS.iter().position(|&tid| tid == id) {
                        theme::draw_tab_button(
                            &st.theme,
                            st.dpi,
                            st.font_ui,
                            st.font_bold,
                            dis,
                            tab_idx == st.active_tab,
                        );
                        return LRESULT(1);
                    }
                }
            }
            WM_CTLCOLORDLG | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                if let Some(st) = ptr.as_ref() {
                    let hdc = HDC(wparam.0 as *mut c_void);
                    let ctrl = HWND(lparam.0 as *mut c_void);
                    let id = GetDlgCtrlID(ctrl);

                    if id == IDC_STATUS_BANNER {
                        SetTextColor(hdc, st.theme.palette.text);
                        SetBkColor(hdc, st.theme.palette.banner_bg);
                        SetBkMode(hdc, OPAQUE);
                        return LRESULT(st.theme.banner_brush.0 as isize);
                    }

                    let color = match id {
                        IDC_RAM_EST | IDC_LBL_VU_METER | IDC_HDR_UPDATES => st.theme.palette.accent,
                        IDC_HINT_HOTKEY
                        | IDC_VU_HINT
                        | IDC_GAMES_ONLY_HINT
                        | IDC_UPDATE_STATUS => st.theme.palette.muted,
                        IDC_LBL_BITRATE => {
                            if is_ctrl_enabled(hwnd, IDC_BITRATE) {
                                st.theme.palette.text
                            } else {
                                st.theme.palette.muted
                            }
                        }
                        IDC_LBL_QUALITY_LEVEL => {
                            if is_ctrl_enabled(hwnd, IDC_QUALITY_LEVEL) {
                                st.theme.palette.text
                            } else {
                                st.theme.palette.muted
                            }
                        }
                        _ => st.theme.palette.text,
                    };
                    SetTextColor(hdc, color);
                    SetBkColor(hdc, st.theme.palette.bg);
                    SetBkMode(hdc, TRANSPARENT);
                    return LRESULT(st.theme.bg_brush.0 as isize);
                }
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                if let Some(st) = ptr.as_ref() {
                    let hdc = HDC(wparam.0 as *mut c_void);
                    SetTextColor(hdc, st.theme.palette.text);
                    SetBkColor(hdc, st.theme.palette.input_bg);
                    return LRESULT(st.theme.input_brush.0 as isize);
                }
            }
            WM_TIMER => {
                if wparam.0 == TIMER_VU
                    && let Some(st) = ptr.as_mut()
                {
                    let mic_enabled =
                        get_check(hwnd, IDC_MIC_AUDIO) && !get_check(hwnd, IDC_MIC_MUTED);
                    let raw = if mic_enabled {
                        f32::from_bits(st.mic_level.load(Ordering::Relaxed)).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    // Fast attack, smooth decay for pleasant real-time VU ballistics.
                    st.vu_smoothed = if raw >= st.vu_smoothed {
                        st.vu_smoothed * 0.35 + raw * 0.65
                    } else {
                        st.vu_smoothed * 0.78 + raw * 0.22
                    };
                    if st.vu_smoothed < 0.002 {
                        st.vu_smoothed = 0.0;
                    }
                    if let Ok(vu) = GetDlgItem(Some(hwnd), IDC_VU_METER) {
                        let _ = InvalidateRect(Some(vu), None, false);
                    }
                    return LRESULT(0);
                }
            }
            WM_DPICHANGED => {
                let suggested = *(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                if let Some(st) = ptr.as_mut() {
                    let new_dpi = ((wparam.0 & 0xFFFF) as i32).max(96);
                    let old_dpi = st.dpi.max(96);
                    if new_dpi != old_dpi {
                        let (new_ui, new_bold) = create_ui_fonts(new_dpi);
                        let old_ui = st.font_ui;
                        let old_bold = st.font_bold;
                        st.font_ui = new_ui;
                        st.font_bold = new_bold;
                        st.dpi = new_dpi;

                        let all_groups: [&[i32]; 7] = [
                            &[IDC_STATUS_BANNER],
                            &TAB_BUTTON_IDS,
                            TAB_VIDEO_IDS,
                            TAB_AUDIO_IDS,
                            TAB_CLIPS_IDS,
                            TAB_SYSTEM_IDS,
                            &[IDC_RESET_DEFAULTS, IDC_CANCEL, IDC_SAVE],
                        ];
                        for group in all_groups {
                            rescale_children_for_dpi(
                                hwnd,
                                old_dpi,
                                new_dpi,
                                group,
                                BOLD_CTRL_IDS,
                                COMBO_IDS,
                                new_ui,
                                new_bold,
                            );
                        }
                        if !old_ui.is_invalid() {
                            let _ = DeleteObject(HGDIOBJ(old_ui.0));
                        }
                        if !old_bold.is_invalid() {
                            let _ = DeleteObject(HGDIOBJ(old_bold.0));
                        }
                    }
                }
                let _ = InvalidateRect(Some(hwnd), None, true);
                let _ = RedrawWindow(
                    Some(hwnd),
                    None,
                    None,
                    RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
                );
                return LRESULT(0);
            }
            WM_SETTINGS_UPDATE_RESULT => {
                let res_ptr = lparam.0 as *mut SettingsUpdateResultPayload;
                if !res_ptr.is_null() {
                    let payload = Box::from_raw(res_ptr);
                    if let Some(st) = ptr.as_mut()
                        && st.generation == payload.generation
                    {
                        handle_settings_update_result(hwnd, st, payload.outcome);
                    }
                }
                return LRESULT(0);
            }
            WM_SETTINGS_UPDATE_DOWNLOAD_DONE => {
                let res_ptr = lparam.0 as *mut SettingsUpdateDownloadPayload;
                if !res_ptr.is_null() {
                    let payload = Box::from_raw(res_ptr);
                    let should_destroy = if let Some(st) = ptr.as_mut()
                        && st.generation == payload.generation
                    {
                        handle_settings_update_download_done(hwnd, st, payload.outcome)
                    } else {
                        false
                    };
                    if should_destroy {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                return LRESULT(0);
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u32;

                // Handle modal folder picker without holding a live `&mut SettingsState` across
                // `IFileOpenDialog::Show`'s nested message loop.
                if id == IDC_BROWSE && code == BN_CLICKED {
                    let lang = ptr.as_ref().map(|st| st.lang);
                    if let Some(lang) = lang
                        && let Some(picked) = browse_folder(hwnd, lang)
                        && IsWindow(Some(hwnd)).as_bool()
                    {
                        let fresh_ptr =
                            GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsState;
                        if !fresh_ptr.is_null() {
                            set_text_id(hwnd, IDC_OUTPUT_DIR, &picked);
                        }
                    }
                    return LRESULT(0);
                }

                // Handle Save / Cancel so `DestroyWindow(hwnd)` runs outside any live
                // `&mut SettingsState` borrow (since `WM_NCDESTROY` synchronously frees `state`).
                if matches!(
                    (id, code),
                    (IDC_SAVE, BN_CLICKED)
                        | (IDOK_CMD, BN_CLICKED)
                        | (IDC_CANCEL, BN_CLICKED)
                        | (IDCANCEL_CMD, BN_CLICKED)
                ) {
                    let should_destroy = if let Some(st) = ptr.as_mut() {
                        if st.capturing_hotkey {
                            false
                        } else {
                            if matches!(id, IDC_SAVE | IDOK_CMD) {
                                let new_cfg = collect_config(hwnd, st);
                                (st.on_apply)(new_cfg);
                            }
                            true
                        }
                    } else {
                        false
                    };
                    if should_destroy {
                        let _ = DestroyWindow(hwnd);
                    }
                    return LRESULT(0);
                }

                if let Some(st) = ptr.as_mut() {
                    match (id, code) {
                        (IDC_TAB_VIDEO, BN_CLICKED) => {
                            switch_tab(hwnd, st, 0);
                            return LRESULT(0);
                        }
                        (IDC_TAB_AUDIO, BN_CLICKED) => {
                            switch_tab(hwnd, st, 1);
                            return LRESULT(0);
                        }
                        (IDC_TAB_CLIPS, BN_CLICKED) => {
                            switch_tab(hwnd, st, 2);
                            return LRESULT(0);
                        }
                        (IDC_TAB_SYSTEM, BN_CLICKED) => {
                            switch_tab(hwnd, st, 3);
                            return LRESULT(0);
                        }
                        (IDC_HOTKEY_BTN, BN_CLICKED) => {
                            st.capturing_hotkey = !st.capturing_hotkey;
                            if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_HOTKEY_BTN) {
                                if st.capturing_hotkey {
                                    let prompt = if st.lang == LanguagePref::Fr {
                                        w!("Appuyez sur la touche... (Échap annuler)")
                                    } else {
                                        w!("Press shortcut... (Esc cancel)")
                                    };
                                    let _ = SetWindowTextW(btn, prompt);
                                    let _ = SetFocus(Some(btn));
                                } else {
                                    let txt = util::wide(&util::format_hotkey(
                                        st.hotkey_mods,
                                        st.hotkey_vk,
                                    ));
                                    let _ = SetWindowTextW(btn, PCWSTR(txt.as_ptr()));
                                }
                            }
                            return LRESULT(0);
                        }
                        (IDC_SYS_AUDIO, BN_CLICKED)
                        | (IDC_MIC_AUDIO, BN_CLICKED)
                        | (IDC_SEPARATE_TRACKS, BN_CLICKED) => {
                            sync_audio_enabled(hwnd);
                            update_ram_estimate(hwnd, st);
                            return LRESULT(0);
                        }
                        (IDC_RATE_CONTROL, CBN_SELCHANGE) => {
                            sync_rate_control_enabled(hwnd);
                            update_ram_estimate(hwnd, st);
                            return LRESULT(0);
                        }
                        (IDC_MIC_GATE, CBN_SELCHANGE) => {
                            if let Some(&db) =
                                st.mic_gate_values.get(combo_get_sel(hwnd, IDC_MIC_GATE))
                            {
                                st.selected_gate_db = db;
                            }
                            if let Ok(vu) = GetDlgItem(Some(hwnd), IDC_VU_METER) {
                                let _ = InvalidateRect(Some(vu), None, false);
                            }
                            return LRESULT(0);
                        }
                        (IDC_REPLAY_LEN, CBN_SELCHANGE)
                        | (IDC_BITRATE, CBN_SELCHANGE)
                        | (IDC_GOP, CBN_SELCHANGE) => {
                            update_ram_estimate(hwnd, st);
                            return LRESULT(0);
                        }
                        (IDC_THEME, CBN_SELCHANGE) => {
                            let theme_pref = read_theme(hwnd);
                            apply_live_theme(hwnd, st, theme_pref);
                            return LRESULT(0);
                        }
                        (IDC_LANGUAGE, CBN_SELCHANGE) => {
                            let lang = read_language(hwnd);
                            populate_localized_strings(hwnd, st, lang, true);
                            update_ram_estimate(hwnd, st);
                            return LRESULT(0);
                        }
                        (IDC_CHECK_UPDATES, BN_CLICKED) => {
                            start_settings_update_check(hwnd, st);
                            return LRESULT(0);
                        }
                        (IDC_INSTALL_UPDATE, BN_CLICKED) => {
                            start_settings_update_download(hwnd, st);
                            return LRESULT(0);
                        }
                        (IDC_OPEN_LOG, BN_CLICKED) => {
                            util::open_log_file();
                            return LRESULT(0);
                        }
                        (IDC_RESET_DEFAULTS, BN_CLICKED) => {
                            let defaults = Config::default();
                            populate_localized_strings(hwnd, st, defaults.language, false);
                            apply_config_to_controls(hwnd, st, &defaults);
                            sync_audio_enabled(hwnd);
                            sync_rate_control_enabled(hwnd);
                            apply_live_theme(hwnd, st, defaults.theme);
                            update_ram_estimate(hwnd, st);
                            return LRESULT(0);
                        }
                        _ => {}
                    }
                }
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            WM_DESTROY => {
                if let Some(st) = ptr.as_mut()
                    && st.vu_timer_active
                {
                    let _ = KillTimer(Some(hwnd), TIMER_VU);
                    st.vu_timer_active = false;
                }
                return LRESULT(0);
            }
            WM_NCDESTROY => {
                ACTIVE_SETTINGS_GEN.store(0, Ordering::Release);
                ACTIVE_SETTINGS_HWND.store(0, Ordering::Release);
                if !ptr.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ptr));
                }
                crate::util::trim_working_set();
                return LRESULT(0);
            }
            _ => {}
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

/// Custom-painted real-time microphone VU meter child window (`altf10.VuMeter`).
unsafe extern "system" fn vu_meter_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);

                if let Ok(parent) = GetParent(hwnd) {
                    let ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *const SettingsState;
                    if let Some(st) = ptr.as_ref() {
                        theme::draw_vu_meter(hdc, &rc, &st.theme, st.vu_smoothed, st.selected_gate_db);
                    }
                }

                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

unsafe fn start_settings_update_check(hwnd: HWND, st: &mut SettingsState) {
    if st.checking_updates {
        return;
    }
    st.checking_updates = true;
    let fr = st.lang == LanguagePref::Fr;
    unsafe {
        if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
            let _ = EnableWindow(btn, false);
        }
        set_text_id(
            hwnd,
            IDC_CHECK_UPDATES,
            if fr { "Vérification..." } else { "Checking..." },
        );
        set_text_id(
            hwnd,
            IDC_UPDATE_STATUS,
            if fr {
                "Contact de GitHub Releases..."
            } else {
                "Contacting GitHub Releases..."
            },
        );
    }

    let hwnd_raw = hwnd.0 as usize;
    let generation = st.generation;
    let res = thread::Builder::new()
        .name("altf10-settings-update".to_string())
        .spawn(move || {
            let outcome = util::check_for_updates();
            let target = HWND(hwnd_raw as *mut c_void);
            unsafe {
                if ACTIVE_SETTINGS_GEN.load(Ordering::Acquire) == generation
                    && ACTIVE_SETTINGS_HWND.load(Ordering::Acquire) == hwnd_raw as isize
                    && IsWindow(Some(target)).as_bool()
                {
                    let raw = Box::into_raw(Box::new(SettingsUpdateResultPayload {
                        generation,
                        outcome,
                    }));
                    if PostMessageW(
                        Some(target),
                        WM_SETTINGS_UPDATE_RESULT,
                        WPARAM(0),
                        LPARAM(raw as isize),
                    )
                    .is_err()
                    {
                        drop(Box::from_raw(raw));
                    }
                }
            }
        });

    if res.is_err() {
        st.checking_updates = false;
        unsafe {
            if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
                let _ = EnableWindow(btn, true);
            }
            set_text_id(
                hwnd,
                IDC_CHECK_UPDATES,
                if fr {
                    "Vérifier les mises à jour"
                } else {
                    "Check for updates"
                },
            );
        }
    }
}

unsafe fn handle_settings_update_result(
    hwnd: HWND,
    st: &mut SettingsState,
    outcome: UpdateCheckResult,
) {
    st.checking_updates = false;
    let fr = st.lang == LanguagePref::Fr;
    unsafe {
        if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
            let _ = EnableWindow(btn, true);
        }
        set_text_id(
            hwnd,
            IDC_CHECK_UPDATES,
            if fr {
                "Vérifier les mises à jour"
            } else {
                "Check for updates"
            },
        );
        match outcome {
            UpdateCheckResult::UpToDate { current_sha } => {
                st.update_available_sha = None;
                if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_INSTALL_UPDATE) {
                    let _ = ShowWindow(btn, SW_HIDE);
                }
                let msg = if fr {
                    format!("✓ Vous êtes à jour ({current_sha}).")
                } else {
                    format!("✓ You are up to date ({current_sha}).")
                };
                set_text_id(hwnd, IDC_UPDATE_STATUS, &msg);
            }
            UpdateCheckResult::UpdateAvailable { latest_sha, url: _ } => {
                st.update_available_sha = Some(latest_sha.clone());
                if st.active_tab == 3
                    && let Ok(btn) = GetDlgItem(Some(hwnd), IDC_INSTALL_UPDATE)
                {
                    let _ = EnableWindow(btn, true);
                    let _ = ShowWindow(btn, SW_SHOW);
                }
                set_text_id(
                    hwnd,
                    IDC_INSTALL_UPDATE,
                    if fr {
                        "Installer la mise à jour"
                    } else {
                        "Install update"
                    },
                );
                let msg = if fr {
                    format!(
                        "Nouvelle version ({latest_sha}) disponible — cliquez sur « Installer la mise à jour »."
                    )
                } else {
                    format!(
                        "Update ({latest_sha}) available — click \"Install update\" to install and restart."
                    )
                };
                set_text_id(hwnd, IDC_UPDATE_STATUS, &msg);
            }
            UpdateCheckResult::Error(err) => {
                let msg = if fr {
                    format!("Erreur lors de la vérification : {err}")
                } else {
                    format!("Update check failed: {err}")
                };
                set_text_id(hwnd, IDC_UPDATE_STATUS, &msg);
            }
        }
    }
}

unsafe fn start_settings_update_download(hwnd: HWND, st: &mut SettingsState) {
    if st.installing_update {
        return;
    }
    st.installing_update = true;
    let fr = st.lang == LanguagePref::Fr;
    unsafe {
        if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_INSTALL_UPDATE) {
            let _ = EnableWindow(btn, false);
        }
        if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
            let _ = EnableWindow(btn, false);
        }
        set_text_id(
            hwnd,
            IDC_INSTALL_UPDATE,
            if fr {
                "Téléchargement..."
            } else {
                "Downloading..."
            },
        );
        set_text_id(
            hwnd,
            IDC_UPDATE_STATUS,
            if fr {
                "Téléchargement de altf10.exe depuis GitHub Releases..."
            } else {
                "Downloading altf10.exe from GitHub Releases..."
            },
        );
    }

    let hwnd_raw = hwnd.0 as usize;
    let generation = st.generation;
    let res = thread::Builder::new()
        .name("altf10-settings-dl".to_string())
        .spawn(move || {
            let outcome = util::download_update_binary();
            let target = HWND(hwnd_raw as *mut c_void);
            unsafe {
                if ACTIVE_SETTINGS_GEN.load(Ordering::Acquire) == generation
                    && ACTIVE_SETTINGS_HWND.load(Ordering::Acquire) == hwnd_raw as isize
                    && IsWindow(Some(target)).as_bool()
                {
                    let raw = Box::into_raw(Box::new(SettingsUpdateDownloadPayload {
                        generation,
                        outcome,
                    }));
                    if PostMessageW(
                        Some(target),
                        WM_SETTINGS_UPDATE_DOWNLOAD_DONE,
                        WPARAM(0),
                        LPARAM(raw as isize),
                    )
                    .is_err()
                    {
                        drop(Box::from_raw(raw));
                    }
                }
            }
        });

    if res.is_err() {
        st.installing_update = false;
        unsafe {
            if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_INSTALL_UPDATE) {
                let _ = EnableWindow(btn, true);
            }
            if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
                let _ = EnableWindow(btn, true);
            }
            set_text_id(
                hwnd,
                IDC_INSTALL_UPDATE,
                if fr {
                    "Installer la mise à jour"
                } else {
                    "Install update"
                },
            );
        }
    }
}

/// Returns `true` when the Settings window should be destroyed after releasing the `&mut SettingsState` borrow.
unsafe fn handle_settings_update_download_done(
    hwnd: HWND,
    st: &mut SettingsState,
    outcome: Result<PathBuf, String>,
) -> bool {
    st.installing_update = false;
    let fr = st.lang == LanguagePref::Fr;
    unsafe {
        match outcome {
            Ok(new_exe) => match util::launch_self_update_script(&new_exe) {
                Ok(()) => {
                    crate::log_info!("Self-update ready from Settings; posting clean quit");
                    let owner = st.owner;
                    let _ = PostMessageW(
                        Some(owner),
                        crate::app::WM_SELF_UPDATE_QUIT,
                        WPARAM(0),
                        LPARAM(0),
                    );
                    true
                }
                Err(err) => {
                    if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_INSTALL_UPDATE) {
                        let _ = EnableWindow(btn, true);
                    }
                    if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
                        let _ = EnableWindow(btn, true);
                    }
                    set_text_id(
                        hwnd,
                        IDC_INSTALL_UPDATE,
                        if fr {
                            "Installer la mise à jour"
                        } else {
                            "Install update"
                        },
                    );
                    let msg = if fr {
                        format!("Échec de l'installation : {err}")
                    } else {
                        format!("Install failed: {err}")
                    };
                    set_text_id(hwnd, IDC_UPDATE_STATUS, &msg);
                    false
                }
            },
            Err(err) => {
                if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_INSTALL_UPDATE) {
                    let _ = EnableWindow(btn, true);
                }
                if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_CHECK_UPDATES) {
                    let _ = EnableWindow(btn, true);
                }
                set_text_id(
                    hwnd,
                    IDC_INSTALL_UPDATE,
                    if fr {
                        "Installer la mise à jour"
                    } else {
                        "Install update"
                    },
                );
                let msg = if fr {
                    format!("Échec du téléchargement : {err}")
                } else {
                    format!("Download failed: {err}")
                };
                set_text_id(hwnd, IDC_UPDATE_STATUS, &msg);
                false
            }
        }
    }
}

/// Subclassed window proc for the interactive Hotkey capture button.
unsafe extern "system" fn hotkey_btn_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let Ok(parent) = GetParent(hwnd) else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        let ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut SettingsState;
        let Some(st) = ptr.as_mut() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        let orig = st.orig_hotkey_proc;

        if st.capturing_hotkey {
            match msg {
                WM_GETDLGCODE => return LRESULT(DLGC_WANTALLKEYS as isize),
                WM_KEYDOWN | WM_SYSKEYDOWN => {
                    let vk = wparam.0 as u32;
                    if vk == VK_ESCAPE.0 as u32 {
                        st.capturing_hotkey = false;
                        let txt = util::wide(&util::format_hotkey(st.hotkey_mods, st.hotkey_vk));
                        let _ = SetWindowTextW(hwnd, PCWSTR(txt.as_ptr()));
                        return LRESULT(0);
                    }
                    if vk == VK_BACK.0 as u32 {
                        st.hotkey_mods = MOD_ALT;
                        st.hotkey_vk = VK_F10;
                        st.capturing_hotkey = false;
                        let txt = util::wide(&util::format_hotkey(st.hotkey_mods, st.hotkey_vk));
                        let _ = SetWindowTextW(hwnd, PCWSTR(txt.as_ptr()));
                        return LRESULT(0);
                    }
                    if is_modifier_vk(vk) {
                        return LRESULT(0);
                    }

                    let mut mods = 0u32;
                    if (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0 {
                        mods |= MOD_CONTROL;
                    }
                    if (GetKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0 {
                        mods |= MOD_ALT;
                    }
                    if (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0 {
                        mods |= MOD_SHIFT;
                    }
                    if (GetKeyState(VK_LWIN.0 as i32) as u16 & 0x8000) != 0
                        || (GetKeyState(VK_RWIN.0 as i32) as u16 & 0x8000) != 0
                    {
                        mods |= MOD_WIN;
                    }

                    st.hotkey_mods = mods;
                    st.hotkey_vk = vk;
                    st.capturing_hotkey = false;
                    let txt = util::wide(&util::format_hotkey(st.hotkey_mods, st.hotkey_vk));
                    let _ = SetWindowTextW(hwnd, PCWSTR(txt.as_ptr()));
                    return LRESULT(0);
                }
                WM_KILLFOCUS => {
                    st.capturing_hotkey = false;
                    let txt = util::wide(&util::format_hotkey(st.hotkey_mods, st.hotkey_vk));
                    let _ = SetWindowTextW(hwnd, PCWSTR(txt.as_ptr()));
                }
                _ => {}
            }
        }

        CallWindowProcW(orig, hwnd, msg, wparam, lparam)
    }
}

fn is_modifier_vk(vk: u32) -> bool {
    let m = [
        VK_SHIFT.0 as u32,
        VK_LSHIFT.0 as u32,
        VK_RSHIFT.0 as u32,
        VK_CONTROL.0 as u32,
        VK_LCONTROL.0 as u32,
        VK_RCONTROL.0 as u32,
        VK_MENU.0 as u32,
        VK_LMENU.0 as u32,
        VK_RMENU.0 as u32,
        VK_LWIN.0 as u32,
        VK_RWIN.0 as u32,
    ];
    m.contains(&vk)
}

unsafe fn sync_audio_enabled(hwnd: HWND) {
    unsafe {
        let sys_on = get_check(hwnd, IDC_SYS_AUDIO);
        let mic_on = get_check(hwnd, IDC_MIC_AUDIO);
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_SYS_DEVICE) {
            let _ = EnableWindow(h, sys_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_MIC_DEVICE) {
            let _ = EnableWindow(h, mic_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_MIC_VOL) {
            let _ = EnableWindow(h, mic_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_MIC_GATE) {
            let _ = EnableWindow(h, mic_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_MIC_HIGHPASS) {
            let _ = EnableWindow(h, mic_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_MIC_MUTED) {
            let _ = EnableWindow(h, mic_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_SEPARATE_TRACKS) {
            let _ = EnableWindow(h, sys_on || mic_on);
        }
        if let Ok(vu) = GetDlgItem(Some(hwnd), IDC_VU_METER) {
            let _ = InvalidateRect(Some(vu), None, false);
        }
    }
}

unsafe fn sync_rate_control_enabled(hwnd: HWND) {
    unsafe {
        let is_cqp = combo_get_sel(hwnd, IDC_RATE_CONTROL) == 1;
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_QUALITY_LEVEL) {
            let _ = EnableWindow(h, is_cqp);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_BITRATE) {
            let _ = EnableWindow(h, !is_cqp);
        }
        for lbl_id in [IDC_LBL_BITRATE, IDC_LBL_QUALITY_LEVEL] {
            if let Ok(lbl) = GetDlgItem(Some(hwnd), lbl_id) {
                let _ = RedrawWindow(Some(lbl), None, None, RDW_INVALIDATE | RDW_ERASE);
            }
        }
    }
}

unsafe fn update_ram_estimate(hwnd: HWND, st: &SettingsState) {
    unsafe {
        let cfg = collect_config(hwnd, st);
        let est_mb = cfg.estimate_ram_mb();
        let text = if st.lang == LanguagePref::Fr {
            format!(
                "Estimation RAM max du buffer : ~{est_mb} Mo\n(Plus bas en VBR / bureau grâce au VFR idle skip)"
            )
        } else {
            format!(
                "Estimated peak buffer: ~{est_mb} MB RAM\n(Lower in VBR / idle desktop thanks to VFR skip)"
            )
        };
        set_text_id(hwnd, IDC_RAM_EST, &text);
    }
}

unsafe fn read_theme(hwnd: HWND) -> ThemePref {
    unsafe {
        match combo_get_sel(hwnd, IDC_THEME) {
            1 => ThemePref::Light,
            2 => ThemePref::Dark,
            _ => ThemePref::System,
        }
    }
}

unsafe fn read_language(hwnd: HWND) -> LanguagePref {
    unsafe {
        match combo_get_sel(hwnd, IDC_LANGUAGE) {
            1 => LanguagePref::En,
            _ => LanguagePref::Fr,
        }
    }
}

unsafe fn collect_config(hwnd: HWND, st: &SettingsState) -> Config {
    unsafe {
        let mut cfg = st.base_cfg.clone();
        cfg.hotkey_mods = st.hotkey_mods;
        cfg.hotkey_vk = st.hotkey_vk;

        if let Some(&secs) = st.replay_values.get(combo_get_sel(hwnd, IDC_REPLAY_LEN)) {
            cfg.replay_seconds = secs;
        }
        let mon_idx = combo_get_sel(hwnd, IDC_MONITOR);
        if mon_idx == 0 {
            cfg.follow_primary = true;
            cfg.monitor = 0;
        } else if let Some(m) = st.monitors.get(mon_idx - 1) {
            cfg.follow_primary = false;
            cfg.monitor = m.index as u32;
        } else {
            cfg.follow_primary = true;
            cfg.monitor = 0;
        }
        if let Some(&res) = st.res_values.get(combo_get_sel(hwnd, IDC_RESOLUTION)) {
            cfg.resolution = res;
        }
        if let Some(&fps) = st.fps_values.get(combo_get_sel(hwnd, IDC_FPS)) {
            cfg.fps = fps;
        }
        cfg.codec = match combo_get_sel(hwnd, IDC_CODEC) {
            1 => VideoCodecPref::Av1,
            2 => VideoCodecPref::Hevc,
            3 => VideoCodecPref::H264,
            _ => VideoCodecPref::Auto,
        };
        cfg.rate_control = match combo_get_sel(hwnd, IDC_RATE_CONTROL) {
            1 => RateControlMode::Quality,
            2 => RateControlMode::Cbr,
            _ => RateControlMode::Vbr,
        };
        if let Some(&br) = st.bitrate_values.get(combo_get_sel(hwnd, IDC_BITRATE)) {
            cfg.bitrate_mbps = br;
        }
        if let Some(&ql) = st
            .quality_values
            .get(combo_get_sel(hwnd, IDC_QUALITY_LEVEL))
        {
            cfg.quality_level = ql;
        }
        cfg.quality_preset = match combo_get_sel(hwnd, IDC_QUALITY_PRESET) {
            0 => QualityPreset::Performance,
            2 => QualityPreset::Quality,
            _ => QualityPreset::Balanced,
        };
        if let Some(&gop) = st.gop_values.get(combo_get_sel(hwnd, IDC_GOP)) {
            cfg.gop_seconds = gop;
        }
        cfg.capture_backend = match combo_get_sel(hwnd, IDC_BACKEND) {
            1 => CaptureBackendPref::Dxgi,
            2 => CaptureBackendPref::Wgc,
            _ => CaptureBackendPref::Auto,
        };
        cfg.ten_bit = get_check(hwnd, IDC_TEN_BIT);
        cfg.keep_stretched = get_check(hwnd, IDC_KEEP_STRETCHED);
        cfg.capture_cursor = get_check(hwnd, IDC_CURSOR);
        cfg.idle_frame_skip = get_check(hwnd, IDC_IDLE_SKIP);

        cfg.record_system_audio = get_check(hwnd, IDC_SYS_AUDIO);
        let sys_sel = combo_get_sel(hwnd, IDC_SYS_DEVICE);
        cfg.system_audio_device = if sys_sel == 0 {
            String::new()
        } else {
            st.output_devices
                .get(sys_sel - 1)
                .map(|d| d.id.clone())
                .unwrap_or_default()
        };

        cfg.record_mic = get_check(hwnd, IDC_MIC_AUDIO);
        let mic_sel = combo_get_sel(hwnd, IDC_MIC_DEVICE);
        cfg.mic_device = if mic_sel == 0 {
            String::new()
        } else {
            st.input_devices
                .get(mic_sel - 1)
                .map(|d| d.id.clone())
                .unwrap_or_default()
        };

        if let Some(&vol) = st.mic_vol_values.get(combo_get_sel(hwnd, IDC_MIC_VOL)) {
            cfg.mic_volume = vol;
        }
        if let Some(&gate_db) = st.mic_gate_values.get(combo_get_sel(hwnd, IDC_MIC_GATE)) {
            cfg.mic_noise_gate_db = gate_db;
        }
        cfg.mic_highpass = get_check(hwnd, IDC_MIC_HIGHPASS);
        cfg.mic_muted = get_check(hwnd, IDC_MIC_MUTED);
        cfg.separate_audio_tracks = get_check(hwnd, IDC_SEPARATE_TRACKS);

        let raw_dir = get_edit_text(hwnd, IDC_OUTPUT_DIR);
        let default_dir = util::default_videos_dir().to_string_lossy().into_owned();
        if raw_dir.trim().is_empty() || raw_dir.trim().eq_ignore_ascii_case(&default_dir) {
            cfg.output_dir = String::new();
        } else {
            cfg.output_dir = raw_dir.trim().to_string();
        }

        cfg.sort_by_game_folder = get_check(hwnd, IDC_SORT_GAME_FOLDERS);
        cfg.copy_to_clipboard = get_check(hwnd, IDC_COPY_CLIPBOARD);
        cfg.play_sound = get_check(hwnd, IDC_PLAY_SOUND);
        cfg.show_notification = get_check(hwnd, IDC_SHOW_NOTIF);

        cfg.games_only = get_check(hwnd, IDC_GAMES_ONLY);
        cfg.theme = read_theme(hwnd);
        cfg.language = read_language(hwnd);
        cfg.autostart = get_check(hwnd, IDC_AUTOSTART);
        cfg
    }
}

/// Open the modern Windows folder picker (`IFileOpenDialog` with `FOS_PICKFOLDERS`).
unsafe fn browse_folder(owner: HWND, lang: LanguagePref) -> Option<String> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        let title = if lang == LanguagePref::Fr {
            w!("Choisir le dossier de sortie des clips")
        } else {
            w!("Select Clips Output Folder")
        };
        dialog.SetTitle(title).ok()?;
        dialog.Show(Some(owner)).ok()?;
        let item = dialog.GetResult().ok()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const c_void));
        path
    }
}
