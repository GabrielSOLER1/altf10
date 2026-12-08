//! On-demand native Win32 4-tab bilingual (FR / EN) Settings window with Windows 11 Dark Mode
//! polish and a real-time 20 Hz microphone VU meter.
//! Zero RAM in background: the window, controls, timer, GDI fonts, and brushes are created only
//! when opened and completely destroyed in `WM_DESTROY` / `WM_NCDESTROY`.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush,
    DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW,
    EndPaint, EnumFontFamiliesExW, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD, FillRect, FrameRect, GetDC,
    HBRUSH, HDC, HFONT, HGDIOBJ, InvalidateRect, LOGFONTW, OPAQUE, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE, RedrawWindow, ReleaseDC, ScreenToClient,
    SelectObject, SetBkColor, SetBkMode, SetTextColor, TEXTMETRICW, TRANSPARENT,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{BST_CHECKED, BST_UNCHECKED, DRAWITEMSTRUCT};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, IsWindowEnabled, SetFocus, VK_BACK, VK_CONTROL, VK_ESCAPE,
    VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
    VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BN_CLICKED, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_OWNERDRAW,
    BS_PUSHBUTTON, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT, CB_SETCURSEL, CBN_SELCHANGE,
    CBS_DROPDOWNLIST, CallWindowProcW, CreateWindowExW, DLGC_WANTALLKEYS, DefWindowProcW,
    DestroyIcon, DestroyWindow, EN_CHANGE, ES_AUTOHSCROLL, GWLP_USERDATA, GWLP_WNDPROC,
    GetClientRect, GetDlgCtrlID, GetDlgItem, GetParent, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, HICON, HMENU, IDC_ARROW, IsWindow, KillTimer, LoadCursorW, MB_ICONERROR, MB_OK,
    MessageBoxW, PostMessageW, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_RESTORE,
    SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_APP, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORDLG, WM_CTLCOLOREDIT,
    WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DESTROY, WM_DPICHANGED, WM_DRAWITEM, WM_ERASEBKGND,
    WM_GETDLGCODE, WM_KEYDOWN, WM_KILLFOCUS, WM_NCDESTROY, WM_PAINT, WM_SETFONT, WM_SETICON,
    WM_SYSKEYDOWN, WM_TIMER, WNDCLASSEXW, WNDPROC, WS_BORDER, WS_CAPTION, WS_CHILD,
    WS_CLIPCHILDREN, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{PCWSTR, w};

use crate::config::{
    CaptureBackendPref, Config, LanguagePref, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN,
    QualityPreset, RateControlMode, ThemePref, VK_F10, VideoCodecPref,
};
use crate::trim::{self, Mp4Info};
use crate::types::{AudioDeviceInfo, MonitorInfo};
use crate::util::{self, BUILD_GIT_SHA, TrayIconState, UpdateCheckResult};

const SETTINGS_CLASS: PCWSTR = w!("altf10.SettingsWindow");
const VU_METER_CLASS: PCWSTR = w!("altf10.VuMeter");

const CLIENT_W: i32 = 560;
const CLIENT_H: i32 = 540;

const TIMER_VU: usize = 1;
const WM_SETTINGS_UPDATE_RESULT: u32 = WM_APP + 30;
const WM_SETTINGS_UPDATE_DOWNLOAD_DONE: u32 = WM_APP + 31;

// Standard Win32 STATIC control style bits (`WinUser.h`)
const SS_NOPREFIX: u32 = 0x0080;
const SS_ENDELLIPSIS: u32 = 0x4000;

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
static CLASSES_REGISTERED: OnceLock<()> = OnceLock::new();

#[inline]
fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

struct ThemeColors {
    bg: COLORREF,
    input_bg: COLORREF,
    banner_bg: COLORREF,
    text: COLORREF,
    accent: COLORREF,
    muted: COLORREF,
    bg_brush: HBRUSH,
    input_brush: HBRUSH,
    banner_brush: HBRUSH,
    tab_active_brush: HBRUSH,
    tab_inactive_brush: HBRUSH,
    accent_brush: HBRUSH,
    divider_brush: HBRUSH,
    vu_track_brush: HBRUSH,
    vu_border_brush: HBRUSH,
    vu_green_brush: HBRUSH,
    vu_amber_brush: HBRUSH,
    vu_red_brush: HBRUSH,
    vu_gate_brush: HBRUSH,
}

impl ThemeColors {
    fn new(dark: bool) -> Self {
        let (
            bg,
            input_bg,
            banner_bg,
            tab_active_bg,
            tab_inactive_bg,
            divider,
            vu_track,
            vu_border,
            text,
            accent,
            muted,
        ) = if dark {
            (
                rgb(24, 24, 28),
                rgb(36, 36, 44),
                rgb(33, 35, 48),
                rgb(42, 44, 58),
                rgb(29, 30, 38),
                rgb(52, 54, 68),
                rgb(30, 32, 42),
                rgb(64, 68, 86),
                rgb(240, 241, 246),
                rgb(129, 140, 248),
                rgb(148, 156, 170),
            )
        } else {
            (
                rgb(245, 246, 250),
                rgb(255, 255, 255),
                rgb(233, 237, 248),
                rgb(255, 255, 255),
                rgb(235, 238, 246),
                rgb(214, 218, 230),
                rgb(228, 232, 242),
                rgb(196, 202, 218),
                rgb(24, 24, 28),
                rgb(79, 70, 229),
                rgb(100, 116, 139),
            )
        };
        unsafe {
            Self {
                bg,
                input_bg,
                banner_bg,
                text,
                accent,
                muted,
                bg_brush: CreateSolidBrush(bg),
                input_brush: CreateSolidBrush(input_bg),
                banner_brush: CreateSolidBrush(banner_bg),
                tab_active_brush: CreateSolidBrush(tab_active_bg),
                tab_inactive_brush: CreateSolidBrush(tab_inactive_bg),
                accent_brush: CreateSolidBrush(accent),
                divider_brush: CreateSolidBrush(divider),
                vu_track_brush: CreateSolidBrush(vu_track),
                vu_border_brush: CreateSolidBrush(vu_border),
                vu_green_brush: CreateSolidBrush(rgb(34, 197, 94)),
                vu_amber_brush: CreateSolidBrush(rgb(245, 158, 11)),
                vu_red_brush: CreateSolidBrush(rgb(239, 68, 68)),
                vu_gate_brush: CreateSolidBrush(if dark {
                    rgb(255, 245, 200)
                } else {
                    rgb(217, 119, 6)
                }),
            }
        }
    }
}

