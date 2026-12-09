//! Shared Dark/Light theme resources, GDI painting helpers, DPI scaling, and Win32 control
//! builders used by both the Settings window and the Trim mini-window.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW,
    EnumFontFamiliesExW, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD, FillRect, FrameRect, GetDC, HBRUSH,
    HDC, HFONT, HGDIOBJ, LOGFONTW, OUT_DEFAULT_PRECIS, ReleaseDC, ScreenToClient, SelectObject,
    SetBkMode, SetTextColor, TEXTMETRICW, TRANSPARENT,
};
use windows::Win32::UI::Controls::{
    BST_CHECKED, BST_UNCHECKED, DRAWITEMSTRUCT, ODS_FOCUS, ODS_SELECTED,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_OWNERDRAW, CB_ADDSTRING, CB_GETCURSEL,
    CB_RESETCONTENT, CB_SETCURSEL, CBS_DROPDOWNLIST, CreateWindowExW, ES_AUTOHSCROLL, GetDlgItem,
    GetWindowRect, GetWindowTextW, HMENU, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW,
    SetWindowPos, SetWindowTextW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_SETFONT, WS_BORDER, WS_CHILD,
    WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{PCWSTR, w};

use crate::util;

// Standard Win32 STATIC control style bits (`WinUser.h`)
pub(crate) const SS_RIGHT: u32 = 0x0002;
pub(crate) const SS_NOPREFIX: u32 = 0x0080;
pub(crate) const SS_ENDELLIPSIS: u32 = 0x4000;

// Standard Win32 dialog command IDs sent by `IsDialogMessageW` on Enter / Escape.
pub(crate) const IDOK_CMD: i32 = 1;
pub(crate) const IDCANCEL_CMD: i32 = 2;

#[inline]
pub(crate) fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

#[inline]
pub(crate) fn scale_px(px: i32, dpi: i32) -> i32 {
    (px * dpi + 48) / 96
}

/// Semantic RGB color palette for Dark and Light mode.
#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub bg: COLORREF,
    pub input_bg: COLORREF,
    pub banner_bg: COLORREF,
    pub tab_active_bg: COLORREF,
    pub tab_inactive_bg: COLORREF,
    pub tab_hover_bg: COLORREF,
    pub tab_pressed_bg: COLORREF,
    pub capture_bg: COLORREF,
    pub divider: COLORREF,
    pub vu_track: COLORREF,
    pub vu_border: COLORREF,
    pub text: COLORREF,
    pub accent: COLORREF,
    pub muted: COLORREF,
    pub success: COLORREF,
    pub warning: COLORREF,
    pub focus_ring: COLORREF,
    pub timeline_track: COLORREF,
    pub timeline_range: COLORREF,
    pub timeline_handle: COLORREF,
    pub timeline_handle_active: COLORREF,
    pub timeline_border: COLORREF,
}

impl Palette {
    pub(crate) fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                bg: rgb(24, 24, 28),
                input_bg: rgb(36, 36, 44),
                banner_bg: rgb(33, 35, 48),
                tab_active_bg: rgb(42, 44, 58),
                tab_inactive_bg: rgb(29, 30, 38),
                tab_hover_bg: rgb(38, 40, 52),
                tab_pressed_bg: rgb(48, 51, 68),
                capture_bg: rgb(38, 40, 66),
                divider: rgb(52, 54, 68),
                vu_track: rgb(30, 32, 42),
                vu_border: rgb(64, 68, 86),
                text: rgb(240, 241, 246),
                accent: rgb(129, 140, 248),
                muted: rgb(148, 156, 170),
                success: rgb(52, 211, 153),
                warning: rgb(251, 191, 36),
                focus_ring: rgb(165, 180, 252),
                timeline_track: rgb(34, 36, 48),
                timeline_range: rgb(99, 102, 241),
                timeline_handle: rgb(240, 241, 248),
                timeline_handle_active: rgb(165, 180, 252),
                timeline_border: rgb(74, 78, 102),
            }
        } else {
            Self {
                bg: rgb(245, 246, 250),
                input_bg: rgb(255, 255, 255),
                banner_bg: rgb(233, 237, 248),
                tab_active_bg: rgb(255, 255, 255),
                tab_inactive_bg: rgb(235, 238, 246),
                tab_hover_bg: rgb(242, 245, 252),
                tab_pressed_bg: rgb(224, 229, 244),
                capture_bg: rgb(234, 237, 255),
                divider: rgb(214, 218, 230),
                vu_track: rgb(228, 232, 242),
                vu_border: rgb(196, 202, 218),
                text: rgb(24, 24, 28),
                accent: rgb(79, 70, 229),
                muted: rgb(100, 116, 139),
                success: rgb(22, 163, 74),
                warning: rgb(217, 119, 6),
                focus_ring: rgb(79, 70, 229),
                timeline_track: rgb(226, 231, 242),
                timeline_range: rgb(99, 102, 241),
                timeline_handle: rgb(255, 255, 255),
                timeline_handle_active: rgb(79, 70, 229),
                timeline_border: rgb(176, 184, 204),
            }
        }
    }
}

