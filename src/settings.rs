//! On-demand native Win32 Settings window.
//! Zero RAM in background: the window, controls, GDI fonts, and brushes are created only when
//! opened and completely destroyed in `WM_NCDESTROY` upon Save, Cancel, or Close.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, DeleteObject, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD, FillRect, HBRUSH, HDC,
    HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS, RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE, RedrawWindow,
    SetBkColor, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{BST_CHECKED, BST_UNCHECKED};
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
    BM_GETCHECK, BM_SETCHECK, BN_CLICKED, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON,
    CB_ADDSTRING, CB_GETCURSEL, CB_SETCURSEL, CBN_SELCHANGE, CBS_DROPDOWNLIST, CallWindowProcW,
    CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, DLGC_WANTALLKEYS, ES_AUTOHSCROLL,
    GWLP_USERDATA, GWLP_WNDPROC, GetClientRect, GetDlgCtrlID, GetDlgItem, GetParent,
    GetWindowLongPtrW, GetWindowTextW, HICON, HMENU, IDC_ARROW, IsWindow, LoadCursorW,
    RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_RESTORE, SW_SHOW, SendMessageW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowTextW, ShowWindow, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORDLG, WM_CTLCOLOREDIT,
    WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_ERASEBKGND, WM_GETDLGCODE, WM_KEYDOWN, WM_KILLFOCUS,
    WM_NCDESTROY, WM_SETFONT, WM_SYSKEYDOWN, WNDCLASSEXW, WNDPROC, WS_BORDER, WS_CAPTION,
    WS_CHILD, WS_CLIPCHILDREN, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{PCWSTR, w};

use crate::config::{
    CaptureBackendPref, Config, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, QualityPreset,
    RateControlMode, ThemePref, VK_F10, VideoCodecPref,
};
use crate::types::{AudioDeviceInfo, MonitorInfo};
use crate::util;

const SETTINGS_CLASS: PCWSTR = w!("altf10.SettingsWindow");

// Control IDs
const IDC_HDR_VIDEO: i32 = 1001;
const IDC_HDR_AUDIO: i32 = 1002;
const IDC_HDR_GENERAL: i32 = 1003;
const IDC_RAM_EST: i32 = 1004;
const IDC_HINT: i32 = 1005;

const IDC_HOTKEY_BTN: i32 = 1101;
const IDC_REPLAY_LEN: i32 = 1102;
const IDC_MONITOR: i32 = 1103;
const IDC_RESOLUTION: i32 = 1104;
const IDC_FPS: i32 = 1105;
const IDC_CODEC: i32 = 1106;
const IDC_RATE_CONTROL: i32 = 1107;
const IDC_BITRATE: i32 = 1108;
const IDC_QUALITY_PRESET: i32 = 1109;
const IDC_BACKEND: i32 = 1110;
const IDC_CURSOR: i32 = 1111;
const IDC_IDLE_SKIP: i32 = 1112;

const IDC_SYS_AUDIO: i32 = 1201;
const IDC_SYS_DEVICE: i32 = 1202;
const IDC_MIC_AUDIO: i32 = 1203;
const IDC_MIC_DEVICE: i32 = 1204;
const IDC_MIC_VOL: i32 = 1205;
const IDC_SEPARATE_TRACKS: i32 = 1206;

const IDC_OUTPUT_DIR: i32 = 1301;
const IDC_BROWSE: i32 = 1302;
const IDC_SORT_GAME_FOLDERS: i32 = 1307;
const IDC_PLAY_SOUND: i32 = 1303;
const IDC_SHOW_NOTIF: i32 = 1304;
const IDC_THEME: i32 = 1305;
const IDC_AUTOSTART: i32 = 1306;

const IDC_SAVE: i32 = 1401;
const IDC_CANCEL: i32 = 1402;

static ACTIVE_SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);
static CLASS_REGISTERED: OnceLock<()> = OnceLock::new();

#[inline]
fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

struct ThemeColors {
    bg: COLORREF,
    input_bg: COLORREF,
    text: COLORREF,
    accent: COLORREF,
    muted: COLORREF,
    bg_brush: HBRUSH,
    input_brush: HBRUSH,
}