impl Drop for ThemeColors {
    fn drop(&mut self) {
        unsafe {
            for brush in [
                self.bg_brush,
                self.input_brush,
                self.banner_brush,
                self.tab_active_brush,
                self.tab_inactive_brush,
                self.accent_brush,
                self.divider_brush,
                self.vu_track_brush,
                self.vu_border_brush,
                self.vu_green_brush,
                self.vu_amber_brush,
                self.vu_red_brush,
                self.vu_gate_brush,
            ] {
                if !brush.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(brush.0));
                }
            }
        }
    }
}

struct SettingsState {
    owner: HWND,
    base_cfg: Config,
    live_status: String,
    mic_level: Arc<AtomicU32>,
    vu_smoothed: f32,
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
    colors: ThemeColors,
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

/// Prefer `"Segoe UI Variable Text"` on Windows 11, falling back cleanly to `"Segoe UI"` on Windows 10.
fn preferred_ui_font_face() -> PCWSTR {
    static USE_SEGOE_VARIABLE: OnceLock<bool> = OnceLock::new();
    let use_var = *USE_SEGOE_VARIABLE.get_or_init(|| unsafe {
        let hdc = GetDC(None);
        if hdc.is_invalid() {
            return false;
        }
        let mut lf = LOGFONTW {
            lfCharSet: DEFAULT_CHARSET,
            ..Default::default()
        };
        util::copy_wide_trunc(&mut lf.lfFaceName, "Segoe UI Variable Text");
        let mut found = false;
        unsafe extern "system" fn enum_cb(
            _lf: *const LOGFONTW,
            _tm: *const TEXTMETRICW,
            _font_type: u32,
            lparam: LPARAM,
        ) -> i32 {
            let flag = lparam.0 as *mut bool;
            if !flag.is_null() {
                unsafe {
                    *flag = true;
                }
            }
            0
        }
        let _ = EnumFontFamiliesExW(
            hdc,
            &lf,
            Some(enum_cb),
            LPARAM(&mut found as *mut bool as isize),
            0,
        );
        let _ = ReleaseDC(None, hdc);
        found
    });

    if use_var {
        w!("Segoe UI Variable Text")
    } else {
        w!("Segoe UI")
    }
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
        let s = |px: i32| -> i32 { (px * dpi + 48) / 96 };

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

        let mut state = Box::new(SettingsState {
            owner,
            hotkey_mods: current.hotkey_mods,
            hotkey_vk: current.hotkey_vk,
            capturing_hotkey: false,
            orig_hotkey_proc: None,
            base_cfg: current,
            live_status,
            mic_level,
            vu_smoothed: 0.0,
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
            colors: ThemeColors::new(dark),
        });

        build_controls(hwnd, hinstance, &mut state, dpi);
        apply_control_themes(hwnd, dark);

        let ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        ACTIVE_SETTINGS_HWND.store(hwnd.0 as isize, Ordering::Relaxed);

        if let Some(st) = ptr.as_mut() {
            sync_audio_enabled(hwnd);
            sync_rate_control_enabled(hwnd);
            switch_tab(hwnd, st, 0);
            update_ram_estimate(hwnd, st);
        }

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

unsafe fn build_controls(hwnd: HWND, hinst: HINSTANCE, st: &mut SettingsState, dpi: i32) {
    unsafe {
        let s = |px: i32| -> i32 { (px * dpi + 48) / 96 };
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
        create_static(
            hwnd,
            hinst,
            &st.live_status,
            pad_x + 8,
            15,
            content_w - 16,
            20,
            IDC_STATUS_BANNER,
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
                    if fr { "75 (Défaut)".to_string() } else { "75 (Default)".to_string() }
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
                    if fr { "2s (Recommandé)".to_string() } else { "2s (Recommended)".to_string() }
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

unsafe fn rebuild_combo(
    parent: HWND,
    id: i32,
    preserve_sel: bool,
    fill: impl FnOnce(HWND),
) {
    unsafe {
        let Ok(cb) = GetDlgItem(Some(parent), id) else {
            return;
        };
        let prev = if preserve_sel {
            combo_get_sel(parent, id)
        } else {
            0
        };
        SendMessageW(cb, CB_RESETCONTENT, Some(WPARAM(0)), Some(LPARAM(0)));
        fill(cb);
        if preserve_sel {
            SendMessageW(cb, CB_SETCURSEL, Some(WPARAM(prev)), Some(LPARAM(0)));
        }
    }
}

/// Toggle visibility of each tab's child controls and manage the 20 Hz VU meter timer cleanly.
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

        // Run the 20 Hz VU meter timer ONLY while Tab 1 (Audio) is visible.
        if st.active_tab == 1 {
            SetTimer(Some(hwnd), TIMER_VU, 50, None);
        } else {
            let _ = KillTimer(Some(hwnd), TIMER_VU);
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

/// Apply Windows 11 native dark/light control theming to every interactive child control.
unsafe fn apply_control_themes(hwnd: HWND, dark: bool) {
    unsafe {
        for &id in COMBO_IDS {
            if let Ok(ctrl) = GetDlgItem(Some(hwnd), id) {
                util::apply_control_theme(ctrl, dark, true);
            }
        }
        for &id in EXPLORER_IDS {
            if let Ok(ctrl) = GetDlgItem(Some(hwnd), id) {
                util::apply_control_theme(ctrl, dark, false);
            }
        }
    }
}

unsafe fn apply_live_theme(hwnd: HWND, st: &mut SettingsState, theme: ThemePref) {
    let dark = util::effective_dark_mode(theme);
    util::apply_window_theme(hwnd, theme);
    st.colors = ThemeColors::new(dark);
    unsafe {
        apply_control_themes(hwnd, dark);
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
                    FillRect(hdc, &rc, st.colors.bg_brush);

                    let dpi = st.dpi;
                    let s = |px: i32| -> i32 { (px * dpi + 48) / 96 };

                    // Top live status banner surface
                    let banner_rc = RECT {
                        left: s(18),
                        top: s(10),
                        right: s(CLIENT_W - 18),
                        bottom: s(40),
                    };
                    FillRect(hdc, &banner_rc, st.colors.banner_brush);

                    // 1px divider below tab bar
                    let tab_div_rc = RECT {
                        left: s(18),
                        top: s(82),
                        right: s(CLIENT_W - 18),
                        bottom: s(82) + 1,
                    };
                    FillRect(hdc, &tab_div_rc, st.colors.divider_brush);

                    // 1px divider above bottom action bar
                    let bot_div_rc = RECT {
                        left: s(18),
                        top: s(490),
                        right: s(CLIENT_W - 18),
                        bottom: s(490) + 1,
                    };
                    FillRect(hdc, &bot_div_rc, st.colors.divider_brush);
                    return LRESULT(1);
                }
            }
            WM_DRAWITEM => {
                if let Some(st) = ptr.as_ref() {
                    let dis = &*(lparam.0 as *const DRAWITEMSTRUCT);
                    let id = dis.CtlID as i32;
                    if let Some(tab_idx) = TAB_BUTTON_IDS.iter().position(|&tid| tid == id) {
                        draw_tab_button(st, dis, tab_idx == st.active_tab);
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
                        SetTextColor(hdc, st.colors.text);
                        SetBkColor(hdc, st.colors.banner_bg);
                        SetBkMode(hdc, OPAQUE);
                        return LRESULT(st.colors.banner_brush.0 as isize);
                    }

                    let color = match id {
                        IDC_RAM_EST | IDC_LBL_VU_METER | IDC_HDR_UPDATES => st.colors.accent,
                        IDC_HINT_HOTKEY
                        | IDC_VU_HINT
                        | IDC_GAMES_ONLY_HINT
                        | IDC_UPDATE_STATUS => st.colors.muted,
                        IDC_LBL_BITRATE => {
                            if is_ctrl_enabled(hwnd, IDC_BITRATE) {
                                st.colors.text
                            } else {
                                st.colors.muted
                            }
                        }
                        IDC_LBL_QUALITY_LEVEL => {
                            if is_ctrl_enabled(hwnd, IDC_QUALITY_LEVEL) {
                                st.colors.text
                            } else {
                                st.colors.muted
                            }
                        }
                        _ => st.colors.text,
                    };
                    SetTextColor(hdc, color);
                    SetBkColor(hdc, st.colors.bg);
                    SetBkMode(hdc, TRANSPARENT);
                    return LRESULT(st.colors.bg_brush.0 as isize);
                }
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
                if let Some(st) = ptr.as_ref() {
                    let hdc = HDC(wparam.0 as *mut c_void);
                    SetTextColor(hdc, st.colors.text);
                    SetBkColor(hdc, st.colors.input_bg);
                    return LRESULT(st.colors.input_brush.0 as isize);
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
                let res_ptr = lparam.0 as *mut UpdateCheckResult;
                if !res_ptr.is_null() {
                    let outcome = Box::from_raw(res_ptr);
                    if let Some(st) = ptr.as_mut() {
                        handle_settings_update_result(hwnd, st, *outcome);
                    }
                }
                return LRESULT(0);
            }
            WM_SETTINGS_UPDATE_DOWNLOAD_DONE => {
                let res_ptr = lparam.0 as *mut Result<PathBuf, String>;
                if !res_ptr.is_null() {
                    let outcome = Box::from_raw(res_ptr);
                    if let Some(st) = ptr.as_mut() {
                        handle_settings_update_download_done(hwnd, st, *outcome);
                    }
                }
                return LRESULT(0);
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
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
                        (IDC_BROWSE, BN_CLICKED) => {
                            if let Some(picked) = browse_folder(hwnd, st.lang) {
                                set_text_id(hwnd, IDC_OUTPUT_DIR, &picked);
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
                            let theme = read_theme(hwnd);
                            apply_live_theme(hwnd, st, theme);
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
                        (IDC_SAVE, BN_CLICKED) => {
                            let new_cfg = collect_config(hwnd, st);
                            (st.on_apply)(new_cfg);
                            let _ = DestroyWindow(hwnd);
                            return LRESULT(0);
                        }
                        (IDC_CANCEL, BN_CLICKED) => {
                            let _ = DestroyWindow(hwnd);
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
                let _ = KillTimer(Some(hwnd), TIMER_VU);
                return LRESULT(0);
            }
            WM_NCDESTROY => {
                ACTIVE_SETTINGS_HWND.store(0, Ordering::Relaxed);
                if !ptr.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ptr));
                }
                return LRESULT(0);
            }
            _ => {}
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

/// Paint one of the 4 custom-themed Dark/Light tab buttons (`BS_OWNERDRAW`) with an indigo accent underline.
unsafe fn draw_tab_button(st: &SettingsState, dis: &DRAWITEMSTRUCT, active: bool) {
    unsafe {
        let hdc = dis.hDC;
        let rc = dis.rcItem;

        FillRect(
            hdc,
            &rc,
            if active {
                st.colors.tab_active_brush
            } else {
                st.colors.tab_inactive_brush
            },
        );

        if active {
            let accent_h = ((2 * st.dpi + 48) / 96).max(2);
            let bar = RECT {
                left: rc.left,
                top: rc.bottom - accent_h,
                right: rc.right,
                bottom: rc.bottom,
            };
            FillRect(hdc, &bar, st.colors.accent_brush);
        } else {
            FrameRect(hdc, &rc, st.colors.divider_brush);
        }

        let mut text_buf = [0u16; 64];
        let len = GetWindowTextW(dis.hwndItem, &mut text_buf);
        if len > 0 {
            let prev_font = SelectObject(
                hdc,
                HGDIOBJ(if active { st.font_bold.0 } else { st.font_ui.0 }),
            );
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, if active { st.colors.text } else { st.colors.muted });
            let mut text_rc = rc;
            let _ = DrawTextW(
                hdc,
                &mut text_buf[..len as usize],
                &mut text_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            let _ = SelectObject(hdc, prev_font);
        }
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
                        FillRect(hdc, &rc, st.colors.vu_track_brush);

                        let pad = 2;
                        let inner_w = (rc.right - rc.left - pad * 2).max(0);
                        let level = st.vu_smoothed.clamp(0.0, 1.0);
                        let fill_w = ((inner_w as f32) * level).round() as i32;

                        if fill_w > 0 {
                            let green_end = ((inner_w as f32) * 0.65).round() as i32;
                            let amber_end = ((inner_w as f32) * 0.85).round() as i32;
                            let left = rc.left + pad;
                            let top = rc.top + pad;
                            let bottom = (rc.bottom - pad).max(top);

                            let g_w = fill_w.min(green_end);
                            if g_w > 0 {
                                let g_rc = RECT {
                                    left,
                                    top,
                                    right: left + g_w,
                                    bottom,
                                };
                                FillRect(hdc, &g_rc, st.colors.vu_green_brush);
                            }

                            if fill_w > green_end {
                                let a_end = fill_w.min(amber_end);
                                let a_rc = RECT {
                                    left: left + green_end,
                                    top,
                                    right: left + a_end,
                                    bottom,
                                };
                                FillRect(hdc, &a_rc, st.colors.vu_amber_brush);
                            }

                            if fill_w > amber_end {
                                let r_rc = RECT {
                                    left: left + amber_end,
                                    top,
                                    right: left + fill_w,
                                    bottom,
                                };
                                FillRect(hdc, &r_rc, st.colors.vu_red_brush);
                            }
                        }

                        // Draw crisp 2 px vertical threshold marker when Noise Gate is active.
                        // `audio::compute_mic_vu_level` maps linear RMS `r` via `db = 20 * log10(r)`
                        // onto `[-54 dB .. 0 dB] -> [0.0 .. 1.0]`.
                        if st.selected_gate_db > -60 && inner_w > 2 {
                            const VU_MIN_DB: f32 = -54.0;
                            let rms_thresh = 10.0f32.powf(st.selected_gate_db as f32 / 20.0);
                            let db = 20.0 * rms_thresh.log10();
                            let norm = ((db - VU_MIN_DB) / (-VU_MIN_DB)).clamp(0.0, 1.0);
                            let marker_w = 2;
                            let x = rc.left + pad + ((inner_w as f32) * norm).round() as i32;
                            let x_clamped = x.clamp(rc.left + pad, rc.right - pad - marker_w);
                            let marker_rc = RECT {
                                left: x_clamped,
                                top: rc.top + 1,
                                right: x_clamped + marker_w,
                                bottom: (rc.bottom - 1).max(rc.top + 1),
                            };
                            FillRect(hdc, &marker_rc, st.colors.vu_gate_brush);
                        }

                        FrameRect(hdc, &rc, st.colors.vu_border_brush);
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
    let res = thread::Builder::new()
        .name("altf10-settings-update".to_string())
        .spawn(move || {
            let outcome = util::check_for_updates();
            let target = HWND(hwnd_raw as *mut c_void);
            unsafe {
                if IsWindow(Some(target)).as_bool() {
                    let raw = Box::into_raw(Box::new(outcome));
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
                if fr { "Vérifier les mises à jour" } else { "Check for updates" },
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
            if fr { "Vérifier les mises à jour" } else { "Check for updates" },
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
                    if fr { "Installer la mise à jour" } else { "Install update" },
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
            if fr { "Téléchargement..." } else { "Downloading..." },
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
    let res = thread::Builder::new()
        .name("altf10-settings-dl".to_string())
        .spawn(move || {
            let outcome = util::download_update_binary();
            let target = HWND(hwnd_raw as *mut c_void);
            unsafe {
                if IsWindow(Some(target)).as_bool() {
                    let raw = Box::into_raw(Box::new(outcome));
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
                if fr { "Installer la mise à jour" } else { "Install update" },
            );
        }
    }
}

unsafe fn handle_settings_update_download_done(
    hwnd: HWND,
    st: &mut SettingsState,
    outcome: Result<PathBuf, String>,
) {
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
                    let _ = DestroyWindow(hwnd);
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
                        if fr { "Installer la mise à jour" } else { "Install update" },
                    );
                    let msg = if fr {
                        format!("Échec de l'installation : {err}")
                    } else {
                        format!("Install failed: {err}")
                    };
                    set_text_id(hwnd, IDC_UPDATE_STATUS, &msg);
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
                    if fr { "Installer la mise à jour" } else { "Install update" },
                );
                let msg = if fr {
                    format!("Échec du téléchargement : {err}")
                } else {
                    format!("Download failed: {err}")
                };
                set_text_id(hwnd, IDC_UPDATE_STATUS, &msg);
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

unsafe fn is_ctrl_enabled(parent: HWND, id: i32) -> bool {
    unsafe {
        GetDlgItem(Some(parent), id)
            .map(|h| IsWindowEnabled(h).as_bool())
            .unwrap_or(true)
    }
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

// --- Win32 Child Control Helpers ---

unsafe fn set_ctrl_font(hwnd: HWND, font: HFONT) {
    unsafe {
        SendMessageW(
            hwnd,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
    }
}

unsafe fn set_text_id(parent: HWND, id: i32, text: &str) {
    unsafe {
        if let Ok(ctrl) = GetDlgItem(Some(parent), id) {
            let w = util::wide(text);
            let _ = SetWindowTextW(ctrl, PCWSTR(w.as_ptr()));
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn create_ownerdraw_tab(
    parent: HWND,
    hinst: HINSTANCE,
    text: &str,
    x: i32,
    y: i32,
    w_px: i32,
    h_px: i32,
    id: i32,
    font: HFONT,
    s: impl Fn(i32) -> i32,
) -> HWND {
    unsafe {
        let txt = util::wide(text);
        let style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            PCWSTR(txt.as_ptr()),
            style,
            s(x),
            s(y),
            s(w_px),
            s(h_px),
            Some(parent),
            Some(HMENU(id as isize as *mut c_void)),
            Some(hinst),
            None,
        )
        .unwrap_or_default();
        set_ctrl_font(h, font);
        h
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn create_static(
    parent: HWND,
    hinst: HINSTANCE,
    text: &str,
    x: i32,
    y: i32,
    w_px: i32,
    h_px: i32,
    id: i32,
    font: HFONT,
    s: impl Fn(i32) -> i32,
) -> HWND {
    unsafe {
        let txt = util::wide(text);
        let mut style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(SS_NOPREFIX);
        if id == IDC_STATUS_BANNER || id == IDC_TRIM_FILENAME {
            style |= WINDOW_STYLE(SS_ENDELLIPSIS);
        }
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            PCWSTR(txt.as_ptr()),
            style,
            s(x),
            s(y),
            s(w_px),
            s(h_px),
            Some(parent),
            Some(HMENU(id as isize as *mut c_void)),
            Some(hinst),
            None,
        )
        .unwrap_or_default();
        set_ctrl_font(h, font);
        h
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn create_combo(
    parent: HWND,
    hinst: HINSTANCE,
    x: i32,
    y: i32,
    w_px: i32,
    h_px: i32,
    id: i32,
    font: HFONT,
    s: impl Fn(i32) -> i32,
) -> HWND {
    unsafe {
        let style = WS_CHILD
            | WS_VISIBLE
            | WS_TABSTOP
            | WS_VSCROLL
            | WINDOW_STYLE(CBS_DROPDOWNLIST as u32);
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("COMBOBOX"),
            PCWSTR::null(),
            style,
            s(x),
            s(y),
            s(w_px),
            s(h_px),
            Some(parent),
            Some(HMENU(id as isize as *mut c_void)),
            Some(hinst),
            None,
        )
        .unwrap_or_default();
        set_ctrl_font(h, font);
        h
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn create_checkbox(
    parent: HWND,
    hinst: HINSTANCE,
    text: &str,
    x: i32,
    y: i32,
    w_px: i32,
    h_px: i32,
    id: i32,
    font: HFONT,
    s: impl Fn(i32) -> i32,
) -> HWND {
    unsafe {
        let txt = util::wide(text);
        let style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32);
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            PCWSTR(txt.as_ptr()),
            style,
            s(x),
            s(y),
            s(w_px),
            s(h_px),
            Some(parent),
            Some(HMENU(id as isize as *mut c_void)),
            Some(hinst),
            None,
        )
        .unwrap_or_default();
        set_ctrl_font(h, font);
        h
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn create_button(
    parent: HWND,
    hinst: HINSTANCE,
    text: &str,
    x: i32,
    y: i32,
    w_px: i32,
    h_px: i32,
    id: i32,
    btn_style: i32,
    font: HFONT,
    s: impl Fn(i32) -> i32,
) -> HWND {
    unsafe {
        let txt = util::wide(text);
        let style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(btn_style as u32);
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            PCWSTR(txt.as_ptr()),
            style,
            s(x),
            s(y),
            s(w_px),
            s(h_px),
            Some(parent),
            Some(HMENU(id as isize as *mut c_void)),
            Some(hinst),
            None,
        )
        .unwrap_or_default();
        set_ctrl_font(h, font);
        h
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn create_edit(
    parent: HWND,
    hinst: HINSTANCE,
    text: &str,
    x: i32,
    y: i32,
    w_px: i32,
    h_px: i32,
    id: i32,
    font: HFONT,
    s: impl Fn(i32) -> i32,
) -> HWND {
    unsafe {
        let txt = util::wide(text);
        let style =
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            PCWSTR(txt.as_ptr()),
            style,
            s(x),
            s(y),
            s(w_px),
            s(h_px),
            Some(parent),
            Some(HMENU(id as isize as *mut c_void)),
            Some(hinst),
            None,
        )
        .unwrap_or_default();
        set_ctrl_font(h, font);
        h
    }
}

unsafe fn combo_add(cb: HWND, text: &str) {
    unsafe {
        let w = util::wide(text);
        SendMessageW(
            cb,
            CB_ADDSTRING,
            Some(WPARAM(0)),
            Some(LPARAM(w.as_ptr() as isize)),
        );
    }
}

unsafe fn combo_set_sel_id(parent: HWND, id: i32, idx: usize) {
    unsafe {
        if let Ok(cb) = GetDlgItem(Some(parent), id) {
            SendMessageW(cb, CB_SETCURSEL, Some(WPARAM(idx)), Some(LPARAM(0)));
        }
    }
}

unsafe fn combo_get_sel(parent: HWND, id: i32) -> usize {
    unsafe {
        let Ok(cb) = GetDlgItem(Some(parent), id) else {
            return 0;
        };
        let res = SendMessageW(cb, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
        if res < 0 { 0 } else { res as usize }
    }
}

unsafe fn set_check_id(parent: HWND, id: i32, checked: bool) {
    unsafe {
        if let Ok(chk) = GetDlgItem(Some(parent), id) {
            let val = if checked {
                BST_CHECKED.0 as usize
            } else {
                BST_UNCHECKED.0 as usize
            };
            SendMessageW(chk, BM_SETCHECK, Some(WPARAM(val)), Some(LPARAM(0)));
        }
    }
}

unsafe fn get_check(parent: HWND, id: i32) -> bool {
    unsafe {
        let Ok(chk) = GetDlgItem(Some(parent), id) else {
            return false;
        };
        SendMessageW(chk, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0
            == BST_CHECKED.0 as isize
    }
}

unsafe fn get_edit_text(parent: HWND, id: i32) -> String {
    unsafe {
        let Ok(ed) = GetDlgItem(Some(parent), id) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let len = GetWindowTextW(ed, &mut buf);
        if len <= 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..len as usize])
        }
    }
}

unsafe fn create_ui_fonts(dpi: i32) -> (HFONT, HFONT) {
    let s = |px: i32| -> i32 { (px * dpi + 48) / 96 };
    let font_face = preferred_ui_font_face();
    unsafe {
        let font_ui = CreateFontW(
            -s(13),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 as u32) | (FF_DONTCARE.0 as u32),
            font_face,
        );
        let font_bold = CreateFontW(
            -s(13),
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (DEFAULT_PITCH.0 as u32) | (FF_DONTCARE.0 as u32),
            font_face,
        );
        (font_ui, font_bold)
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn rescale_children_for_dpi(
    parent: HWND,
    old_dpi: i32,
    new_dpi: i32,
    ids: &[i32],
    bold_ids: &[i32],
    combo_ids: &[i32],
    font_ui: HFONT,
    font_bold: HFONT,
) {
    let rescale = |v: i32| -> i32 { (v * new_dpi + old_dpi / 2) / old_dpi };
    let combo_drop_h = (220 * new_dpi + 48) / 96;
    unsafe {
        for &id in ids {
            let Ok(ctrl) = GetDlgItem(Some(parent), id) else {
                continue;
            };
            let mut wr = RECT::default();
            if GetWindowRect(ctrl, &mut wr).is_ok() {
                let mut tl = POINT {
                    x: wr.left,
                    y: wr.top,
                };
                let mut br = POINT {
                    x: wr.right,
                    y: wr.bottom,
                };
                let _ = ScreenToClient(parent, &mut tl);
                let _ = ScreenToClient(parent, &mut br);
                let x = rescale(tl.x);
                let y = rescale(tl.y);
                let w = rescale(br.x - tl.x).max(1);
                let h = if combo_ids.contains(&id) {
                    combo_drop_h
                } else {
                    rescale(br.y - tl.y).max(1)
                };
                let _ = SetWindowPos(
                    ctrl,
                    None,
                    x,
                    y,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let font = if bold_ids.contains(&id) {
                font_bold
            } else {
                font_ui
            };
            set_ctrl_font(ctrl, font);
        }
    }
}

// =============================================================================
// On-demand Lossless Trim Mini-Window (`U4`) — 0 MB RAM when closed
// =============================================================================

const TRIM_CLASS: PCWSTR = w!("altf10.TrimWindow");
const TRIM_W: i32 = 460;
const TRIM_H: i32 = 312;

const IDC_TRIM_FILENAME: i32 = 3001;
const IDC_TRIM_META: i32 = 3002;
const IDC_TRIM_LBL_START: i32 = 3003;
const IDC_TRIM_START: i32 = 3004;
const IDC_TRIM_LBL_END: i32 = 3005;
const IDC_TRIM_END: i32 = 3006;
const IDC_TRIM_PRESET_15: i32 = 3007;
const IDC_TRIM_PRESET_30: i32 = 3008;
const IDC_TRIM_PRESET_60: i32 = 3009;
const IDC_TRIM_ESTIMATE: i32 = 3010;
const IDC_TRIM_CLIPBOARD: i32 = 3011;
const IDC_TRIM_STATUS: i32 = 3012;
const IDC_TRIM_REVEAL: i32 = 3013;
const IDC_TRIM_CANCEL: i32 = 3014;
const IDC_TRIM_EXPORT: i32 = 3015;

const TRIM_ALL_IDS: &[i32] = &[
    IDC_TRIM_FILENAME,
    IDC_TRIM_META,
    IDC_TRIM_LBL_START,
    IDC_TRIM_START,
    IDC_TRIM_LBL_END,
    IDC_TRIM_END,
    IDC_TRIM_PRESET_15,
    IDC_TRIM_PRESET_30,
    IDC_TRIM_PRESET_60,
    IDC_TRIM_ESTIMATE,
    IDC_TRIM_CLIPBOARD,
    IDC_TRIM_STATUS,
    IDC_TRIM_REVEAL,
    IDC_TRIM_CANCEL,
    IDC_TRIM_EXPORT,
];

const TRIM_BOLD_IDS: &[i32] = &[IDC_TRIM_FILENAME, IDC_TRIM_ESTIMATE, IDC_TRIM_EXPORT];

const TRIM_EXPLORER_IDS: &[i32] = &[
    IDC_TRIM_START,
    IDC_TRIM_END,
    IDC_TRIM_PRESET_15,
    IDC_TRIM_PRESET_30,
    IDC_TRIM_PRESET_60,
    IDC_TRIM_CLIPBOARD,
    IDC_TRIM_REVEAL,
    IDC_TRIM_CANCEL,
    IDC_TRIM_EXPORT,
];

static ACTIVE_TRIM_HWND: AtomicIsize = AtomicIsize::new(0);
static TRIM_CLASS_REGISTERED: OnceLock<()> = OnceLock::new();

struct TrimState {
    clip_path: PathBuf,
    info: Mp4Info,
    lang: LanguagePref,
    dpi: i32,
    last_exported: Option<PathBuf>,
    font_ui: HFONT,
    font_bold: HFONT,
    icon: HICON,
    colors: ThemeColors,
}

impl Drop for TrimState {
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

/// Open the on-demand Lossless Trim mini-window for `clip_path`.
/// Single-instance; all GDI handles and state are freed immediately in `WM_NCDESTROY` (0 MB RAM when closed).
///
/// # Safety
/// Must be called from the UI thread with a valid `owner` `HWND`.
pub unsafe fn open_trim_dialog(
    owner: HWND,
    clip_path: PathBuf,
    theme: ThemePref,
    language: LanguagePref,
    default_copy_clipboard: bool,
) {
    let fr = language == LanguagePref::Fr;

    unsafe {
        let existing = ACTIVE_TRIM_HWND.load(Ordering::Relaxed);
        if existing != 0 {
            let hwnd = HWND(existing as *mut c_void);
            if IsWindow(Some(hwnd)).as_bool() {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrimState;
                if let Some(st) = ptr.as_ref()
                    && st.clip_path == clip_path
                {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                    return;
                }
                let _ = DestroyWindow(hwnd);
            }
            ACTIVE_TRIM_HWND.store(0, Ordering::Relaxed);
        }

        let info = match trim::probe_mp4(&clip_path) {
            Ok(info) => info,
            Err(e) => {
                let title = if fr {
                    util::wide("Découpe impossible")
                } else {
                    util::wide("Cannot trim clip")
                };
                let body = if fr {
                    util::wide(&format!("Impossible d'ouvrir le clip pour la découpe :\n{e}"))
                } else {
                    util::wide(&format!("Could not inspect clip for trimming:\n{e}"))
                };
                MessageBoxW(
                    Some(owner),
                    PCWSTR(body.as_ptr()),
                    PCWSTR(title.as_ptr()),
                    MB_OK | MB_ICONERROR,
                );
                return;
            }
        };

        let hinstance = HINSTANCE(GetModuleHandleW(None).unwrap_or_default().0);
        TRIM_CLASS_REGISTERED.get_or_init(|| {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(trim_wnd_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: TRIM_CLASS,
                ..Default::default()
            };
            RegisterClassExW(&wc);
        });

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
        let ex_style = WINDOW_EX_STYLE(0);
        let title_w = if fr {
            w!("altf10 — Découper le clip")
        } else {
            w!("altf10 — Trim clip")
        };

        let Ok(hwnd) = CreateWindowExW(
            ex_style,
            TRIM_CLASS,
            title_w,
            style,
            0,
            0,
            TRIM_W,
            TRIM_H,
            Some(owner),
            None,
            Some(hinstance),
            None,
        ) else {
            return;
        };

        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let s = |px: i32| -> i32 { (px * dpi + 48) / 96 };

        let mut rect = RECT {
            left: 0,
            top: 0,
            right: s(TRIM_W),
            bottom: s(TRIM_H),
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

        let dark = util::effective_dark_mode(theme);
        util::apply_window_theme(hwnd, theme);

        let pad_x = 18;
        let content_w = TRIM_W - pad_x * 2; // 424 px
        let fname = clip_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("clip.mp4")
            .to_string();
        let meta_text = format!(
            "{}x{} • {} ({:.1} s) • {}",
            info.video_width,
            info.video_height,
            format_mmss_tenths(info.duration_secs),
            info.duration_secs,
            format_bytes_human(info.file_size_bytes, fr),
        );

        create_static(
            hwnd,
            hinstance,
            &fname,
            pad_x,
            14,
            content_w,
            20,
            IDC_TRIM_FILENAME,
            font_bold,
            s,
        );
        create_static(
            hwnd,
            hinstance,
            &meta_text,
            pad_x,
            36,
            content_w,
            20,
            IDC_TRIM_META,
            font_ui,
            s,
        );

        let start_str = "0.0".to_string();
        let end_str = format!("{:.1}", info.duration_secs);

        create_static(
            hwnd,
            hinstance,
            if fr { "Début (s)" } else { "Start (s)" },
            pad_x,
            71,
            76,
            20,
            IDC_TRIM_LBL_START,
            font_ui,
            s,
        );
        create_edit(
            hwnd,
            hinstance,
            &start_str,
            pad_x + 80,
            68,
            106,
            24,
            IDC_TRIM_START,
            font_ui,
            s,
        );
        create_static(
            hwnd,
            hinstance,
            if fr { "Fin (s)" } else { "End (s)" },
            pad_x + 212,
            71,
            64,
            20,
            IDC_TRIM_LBL_END,
            font_ui,
            s,
        );
        create_edit(
            hwnd,
            hinstance,
            &end_str,
            pad_x + 280,
            68,
            106,
            24,
            IDC_TRIM_END,
            font_ui,
            s,
        );

        create_button(
            hwnd,
            hinstance,
            if fr { "15 dernières s" } else { "Last 15s" },
            pad_x,
            104,
            134,
            25,
            IDC_TRIM_PRESET_15,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        create_button(
            hwnd,
            hinstance,
            if fr { "30 dernières s" } else { "Last 30s" },
            pad_x + 142,
            104,
            134,
            25,
            IDC_TRIM_PRESET_30,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        create_button(
            hwnd,
            hinstance,
            if fr { "60 dernières s" } else { "Last 60s" },
            pad_x + 284,
            104,
            140,
            25,
            IDC_TRIM_PRESET_60,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );

        create_static(
            hwnd,
            hinstance,
            "",
            pad_x,
            140,
            content_w,
            20,
            IDC_TRIM_ESTIMATE,
            font_bold,
            s,
        );

        create_checkbox(
            hwnd,
            hinstance,
            if fr {
                "Copier dans le presse-papiers (Ctrl+V)"
            } else {
                "Copy to clipboard (Ctrl+V)"
            },
            pad_x,
            168,
            content_w,
            22,
            IDC_TRIM_CLIPBOARD,
            font_ui,
            s,
        );
        set_check_id(hwnd, IDC_TRIM_CLIPBOARD, default_copy_clipboard);

        create_static(
            hwnd,
            hinstance,
            if fr {
                "Découpe instantanée sans ré-encodage (alignée sur l'image clé précédente)."
            } else {
                "Instant lossless trim (snaps start to the preceding keyframe)."
            },
            pad_x,
            200,
            content_w,
            42,
            IDC_TRIM_STATUS,
            font_ui,
            s,
        );

        let bar_y = 266;
        let reveal_btn = create_button(
            hwnd,
            hinstance,
            if fr { "Afficher le fichier" } else { "Show file" },
            pad_x,
            bar_y,
            154,
            30,
            IDC_TRIM_REVEAL,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        let _ = ShowWindow(reveal_btn, SW_HIDE);

        create_button(
            hwnd,
            hinstance,
            if fr { "Annuler" } else { "Cancel" },
            TRIM_W - pad_x - 102 - 8 - 94,
            bar_y,
            94,
            30,
            IDC_TRIM_CANCEL,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        create_button(
            hwnd,
            hinstance,
            if fr { "Exporter" } else { "Export" },
            TRIM_W - pad_x - 102,
            bar_y,
            102,
            30,
            IDC_TRIM_EXPORT,
            BS_DEFPUSHBUTTON,
            font_bold,
            s,
        );

        for &id in TRIM_EXPLORER_IDS {
            if let Ok(ctrl) = GetDlgItem(Some(hwnd), id) {
                util::apply_control_theme(ctrl, dark, false);
            }
        }

        let state = Box::new(TrimState {
            clip_path,
            info,
            lang: language,
            dpi,
            last_exported: None,
            font_ui,
            font_bold,
            icon,
            colors: ThemeColors::new(dark),
        });
        let ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        ACTIVE_TRIM_HWND.store(hwnd.0 as isize, Ordering::Relaxed);

        if let Some(st) = ptr.as_ref() {
            update_trim_estimate(hwnd, st);
        }

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

unsafe extern "system" fn trim_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrimState;

        match msg {
            WM_ERASEBKGND => {
                if let Some(st) = ptr.as_ref() {
                    let hdc = HDC(wparam.0 as *mut c_void);
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    FillRect(hdc, &rc, st.colors.bg_brush);

                    let dpi = st.dpi;
                    let s = |px: i32| -> i32 { (px * dpi + 48) / 96 };
                    let div_rc = RECT {
                        left: s(18),
                        top: s(254),
                        right: s(TRIM_W - 18),
                        bottom: s(254) + 1,
                    };
                    FillRect(hdc, &div_rc, st.colors.divider_brush);
                    return LRESULT(1);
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
                        rescale_children_for_dpi(
                            hwnd,
                            old_dpi,
                            new_dpi,
                            TRIM_ALL_IDS,
                            TRIM_BOLD_IDS,
                            &[],
                            new_ui,
                            new_bold,
                        );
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
            WM_CTLCOLORDLG | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                if let Some(st) = ptr.as_ref() {
                    let hdc = HDC(wparam.0 as *mut c_void);
                    let ctrl = HWND(lparam.0 as *mut c_void);
                    let id = GetDlgCtrlID(ctrl);
                    let color = match id {
                        IDC_TRIM_ESTIMATE => st.colors.accent,
                        IDC_TRIM_META | IDC_TRIM_STATUS => st.colors.muted,
                        _ => st.colors.text,
                    };
                    SetTextColor(hdc, color);
                    SetBkColor(hdc, st.colors.bg);
                    SetBkMode(hdc, TRANSPARENT);
                    return LRESULT(st.colors.bg_brush.0 as isize);
                }
            }
            WM_CTLCOLOREDIT => {
                if let Some(st) = ptr.as_ref() {
                    let hdc = HDC(wparam.0 as *mut c_void);
                    SetTextColor(hdc, st.colors.text);
                    SetBkColor(hdc, st.colors.input_bg);
                    return LRESULT(st.colors.input_brush.0 as isize);
                }
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
                if let Some(st) = ptr.as_mut() {
                    match (id, code) {
                        (IDC_TRIM_START, EN_CHANGE) | (IDC_TRIM_END, EN_CHANGE) => {
                            update_trim_estimate(hwnd, st);
                            return LRESULT(0);
                        }
                        (IDC_TRIM_PRESET_15, BN_CLICKED) => {
                            apply_trim_last_preset(hwnd, st, 15.0);
                            return LRESULT(0);
                        }
                        (IDC_TRIM_PRESET_30, BN_CLICKED) => {
                            apply_trim_last_preset(hwnd, st, 30.0);
                            return LRESULT(0);
                        }
                        (IDC_TRIM_PRESET_60, BN_CLICKED) => {
                            apply_trim_last_preset(hwnd, st, 60.0);
                            return LRESULT(0);
                        }
                        (IDC_TRIM_EXPORT, BN_CLICKED) => {
                            perform_trim_export(hwnd, st);
                            return LRESULT(0);
                        }
                        (IDC_TRIM_REVEAL, BN_CLICKED) => {
                            if let Some(ref exported) = st.last_exported {
                                util::reveal_file_in_explorer(exported);
                            }
                            return LRESULT(0);
                        }
                        (IDC_TRIM_CANCEL, BN_CLICKED) => {
                            let _ = DestroyWindow(hwnd);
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
            WM_NCDESTROY => {
                ACTIVE_TRIM_HWND.store(0, Ordering::Relaxed);
                if !ptr.is_null() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ptr));
                }
                return LRESULT(0);
            }
            _ => {}
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

fn parse_trim_seconds(raw: &str) -> Option<f64> {
    let normalized = raw.trim().replace(',', ".");
    if normalized.is_empty() {
        return None;
    }
    if let Some((m, s)) = normalized.split_once(':') {
        let mins: f64 = m.trim().parse().ok()?;
        let secs: f64 = s.trim().parse().ok()?;
        if mins.is_finite() && secs.is_finite() && mins >= 0.0 && (0.0..60.0).contains(&secs) {
            return Some(mins * 60.0 + secs);
        }
        return None;
    }
    let val: f64 = normalized.parse().ok()?;
    if val.is_finite() { Some(val) } else { None }
}

fn format_mmss_tenths(secs: f64) -> String {
    let clamped = secs.max(0.0);
    let mins = (clamped / 60.0).floor() as u32;
    let rem = clamped - (mins as f64) * 60.0;
    format!("{mins:02}:{rem:04.1}")
}

fn format_bytes_human(bytes: u64, fr: bool) -> String {
    if bytes >= 1024 * 1024 {
        let mb = bytes as f64 / (1024.0 * 1024.0);
        if fr {
            format!("{mb:.1} Mo")
        } else {
            format!("{mb:.1} MB")
        }
    } else {
        let kb = (bytes / 1024).max(1);
        if fr {
            format!("{kb} Ko")
        } else {
            format!("{kb} KB")
        }
    }
}

unsafe fn read_valid_trim_range(hwnd: HWND, info: &Mp4Info) -> Option<(f64, f64)> {
    unsafe {
        let start = parse_trim_seconds(&get_edit_text(hwnd, IDC_TRIM_START))?;
        let end = parse_trim_seconds(&get_edit_text(hwnd, IDC_TRIM_END))?;
        if start >= 0.0 && end > start && end <= info.duration_secs + 0.1 {
            Some((start, end.min(info.duration_secs)))
        } else {
            None
        }
    }
}

unsafe fn apply_trim_last_preset(hwnd: HWND, st: &TrimState, last_secs: f64) {
    let end = st.info.duration_secs;
    let start = (end - last_secs).max(0.0);
    unsafe {
        set_text_id(hwnd, IDC_TRIM_START, &format!("{start:.1}"));
        set_text_id(hwnd, IDC_TRIM_END, &format!("{end:.1}"));
        update_trim_estimate(hwnd, st);
    }
}

unsafe fn update_trim_estimate(hwnd: HWND, st: &TrimState) {
    let fr = st.lang == LanguagePref::Fr;
    unsafe {
        let text = match read_valid_trim_range(hwnd, &st.info) {
            Some((start, end)) => {
                let est = trim::estimate_trimmed_bytes(&st.info, start, end);
                let dur = (end - start).max(0.0);
                let size_str = format_bytes_human(est, fr);
                if fr {
                    format!("Taille estimée : ~{size_str} ({dur:.1} s — sans ré-encodage)")
                } else {
                    format!("Estimated size: ~{size_str} ({dur:.1} s — lossless)")
                }
            }
            None => {
                if fr {
                    format!("Plage invalide (0.0 ≤ Début < Fin ≤ {:.1} s)", st.info.duration_secs)
                } else {
                    format!("Invalid range (0.0 ≤ Start < End ≤ {:.1} s)", st.info.duration_secs)
                }
            }
        };
        set_text_id(hwnd, IDC_TRIM_ESTIMATE, &text);
    }
}

unsafe fn perform_trim_export(hwnd: HWND, st: &mut TrimState) {
    let fr = st.lang == LanguagePref::Fr;
    unsafe {
        let Some((start, end)) = read_valid_trim_range(hwnd, &st.info) else {
            let msg = if fr {
                format!(
                    "Plage invalide : vérifiez 0.0 ≤ Début < Fin ≤ {:.1} s.",
                    st.info.duration_secs
                )
            } else {
                format!(
                    "Invalid range: ensure 0.0 ≤ Start < End ≤ {:.1} s.",
                    st.info.duration_secs
                )
            };
            set_text_id(hwnd, IDC_TRIM_STATUS, &msg);
            return;
        };

        let out_path = trim::default_trim_output_path(&st.clip_path);
        match trim::trim_mp4(&st.clip_path, &out_path, start, end) {
            Ok(res) => {
                let copied = if get_check(hwnd, IDC_TRIM_CLIPBOARD) {
                    util::copy_file_to_clipboard(&res.output_path)
                } else {
                    false
                };
                let fname = res
                    .output_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("clip_trim.mp4")
                    .to_string();
                let size_str = format_bytes_human(res.output_bytes, fr);
                let copied_tag = if copied {
                    if fr { " • Copié (Ctrl+V)" } else { " • Copied (Ctrl+V)" }
                } else {
                    ""
                };
                let msg = if fr {
                    format!(
                        "✓ Exporté : {fname}\nPlage réelle : {:.1}s – {:.1}s • {size_str}{copied_tag}",
                        res.actual_start_secs, res.actual_end_secs
                    )
                } else {
                    format!(
                        "✓ Exported: {fname}\nActual range: {:.1}s – {:.1}s • {size_str}{copied_tag}",
                        res.actual_start_secs, res.actual_end_secs
                    )
                };
                crate::log_info!(
                    "Trimmed clip saved: {} ({:.1}s..{:.1}s, {size_str}{})",
                    res.output_path.display(),
                    res.actual_start_secs,
                    res.actual_end_secs,
                    if copied { ", copied to clipboard" } else { "" }
                );
                st.last_exported = Some(res.output_path);
                set_text_id(hwnd, IDC_TRIM_STATUS, &msg);
                set_text_id(hwnd, IDC_TRIM_CANCEL, if fr { "Fermer" } else { "Close" });
                if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_TRIM_REVEAL) {
                    let _ = ShowWindow(btn, SW_SHOW);
                }
            }
            Err(e) => {
                crate::log_info!("Lossless trim failed: {e}");
                let msg = if fr {
                    format!("Erreur lors de la découpe : {e}")
                } else {
                    format!("Trim failed: {e}")
                };
                set_text_id(hwnd, IDC_TRIM_STATUS, &msg);
            }
        }
    }
}
