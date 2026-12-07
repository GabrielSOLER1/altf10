//! On-demand native Win32 Settings window with Windows 11 dark mode polish.
//! Zero RAM in background: the window, controls, GDI fonts, and brushes are created only when
//! opened and completely destroyed in `WM_NCDESTROY` upon Save, Cancel, or Close.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, DeleteObject, EnumFontFamiliesExW, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD,
    FillRect, GetDC, HBRUSH, HDC, HFONT, HGDIOBJ, LOGFONTW, OPAQUE, OUT_DEFAULT_PRECIS,
    RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE, RedrawWindow, ReleaseDC, SetBkColor, SetBkMode,
    SetTextColor, TEXTMETRICW, TRANSPARENT,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{BST_CHECKED, BST_UNCHECKED};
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
    BM_GETCHECK, BM_SETCHECK, BN_CLICKED, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON,
    CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBN_SELCHANGE, CBS_DROPDOWNLIST, CallWindowProcW,
    CreateWindowExW, DLGC_WANTALLKEYS, DefWindowProcW, DestroyIcon, DestroyWindow, ES_AUTOHSCROLL,
    GWLP_USERDATA, GWLP_WNDPROC, GetClientRect, GetDlgCtrlID, GetDlgItem, GetParent,
    GetWindowLongPtrW, GetWindowTextW, HICON, HMENU, IDC_ARROW, IsWindow, LoadCursorW,
    RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER,
    SendMessageW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORDLG,
    WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_ERASEBKGND, WM_GETDLGCODE,
    WM_KEYDOWN, WM_KILLFOCUS, WM_NCDESTROY, WM_SETFONT, WM_SETICON, WM_SYSKEYDOWN, WNDCLASSEXW,
    WNDPROC, WS_BORDER, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_OVERLAPPED, WS_SYSMENU,
    WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{PCWSTR, w};

use crate::config::{
    CaptureBackendPref, Config, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, QualityPreset,
    RateControlMode, ThemePref, VK_F10, VideoCodecPref,
};
use crate::types::{AudioDeviceInfo, MonitorInfo};
use crate::util::{self, TrayIconState};

const SETTINGS_CLASS: PCWSTR = w!("altf10.SettingsWindow");

const CLIENT_W: i32 = 780;
const CLIENT_H: i32 = 582;

// Standard Win32 STATIC control style bits (`WinUser.h`)
const SS_NOPREFIX: u32 = 0x0080;
const SS_ENDELLIPSIS: u32 = 0x4000;

// Control IDs
const IDC_STATUS_BANNER: i32 = 1000;
const IDC_HDR_VIDEO: i32 = 1001;
const IDC_HDR_AUDIO: i32 = 1002;
const IDC_HDR_GENERAL: i32 = 1003;
const IDC_RAM_EST: i32 = 1004;
const IDC_HINT: i32 = 1005;
const IDC_LBL_BITRATE: i32 = 1006;
const IDC_LBL_QUALITY_LEVEL: i32 = 1007;

const IDC_HOTKEY_BTN: i32 = 1101;
const IDC_REPLAY_LEN: i32 = 1102;
const IDC_MONITOR: i32 = 1103;
const IDC_RESOLUTION: i32 = 1104;
const IDC_FPS: i32 = 1105;
const IDC_CODEC: i32 = 1106;
const IDC_RATE_CONTROL: i32 = 1107;
const IDC_BITRATE: i32 = 1108;
const IDC_QUALITY_LEVEL: i32 = 1113;
const IDC_QUALITY_PRESET: i32 = 1109;
const IDC_GOP: i32 = 1114;
const IDC_BACKEND: i32 = 1110;
const IDC_CURSOR: i32 = 1111;
const IDC_IDLE_SKIP: i32 = 1112;

const IDC_SYS_AUDIO: i32 = 1201;
const IDC_SYS_DEVICE: i32 = 1202;
const IDC_MIC_AUDIO: i32 = 1203;
const IDC_MIC_DEVICE: i32 = 1204;
const IDC_MIC_VOL: i32 = 1205;
const IDC_MIC_MUTED: i32 = 1207;
const IDC_SEPARATE_TRACKS: i32 = 1206;

