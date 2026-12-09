//! On-demand Lossless Trim mini-window (`0 MB RAM` when closed).
//!
//! Features:
//! - Interactive GDI visual timeline bar with draggable start/end handles & real-time sync
//! - Native `IFileOpenDialog` clip switcher ("Open another clip...")
//! - Discord size indicator (`< 10 MB` green / `Discord Nitro` amber)
//! - Non-blocking worker-thread lossless MP4 export
//! - Keyboard navigation (`Enter` / `Escape` / `Tab`), dynamic Dark/Light theme (`WM_SETTINGCHANGE`),
//!   per-monitor DPI scaling (`WM_DPICHANGED`), and working set trim on close.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::thread;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreatePen, DeleteDC,
    DeleteObject, EndPaint, FillRect, FrameRect, GetStockObject, HDC, HFONT, HGDIOBJ,
    InvalidateRect, NULL_PEN, PAINTSTRUCT, PS_SOLID, RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE,
    RedrawWindow, RoundRect, SRCCOPY, ScreenToClient, SelectObject, SetBkColor, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetFocus, ReleaseCapture, SetCapture, SetFocus,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FileOpenDialog, IFileOpenDialog, IShellItem,
    SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyWindow, EN_CHANGE, GWLP_USERDATA, GetClientRect, GetCursorPos, GetDlgCtrlID,
    GetDlgItem, GetParent, GetWindowLongPtrW, HICON, HMENU, IDC_ARROW, IDC_SIZEWE, IsWindow,
    LoadCursorW, MB_ICONERROR, MB_OK, MessageBoxW, PostMessageW, RegisterClassExW, SM_CXSCREEN,
    SM_CYSCREEN, SW_HIDE, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW,
    SetCursor, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, WINDOW_EX_STYLE,
    WM_APP, WM_CAPTURECHANGED, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORDLG,
    WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_DPICHANGED, WM_ERASEBKGND, WM_KILLFOCUS, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCDESTROY, WM_PAINT, WM_SETCURSOR, WM_SETFOCUS, WM_SETICON,
    WM_SETTINGCHANGE, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_OVERLAPPED,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use crate::config::{LanguagePref, ThemePref};
use crate::settings::theme::{
    self, IDCANCEL_CMD, IDOK_CMD, SS_ENDELLIPSIS, SS_RIGHT, ThemeResources, create_button,
    create_checkbox, create_edit, create_static, create_static_styled, create_ui_fonts, get_check,
    get_edit_text, rescale_children_for_dpi, scale_px, set_check_id, set_text_id,
};
use crate::trim::{self, Mp4Info, TrimResult};
use crate::util::{self, TrayIconState};

const TRIM_CLASS: PCWSTR = w!("altf10.TrimWindow");
const TRIM_TIMELINE_CLASS: PCWSTR = w!("altf10.TrimTimeline");

const TRIM_W: i32 = 500;
const TRIM_H: i32 = 346;

const WM_TRIM_EXPORT_DONE: u32 = WM_APP + 40;

const MK_LBUTTON_FLAG: usize = 0x0001;
const HTCLIENT_CODE: u16 = 1;

const DISCORD_FREE_LIMIT_BYTES: u64 = 10_000_000;
const DISCORD_NITRO_LIMIT_BYTES: u64 = 50_000_000;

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
const IDC_TRIM_TIMELINE: i32 = 3016;
const IDC_TRIM_BROWSE: i32 = 3017;
const IDC_TRIM_DISCORD_BADGE: i32 = 3018;

const TRIM_ALL_IDS: &[i32] = &[
    IDC_TRIM_FILENAME,
    IDC_TRIM_BROWSE,
    IDC_TRIM_META,
    IDC_TRIM_TIMELINE,
    IDC_TRIM_LBL_START,
    IDC_TRIM_START,
    IDC_TRIM_LBL_END,
    IDC_TRIM_END,
    IDC_TRIM_PRESET_15,
    IDC_TRIM_PRESET_30,
    IDC_TRIM_PRESET_60,
    IDC_TRIM_ESTIMATE,
    IDC_TRIM_DISCORD_BADGE,
    IDC_TRIM_CLIPBOARD,
    IDC_TRIM_STATUS,
    IDC_TRIM_REVEAL,
    IDC_TRIM_CANCEL,
    IDC_TRIM_EXPORT,
];

const TRIM_BOLD_IDS: &[i32] = &[
    IDC_TRIM_FILENAME,
    IDC_TRIM_ESTIMATE,
    IDC_TRIM_DISCORD_BADGE,
    IDC_TRIM_EXPORT,
];