impl ThemeColors {
    fn new(dark: bool) -> Self {
        let (bg, input_bg, text, accent, muted) = if dark {
            (
                rgb(24, 24, 28),
                rgb(36, 36, 44),
                rgb(240, 241, 246),
                rgb(165, 180, 252),
                rgb(156, 163, 175),
            )
        } else {
            (
                rgb(245, 246, 250),
                rgb(255, 255, 255),
                rgb(24, 24, 28),
                rgb(67, 56, 202),
                rgb(100, 116, 139),
            )
        };
        unsafe {
            Self {
                bg,
                input_bg,
                text,
                accent,
                muted,
                bg_brush: CreateSolidBrush(bg),
                input_brush: CreateSolidBrush(input_bg),
            }
        }
    }
}

impl Drop for ThemeColors {
    fn drop(&mut self) {
        unsafe {
            if !self.bg_brush.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.bg_brush.0));
            }
            if !self.input_brush.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.input_brush.0));
            }
        }
    }
}

struct SettingsState {
    base_cfg: Config,
    on_apply: Box<dyn Fn(Config) + Send + 'static>,
    hotkey_mods: u32,
    hotkey_vk: u32,
    capturing_hotkey: bool,
    orig_hotkey_proc: WNDPROC,

    replay_values: Vec<u32>,
    monitors: Vec<MonitorInfo>,
    res_values: Vec<u32>,
    fps_values: Vec<u32>,
    bitrate_values: Vec<u32>,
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

/// Open the native Win32 Settings window, or focus it if already open.
pub fn open_or_focus(
    owner: HWND,
    current: Config,
    on_apply: Box<dyn Fn(Config) + Send + 'static>,
) {
    unsafe {
        let existing = ACTIVE_SETTINGS_HWND.load(Ordering::Relaxed);
        if existing != 0 {
            let hwnd = HWND(existing as *mut c_void);
            if IsWindow(Some(hwnd)).as_bool() {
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
            780,
            560,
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
        const CLIENT_W: i32 = 760;
        const CLIENT_H: i32 = 526;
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

        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            None,
            pos_x,
            pos_y,
            win_w,
            win_h,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
        );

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
            w!("Segoe UI"),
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
            w!("Segoe UI"),
        );

        let icon = util::create_tray_icon(true, false);
        if !icon.is_invalid() {
            SendMessageW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::WM_SETICON,
                Some(WPARAM(0)),
                Some(LPARAM(icon.0 as isize)),
            );
            SendMessageW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::WM_SETICON,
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
            on_apply,
            replay_values,
            monitors,
            res_values,
            fps_values,
            bitrate_values,
            output_devices,
            input_devices,
            mic_vol_values,
            font_ui,
            font_bold,
            icon,
            colors: ThemeColors::new(dark),
        });

        build_controls(hwnd, hinstance, &mut state, dpi);

        let ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        ACTIVE_SETTINGS_HWND.store(hwnd.0 as isize, Ordering::Relaxed);