const IDC_OUTPUT_DIR: i32 = 1301;
const IDC_BROWSE: i32 = 1302;
const IDC_SORT_GAME_FOLDERS: i32 = 1307;
const IDC_PLAY_SOUND: i32 = 1303;
const IDC_SHOW_NOTIF: i32 = 1304;
const IDC_THEME: i32 = 1305;
const IDC_AUTOSTART: i32 = 1306;

const IDC_OPEN_LOG: i32 = 1403;
const IDC_RESET_DEFAULTS: i32 = 1404;
const IDC_SAVE: i32 = 1401;
const IDC_CANCEL: i32 = 1402;

/// All ComboBox control IDs (styled with `DarkMode_CFD` in dark mode).
const COMBO_IDS: &[i32] = &[
    IDC_REPLAY_LEN,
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
    IDC_THEME,
];

/// All Button / Checkbox / Edit control IDs (styled with `DarkMode_Explorer` in dark mode).
const EXPLORER_IDS: &[i32] = &[
    IDC_HOTKEY_BTN,
    IDC_CURSOR,
    IDC_IDLE_SKIP,
    IDC_SYS_AUDIO,
    IDC_MIC_AUDIO,
    IDC_MIC_MUTED,
    IDC_SEPARATE_TRACKS,
    IDC_OUTPUT_DIR,
    IDC_BROWSE,
    IDC_SORT_GAME_FOLDERS,
    IDC_PLAY_SOUND,
    IDC_SHOW_NOTIF,
    IDC_AUTOSTART,
    IDC_OPEN_LOG,
    IDC_RESET_DEFAULTS,
    IDC_CANCEL,
    IDC_SAVE,
];

static ACTIVE_SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);
static CLASS_REGISTERED: OnceLock<()> = OnceLock::new();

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
    divider_brush: HBRUSH,
}

impl ThemeColors {
    fn new(dark: bool) -> Self {
        let (bg, input_bg, banner_bg, divider, text, accent, muted) = if dark {
            (
                rgb(24, 24, 28),
                rgb(36, 36, 44),
                rgb(33, 35, 48),
                rgb(50, 52, 64),
                rgb(240, 241, 246),
                rgb(165, 180, 252),
                rgb(148, 156, 170),
            )
        } else {
            (
                rgb(245, 246, 250),
                rgb(255, 255, 255),
                rgb(233, 237, 248),
                rgb(216, 220, 232),
                rgb(24, 24, 28),
                rgb(67, 56, 202),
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
                divider_brush: CreateSolidBrush(divider),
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
                self.divider_brush,
            ] {
                if !brush.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(brush.0));
                }
            }
        }
    }
}