/// Owned GDI brushes matching `Palette`; automatically freed on `Drop`.
pub(crate) struct ThemeResources {
    pub dark: bool,
    pub palette: Palette,
    pub bg_brush: HBRUSH,
    pub input_brush: HBRUSH,
    pub banner_brush: HBRUSH,
    pub tab_active_brush: HBRUSH,
    pub tab_inactive_brush: HBRUSH,
    pub tab_hover_brush: HBRUSH,
    pub tab_pressed_brush: HBRUSH,
    pub capture_brush: HBRUSH,
    pub accent_brush: HBRUSH,
    pub warning_brush: HBRUSH,
    pub divider_brush: HBRUSH,
    pub focus_brush: HBRUSH,
    pub vu_track_brush: HBRUSH,
    pub vu_border_brush: HBRUSH,
    pub vu_green_brush: HBRUSH,
    pub vu_amber_brush: HBRUSH,
    pub vu_red_brush: HBRUSH,
    pub vu_gate_brush: HBRUSH,
    pub timeline_track_brush: HBRUSH,
    pub timeline_range_brush: HBRUSH,
    pub timeline_handle_brush: HBRUSH,
    pub timeline_handle_active_brush: HBRUSH,
}

impl ThemeResources {
    pub(crate) fn new(dark: bool) -> Self {
        let p = Palette::for_mode(dark);
        unsafe {
            Self {
                dark,
                palette: p,
                bg_brush: CreateSolidBrush(p.bg),
                input_brush: CreateSolidBrush(p.input_bg),
                banner_brush: CreateSolidBrush(p.banner_bg),
                tab_active_brush: CreateSolidBrush(p.tab_active_bg),
                tab_inactive_brush: CreateSolidBrush(p.tab_inactive_bg),
                tab_hover_brush: CreateSolidBrush(p.tab_hover_bg),
                tab_pressed_brush: CreateSolidBrush(p.tab_pressed_bg),
                capture_brush: CreateSolidBrush(p.capture_bg),
                accent_brush: CreateSolidBrush(p.accent),
                warning_brush: CreateSolidBrush(p.warning),
                divider_brush: CreateSolidBrush(p.divider),
                focus_brush: CreateSolidBrush(p.focus_ring),
                vu_track_brush: CreateSolidBrush(p.vu_track),
                vu_border_brush: CreateSolidBrush(p.vu_border),
                vu_green_brush: CreateSolidBrush(rgb(34, 197, 94)),
                vu_amber_brush: CreateSolidBrush(rgb(245, 158, 11)),
                vu_red_brush: CreateSolidBrush(rgb(239, 68, 68)),
                vu_gate_brush: CreateSolidBrush(if dark {
                    rgb(255, 245, 200)
                } else {
                    rgb(217, 119, 6)
                }),
                timeline_track_brush: CreateSolidBrush(p.timeline_track),
                timeline_range_brush: CreateSolidBrush(p.timeline_range),
                timeline_handle_brush: CreateSolidBrush(p.timeline_handle),
                timeline_handle_active_brush: CreateSolidBrush(p.timeline_handle_active),
            }
        }
    }
}

impl Drop for ThemeResources {
    fn drop(&mut self) {
        unsafe {
            for brush in [
                self.bg_brush,
                self.input_brush,
                self.banner_brush,
                self.tab_active_brush,
                self.tab_inactive_brush,
                self.tab_hover_brush,
                self.tab_pressed_brush,
                self.capture_brush,
                self.accent_brush,
                self.warning_brush,
                self.divider_brush,
                self.focus_brush,
                self.vu_track_brush,
                self.vu_border_brush,
                self.vu_green_brush,
                self.vu_amber_brush,
                self.vu_red_brush,
                self.vu_gate_brush,
                self.timeline_track_brush,
                self.timeline_range_brush,
                self.timeline_handle_brush,
                self.timeline_handle_active_brush,
            ] {
                if !brush.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(brush.0));
                }
            }
        }
    }
}