        // Initial dynamic states
        if let Some(st) = (ptr as *mut SettingsState).as_mut() {
            sync_audio_enabled(hwnd);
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
    let right_x = 390;
    let label_w = 122;
    let ctrl_w = 230;
    let row_h = 29;
    let ctrl_h = 23;
    let combo_drop_h = 220;

    // --- LEFT COLUMN: CAPTURE & VIDEO ---
    let mut y = 14;
    create_static(hwnd, hinst, "CAPTURE & VIDEO", left_x, y, 350, 20, IDC_HDR_VIDEO, font_bold, s);
    y += 26;

    // Hotkey
    create_static(hwnd, hinst, "Save Hotkey", left_x, y + 3, label_w, 20, 0, font_ui, s);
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
    create_static(hwnd, hinst, "Replay Length", left_x, y + 3, label_w, 20, 0, font_ui, s);
    let cb_len = create_combo(hwnd, hinst, left_x + label_w, y, ctrl_w, combo_drop_h, IDC_REPLAY_LEN, font_ui, s);
    let mut len_sel = 0usize;
    for (idx, &secs) in st.replay_values.iter().enumerate() {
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
        if secs == st.base_cfg.replay_seconds {
            len_sel = idx;
        }
    }
    combo_set_sel(cb_len, len_sel);
    y += row_h;

    // Monitor
    create_static(hwnd, hinst, "Monitor", left_x, y + 3, label_w, 20, 0, font_ui, s);
    let cb_mon = create_combo(hwnd, hinst, left_x + label_w, y, ctrl_w, combo_drop_h, IDC_MONITOR, font_ui, s);
    if st.monitors.is_empty() {
        combo_add(cb_mon, "Monitor 1 (Primary)");
        combo_set_sel(cb_mon, 0);
    } else {
        let mut mon_sel = 0usize;
        for (idx, m) in st.monitors.iter().enumerate() {
            let tag = if m.primary { " (Primary)" } else { "" };
            let label = format!("Monitor {}: {}x{}{tag}", m.index + 1, m.width, m.height);
            combo_add(cb_mon, &label);
            if m.index as u32 == st.base_cfg.monitor {
                mon_sel = idx;
            }
        }
        combo_set_sel(cb_mon, mon_sel);
    }
    y += row_h;

    // Resolution
    create_static(hwnd, hinst, "Resolution", left_x, y + 3, label_w, 20, 0, font_ui, s);
    let cb_res = create_combo(hwnd, hinst, left_x + label_w, y, ctrl_w, combo_drop_h, IDC_RESOLUTION, font_ui, s);
    let mut res_sel = 0usize;
    for (idx, &h) in st.res_values.iter().enumerate() {
        let label = if h == 0 {
            "Native".to_string()
        } else {
            format!("{h}p")
        };
        combo_add(cb_res, &label);
        if h == st.base_cfg.resolution {
            res_sel = idx;
        }
    }
    combo_set_sel(cb_res, res_sel);
    y += row_h;

    // Max FPS
    create_static(hwnd, hinst, "Max FPS", left_x, y + 3, label_w, 20, 0, font_ui, s);
    let cb_fps = create_combo(hwnd, hinst, left_x + label_w, y, ctrl_w, combo_drop_h, IDC_FPS, font_ui, s);
    let mut fps_sel = 1usize;
    for (idx, &fps) in st.fps_values.iter().enumerate() {
        combo_add(cb_fps, &format!("{fps} FPS"));
        if fps == st.base_cfg.fps {
            fps_sel = idx;
        }
    }
    combo_set_sel(cb_fps, fps_sel);
    y += row_h;

    // Codec
    create_static(hwnd, hinst, "Video Codec", left_x, y + 3, label_w, 20, 0, font_ui, s);
    let cb_codec = create_combo(hwnd, hinst, left_x + label_w, y, ctrl_w, combo_drop_h, IDC_CODEC, font_ui, s);
    combo_add(cb_codec, "Auto (HEVC -> H.264)");
    combo_add(cb_codec, "HEVC (H.265)");
    combo_add(cb_codec, "H.264");
    combo_set_sel(
        cb_codec,
        match st.base_cfg.codec {
            VideoCodecPref::Auto => 0,
            VideoCodecPref::Hevc => 1,
            VideoCodecPref::H264 => 2,
        },
    );
    y += row_h;

    // Rate Control
    create_static(hwnd, hinst, "Rate Control", left_x, y + 3, label_w, 20, 0, font_ui, s);
    let cb_rc = create_combo(hwnd, hinst, left_x + label_w, y, ctrl_w, combo_drop_h, IDC_RATE_CONTROL, font_ui, s);
    combo_add(cb_rc, "VBR (Recommended)");
    combo_add(cb_rc, "Quality (CQP)");
    combo_add(cb_rc, "CBR");
    combo_set_sel(
        cb_rc,
        match st.base_cfg.rate_control {
            RateControlMode::Vbr => 0,
            RateControlMode::Quality => 1,
            RateControlMode::Cbr => 2,
        },
    );
    y += row_h;

    // Bitrate
    create_static(hwnd, hinst, "Bitrate (Mbps)", left_x, y + 3, label_w, 20, 0, font_ui, s);
    let cb_br = create_combo(hwnd, hinst, left_x + label_w, y, ctrl_w, combo_drop_h, IDC_BITRATE, font_ui, s);
    let mut br_sel = 0usize;
    for (idx, &mbps) in st.bitrate_values.iter().enumerate() {
        combo_add(cb_br, &format!("{mbps} Mbps"));
        if mbps == st.base_cfg.bitrate_mbps {
            br_sel = idx;
        }
    }
    combo_set_sel(cb_br, br_sel);
    y += row_h;

    // Encoding Quality Preset
    create_static(hwnd, hinst, "Encoding Quality", left_x, y + 3, label_w, 20, 0, font_ui, s);
    let cb_qp = create_combo(hwnd, hinst, left_x + label_w, y, ctrl_w, combo_drop_h, IDC_QUALITY_PRESET, font_ui, s);
    combo_add(cb_qp, "Performance");
    combo_add(cb_qp, "Balanced");
    combo_add(cb_qp, "Quality");
    combo_set_sel(
        cb_qp,
        match st.base_cfg.quality_preset {
            QualityPreset::Performance => 0,
            QualityPreset::Balanced => 1,
            QualityPreset::Quality => 2,
        },
    );
    y += row_h;

    // Capture Backend
    create_static(hwnd, hinst, "Capture Backend", left_x, y + 3, label_w, 20, 0, font_ui, s);
    let cb_be = create_combo(hwnd, hinst, left_x + label_w, y, ctrl_w, combo_drop_h, IDC_BACKEND, font_ui, s);
    combo_add(cb_be, "Auto (WGC Win11 / DXGI Win10)");
    combo_add(cb_be, "WGC");
    combo_add(cb_be, "DXGI");
    combo_set_sel(
        cb_be,
        match st.base_cfg.capture_backend {
            CaptureBackendPref::Auto => 0,
            CaptureBackendPref::Wgc => 1,
            CaptureBackendPref::Dxgi => 2,
        },
    );
    y += row_h + 2;

    // Checkboxes
    let chk_cursor = create_checkbox(
        hwnd,
        hinst,
        "Capture mouse cursor",
        left_x,
        y,
        352,
        22,
        IDC_CURSOR,
        font_ui,
        s,
    );
    set_check(chk_cursor, st.base_cfg.capture_cursor);
    y += 25;

    let chk_vfr = create_checkbox(
        hwnd,
        hinst,
        "Idle frame skip (VFR — saves GPU/CPU/RAM)",
        left_x,
        y,
        352,
        22,
        IDC_IDLE_SKIP,
        font_ui,
        s,
    );
    set_check(chk_vfr, st.base_cfg.idle_frame_skip);
    y += 30;

    // Live RAM estimate label
    create_static(hwnd, hinst, "", left_x, y, 356, 36, IDC_RAM_EST, font_bold, s);

    // --- RIGHT COLUMN: AUDIO & GENERAL ---
    let mut ry = 14;
    create_static(hwnd, hinst, "AUDIO", right_x, ry, 350, 20, IDC_HDR_AUDIO, font_bold, s);
    ry += 26;

    let chk_sys = create_checkbox(
        hwnd,
        hinst,
        "Record system audio",
        right_x,
        ry,
        352,
        22,
        IDC_SYS_AUDIO,
        font_ui,
        s,
    );
    set_check(chk_sys, st.base_cfg.record_system_audio);
    ry += 26;

    create_static(hwnd, hinst, "Output Device", right_x, ry + 3, label_w, 20, 0, font_ui, s);
    let cb_sys_dev = create_combo(hwnd, hinst, right_x + label_w, ry, ctrl_w, combo_drop_h, IDC_SYS_DEVICE, font_ui, s);
    combo_add(cb_sys_dev, "Default");
    let mut sys_sel = 0usize;
    for (idx, dev) in st.output_devices.iter().enumerate() {
        combo_add(cb_sys_dev, &dev.name);
        if !st.base_cfg.system_audio_device.is_empty() && dev.id == st.base_cfg.system_audio_device {
            sys_sel = idx + 1;
        }
    }
    combo_set_sel(cb_sys_dev, sys_sel);
    ry += row_h + 2;

    let chk_mic = create_checkbox(
        hwnd,
        hinst,
        "Record microphone",
        right_x,
        ry,
        352,
        22,
        IDC_MIC_AUDIO,
        font_ui,
        s,
    );
    set_check(chk_mic, st.base_cfg.record_mic);
    ry += 26;

    create_static(hwnd, hinst, "Input Device", right_x, ry + 3, label_w, 20, 0, font_ui, s);
    let cb_mic_dev = create_combo(hwnd, hinst, right_x + label_w, ry, ctrl_w, combo_drop_h, IDC_MIC_DEVICE, font_ui, s);
    combo_add(cb_mic_dev, "Default");
    let mut mic_sel = 0usize;
    for (idx, dev) in st.input_devices.iter().enumerate() {
        combo_add(cb_mic_dev, &dev.name);
        if !st.base_cfg.mic_device.is_empty() && dev.id == st.base_cfg.mic_device {
            mic_sel = idx + 1;
        }
    }
    combo_set_sel(cb_mic_dev, mic_sel);
    ry += row_h;

    create_static(hwnd, hinst, "Mic Volume", right_x, ry + 3, label_w, 20, 0, font_ui, s);
    let cb_mic_vol = create_combo(hwnd, hinst, right_x + label_w, ry, ctrl_w, combo_drop_h, IDC_MIC_VOL, font_ui, s);
    let mut vol_sel = 2usize;
    for (idx, &v) in st.mic_vol_values.iter().enumerate() {
        combo_add(cb_mic_vol, &format!("{v}%"));
        if v == st.base_cfg.mic_volume {
            vol_sel = idx;
        }
    }
    combo_set_sel(cb_mic_vol, vol_sel);
    ry += row_h + 2;

    let chk_sep = create_checkbox(
        hwnd,
        hinst,
        "Separate audio tracks (for editing)",
        right_x,
        ry,
        352,
        22,
        IDC_SEPARATE_TRACKS,
        font_ui,
        s,
    );
    set_check(chk_sep, st.base_cfg.separate_audio_tracks);
    ry += 38;

    // --- GENERAL ---
    create_static(hwnd, hinst, "GENERAL", right_x, ry, 350, 20, IDC_HDR_GENERAL, font_bold, s);
    ry += 26;

    create_static(hwnd, hinst, "Output Folder", right_x, ry + 3, label_w, 20, 0, font_ui, s);
    let dir_display = if st.base_cfg.output_dir.trim().is_empty() {
        util::resolve_output_dir("").to_string_lossy().into_owned()
    } else {
        st.base_cfg.output_dir.clone()
    };
    let ed_dir = create_edit(
        hwnd,
        hinst,
        &dir_display,
        right_x + label_w,
        ry,
        156,
        ctrl_h,
        IDC_OUTPUT_DIR,
        font_ui,
        s,
    );
    let _ = ed_dir;
    create_button(
        hwnd,
        hinst,
        "Browse...",
        right_x + label_w + 162,
        ry,
        68,
        ctrl_h,
        IDC_BROWSE,
        BS_PUSHBUTTON,
        font_ui,
        s,
    );
    ry += row_h + 2;

    let chk_sort = create_checkbox(
        hwnd,
        hinst,
        "Sort clips into game folders (or Bureau)",
        right_x,
        ry,
        352,
        22,
        IDC_SORT_GAME_FOLDERS,
        font_ui,
        s,
    );
    set_check(chk_sort, st.base_cfg.sort_by_game_folder);
    ry += 25;

    let chk_sound = create_checkbox(
        hwnd,
        hinst,
        "Play sound on save",
        right_x,
        ry,
        352,
        22,
        IDC_PLAY_SOUND,
        font_ui,
        s,
    );
    set_check(chk_sound, st.base_cfg.play_sound);
    ry += 25;

    let chk_notif = create_checkbox(
        hwnd,
        hinst,
        "Show notification",
        right_x,
        ry,
        352,
        22,
        IDC_SHOW_NOTIF,
        font_ui,
        s,
    );
    set_check(chk_notif, st.base_cfg.show_notification);
    ry += 28;

    create_static(hwnd, hinst, "Theme", right_x, ry + 3, label_w, 20, 0, font_ui, s);
    let cb_theme = create_combo(hwnd, hinst, right_x + label_w, ry, ctrl_w, combo_drop_h, IDC_THEME, font_ui, s);
    combo_add(cb_theme, "System");
    combo_add(cb_theme, "Light");
    combo_add(cb_theme, "Dark");
    combo_set_sel(
        cb_theme,
        match st.base_cfg.theme {
            ThemePref::System => 0,
            ThemePref::Light => 1,
            ThemePref::Dark => 2,
        },
    );
    ry += row_h + 2;

    let chk_auto = create_checkbox(
        hwnd,
        hinst,
        "Start with Windows",
        right_x,
        ry,
        352,
        22,
        IDC_AUTOSTART,
        font_ui,
        s,
    );
    set_check(chk_auto, st.base_cfg.autostart);

    // --- BOTTOM ACTION BAR ---
    let bar_y = 480;
    create_static(
        hwnd,
        hinst,
        "Hotkey: Click button, press key combo (Backspace resets to Alt+F10).",
        left_x,
        bar_y + 6,
        510,
        20,
        IDC_HINT,
        font_ui,
        s,
    );
    create_button(
        hwnd,
        hinst,
        "Cancel",
        548,
        bar_y,
        92,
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
        650,
        bar_y,
        94,
        30,
        IDC_SAVE,
        BS_DEFPUSHBUTTON,
        font_bold,
        s,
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
                    return LRESULT(1);
                }
            }
            WM_CTLCOLORDLG | WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                if let Some(st) = ptr.as_ref() {
                    let hdc = HDC(wparam.0 as *mut c_void);
                    let ctrl = HWND(lparam.0 as *mut c_void);
                    let id = GetDlgCtrlID(ctrl);
                    let color = match id {
                        IDC_HDR_VIDEO | IDC_HDR_AUDIO | IDC_HDR_GENERAL | IDC_RAM_EST => {
                            st.colors.accent
                        }
                        IDC_HINT => st.colors.muted,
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
                                    let _ = SetWindowTextW(btn, w!("Press shortcut... (Esc cancel)"));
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
                            if let Some(picked) = browse_folder(hwnd) {
                                if let Ok(ed) = GetDlgItem(Some(hwnd), IDC_OUTPUT_DIR) {
                                    let w = util::wide(&picked);
                                    let _ = SetWindowTextW(ed, PCWSTR(w.as_ptr()));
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
                        (IDC_REPLAY_LEN, CBN_SELCHANGE) | (IDC_BITRATE, CBN_SELCHANGE) => {
                            update_ram_estimate(hwnd, st);
                            return LRESULT(0);
                        }
                        (IDC_THEME, CBN_SELCHANGE) => {
                            let theme = read_theme(hwnd);
                            util::apply_window_theme(hwnd, theme);
                            st.colors = ThemeColors::new(util::effective_dark_mode(theme));
                            let _ = RedrawWindow(
                                Some(hwnd),
                                None,
                                None,
                                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
                            );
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
        if let Ok(h) = GetDlgItem(Some(hwnd), IDC_SEPARATE_TRACKS) {
            let _ = EnableWindow(h, sys_on || mic_on);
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
            1 => VideoCodecPref::Hevc,
            2 => VideoCodecPref::H264,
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
        cfg.quality_preset = match combo_get_sel(hwnd, IDC_QUALITY_PRESET) {
            0 => QualityPreset::Performance,
            2 => QualityPreset::Quality,
            _ => QualityPreset::Balanced,
        };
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
        let h = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("STATIC"),
            PCWSTR(txt.as_ptr()),
            WS_CHILD | WS_VISIBLE,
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

unsafe fn combo_set_sel(cb: HWND, idx: usize) {
    unsafe {
        SendMessageW(cb, CB_SETCURSEL, Some(WPARAM(idx)), Some(LPARAM(0)));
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

unsafe fn set_check(chk: HWND, checked: bool) {
    unsafe {
        let val = if checked {
            BST_CHECKED.0 as usize
        } else {
            BST_UNCHECKED.0 as usize
        };
        SendMessageW(chk, BM_SETCHECK, Some(WPARAM(val)), Some(LPARAM(0)));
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