const TRIM_EXPLORER_IDS: &[i32] = &[
    IDC_TRIM_BROWSE,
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

const TRIM_EXPORT_LOCK_IDS: &[i32] = &[
    IDC_TRIM_BROWSE,
    IDC_TRIM_START,
    IDC_TRIM_END,
    IDC_TRIM_PRESET_15,
    IDC_TRIM_PRESET_30,
    IDC_TRIM_PRESET_60,
    IDC_TRIM_EXPORT,
];

static ACTIVE_TRIM_HWND: AtomicIsize = AtomicIsize::new(0);
static ACTIVE_TRIM_GEN: AtomicU64 = AtomicU64::new(0);
static NEXT_TRIM_GEN: AtomicU64 = AtomicU64::new(1);
static TRIM_CLASSES_REGISTERED: OnceLock<()> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Eq)]
enum TimelineDrag {
    None,
    Start,
    End,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiscordBadgeState {
    None,
    Free,
    Nitro,
}

struct TrimExportOutcome {
    generation: u64,
    result: std::io::Result<TrimResult>,
    copy_to_clipboard: bool,
}

struct TrimState {
    generation: u64,
    clip_path: PathBuf,
    info: Mp4Info,
    theme_pref: ThemePref,
    lang: LanguagePref,
    dpi: i32,
    range_start: f64,
    range_end: f64,
    dragging: TimelineDrag,
    updating_edits: bool,
    exporting: bool,
    discord_badge: DiscordBadgeState,
    last_exported: Option<PathBuf>,
    font_ui: HFONT,
    font_bold: HFONT,
    icon: HICON,
    theme: ThemeResources,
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

/// Return the currently open Trim window `HWND` if alive (for `IsDialogMessageW` routing).
pub(crate) fn active_trim_hwnd() -> Option<HWND> {
    let raw = ACTIVE_TRIM_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        return None;
    }
    let hwnd = HWND(raw as *mut c_void);
    if unsafe { IsWindow(Some(hwnd)).as_bool() } {
        Some(hwnd)
    } else {
        ACTIVE_TRIM_GEN.store(0, Ordering::Release);
        ACTIVE_TRIM_HWND.store(0, Ordering::Release);
        None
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
    theme_pref: ThemePref,
    language: LanguagePref,
    default_copy_clipboard: bool,
) {
    let fr = language == LanguagePref::Fr;

    unsafe {
        let existing = ACTIVE_TRIM_HWND.load(Ordering::Acquire);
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
            ACTIVE_TRIM_GEN.store(0, Ordering::Release);
            ACTIVE_TRIM_HWND.store(0, Ordering::Release);
        }

        let info = match trim::probe_mp4(&clip_path) {
            Ok(info) => info,
            Err(e) => {
                show_probe_error_dialog(owner, fr, &e);
                return;
            }
        };

        let hinstance = HINSTANCE(GetModuleHandleW(None).unwrap_or_default().0);
        TRIM_CLASSES_REGISTERED.get_or_init(|| {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(trim_wnd_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: TRIM_CLASS,
                ..Default::default()
            };
            RegisterClassExW(&wc);

            let tl_wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(timeline_wnd_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: TRIM_TIMELINE_CLASS,
                ..Default::default()
            };
            RegisterClassExW(&tl_wc);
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
        let s = |px: i32| -> i32 { scale_px(px, dpi) };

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

        let dark = util::effective_dark_mode(theme_pref);
        util::apply_window_theme(hwnd, theme_pref);

        let pad_x = 18;
        let content_w = TRIM_W - pad_x * 2; // 464 px
        let browse_w = 156;
        let filename_w = content_w - browse_w - 8;
        let fname = display_filename(&clip_path);
        let meta_text = format_clip_meta(&info, fr);

        create_static_styled(
            hwnd,
            hinstance,
            &fname,
            pad_x,
            15,
            filename_w,
            20,
            IDC_TRIM_FILENAME,
            SS_ENDELLIPSIS,
            font_bold,
            s,
        );
        create_button(
            hwnd,
            hinstance,
            if fr {
                "Ouvrir un autre clip..."
            } else {
                "Open another clip..."
            },
            pad_x + content_w - browse_w,
            11,
            browse_w,
            25,
            IDC_TRIM_BROWSE,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );
        create_static(
            hwnd,
            hinstance,
            &meta_text,
            pad_x,
            40,
            content_w,
            18,
            IDC_TRIM_META,
            font_ui,
            s,
        );

        // Interactive visual timeline bar (`altf10.TrimTimeline`)
        let _ = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            TRIM_TIMELINE_CLASS,
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP,
            s(pad_x),
            s(66),
            s(content_w),
            s(32),
            Some(hwnd),
            Some(HMENU(IDC_TRIM_TIMELINE as isize as *mut c_void)),
            Some(hinstance),
            None,
        );

        let start_str = "0.0".to_string();
        let end_str = format!("{:.1}", info.duration_secs);

        create_static(
            hwnd,
            hinstance,
            if fr { "Début (s)" } else { "Start (s)" },
            pad_x,
            111,
            72,
            20,
            IDC_TRIM_LBL_START,
            font_ui,
            s,
        );
        create_edit(
            hwnd,
            hinstance,
            &start_str,
            pad_x + 74,
            108,
            108,
            24,
            IDC_TRIM_START,
            font_ui,
            s,
        );
        create_static(
            hwnd,
            hinstance,
            if fr { "Fin (s)" } else { "End (s)" },
            pad_x + 236,
            111,
            60,
            20,
            IDC_TRIM_LBL_END,
            font_ui,
            s,
        );
        create_edit(
            hwnd,
            hinstance,
            &end_str,
            pad_x + 298,
            108,
            108,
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
            142,
            149,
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
            pad_x + 157,
            142,
            149,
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
            pad_x + 314,
            142,
            150,
            25,
            IDC_TRIM_PRESET_60,
            BS_PUSHBUTTON,
            font_ui,
            s,
        );

        let badge_w = 144;
        let est_w = content_w - badge_w - 6;
        create_static(
            hwnd,
            hinstance,
            "",
            pad_x,
            178,
            est_w,
            20,
            IDC_TRIM_ESTIMATE,
            font_bold,
            s,
        );
        create_static_styled(
            hwnd,
            hinstance,
            "",
            pad_x + content_w - badge_w,
            178,
            badge_w,
            20,
            IDC_TRIM_DISCORD_BADGE,
            SS_RIGHT,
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
            206,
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
            default_trim_hint(fr),
            pad_x,
            236,
            content_w,
            42,
            IDC_TRIM_STATUS,
            font_ui,
            s,
        );

        let bar_y = 300;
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
            TRIM_W - pad_x - 106 - 8 - 94,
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
            TRIM_W - pad_x - 106,
            bar_y,
            106,
            30,
            IDC_TRIM_EXPORT,
            BS_DEFPUSHBUTTON,
            font_bold,
            s,
        );

        theme::apply_dark_theme_to_controls(hwnd, &[], TRIM_EXPLORER_IDS, dark);

        let generation = NEXT_TRIM_GEN.fetch_add(1, Ordering::Relaxed);
        let initial_end = info.duration_secs.max(0.0);
        let state = Box::new(TrimState {
            generation,
            clip_path,
            info,
            theme_pref,
            lang: language,
            dpi,
            range_start: 0.0,
            range_end: initial_end,
            dragging: TimelineDrag::None,
            updating_edits: false,
            exporting: false,
            discord_badge: DiscordBadgeState::None,
            last_exported: None,
            font_ui,
            font_bold,
            icon,
            theme: ThemeResources::new(dark),
        });
        let ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        ACTIVE_TRIM_HWND.store(hwnd.0 as isize, Ordering::Release);
        ACTIVE_TRIM_GEN.store(generation, Ordering::Release);

        if let Some(st) = ptr.as_mut() {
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
                    FillRect(hdc, &rc, st.theme.bg_brush);

                    let dpi = st.dpi;
                    let div_rc = RECT {
                        left: scale_px(18, dpi),
                        top: scale_px(288, dpi),
                        right: scale_px(TRIM_W - 18, dpi),
                        bottom: scale_px(288, dpi) + 1,
                    };
                    FillRect(hdc, &div_rc, st.theme.divider_brush);
                    return LRESULT(1);
                }
            }
            WM_SETTINGCHANGE => {
                if let Some(st) = ptr.as_mut()
                    && st.theme_pref == ThemePref::System
                {
                    let new_dark = util::effective_dark_mode(ThemePref::System);
                    if new_dark != st.theme.dark {
                        util::apply_window_theme(hwnd, ThemePref::System);
                        st.theme = ThemeResources::new(new_dark);
                        theme::apply_dark_theme_to_controls(hwnd, &[], TRIM_EXPLORER_IDS, new_dark);
                        let _ = RedrawWindow(
                            Some(hwnd),
                            None,
                            None,
                            RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
                        );
                    }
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
                        IDC_TRIM_ESTIMATE => st.theme.palette.accent,
                        IDC_TRIM_DISCORD_BADGE => match st.discord_badge {
                            DiscordBadgeState::Free => st.theme.palette.success,
                            DiscordBadgeState::Nitro => st.theme.palette.warning,
                            DiscordBadgeState::None => st.theme.palette.muted,
                        },
                        IDC_TRIM_META | IDC_TRIM_STATUS => st.theme.palette.muted,
                        _ => st.theme.palette.text,
                    };
                    SetTextColor(hdc, color);
                    SetBkColor(hdc, st.theme.palette.bg);
                    SetBkMode(hdc, TRANSPARENT);
                    return LRESULT(st.theme.bg_brush.0 as isize);
                }
            }
            WM_CTLCOLOREDIT => {
                if let Some(st) = ptr.as_ref() {
                    let hdc = HDC(wparam.0 as *mut c_void);
                    SetTextColor(hdc, st.theme.palette.text);
                    SetBkColor(hdc, st.theme.palette.input_bg);
                    return LRESULT(st.theme.input_brush.0 as isize);
                }
            }
            WM_TRIM_EXPORT_DONE => {
                let res_ptr = lparam.0 as *mut TrimExportOutcome;
                if !res_ptr.is_null() {
                    let outcome = Box::from_raw(res_ptr);
                    if let Some(st) = ptr.as_mut()
                        && st.generation == outcome.generation
                    {
                        handle_trim_export_done(hwnd, st, *outcome);
                    } else if let Ok(res) = outcome.result {
                        crate::log_info!(
                            "Trimmed clip finished after dialog closed: {}",
                            res.output_path.display()
                        );
                    }
                }
                return LRESULT(0);
            }
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u32;