struct SettingsState {
    base_cfg: Config,
    live_status: String,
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

/// Open the native Win32 Settings window, or focus it and refresh its status banner if already open.
pub fn open_or_focus(
    owner: HWND,
    current: Config,
    live_status: String,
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
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
                return;
            }
            ACTIVE_SETTINGS_HWND.store(0, Ordering::Relaxed);
        }

        let hinstance = HINSTANCE(GetModuleHandleW(None).unwrap_or_default().0);
        CLASS_REGISTERED.get_or_init(|| {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(settings_wnd_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: SETTINGS_CLASS,
                ..Default::default()
            };
            RegisterClassExW(&wc);
        });

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
        let ex_style = WINDOW_EX_STYLE(0);

        let Ok(hwnd) = CreateWindowExW(
            ex_style,
            SETTINGS_CLASS,
            w!("altf10 — Settings"),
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

        // Compute DPI-scaled outer window size and center on primary screen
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

        let font_face = preferred_ui_font_face();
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

        // Enumerate devices on demand (never held in background)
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

        let dark = util::effective_dark_mode(current.theme);
        util::apply_window_theme(hwnd, current.theme);

        let mut state = Box::new(SettingsState {
            hotkey_mods: current.hotkey_mods,
            hotkey_vk: current.hotkey_vk,
            capturing_hotkey: false,
            orig_hotkey_proc: None,
            base_cfg: current,
            live_status,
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

        // Initial dynamic control states
        if let Some(st) = ptr.as_mut() {
            sync_audio_enabled(hwnd);
            sync_rate_control_enabled(hwnd);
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

        let left_x = 16;
        let right_x = 400;
        let label_w = 124;
        let ctrl_w = 240;
        let row_h = 28;
        let ctrl_h = 23;
        let combo_drop_h = 220;

        // --- TOP LIVE STATUS BANNER ---
        create_static(
            hwnd,
            hinst,
            &st.live_status,
            left_x + 10,
            15,
            CLIENT_W - 52,
            20,
            IDC_STATUS_BANNER,
            font_bold,
            s,
        );

        // --- LEFT COLUMN: CAPTURE & VIDEO ---
        let mut y = 50;
        create_static(
            hwnd,
            hinst,
            "CAPTURE & VIDEO",
            left_x,
            y,
            360,
            20,
            IDC_HDR_VIDEO,
            font_bold,
            s,
        );
        y += 24;

        // Hotkey
        create_static(
            hwnd,
            hinst,
            "Save Hotkey",
            left_x,
            y + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let hk_label = util::format_hotkey(st.hotkey_mods, st.hotkey_vk);
        let hk_btn = create_button(
            hwnd,
            hinst,
            &hk_label,
            left_x + label_w,
            y,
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
        y += row_h;

        // Replay Length
        create_static(
            hwnd,
            hinst,
            "Replay Length",
            left_x,
            y + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_len = create_combo(
            hwnd,
            hinst,
            left_x + label_w,
            y,
            ctrl_w,
            combo_drop_h,
            IDC_REPLAY_LEN,
            font_ui,
            s,
        );
        for &secs in &st.replay_values {
            let label = match secs {
                15 => "15 seconds".to_string(),
                30 => "30 seconds".to_string(),
                60 => "1 minute (60s)".to_string(),
                150 => "2m30 (150s — Default)".to_string(),
                300 => "5 minutes (300s)".to_string(),
                600 => "10 minutes (600s)".to_string(),
                1200 => "20 minutes (1200s)".to_string(),
                other => format!("{} ({other}s)", util::format_duration_short(other)),
            };
            combo_add(cb_len, &label);
        }
        y += row_h;

        // Monitor
        create_static(
            hwnd,
            hinst,
            "Monitor",
            left_x,
            y + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_mon = create_combo(
            hwnd,
            hinst,
            left_x + label_w,
            y,
            ctrl_w,
            combo_drop_h,
            IDC_MONITOR,
            font_ui,
            s,
        );
        if st.monitors.is_empty() {
            combo_add(cb_mon, "Monitor 1 (Primary)");
        } else {
            for m in &st.monitors {
                let tag = if m.primary { " (Primary)" } else { "" };
                let label = format!("Monitor {}: {}x{}{tag}", m.index + 1, m.width, m.height);
                combo_add(cb_mon, &label);
            }
        }
        y += row_h;

        // Resolution
        create_static(
            hwnd,
            hinst,
            "Resolution",
            left_x,
            y + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_res = create_combo(
            hwnd,
            hinst,
            left_x + label_w,
            y,
            ctrl_w,
            combo_drop_h,
            IDC_RESOLUTION,
            font_ui,
            s,
        );
        for &h in &st.res_values {
            let label = if h == 0 {
                "Native".to_string()
            } else {
                format!("{h}p")
            };
            combo_add(cb_res, &label);
        }
        y += row_h;

        // Max FPS
        create_static(
            hwnd,
            hinst,
            "Max FPS",
            left_x,
            y + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_fps = create_combo(
            hwnd,
            hinst,
            left_x + label_w,
            y,
            ctrl_w,
            combo_drop_h,
            IDC_FPS,
            font_ui,
            s,
        );
        for &fps in &st.fps_values {
            combo_add(cb_fps, &format!("{fps} FPS"));
        }
        y += row_h;

        // Codec (Auto, AV1, HEVC, H.264)
        create_static(
            hwnd,
            hinst,
            "Video Codec",
            left_x,
            y + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_codec = create_combo(
            hwnd,
            hinst,
            left_x + label_w,
            y,
            ctrl_w,
            combo_drop_h,
            IDC_CODEC,
            font_ui,
            s,
        );
        combo_add(cb_codec, "Auto (HEVC -> H.264)");
        combo_add(cb_codec, "AV1 (Hardware — RTX 40/RX 7000/Arc)");
        combo_add(cb_codec, "HEVC (H.265)");
        combo_add(cb_codec, "H.264");
        y += row_h;

        // Rate Control
        create_static(
            hwnd,
            hinst,
            "Rate Control",
            left_x,
            y + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_rc = create_combo(
            hwnd,
            hinst,
            left_x + label_w,
            y,
            ctrl_w,
            combo_drop_h,
            IDC_RATE_CONTROL,
            font_ui,
            s,
        );
        combo_add(cb_rc, "VBR (Recommended)");
        combo_add(cb_rc, "Quality (CQP)");
        combo_add(cb_rc, "CBR");
        y += row_h;

        // Bitrate
        create_static(
            hwnd,
            hinst,
            "Bitrate (Mbps)",
            left_x,
            y + 3,
            label_w,
            20,
            IDC_LBL_BITRATE,
            font_ui,
            s,
        );
        let cb_br = create_combo(
            hwnd,
            hinst,
            left_x + label_w,
            y,
            ctrl_w,
            combo_drop_h,
            IDC_BITRATE,
            font_ui,
            s,
        );
        for &mbps in &st.bitrate_values {
            combo_add(cb_br, &format!("{mbps} Mbps"));
        }
        y += row_h;

        // Quality Level (CQP)
        create_static(
            hwnd,
            hinst,
            "Quality Level",
            left_x,
            y + 3,
            label_w,
            20,
            IDC_LBL_QUALITY_LEVEL,
            font_ui,
            s,
        );
        let cb_ql = create_combo(
            hwnd,
            hinst,
            left_x + label_w,
            y,
            ctrl_w,
            combo_drop_h,
            IDC_QUALITY_LEVEL,
            font_ui,
            s,
        );
        for &q in &st.quality_values {
            let label = if q == 75 {
                "75 (Default)".to_string()
            } else {
                q.to_string()
            };
            combo_add(cb_ql, &label);
        }
        y += row_h;

        // Encoding Quality Preset
        create_static(
            hwnd,
            hinst,
            "Encoding Quality",
            left_x,
            y + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_qp = create_combo(
            hwnd,
            hinst,
            left_x + label_w,
            y,
            ctrl_w,
            combo_drop_h,
            IDC_QUALITY_PRESET,
            font_ui,
            s,
        );
        combo_add(cb_qp, "Performance");
        combo_add(cb_qp, "Balanced");
        combo_add(cb_qp, "Quality");
        y += row_h;

        // Keyframe Interval (GOP)
        create_static(
            hwnd,
            hinst,
            "Keyframe (GOP)",
            left_x,
            y + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_gop = create_combo(
            hwnd,
            hinst,
            left_x + label_w,
            y,
            ctrl_w,
            combo_drop_h,
            IDC_GOP,
            font_ui,
            s,
        );
        for &g in &st.gop_values {
            let label = if g == 2 {
                "2s (Recommended)".to_string()
            } else {
                format!("{g}s")
            };
            combo_add(cb_gop, &label);
        }
        y += row_h;

        // Capture Backend
        create_static(
            hwnd,
            hinst,
            "Capture Backend",
            left_x,
            y + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_be = create_combo(
            hwnd,
            hinst,
            left_x + label_w,
            y,
            ctrl_w,
            combo_drop_h,
            IDC_BACKEND,
            font_ui,
            s,
        );
        combo_add(cb_be, "Auto (DXGI -> WGC)");
        combo_add(cb_be, "WGC");
        combo_add(cb_be, "DXGI");
        y += row_h + 2;

        // Checkboxes
        create_checkbox(
            hwnd,
            hinst,
            "Capture mouse cursor",
            left_x,
            y,
            364,
            22,
            IDC_CURSOR,
            font_ui,
            s,
        );
        y += 24;

        create_checkbox(
            hwnd,
            hinst,
            "Idle frame skip (VFR — saves GPU/CPU/RAM)",
            left_x,
            y,
            364,
            22,
            IDC_IDLE_SKIP,
            font_ui,
            s,
        );
        y += 28;

        // Live RAM estimate label
        create_static(hwnd, hinst, "", left_x, y, 364, 34, IDC_RAM_EST, font_bold, s);

        // --- RIGHT COLUMN: AUDIO & GENERAL ---
        let mut ry = 50;
        create_static(
            hwnd,
            hinst,
            "AUDIO",
            right_x,
            ry,
            360,
            20,
            IDC_HDR_AUDIO,
            font_bold,
            s,
        );
        ry += 24;

        create_checkbox(
            hwnd,
            hinst,
            "Record system audio",
            right_x,
            ry,
            364,
            22,
            IDC_SYS_AUDIO,
            font_ui,
            s,
        );
        ry += 25;

        create_static(
            hwnd,
            hinst,
            "Output Device",
            right_x,
            ry + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_sys_dev = create_combo(
            hwnd,
            hinst,
            right_x + label_w,
            ry,
            ctrl_w,
            combo_drop_h,
            IDC_SYS_DEVICE,
            font_ui,
            s,
        );
        combo_add(cb_sys_dev, "Default");
        for dev in &st.output_devices {
            combo_add(cb_sys_dev, &dev.name);
        }
        ry += row_h + 4;

        create_checkbox(
            hwnd,
            hinst,
            "Record microphone",
            right_x,
            ry,
            364,
            22,
            IDC_MIC_AUDIO,
            font_ui,
            s,
        );
        ry += 25;

        create_static(
            hwnd,
            hinst,
            "Input Device",
            right_x,
            ry + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_mic_dev = create_combo(
            hwnd,
            hinst,
            right_x + label_w,
            ry,
            ctrl_w,
            combo_drop_h,
            IDC_MIC_DEVICE,
            font_ui,
            s,
        );
        combo_add(cb_mic_dev, "Default");
        for dev in &st.input_devices {
            combo_add(cb_mic_dev, &dev.name);
        }
        ry += row_h;

        create_static(
            hwnd,
            hinst,
            "Mic Volume",
            right_x,
            ry + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_mic_vol = create_combo(
            hwnd,
            hinst,
            right_x + label_w,
            ry,
            ctrl_w,
            combo_drop_h,
            IDC_MIC_VOL,
            font_ui,
            s,
        );
        for &v in &st.mic_vol_values {
            combo_add(cb_mic_vol, &format!("{v}%"));
        }
        ry += row_h + 2;

        create_checkbox(
            hwnd,
            hinst,
            "Mute mic in clips",
            right_x,
            ry,
            364,
            22,
            IDC_MIC_MUTED,
            font_ui,
            s,
        );
        ry += 24;

        create_checkbox(
            hwnd,
            hinst,
            "Separate audio tracks (for editing)",
            right_x,
            ry,
            364,
            22,
            IDC_SEPARATE_TRACKS,
            font_ui,
            s,
        );
        ry += 34;

        // --- GENERAL ---
        create_static(
            hwnd,
            hinst,
            "GENERAL",
            right_x,
            ry,
            360,
            20,
            IDC_HDR_GENERAL,
            font_bold,
            s,
        );
        ry += 24;

        create_static(
            hwnd,
            hinst,
            "Output Folder",
            right_x,
            ry + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        create_edit(
            hwnd,
            hinst,
            "",
            right_x + label_w,
            ry,
            164,
            ctrl_h,
            IDC_OUTPUT_DIR,
            font_ui,
            s,
        );
        create_button(
            hwnd,
            hinst,
            "Browse...",
            right_x + label_w + 170,
            ry,
            70,
            ctrl_h,
            IDC_BROWSE,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        ry += row_h + 2;

        create_checkbox(
            hwnd,
            hinst,
            "Sort clips into game folders (or Bureau)",
            right_x,
            ry,
            364,
            22,
            IDC_SORT_GAME_FOLDERS,
            font_ui,
            s,
        );
        ry += 24;

        create_checkbox(
            hwnd,
            hinst,
            "Play sound on save",
            right_x,
            ry,
            364,
            22,
            IDC_PLAY_SOUND,
            font_ui,
            s,
        );
        ry += 24;

        create_checkbox(
            hwnd,
            hinst,
            "Show notification",
            right_x,
            ry,
            364,
            22,
            IDC_SHOW_NOTIF,
            font_ui,
            s,
        );
        ry += 26;

        create_static(
            hwnd,
            hinst,
            "Theme",
            right_x,
            ry + 3,
            label_w,
            20,
            0,
            font_ui,
            s,
        );
        let cb_theme = create_combo(
            hwnd,
            hinst,
            right_x + label_w,
            ry,
            ctrl_w,
            combo_drop_h,
            IDC_THEME,
            font_ui,
            s,
        );
        combo_add(cb_theme, "System");
        combo_add(cb_theme, "Light");
        combo_add(cb_theme, "Dark");
        ry += row_h + 2;

        create_checkbox(
            hwnd,
            hinst,
            "Start with Windows",
            right_x,
            ry,
            364,
            22,
            IDC_AUTOSTART,
            font_ui,
            s,
        );

        // --- HINT LINE ABOVE BOTTOM BAR ---
        create_static(
            hwnd,
            hinst,
            "Hotkey: Click button, press key combo (Backspace resets to Alt+F10).",
            left_x,
            504,
            CLIENT_W - 32,
            18,
            IDC_HINT,
            font_ui,
            s,
        );

        // --- BOTTOM ACTION BAR ---
        let bar_y = 536;
        create_button(
            hwnd,
            hinst,
            "Open Log",
            left_x,
            bar_y,
            94,
            30,
            IDC_OPEN_LOG,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        create_button(
            hwnd,
            hinst,
            "Reset Defaults",
            left_x + 102,
            bar_y,
            116,
            30,
            IDC_RESET_DEFAULTS,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        create_button(
            hwnd,
            hinst,
            "Cancel",
            CLIENT_W - 16 - 94 - 8 - 94,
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
            "Save",
            CLIENT_W - 16 - 94,
            bar_y,
            94,
            30,
            IDC_SAVE,
            BS_DEFPUSHBUTTON,
            font_bold,
            s,
        );

        // Populate initial control selections from `st.base_cfg`
        let initial_cfg = st.base_cfg.clone();
        apply_config_to_controls(hwnd, st, &initial_cfg);
    }
}

/// Apply all values from `cfg` into the dialog controls without closing the window.
unsafe fn apply_config_to_controls(hwnd: HWND, st: &mut SettingsState, cfg: &Config) {
    unsafe {
        st.hotkey_mods = cfg.hotkey_mods;
        st.hotkey_vk = cfg.hotkey_vk;
        st.capturing_hotkey = false;
        if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_HOTKEY_BTN) {
            let txt = util::wide(&util::format_hotkey(st.hotkey_mods, st.hotkey_vk));
            let _ = SetWindowTextW(btn, PCWSTR(txt.as_ptr()));
        }

        let len_sel = st
            .replay_values
            .iter()
            .position(|&v| v == cfg.replay_seconds)
            .unwrap_or(0);
        combo_set_sel_id(hwnd, IDC_REPLAY_LEN, len_sel);

        let mon_sel = st
            .monitors
            .iter()
            .position(|m| m.index as u32 == cfg.monitor)
            .unwrap_or(0);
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
                CaptureBackendPref::Wgc => 1,
                CaptureBackendPref::Dxgi => 2,
            },
        );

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

        set_check_id(hwnd, IDC_MIC_MUTED, cfg.mic_muted);
        set_check_id(hwnd, IDC_SEPARATE_TRACKS, cfg.separate_audio_tracks);

        let dir_display = if cfg.output_dir.trim().is_empty() {
            util::resolve_output_dir("").to_string_lossy().into_owned()
        } else {
            cfg.output_dir.clone()
        };
        if let Ok(ed) = GetDlgItem(Some(hwnd), IDC_OUTPUT_DIR) {
            let w = util::wide(&dir_display);
            let _ = SetWindowTextW(ed, PCWSTR(w.as_ptr()));
        }

        set_check_id(hwnd, IDC_SORT_GAME_FOLDERS, cfg.sort_by_game_folder);
        set_check_id(hwnd, IDC_PLAY_SOUND, cfg.play_sound);
        set_check_id(hwnd, IDC_SHOW_NOTIF, cfg.show_notification);

        combo_set_sel_id(
            hwnd,
            IDC_THEME,
            match cfg.theme {
                ThemePref::System => 0,
                ThemePref::Light => 1,
                ThemePref::Dark => 2,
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

                    // Subtle live status banner surface
                    let banner_rc = RECT {
                        left: s(16),
                        top: s(10),
                        right: s(CLIENT_W - 16),
                        bottom: s(40),
                    };
                    FillRect(hdc, &banner_rc, st.colors.banner_brush);

                    // Crisp 1px divider above the bottom action bar
                    let div_rc = RECT {
                        left: s(16),
                        top: s(526),
                        right: s(CLIENT_W - 16),
                        bottom: s(526) + 1,
                    };
                    FillRect(hdc, &div_rc, st.colors.divider_brush);
                    return LRESULT(1);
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
                        IDC_HDR_VIDEO | IDC_HDR_AUDIO | IDC_HDR_GENERAL | IDC_RAM_EST => {
                            st.colors.accent
                        }
                        IDC_HINT => st.colors.muted,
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
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
                if let Some(st) = ptr.as_mut() {
                    match (id, code) {
                        (IDC_HOTKEY_BTN, BN_CLICKED) => {
                            st.capturing_hotkey = !st.capturing_hotkey;
                            if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_HOTKEY_BTN) {
                                if st.capturing_hotkey {
                                    let _ =
                                        SetWindowTextW(btn, w!("Press shortcut... (Esc cancel)"));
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
                            if let Some(picked) = browse_folder(hwnd)
                                && let Ok(ed) = GetDlgItem(Some(hwnd), IDC_OUTPUT_DIR)
                            {
                                let w = util::wide(&picked);
                                let _ = SetWindowTextW(ed, PCWSTR(w.as_ptr()));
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
                        (IDC_OPEN_LOG, BN_CLICKED) => {
                            util::open_log_file();
                            return LRESULT(0);
                        }
                        (IDC_RESET_DEFAULTS, BN_CLICKED) => {
                            let defaults = Config::default();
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
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_MIC_MUTED) {
            let _ = EnableWindow(h, mic_on);
        }
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_SEPARATE_TRACKS) {
            let _ = EnableWindow(h, sys_on || mic_on);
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
        let text = format!(
            "Estimated peak buffer: ~{est_mb} MB RAM\n(Lower in VBR / idle desktop thanks to VFR skip)"
        );
        if let Ok(lbl) = GetDlgItem(Some(hwnd), IDC_RAM_EST) {
            let w = util::wide(&text);
            let _ = SetWindowTextW(lbl, PCWSTR(w.as_ptr()));
        }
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

unsafe fn collect_config(hwnd: HWND, st: &SettingsState) -> Config {
    unsafe {
        let mut cfg = st.base_cfg.clone();
        cfg.hotkey_mods = st.hotkey_mods;
        cfg.hotkey_vk = st.hotkey_vk;

        if let Some(&secs) = st.replay_values.get(combo_get_sel(hwnd, IDC_REPLAY_LEN)) {
            cfg.replay_seconds = secs;
        }
        let mon_idx = combo_get_sel(hwnd, IDC_MONITOR);
        if let Some(m) = st.monitors.get(mon_idx) {
            cfg.monitor = m.index as u32;
        } else {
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
            1 => CaptureBackendPref::Wgc,
            2 => CaptureBackendPref::Dxgi,
            _ => CaptureBackendPref::Auto,
        };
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
        cfg.play_sound = get_check(hwnd, IDC_PLAY_SOUND);
        cfg.show_notification = get_check(hwnd, IDC_SHOW_NOTIF);
        cfg.theme = read_theme(hwnd);
        cfg.autostart = get_check(hwnd, IDC_AUTOSTART);
        cfg
    }
}

/// Open the modern Windows folder picker (`IFileOpenDialog` with `FOS_PICKFOLDERS`).
unsafe fn browse_folder(owner: HWND) -> Option<String> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        dialog.SetTitle(w!("Select Clips Output Folder")).ok()?;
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
        if id == IDC_STATUS_BANNER {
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