/// Prefer `"Segoe UI Variable Text"` on Windows 11, falling back cleanly to `"Segoe UI"` on Windows 10.
pub(crate) fn preferred_ui_font_face() -> PCWSTR {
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

pub(crate) unsafe fn create_ui_fonts(dpi: i32) -> (HFONT, HFONT) {
    let font_face = preferred_ui_font_face();
    unsafe {
        let font_ui = CreateFontW(
            -scale_px(13, dpi),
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
            -scale_px(13, dpi),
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

/// Apply Windows 11 native dark/light control theming to ComboBoxes and Explorer-themed controls.
pub(crate) unsafe fn apply_dark_theme_to_controls(
    hwnd: HWND,
    combo_ids: &[i32],
    explorer_ids: &[i32],
    dark: bool,
) {
    unsafe {
        for &id in combo_ids {
            if let Ok(ctrl) = GetDlgItem(Some(hwnd), id) {
                util::apply_control_theme(ctrl, dark, true);
            }
        }
        for &id in explorer_ids {
            if let Ok(ctrl) = GetDlgItem(Some(hwnd), id) {
                util::apply_control_theme(ctrl, dark, false);
            }
        }
    }
}

/// Paint one of the custom-themed Dark/Light tab buttons (`BS_OWNERDRAW`) with active accent
/// underline, hover/pressed visual states, and a crisp keyboard focus ring (`ODS_FOCUS`).
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn draw_tab_button(
    theme: &ThemeResources,
    dpi: i32,
    font_ui: HFONT,
    font_bold: HFONT,
    dis: &DRAWITEMSTRUCT,
    active: bool,
    hovered: bool,
) {
    unsafe {
        let hdc = dis.hDC;
        let rc = dis.rcItem;
        let pressed = (dis.itemState.0 & ODS_SELECTED.0) != 0;

        let bg_brush = if pressed {
            theme.tab_pressed_brush
        } else if active {
            theme.tab_active_brush
        } else if hovered {
            theme.tab_hover_brush
        } else {
            theme.tab_inactive_brush
        };
        FillRect(hdc, &rc, bg_brush);

        let accent_h = scale_px(2, dpi).max(2);
        if active {
            let bar = RECT {
                left: rc.left,
                top: rc.bottom - accent_h,
                right: rc.right,
                bottom: rc.bottom,
            };
            FillRect(hdc, &bar, theme.accent_brush);
        } else if pressed {
            FrameRect(hdc, &rc, theme.accent_brush);
        } else if hovered {
            FrameRect(hdc, &rc, theme.vu_border_brush);
        } else {
            FrameRect(hdc, &rc, theme.divider_brush);
        }

        // Keyboard focus indicator for `Tab` / arrow-key navigation.
        if (dis.itemState.0 & ODS_FOCUS.0) != 0 {
            let inset = scale_px(2, dpi).max(2);
            let bottom_inset = if active { accent_h + 1 } else { inset };
            let focus_rc = RECT {
                left: rc.left + inset,
                top: rc.top + inset,
                right: (rc.right - inset).max(rc.left + inset + 1),
                bottom: (rc.bottom - bottom_inset).max(rc.top + inset + 1),
            };
            FrameRect(hdc, &focus_rc, theme.focus_brush);
        }

        let mut text_buf = [0u16; 64];
        let len = GetWindowTextW(dis.hwndItem, &mut text_buf);
        if len > 0 {
            let prev_font = SelectObject(
                hdc,
                HGDIOBJ(if active { font_bold.0 } else { font_ui.0 }),
            );
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(
                hdc,
                if active || pressed || hovered {
                    theme.palette.text
                } else {
                    theme.palette.muted
                },
            );
            let mut text_rc = rc;
            if pressed {
                text_rc.top += 1;
                text_rc.bottom += 1;
            }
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

/// Paint an owner-drawn hotkey capture button (`BS_OWNERDRAW`) with accent highlight/border while
/// capturing, amber border when colliding with another hotkey, and hover/pressed/focus states.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn draw_hotkey_button(
    theme: &ThemeResources,
    dpi: i32,
    font_ui: HFONT,
    font_bold: HFONT,
    dis: &DRAWITEMSTRUCT,
    capturing: bool,
    colliding: bool,
    disabled_binding: bool,
    hovered: bool,
) {
    unsafe {
        let hdc = dis.hDC;
        let rc = dis.rcItem;
        let pressed = (dis.itemState.0 & ODS_SELECTED.0) != 0;

        let bg_brush = if capturing {
            theme.capture_brush
        } else if pressed {
            theme.tab_pressed_brush
        } else if hovered {
            theme.tab_hover_brush
        } else {
            theme.input_brush
        };
        FillRect(hdc, &rc, bg_brush);

        // Crisp border: 2px accent when capturing, 2px amber when colliding, 1px subtle otherwise.
        if capturing || colliding {
            let border_brush = if capturing {
                theme.accent_brush
            } else {
                theme.warning_brush
            };
            let border_w = scale_px(2, dpi).max(2);
            let top_rc = RECT {
                left: rc.left,
                top: rc.top,
                right: rc.right,
                bottom: (rc.top + border_w).min(rc.bottom),
            };
            let bot_rc = RECT {
                left: rc.left,
                top: (rc.bottom - border_w).max(rc.top),
                right: rc.right,
                bottom: rc.bottom,
            };
            let left_rc = RECT {
                left: rc.left,
                top: rc.top,
                right: (rc.left + border_w).min(rc.right),
                bottom: rc.bottom,
            };
            let right_rc = RECT {
                left: (rc.right - border_w).max(rc.left),
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            };
            FillRect(hdc, &top_rc, border_brush);
            FillRect(hdc, &bot_rc, border_brush);
            FillRect(hdc, &left_rc, border_brush);
            FillRect(hdc, &right_rc, border_brush);
        } else {
            FrameRect(
                hdc,
                &rc,
                if hovered || pressed {
                    theme.vu_border_brush
                } else {
                    theme.divider_brush
                },
            );
        }

        if (dis.itemState.0 & ODS_FOCUS.0) != 0 && !capturing {
            let inset = scale_px(2, dpi).max(2);
            let focus_rc = RECT {
                left: rc.left + inset,
                top: rc.top + inset,
                right: (rc.right - inset).max(rc.left + inset + 1),
                bottom: (rc.bottom - inset).max(rc.top + inset + 1),
            };
            FrameRect(hdc, &focus_rc, theme.focus_brush);
        }

        let mut text_buf = [0u16; 96];
        let len = GetWindowTextW(dis.hwndItem, &mut text_buf);
        if len > 0 {
            let prev_font = SelectObject(
                hdc,
                HGDIOBJ(if capturing { font_bold.0 } else { font_ui.0 }),
            );
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(
                hdc,
                if capturing {
                    theme.palette.accent
                } else if disabled_binding {
                    theme.palette.muted
                } else {
                    theme.palette.text
                },
            );
            let mut text_rc = rc;
            if pressed && !capturing {
                text_rc.top += 1;
                text_rc.bottom += 1;
            }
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

/// Paint the real-time segmented microphone VU meter and optional Noise Gate threshold marker.
pub(crate) unsafe fn draw_vu_meter(
    hdc: HDC,
    rc: &RECT,
    theme: &ThemeResources,
    vu_smoothed: f32,
    selected_gate_db: i32,
) {
    unsafe {
        FillRect(hdc, rc, theme.vu_track_brush);

        let pad = 2;
        let inner_w = (rc.right - rc.left - pad * 2).max(0);
        let level = vu_smoothed.clamp(0.0, 1.0);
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
                FillRect(hdc, &g_rc, theme.vu_green_brush);
            }

            if fill_w > green_end {
                let a_end = fill_w.min(amber_end);
                let a_rc = RECT {
                    left: left + green_end,
                    top,
                    right: left + a_end,
                    bottom,
                };
                FillRect(hdc, &a_rc, theme.vu_amber_brush);
            }

            if fill_w > amber_end {
                let r_rc = RECT {
                    left: left + amber_end,
                    top,
                    right: left + fill_w,
                    bottom,
                };
                FillRect(hdc, &r_rc, theme.vu_red_brush);
            }
        }

        // Draw crisp 2 px vertical threshold marker when Noise Gate is active.
        // `audio::compute_mic_vu_level` maps linear RMS `r` via `db = 20 * log10(r)`
        // onto `[-54 dB .. 0 dB] -> [0.0 .. 1.0]`.
        if selected_gate_db > -60 && inner_w > 2 {
            const VU_MIN_DB: f32 = -54.0;
            let rms_thresh = 10.0f32.powf(selected_gate_db as f32 / 20.0);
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
            FillRect(hdc, &marker_rc, theme.vu_gate_brush);
        }

        FrameRect(hdc, rc, theme.vu_border_brush);
    }
}

/// Exact 96-DPI base coordinates for a child control so `WM_DPICHANGED` scales directly from
/// 96 DPI without cumulative integer rounding drift across repeated monitor transitions.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CtrlRect96 {
    pub id: i32,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Rescale every child control recorded in `base_rects` directly from 96-DPI coordinates to `dpi`
/// and assign the appropriate UI or bold font.
pub(crate) unsafe fn apply_base_rects_for_dpi(
    parent: HWND,
    base_rects: &[CtrlRect96],
    bold_ids: &[i32],
    dpi: i32,
    font_ui: HFONT,
    font_bold: HFONT,
) {
    unsafe {
        for r in base_rects {
            let Ok(ctrl) = GetDlgItem(Some(parent), r.id) else {
                continue;
            };
            let _ = SetWindowPos(
                ctrl,
                None,
                scale_px(r.x, dpi),
                scale_px(r.y, dpi),
                scale_px(r.w, dpi).max(1),
                scale_px(r.h, dpi).max(1),
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let font = if bold_ids.contains(&r.id) {
                font_bold
            } else {
                font_ui
            };
            set_ctrl_font(ctrl, font);
        }
    }
}

#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) unsafe fn rescale_children_for_dpi(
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
    let combo_drop_h = scale_px(220, new_dpi);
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
// Shared Win32 Child Control Helpers
// =============================================================================

pub(crate) unsafe fn set_ctrl_font(hwnd: HWND, font: HFONT) {
    unsafe {
        SendMessageW(
            hwnd,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
    }
}

pub(crate) unsafe fn set_text_id(parent: HWND, id: i32, text: &str) {
    unsafe {
        if let Ok(ctrl) = GetDlgItem(Some(parent), id) {
            let w = util::wide(text);
            let _ = SetWindowTextW(ctrl, PCWSTR(w.as_ptr()));
        }
    }
}

pub(crate) unsafe fn is_ctrl_enabled(parent: HWND, id: i32) -> bool {
    unsafe {
        GetDlgItem(Some(parent), id)
            .map(|h| IsWindowEnabled(h).as_bool())
            .unwrap_or(true)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn create_ownerdraw_tab(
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
pub(crate) unsafe fn create_static(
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
        create_static_styled(parent, hinst, text, x, y, w_px, h_px, id, 0, font, s)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn create_static_styled(
    parent: HWND,
    hinst: HINSTANCE,
    text: &str,
    x: i32,
    y: i32,
    w_px: i32,
    h_px: i32,
    id: i32,
    extra_style: u32,
    font: HFONT,
    s: impl Fn(i32) -> i32,
) -> HWND {
    unsafe {
        let txt = util::wide(text);
        let style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(SS_NOPREFIX | extra_style);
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
pub(crate) unsafe fn create_combo(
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
pub(crate) unsafe fn create_checkbox(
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
pub(crate) unsafe fn create_button(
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
pub(crate) unsafe fn create_edit(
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

pub(crate) unsafe fn combo_add(cb: HWND, text: &str) {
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

pub(crate) unsafe fn combo_set_sel_id(parent: HWND, id: i32, idx: usize) {
    unsafe {
        if let Ok(cb) = GetDlgItem(Some(parent), id) {
            SendMessageW(cb, CB_SETCURSEL, Some(WPARAM(idx)), Some(LPARAM(0)));
        }
    }
}

pub(crate) unsafe fn combo_get_sel(parent: HWND, id: i32) -> usize {
    unsafe {
        let Ok(cb) = GetDlgItem(Some(parent), id) else {
            return 0;
        };
        let res = SendMessageW(cb, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
        if res < 0 { 0 } else { res as usize }
    }
}

pub(crate) unsafe fn rebuild_combo(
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

pub(crate) unsafe fn set_check_id(parent: HWND, id: i32, checked: bool) {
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

pub(crate) unsafe fn get_check(parent: HWND, id: i32) -> bool {
    unsafe {
        let Ok(chk) = GetDlgItem(Some(parent), id) else {
            return false;
        };
        SendMessageW(chk, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0
            == BST_CHECKED.0 as isize
    }
}

pub(crate) unsafe fn get_edit_text(parent: HWND, id: i32) -> String {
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