                // Handle modal file picker & probe error dialog without holding a live
                // `&mut TrimState` across nested modal message loops.
                if id == IDC_TRIM_BROWSE && code == BN_CLICKED {
                    let browse_args = ptr.as_ref().and_then(|st| {
                        if st.exporting {
                            None
                        } else {
                            Some((st.clip_path.clone(), st.lang))
                        }
                    });
                    if let Some((clip_path, lang)) = browse_args
                        && let Some(picked) = browse_mp4_clip(hwnd, &clip_path, lang)
                    {
                        match trim::probe_mp4(&picked) {
                            Ok(info) => {
                                if IsWindow(Some(hwnd)).as_bool() {
                                    let fresh_ptr =
                                        GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrimState;
                                    if let Some(st) = fresh_ptr.as_mut()
                                        && !st.exporting
                                    {
                                        apply_loaded_clip(hwnd, st, picked, info);
                                    }
                                }
                            }
                            Err(e) => {
                                if IsWindow(Some(hwnd)).as_bool() {
                                    show_probe_error_dialog(hwnd, lang == LanguagePref::Fr, &e);
                                }
                            }
                        }
                    }
                    return LRESULT(0);
                }

                // Destroy outside any live `&mut TrimState` borrow (`WM_NCDESTROY` frees `state`).
                if matches!(
                    (id, code),
                    (IDC_TRIM_CANCEL, BN_CLICKED) | (IDCANCEL_CMD, BN_CLICKED)
                ) {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }

                if let Some(st) = ptr.as_mut() {
                    match (id, code) {
                        (IDC_TRIM_START, EN_CHANGE) | (IDC_TRIM_END, EN_CHANGE) => {
                            if !st.updating_edits {
                                if let Some((start, end)) = read_valid_trim_range(hwnd, &st.info) {
                                    st.range_start = start;
                                    st.range_end = end;
                                    invalidate_timeline(hwnd);
                                }
                                update_trim_estimate(hwnd, st);
                            }
                            return LRESULT(0);
                        }
                        (IDC_TRIM_PRESET_15, BN_CLICKED) => {
                            if !st.exporting {
                                apply_trim_last_preset(hwnd, st, 15.0);
                            }
                            return LRESULT(0);
                        }
                        (IDC_TRIM_PRESET_30, BN_CLICKED) => {
                            if !st.exporting {
                                apply_trim_last_preset(hwnd, st, 30.0);
                            }
                            return LRESULT(0);
                        }
                        (IDC_TRIM_PRESET_60, BN_CLICKED) => {
                            if !st.exporting {
                                apply_trim_last_preset(hwnd, st, 60.0);
                            }
                            return LRESULT(0);
                        }
                        (IDC_TRIM_EXPORT, BN_CLICKED) | (IDOK_CMD, BN_CLICKED) => {
                            start_trim_export(hwnd, st);
                            return LRESULT(0);
                        }
                        (IDC_TRIM_REVEAL, BN_CLICKED) => {
                            if let Some(ref exported) = st.last_exported {
                                util::reveal_file_in_explorer(exported);
                            }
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
                ACTIVE_TRIM_GEN.store(0, Ordering::Release);
                ACTIVE_TRIM_HWND.store(0, Ordering::Release);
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

// =============================================================================
// Interactive Visual Timeline Bar (`altf10.TrimTimeline`)
// =============================================================================

struct TimelineMetrics {
    track_left: i32,
    track_right: i32,
    track_top: i32,
    track_bottom: i32,
    handle_w: i32,
    handle_h: i32,
    handle_top: i32,
    handle_bottom: i32,
}

impl TimelineMetrics {
    fn compute(rc: &RECT, dpi: i32) -> Self {
        let handle_w = scale_px(10, dpi).max(8);
        let handle_half = handle_w / 2;
        let pad_x = handle_half + scale_px(2, dpi).max(2);
        let track_left = rc.left + pad_x;
        let track_right = (rc.right - pad_x).max(track_left + 1);
        let track_h = scale_px(10, dpi).max(8);
        let center_y = (rc.top + rc.bottom) / 2;
        let track_top = center_y - track_h / 2;
        let track_bottom = track_top + track_h;
        let handle_h = scale_px(22, dpi).max(18).min((rc.bottom - rc.top - 4).max(10));
        let handle_top = center_y - handle_h / 2;
        let handle_bottom = handle_top + handle_h;

        Self {
            track_left,
            track_right,
            track_top,
            track_bottom,
            handle_w,
            handle_h,
            handle_top,
            handle_bottom,
        }
    }

    fn time_to_x(&self, secs: f64, duration: f64) -> i32 {
        let track_w = (self.track_right - self.track_left).max(1) as f64;
        let ratio = if duration > 0.0 {
            (secs / duration).clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.track_left + (ratio * track_w).round() as i32
    }

    fn x_to_time(&self, x: i32, duration: f64) -> f64 {
        if duration <= 0.0 {
            return 0.0;
        }
        let track_w = (self.track_right - self.track_left).max(1) as f64;
        let ratio = ((x - self.track_left) as f64 / track_w).clamp(0.0, 1.0);
        ratio * duration
    }
}

unsafe extern "system" fn timeline_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => return LRESULT(1),
            WM_SETFOCUS | WM_KILLFOCUS => {
                let _ = InvalidateRect(Some(hwnd), None, false);
                return LRESULT(0);
            }
            WM_SETCURSOR => {
                let hit = (lparam.0 & 0xFFFF) as u16;
                if hit == HTCLIENT_CODE
                    && let Ok(parent) = GetParent(hwnd)
                {
                    let ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *const TrimState;
                    if let Some(st) = ptr.as_ref() {
                        let mut rc = RECT::default();
                        let _ = GetClientRect(hwnd, &mut rc);
                        let m = TimelineMetrics::compute(&rc, st.dpi);
                        let mut pt = POINT::default();
                        let over_handle = if GetCursorPos(&mut pt).is_ok()
                            && ScreenToClient(hwnd, &mut pt).as_bool()
                        {
                            let xs = m.time_to_x(st.range_start, st.info.duration_secs);
                            let xe = m.time_to_x(st.range_end, st.info.duration_secs);
                            let hit_r = m.handle_w.max(10);
                            (pt.x - xs).abs() <= hit_r || (pt.x - xe).abs() <= hit_r
                        } else {
                            false
                        };
                        if (st.dragging != TimelineDrag::None || over_handle)
                            && let Ok(cur) = LoadCursorW(None, IDC_SIZEWE)
                        {
                            SetCursor(Some(cur));
                            return LRESULT(1);
                        }
                    }
                }
            }
            WM_LBUTTONDOWN => {
                if let Ok(parent) = GetParent(hwnd) {
                    let ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut TrimState;
                    if let Some(st) = ptr.as_mut()
                        && !st.exporting
                        && st.info.duration_secs > 0.0
                    {
                        let x = (lparam.0 & 0xFFFF) as i16 as i32;
                        let mut rc = RECT::default();
                        let _ = GetClientRect(hwnd, &mut rc);
                        let m = TimelineMetrics::compute(&rc, st.dpi);
                        let xs = m.time_to_x(st.range_start, st.info.duration_secs);
                        let xe = m.time_to_x(st.range_end, st.info.duration_secs);

                        st.dragging = if x <= xs {
                            TimelineDrag::Start
                        } else if x >= xe {
                            TimelineDrag::End
                        } else if (x - xs).abs() <= (x - xe).abs() {
                            TimelineDrag::Start
                        } else {
                            TimelineDrag::End
                        };

                        let _ = SetFocus(Some(hwnd));
                        SetCapture(hwnd);
                        apply_timeline_drag_x(parent, hwnd, st, &m, x);
                        return LRESULT(0);
                    }
                }
            }
            WM_MOUSEMOVE => {
                if (wparam.0 & MK_LBUTTON_FLAG) != 0
                    && let Ok(parent) = GetParent(hwnd)
                {
                    let ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut TrimState;
                    if let Some(st) = ptr.as_mut()
                        && st.dragging != TimelineDrag::None
                    {
                        let x = (lparam.0 & 0xFFFF) as i16 as i32;
                        let mut rc = RECT::default();
                        let _ = GetClientRect(hwnd, &mut rc);
                        let m = TimelineMetrics::compute(&rc, st.dpi);
                        apply_timeline_drag_x(parent, hwnd, st, &m, x);
                        return LRESULT(0);
                    }
                }
            }
            WM_LBUTTONUP => {
                if let Ok(parent) = GetParent(hwnd) {
                    let ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut TrimState;
                    if let Some(st) = ptr.as_mut()
                        && st.dragging != TimelineDrag::None
                    {
                        st.dragging = TimelineDrag::None;
                        let _ = ReleaseCapture();
                        let _ = InvalidateRect(Some(hwnd), None, false);
                        return LRESULT(0);
                    }
                }
            }
            WM_CAPTURECHANGED => {
                if let Ok(parent) = GetParent(hwnd) {
                    let ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut TrimState;
                    if let Some(st) = ptr.as_mut()
                        && st.dragging != TimelineDrag::None
                    {
                        st.dragging = TimelineDrag::None;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                return LRESULT(0);
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);

                if let Ok(parent) = GetParent(hwnd) {
                    let ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *const TrimState;
                    if let Some(st) = ptr.as_ref() {
                        paint_timeline(hwnd, hdc, &rc, st);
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

unsafe fn apply_timeline_drag_x(
    parent: HWND,
    timeline_hwnd: HWND,
    st: &mut TrimState,
    m: &TimelineMetrics,
    x: i32,
) {
    let dur = st.info.duration_secs.max(0.0);
    if dur <= 0.0 {
        return;
    }
    let min_gap = 0.1f64.min(dur * 0.5);
    let raw_t = m.x_to_time(x, dur);
    let snapped_t = ((raw_t * 10.0).round() / 10.0).clamp(0.0, dur);

    match st.dragging {
        TimelineDrag::Start => {
            let max_start = (st.range_end - min_gap).max(0.0);
            st.range_start = snapped_t.min(max_start);
            st.updating_edits = true;
            unsafe {
                set_text_id(parent, IDC_TRIM_START, &format!("{:.1}", st.range_start));
            }
            st.updating_edits = false;
        }
        TimelineDrag::End => {
            let min_end = (st.range_start + min_gap).min(dur);
            st.range_end = snapped_t.max(min_end);
            st.updating_edits = true;
            unsafe {
                set_text_id(parent, IDC_TRIM_END, &format!("{:.1}", st.range_end));
            }
            st.updating_edits = false;
        }
        TimelineDrag::None => return,
    }

    unsafe {
        update_trim_estimate(parent, st);
        let _ = InvalidateRect(Some(timeline_hwnd), None, false);
    }
}

unsafe fn paint_timeline(hwnd: HWND, hdc: HDC, rc: &RECT, st: &TrimState) {
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);

    unsafe {
        // Double-buffer for completely flicker-free handle dragging.
        let mem_dc = CreateCompatibleDC(Some(hdc));
        let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
        let (target_dc, prev_bmp) = if !mem_dc.is_invalid() && !mem_bmp.is_invalid() {
            let prev = SelectObject(mem_dc, HGDIOBJ(mem_bmp.0));
            (mem_dc, Some(prev))
        } else {
            (hdc, None)
        };

        let draw_rc = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        FillRect(target_dc, &draw_rc, st.theme.bg_brush);

        let m = TimelineMetrics::compute(&draw_rc, st.dpi);
        let track_r = (m.track_bottom - m.track_top).max(4);

        // 1. Rounded track background
        let border_pen = CreatePen(PS_SOLID, 1, st.theme.palette.timeline_border);
        let prev_pen = SelectObject(target_dc, HGDIOBJ(border_pen.0));
        let prev_brush = SelectObject(target_dc, HGDIOBJ(st.theme.timeline_track_brush.0));
        let _ = RoundRect(
            target_dc,
            m.track_left,
            m.track_top,
            m.track_right,
            m.track_bottom,
            track_r,
            track_r,
        );

        // 2. Highlighted selected range `[range_start .. range_end]`
        let xs = m.time_to_x(st.range_start, st.info.duration_secs);
        let xe = m.time_to_x(st.range_end, st.info.duration_secs);
        if xe > xs {
            let null_pen = GetStockObject(NULL_PEN);
            let _ = SelectObject(target_dc, null_pen);
            let _ = SelectObject(target_dc, HGDIOBJ(st.theme.timeline_range_brush.0));
            let range_r = (m.track_bottom - m.track_top - 2).max(2);
            let _ = RoundRect(
                target_dc,
                xs,
                m.track_top + 1,
                xe + 1,
                m.track_bottom,
                range_r,
                range_r,
            );
        }

        // 3. Crisp draggable start & end handles
        let accent_pen = CreatePen(PS_SOLID, 1, st.theme.palette.accent);
        let handle_r = scale_px(5, st.dpi).max(4);
        let handle_half = m.handle_w / 2;

        for (hx, is_active) in [
            (xs, st.dragging == TimelineDrag::Start),
            (xe, st.dragging == TimelineDrag::End),
        ] {
            let h_left = hx - handle_half;
            let h_right = h_left + m.handle_w;
            let pen = if is_active { accent_pen } else { border_pen };
            let brush = if is_active {
                st.theme.timeline_handle_active_brush
            } else {
                st.theme.timeline_handle_brush
            };
            let _ = SelectObject(target_dc, HGDIOBJ(pen.0));
            let _ = SelectObject(target_dc, HGDIOBJ(brush.0));
            let _ = RoundRect(
                target_dc,
                h_left,
                m.handle_top,
                h_right,
                m.handle_bottom,
                handle_r,
                handle_r,
            );

            // Subtle inner center grip line
            let grip_pad = (m.handle_h / 4).max(4);
            let grip_x = (h_left + h_right) / 2;
            let grip_rc = RECT {
                left: grip_x,
                top: m.handle_top + grip_pad,
                right: grip_x + 1,
                bottom: (m.handle_bottom - grip_pad).max(m.handle_top + grip_pad + 1),
            };
            FillRect(
                target_dc,
                &grip_rc,
                if is_active {
                    st.theme.tab_active_brush
                } else {
                    st.theme.divider_brush
                },
            );
        }

        // Restore GDI objects and free temporary pens
        let _ = SelectObject(target_dc, prev_brush);
        let _ = SelectObject(target_dc, prev_pen);
        if !border_pen.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(border_pen.0));
        }
        if !accent_pen.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(accent_pen.0));
        }

        // Keyboard focus ring when tabbed onto the timeline
        if GetFocus() == hwnd {
            FrameRect(target_dc, &draw_rc, st.theme.focus_brush);
        }

        if let Some(prev) = prev_bmp {
            let _ = BitBlt(hdc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
            let _ = SelectObject(mem_dc, prev);
        }
        if !mem_bmp.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(mem_bmp.0));
        }
        if !mem_dc.is_invalid() {
            let _ = DeleteDC(mem_dc);
        }
    }
}

unsafe fn invalidate_timeline(parent: HWND) {
    unsafe {
        if let Ok(tl) = GetDlgItem(Some(parent), IDC_TRIM_TIMELINE) {
            let _ = InvalidateRect(Some(tl), None, false);
        }
    }
}

// =============================================================================
// File Picker ("Open another clip...") & State Updates
// =============================================================================

/// Open a native `IFileOpenDialog` filtered to `*.mp4` starting in `current_clip`'s folder.
unsafe fn browse_mp4_clip(owner: HWND, current_clip: &Path, lang: LanguagePref) -> Option<PathBuf> {
    let fr = lang == LanguagePref::Fr;
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(opts | FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM)
            .ok()?;

        let title = if fr {
            w!("Choisir un clip MP4 à découper")
        } else {
            w!("Select MP4 Clip to Trim")
        };
        let _ = dialog.SetTitle(title);

        let filter_name = if fr {
            w!("Vidéos MP4 (*.mp4)")
        } else {
            w!("MP4 Videos (*.mp4)")
        };
        let specs = [COMDLG_FILTERSPEC {
            pszName: filter_name,
            pszSpec: w!("*.mp4"),
        }];
        let _ = dialog.SetFileTypes(&specs);
        let _ = dialog.SetFileTypeIndex(1);

        if let Some(parent_dir) = current_clip.parent()
            && parent_dir.is_dir()
        {
            let dir_w = util::wide(&parent_dir.to_string_lossy());
            if let Ok(folder_item) =
                SHCreateItemFromParsingName::<PCWSTR, _, IShellItem>(PCWSTR(dir_w.as_ptr()), None)
            {
                let _ = dialog.SetFolder(&folder_item);
            }
        }

        dialog.Show(Some(owner)).ok()?;
        let item = dialog.GetResult().ok()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = pwstr.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(pwstr.0 as *const c_void));
        path
    }
}

unsafe fn apply_loaded_clip(hwnd: HWND, st: &mut TrimState, new_path: PathBuf, info: Mp4Info) {
    let fr = st.lang == LanguagePref::Fr;

    st.clip_path = new_path;
    st.info = info;
    st.range_start = 0.0;
    st.range_end = st.info.duration_secs.max(0.0);
    st.last_exported = None;

    let fname = display_filename(&st.clip_path);
    let meta_text = format_clip_meta(&st.info, fr);

    unsafe {
        set_text_id(hwnd, IDC_TRIM_FILENAME, &fname);
        set_text_id(hwnd, IDC_TRIM_META, &meta_text);

        st.updating_edits = true;
        set_text_id(hwnd, IDC_TRIM_START, "0.0");
        set_text_id(hwnd, IDC_TRIM_END, &format!("{:.1}", st.range_end));
        st.updating_edits = false;

        set_text_id(hwnd, IDC_TRIM_STATUS, default_trim_hint(fr));
        set_text_id(hwnd, IDC_TRIM_CANCEL, if fr { "Annuler" } else { "Cancel" });
        if let Ok(btn) = GetDlgItem(Some(hwnd), IDC_TRIM_REVEAL) {
            let _ = ShowWindow(btn, SW_HIDE);
        }

        update_trim_estimate(hwnd, st);
        invalidate_timeline(hwnd);
    }
}

unsafe fn show_probe_error_dialog(owner: HWND, fr: bool, e: &std::io::Error) {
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
    unsafe {
        MessageBoxW(
            Some(owner),
            PCWSTR(body.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

// =============================================================================
// Formatting, Presets, Estimates & Discord Badge
// =============================================================================

fn display_filename(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clip.mp4")
        .to_string()
}

fn format_clip_meta(info: &Mp4Info, fr: bool) -> String {
    format!(
        "{}x{} • {} ({:.1} s) • {}",
        info.video_width,
        info.video_height,
        format_mmss_tenths(info.duration_secs),
        info.duration_secs,
        format_bytes_human(info.file_size_bytes, fr),
    )
}

fn default_trim_hint(fr: bool) -> &'static str {
    if fr {
        "Découpe instantanée sans ré-encodage (alignée sur l'image clé précédente)."
    } else {
        "Instant lossless trim (snaps start to the preceding keyframe)."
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

unsafe fn apply_trim_last_preset(hwnd: HWND, st: &mut TrimState, last_secs: f64) {
    let end = st.info.duration_secs.max(0.0);
    let start = (end - last_secs).max(0.0);
    st.range_start = start;
    st.range_end = end;
    st.updating_edits = true;
    unsafe {
        set_text_id(hwnd, IDC_TRIM_START, &format!("{start:.1}"));
        set_text_id(hwnd, IDC_TRIM_END, &format!("{end:.1}"));
    }
    st.updating_edits = false;
    unsafe {
        update_trim_estimate(hwnd, st);
        invalidate_timeline(hwnd);
    }
}

unsafe fn update_trim_estimate(hwnd: HWND, st: &mut TrimState) {
    let fr = st.lang == LanguagePref::Fr;
    unsafe {
        let prev_badge = st.discord_badge;
        let (est_text, badge_state, badge_text) = match read_valid_trim_range(hwnd, &st.info) {
            Some((start, end)) => {
                let est = trim::estimate_trimmed_bytes(&st.info, start, end);
                let dur = (end - start).max(0.0);
                let size_str = format_bytes_human(est, fr);
                let text = if fr {
                    format!("Taille estimée : ~{size_str} ({dur:.1} s)")
                } else {
                    format!("Estimated size: ~{size_str} ({dur:.1} s)")
                };
                let (badge, tag) = if est <= DISCORD_FREE_LIMIT_BYTES {
                    (
                        DiscordBadgeState::Free,
                        if fr {
                            "✓ Discord (< 10 Mo)"
                        } else {
                            "✓ Discord (< 10 MB)"
                        },
                    )
                } else if est <= DISCORD_NITRO_LIMIT_BYTES {
                    (DiscordBadgeState::Nitro, "Discord Nitro")
                } else {
                    (DiscordBadgeState::None, "")
                };
                (text, badge, tag)
            }
            None => {
                let text = if fr {
                    format!(
                        "Plage invalide (0.0 ≤ Début < Fin ≤ {:.1} s)",
                        st.info.duration_secs
                    )
                } else {
                    format!(
                        "Invalid range (0.0 ≤ Start < End ≤ {:.1} s)",
                        st.info.duration_secs
                    )
                };
                (text, DiscordBadgeState::None, "")
            }
        };

        st.discord_badge = badge_state;
        set_text_id(hwnd, IDC_TRIM_ESTIMATE, &est_text);
        set_text_id(hwnd, IDC_TRIM_DISCORD_BADGE, badge_text);
        if prev_badge != badge_state
            && let Ok(badge) = GetDlgItem(Some(hwnd), IDC_TRIM_DISCORD_BADGE)
        {
            let _ = RedrawWindow(Some(badge), None, None, RDW_INVALIDATE | RDW_ERASE);
        }
    }
}

// =============================================================================
// Non-blocking Worker Thread Lossless Export
// =============================================================================

unsafe fn set_export_controls_enabled(hwnd: HWND, enabled: bool) {
    unsafe {
        for &id in TRIM_EXPORT_LOCK_IDS {
            if let Ok(ctrl) = GetDlgItem(Some(hwnd), id) {
                let _ = EnableWindow(ctrl, enabled);
            }
        }
    }
}

unsafe fn start_trim_export(hwnd: HWND, st: &mut TrimState) {
    if st.exporting {
        return;
    }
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

        st.exporting = true;
        set_export_controls_enabled(hwnd, false);
        set_text_id(
            hwnd,
            IDC_TRIM_EXPORT,
            if fr { "Export..." } else { "Exporting..." },
        );
        set_text_id(
            hwnd,
            IDC_TRIM_STATUS,
            if fr {
                "Découpe sans ré-encodage en cours..."
            } else {
                "Exporting lossless clip..."
            },
        );

        let clip_path = st.clip_path.clone();
        let out_path = trim::default_trim_output_path(&st.clip_path);
        let copy_to_clipboard = get_check(hwnd, IDC_TRIM_CLIPBOARD);
        let hwnd_raw = hwnd.0 as usize;
        let generation = st.generation;

        let spawn_res = thread::Builder::new()
            .name("altf10-trim-export".to_string())
            .spawn(move || {
                let result = trim::trim_mp4(&clip_path, &out_path, start, end);
                let target = HWND(hwnd_raw as *mut c_void);
                if ACTIVE_TRIM_GEN.load(Ordering::Acquire) == generation
                    && ACTIVE_TRIM_HWND.load(Ordering::Acquire) == hwnd_raw as isize
                    && IsWindow(Some(target)).as_bool()
                {
                    let raw = Box::into_raw(Box::new(TrimExportOutcome {
                        generation,
                        result,
                        copy_to_clipboard,
                    }));
                    if PostMessageW(
                        Some(target),
                        WM_TRIM_EXPORT_DONE,
                        WPARAM(0),
                        LPARAM(raw as isize),
                    )
                    .is_err()
                    {
                        drop(Box::from_raw(raw));
                    }
                } else if let Ok(res) = result {
                    crate::log_info!(
                        "Trimmed clip finished after dialog closed: {}",
                        res.output_path.display()
                    );
                }
            });

        if let Err(e) = spawn_res {
            st.exporting = false;
            set_export_controls_enabled(hwnd, true);
            set_text_id(hwnd, IDC_TRIM_EXPORT, if fr { "Exporter" } else { "Export" });
            let msg = if fr {
                format!("Erreur lors du lancement de l'export : {e}")
            } else {
                format!("Failed to start export worker: {e}")
            };
            set_text_id(hwnd, IDC_TRIM_STATUS, &msg);
        }
    }
}

unsafe fn handle_trim_export_done(hwnd: HWND, st: &mut TrimState, outcome: TrimExportOutcome) {
    st.exporting = false;
    let fr = st.lang == LanguagePref::Fr;

    unsafe {
        set_export_controls_enabled(hwnd, true);
        set_text_id(hwnd, IDC_TRIM_EXPORT, if fr { "Exporter" } else { "Export" });

        match outcome.result {
            Ok(res) => {
                let copied = if outcome.copy_to_clipboard {
                    util::copy_file_to_clipboard(&res.output_path, Some(hwnd))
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
                    if fr {
                        " • Copié (Ctrl+V)"
                    } else {
                        " • Copied (Ctrl+V)"
                    }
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
