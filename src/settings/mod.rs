//! On-demand native Win32 4-tab bilingual (FR / EN) Settings window with Windows 11 Dark Mode
//! polish, drift-free 96-DPI layout, keyboard navigation, dynamic theme/language sync, and a
//! real-time 20 Hz microphone VU meter.
//! Zero RAM in background: the window, controls, timer, GDI fonts, and brushes are created only
//! when opened and completely destroyed in `WM_DESTROY` / `WM_NCDESTROY`.

pub mod theme;
pub mod trim_ui;

mod hotkey;
mod i18n;
mod layout;
mod tab_audio;
mod tab_clips;
mod tab_system;
mod tab_video;

pub use trim_ui::open_trim_dialog;

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    DeleteObject, FillRect, HDC, HFONT, HGDIOBJ, InvalidateRect, OPAQUE, RDW_ALLCHILDREN,
    RDW_ERASE, RDW_INVALIDATE, RedrawWindow, SetBkColor, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_END, VK_HOME, VK_LEFT, VK_RIGHT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BN_CLICKED, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CBN_SELCHANGE, CS_HREDRAW, CS_VREDRAW,
    CallWindowProcW, CreateWindowExW, DLGC_WANTARROWS, DefWindowProcW, DestroyIcon, DestroyWindow,
    GWLP_USERDATA, GWLP_WNDPROC, GetClientRect, GetDlgCtrlID, GetDlgItem, GetParent,
    GetWindowLongPtrW, HICON, IDC_ARROW, IsWindow, KillTimer, LoadCursorW, RegisterClassExW,
    SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER,
    SendMessageW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowTextW,
    ShowWindow, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLORDLG,
    WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DESTROY, WM_DPICHANGED, WM_DRAWITEM,
    WM_ERASEBKGND, WM_GETDLGCODE, WM_KEYDOWN, WM_MOUSEMOVE, WM_NCDESTROY,
    WM_SETICON, WM_SETTINGCHANGE, WM_TIMER, WNDCLASSEXW, WNDPROC, WS_CAPTION, WS_CLIPCHILDREN,
    WS_OVERLAPPED, WS_SYSMENU,
};
use windows::core::{PCWSTR, w};

use crate::config::{Config, LanguagePref, ThemePref};
use crate::settings::hotkey::{HotkeySlot, HotkeyState};
use crate::settings::i18n::{UpdateStatusState, populate_localized_strings, window_title_w};
use crate::settings::layout::{
    BANNER_BOTTOM, BANNER_TOP, BAR_Y, BOLD_CTRL_IDS, BOT_DIV_Y, CLIENT_H, CLIENT_W, COMBO_IDS,
    CONTENT_W, EXPLORER_IDS, IDC_BITRATE, IDC_BROWSE, IDC_CANCEL, IDC_CHECK_UPDATES,
    IDC_GAMES_ONLY_HINT, IDC_GOP, IDC_HINT_HOTKEY, IDC_HOTKEY_CONFLICT, IDC_INSTALL_UPDATE,
    IDC_LANGUAGE, IDC_LBL_BITRATE, IDC_LBL_MIC_DEVICE, IDC_LBL_MIC_GATE, IDC_LBL_MIC_VOL,
    IDC_LBL_QUALITY_LEVEL, IDC_LBL_SYS_DEVICE, IDC_LBL_VU_METER, IDC_MIC_AUDIO,
    IDC_MIC_AUTO_DUCKING, IDC_MIC_DEVICE, IDC_MIC_GATE, IDC_MIC_HIGHPASS, IDC_MIC_MUTED,
    IDC_MIC_VOL, IDC_OPEN_LOG, IDC_OPEN_OUTPUT_DIR, IDC_OUTPUT_DIR, IDC_QUALITY_LEVEL, IDC_RAM_EST,
    IDC_RATE_CONTROL, IDC_REPLAY_LEN, IDC_RESET_DEFAULTS, IDC_SAVE, IDC_SEPARATE_TRACKS,
    IDC_STATUS_BANNER, IDC_SYS_AUDIO, IDC_SYS_DEVICE, IDC_TAB_AUDIO, IDC_TAB_CLIPS, IDC_TAB_SYSTEM,
    IDC_TAB_VIDEO, IDC_THEME, IDC_UPDATE_STATUS, IDC_VU_HINT, IDC_VU_METER, LayoutBuilder, PAD_X,
    TAB_AUDIO_IDS, TAB_BUTTON_IDS, TAB_CLIPS_IDS, TAB_DIV_Y, TAB_GAP, TAB_H, TAB_SYSTEM_IDS,
    TAB_VIDEO_IDS, TAB_Y,
};
use crate::settings::theme::{
    CtrlRect96, IDCANCEL_CMD, IDOK_CMD, SS_ENDELLIPSIS, ThemeResources, apply_base_rects_for_dpi,
    combo_get_sel, create_ui_fonts, get_edit_text, is_ctrl_enabled, scale_px, set_text_id,
};
use crate::types::{AudioDeviceInfo, MonitorInfo};
use crate::util::{self, TrayIconState, UpdateCheckResult};

const SETTINGS_CLASS: PCWSTR = w!("altf10.SettingsWindow");
pub(crate) const VU_METER_CLASS: PCWSTR = w!("altf10.VuMeter");

const TIMER_VU: usize = 1;
pub(crate) const WM_SETTINGS_UPDATE_RESULT: u32 = WM_APP + 30;
pub(crate) const WM_SETTINGS_UPDATE_DOWNLOAD_DONE: u32 = WM_APP + 31;

pub(crate) static ACTIVE_SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);
pub(crate) static ACTIVE_SETTINGS_GEN: AtomicU64 = AtomicU64::new(0);
static NEXT_SETTINGS_GEN: AtomicU64 = AtomicU64::new(1);
static CLASSES_REGISTERED: OnceLock<()> = OnceLock::new();

pub(crate) struct SettingsUpdateResultPayload {
    pub generation: u64,
    pub outcome: UpdateCheckResult,
}

pub(crate) struct SettingsUpdateDownloadPayload {
    pub generation: u64,
    pub outcome: Result<PathBuf, String>,
}

pub(crate) struct SettingsState {
    pub generation: u64,
    pub owner: HWND,
    pub base_cfg: Config,
    pub live_status: String,
    pub mic_level: Arc<AtomicU32>,
    pub vu_smoothed: f32,
    pub vu_timer_active: bool,
    pub active_tab: usize,
    pub hovered_tab: Option<usize>,
    pub orig_tab_proc: WNDPROC,
    pub lang: LanguagePref,
    pub checking_updates: bool,
    pub installing_update: bool,
    pub update_available_sha: Option<String>,
    pub update_status: UpdateStatusState,
    pub on_apply: Box<dyn Fn(Config) + Send + 'static>,
    pub dpi: i32,
    pub hotkeys: HotkeyState,
    pub base_rects: Vec<CtrlRect96>,

    pub replay_values: Vec<u32>,
    pub short_clip_values: Vec<u32>,
    pub monitors: Vec<MonitorInfo>,
    pub res_values: Vec<u32>,
    pub fps_values: Vec<u32>,
    pub bitrate_values: Vec<u32>,
    pub quality_values: Vec<u32>,
    pub gop_values: Vec<u32>,
    pub output_devices: Vec<AudioDeviceInfo>,
    pub input_devices: Vec<AudioDeviceInfo>,
    pub mic_vol_values: Vec<u32>,
    pub mic_gate_values: Vec<i32>,
    pub selected_gate_db: i32,

    pub font_ui: HFONT,
    pub font_bold: HFONT,
    pub icon: HICON,
    pub theme: ThemeResources,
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
                    st.live_status = live_status;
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
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(tab_audio::vu_meter_wnd_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: VU_METER_CLASS,
                ..Default::default()
            };
            RegisterClassExW(&vu_wc);
        });

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
        let ex_style = WINDOW_EX_STYLE(0);
        let title_w = window_title_w(current.language);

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
        let mut short_clip_values = vec![15, 30, 45, 60, 90, 120];
        let clamped_short = current.short_clip_seconds.clamp(5, 120);
        if !short_clip_values.contains(&clamped_short) {
            short_clip_values.push(clamped_short);
            short_clip_values.sort_unstable();
        }
        let mut res_values = vec![0, 720, 1080, 1440, 2160];
        if !res_values.contains(&current.resolution) {
            res_values.push(current.resolution);
            res_values.sort_unstable();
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
        let hotkeys = HotkeyState::from_config(&current);
        let mut state = Box::new(SettingsState {
            generation,
            owner,
            base_cfg: current,
            live_status,
            mic_level,
            vu_smoothed: 0.0,
            vu_timer_active: false,
            active_tab: 0,
            hovered_tab: None,
            orig_tab_proc: None,
            lang,
            checking_updates: false,
            installing_update: false,
            update_available_sha: None,
            update_status: UpdateStatusState::Idle,
            on_apply,
            dpi,
            hotkeys,
            base_rects: Vec::with_capacity(96),
            replay_values,
            short_clip_values,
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
            tab_audio::sync_audio_enabled(hwnd);
            tab_video::sync_rate_control_enabled(hwnd);
            // Initial tab is 0 (Video) -> `TIMER_VU` stays stopped until user selects Audio tab.
            switch_tab(hwnd, st, 0);
            let cfg = collect_config(hwnd, st);
            tab_video::update_ram_estimate(hwnd, st, &cfg);
        }

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

unsafe fn build_controls(hwnd: HWND, hinst: HINSTANCE, st: &mut SettingsState, dpi: i32) {
    let mut base_rects = std::mem::take(&mut st.base_rects);
    let font_ui = st.font_ui;
    let font_bold = st.font_bold;

    unsafe {
        let mut b = LayoutBuilder::new(hwnd, hinst, dpi, font_ui, font_bold, &mut base_rects);

        // --- TOP LIVE STATUS BANNER ---
        b.static_styled(
            &st.live_status,
            PAD_X + 8,
            15,
            CONTENT_W - 16,
            20,
            IDC_STATUS_BANNER,
            SS_ENDELLIPSIS,
            true,
        );

        // --- 4 CUSTOM-THEMED OWNER-DRAW TAB BUTTONS ---
        let tab_w = (CONTENT_W - TAB_GAP * 3) / 4;
        for (idx, &tab_id) in TAB_BUTTON_IDS.iter().enumerate() {
            let x = PAD_X + idx as i32 * (tab_w + TAB_GAP);
            let btn = b.ownerdraw_button("", x, TAB_Y, tab_w, TAB_H, tab_id, true);
            let prev = SetWindowLongPtrW(
                btn,
                GWLP_WNDPROC,
                tab_btn_proc as *const () as usize as isize,
            );
            if st.orig_tab_proc.is_none() {
                st.orig_tab_proc = std::mem::transmute::<isize, WNDPROC>(prev);
            }
        }

        // --- 4 TAB PANELS ---
        tab_video::build_controls(&mut b);
        tab_audio::build_controls(&mut b);
        tab_clips::build_controls(&mut b, st);
        tab_system::build_controls(&mut b);

        // --- BOTTOM ACTION BAR (always visible) ---
        b.button(
            "",
            PAD_X,
            BAR_Y,
            132,
            30,
            IDC_RESET_DEFAULTS,
            BS_PUSHBUTTON,
            false,
        );
        b.button(
            "",
            CLIENT_W - PAD_X - 106 - 8 - 96,
            BAR_Y,
            96,
            30,
            IDC_CANCEL,
            BS_PUSHBUTTON,
            false,
        );
        b.button(
            "",
            CLIENT_W - PAD_X - 106,
            BAR_Y,
            106,
            30,
            IDC_SAVE,
            BS_DEFPUSHBUTTON,
            true,
        );
    }

    st.base_rects = base_rects;

    unsafe {
        let initial_lang = st.lang;
        populate_localized_strings(hwnd, st, initial_lang, false);
        let initial_cfg = st.base_cfg.clone();
        apply_config_to_controls(hwnd, st, &initial_cfg);
    }
}

/// Toggle visibility of each tab's child controls and run `TIMER_VU` (50 ms) ONLY on Tab 1 (Audio).
unsafe fn switch_tab(hwnd: HWND, st: &mut SettingsState, tab: usize) {
    let target = tab.min(3);
    if st.active_tab != target {
        unsafe {
            hotkey::cancel_capture(hwnd, st);
        }
    }
    st.active_tab = target;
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
        tab_video::apply_config(hwnd, st, cfg);
        tab_audio::apply_config(hwnd, st, cfg);
        tab_clips::apply_config(hwnd, st, cfg);
        tab_system::apply_config(hwnd, cfg);
    }
}

unsafe fn collect_config(hwnd: HWND, st: &SettingsState) -> Config {
    let mut cfg = st.base_cfg.clone();
    unsafe {
        tab_video::collect_config(hwnd, st, &mut cfg);
        tab_audio::collect_config(hwnd, st, &mut cfg);
        tab_clips::collect_config(hwnd, st, &mut cfg);
        tab_system::collect_config(hwnd, &mut cfg);
    }
    cfg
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

/// Subclassed window proc for the 4 tab buttons: supports Left/Right/Home/End keyboard switching
/// when a tab button has focus, plus hover tracking for `theme::draw_tab_button`.
unsafe extern "system" fn tab_btn_proc(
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
        let orig = st.orig_tab_proc;
        let id = GetDlgCtrlID(hwnd);
        let tab_idx = TAB_BUTTON_IDS.iter().position(|&tid| tid == id);

        match msg {
            WM_GETDLGCODE => {
                let base = CallWindowProcW(orig, hwnd, msg, wparam, lparam).0;
                return LRESULT(base | (DLGC_WANTARROWS as isize));
            }
            WM_KEYDOWN => {
                if let Some(cur) = tab_idx {
                    let vk = wparam.0 as u16;
                    let next = if vk == VK_LEFT.0 {
                        Some((cur + TAB_BUTTON_IDS.len() - 1) % TAB_BUTTON_IDS.len())
                    } else if vk == VK_RIGHT.0 {
                        Some((cur + 1) % TAB_BUTTON_IDS.len())
                    } else if vk == VK_HOME.0 {
                        Some(0)
                    } else if vk == VK_END.0 {
                        Some(TAB_BUTTON_IDS.len() - 1)
                    } else {
                        None
                    };
                    if let Some(target) = next {
                        switch_tab(parent, st, target);
                        if let Ok(btn) = GetDlgItem(Some(parent), TAB_BUTTON_IDS[target]) {
                            let _ = SetFocus(Some(btn));
                        }
                        return LRESULT(0);
                    }
                }
            }
            WM_MOUSEMOVE => {
                if let Some(idx) = tab_idx
                    && st.hovered_tab != Some(idx)
                {
                    st.hovered_tab = Some(idx);
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            WM_MOUSELEAVE => {
                if let Some(idx) = tab_idx
                    && st.hovered_tab == Some(idx)
                {
                    st.hovered_tab = None;
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            _ => {}
        }

        CallWindowProcW(orig, hwnd, msg, wparam, lparam)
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
                        left: s(PAD_X),
                        top: s(BANNER_TOP),
                        right: s(CLIENT_W - PAD_X),
                        bottom: s(BANNER_BOTTOM),
                    };
                    FillRect(hdc, &banner_rc, st.theme.banner_brush);

                    // 1px divider below tab bar
                    let tab_div_rc = RECT {
                        left: s(PAD_X),
                        top: s(TAB_DIV_Y),
                        right: s(CLIENT_W - PAD_X),
                        bottom: s(TAB_DIV_Y) + 1,
                    };
                    FillRect(hdc, &tab_div_rc, st.theme.divider_brush);

                    // 1px divider above bottom action bar
                    let bot_div_rc = RECT {
                        left: s(PAD_X),
                        top: s(BOT_DIV_Y),
                        right: s(CLIENT_W - PAD_X),
                        bottom: s(BOT_DIV_Y) + 1,
                    };
                    FillRect(hdc, &bot_div_rc, st.theme.divider_brush);
                    return LRESULT(1);
                }
            }
            WM_SETTINGCHANGE => {
                if let Some(st) = ptr.as_mut()
                    && tab_system::read_theme(hwnd) == ThemePref::System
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
                            st.hovered_tab == Some(tab_idx),
                        );
                        return LRESULT(1);
                    }
                    if let Some(slot) = HotkeySlot::from_control_id(id) {
                        theme::draw_hotkey_button(
                            &st.theme,
                            st.dpi,
                            st.font_ui,
                            st.font_bold,
                            dis,
                            st.hotkeys.capturing == Some(slot),
                            st.hotkeys.is_slot_colliding(slot),
                            st.hotkeys.binding(slot).is_disabled(),
                            st.hotkeys.hovered == Some(slot),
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
                        IDC_HOTKEY_CONFLICT => st.theme.palette.warning,
                        IDC_RAM_EST | IDC_LBL_VU_METER | layout::IDC_HDR_UPDATES => {
                            st.theme.palette.accent
                        }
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
                        IDC_LBL_SYS_DEVICE => {
                            if is_ctrl_enabled(hwnd, IDC_SYS_DEVICE) {
                                st.theme.palette.text
                            } else {
                                st.theme.palette.muted
                            }
                        }
                        IDC_LBL_MIC_DEVICE => {
                            if is_ctrl_enabled(hwnd, IDC_MIC_DEVICE) {
                                st.theme.palette.text
                            } else {
                                st.theme.palette.muted
                            }
                        }
                        IDC_LBL_MIC_VOL => {
                            if is_ctrl_enabled(hwnd, IDC_MIC_VOL) {
                                st.theme.palette.text
                            } else {
                                st.theme.palette.muted
                            }
                        }
                        IDC_LBL_MIC_GATE => {
                            if is_ctrl_enabled(hwnd, IDC_MIC_GATE) {
                                st.theme.palette.text
                            } else {
                                st.theme.palette.muted
                            }
                        }
                        IDC_MIC_HIGHPASS
                        | IDC_MIC_AUTO_DUCKING
                        | IDC_MIC_MUTED
                        | IDC_SEPARATE_TRACKS => {
                            if is_ctrl_enabled(hwnd, id) {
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
                    tab_audio::tick_vu_meter(hwnd, st);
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

                        apply_base_rects_for_dpi(
                            hwnd,
                            &st.base_rects,
                            BOLD_CTRL_IDS,
                            new_dpi,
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
            WM_SETTINGS_UPDATE_RESULT => {
                let res_ptr = lparam.0 as *mut SettingsUpdateResultPayload;
                if !res_ptr.is_null() {
                    let payload = Box::from_raw(res_ptr);
                    if let Some(st) = ptr.as_mut()
                        && st.generation == payload.generation
                    {
                        tab_system::handle_settings_update_result(hwnd, st, payload.outcome);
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
                        tab_system::handle_settings_update_download_done(hwnd, st, payload.outcome)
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
                        && let Some(picked) = tab_clips::browse_folder(hwnd, lang)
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

                // Handle Open Output Folder outside any live `&mut SettingsState` borrow because
                // an invalid folder path displays a modal `MessageBoxW`.
                if id == IDC_OPEN_OUTPUT_DIR && code == BN_CLICKED {
                    let lang = ptr.as_ref().map(|st| st.lang);
                    if let Some(lang) = lang {
                        tab_clips::open_output_folder(hwnd, lang);
                    }
                    return LRESULT(0);
                }

                // Handle Save / Cancel so modal validation warnings and `DestroyWindow(hwnd)` run
                // outside any live `&mut SettingsState` borrow (`WM_NCDESTROY` synchronously frees `state`).
                if matches!(
                    (id, code),
                    (IDC_SAVE, BN_CLICKED)
                        | (IDOK_CMD, BN_CLICKED)
                        | (IDC_CANCEL, BN_CLICKED)
                        | (IDCANCEL_CMD, BN_CLICKED)
                ) {
                    let is_save = matches!(id, IDC_SAVE | IDOK_CMD);
                    let mut invalid_dir_err = None;
                    let mut err_lang = LanguagePref::Fr;

                    let should_destroy = if let Some(st) = ptr.as_mut() {
                        if st.hotkeys.is_capturing() {
                            false
                        } else if is_save {
                            if let Some((_, slot_b)) = st.hotkeys.first_collision() {
                                switch_tab(hwnd, st, 2);
                                hotkey::refresh_hotkey_ui(hwnd, st);
                                if let Ok(btn) = GetDlgItem(Some(hwnd), slot_b.control_id()) {
                                    let _ = SetFocus(Some(btn));
                                }
                                false
                            } else {
                                let raw_dir = get_edit_text(hwnd, IDC_OUTPUT_DIR);
                                match tab_clips::validate_output_dir(&raw_dir) {
                                    Ok(_) => {
                                        let new_cfg = collect_config(hwnd, st);
                                        (st.on_apply)(new_cfg);
                                        true
                                    }
                                    Err(err) => {
                                        switch_tab(hwnd, st, 2);
                                        if let Ok(ed) = GetDlgItem(Some(hwnd), IDC_OUTPUT_DIR) {
                                            let _ = SetFocus(Some(ed));
                                        }
                                        err_lang = st.lang;
                                        invalid_dir_err = Some(err);
                                        false
                                    }
                                }
                            }
                        } else {
                            true
                        }
                    } else {
                        false
                    };

                    if let Some(err) = invalid_dir_err {
                        tab_clips::show_output_dir_error(hwnd, err_lang, &err);
                    } else if should_destroy {
                        let _ = DestroyWindow(hwnd);
                    }
                    return LRESULT(0);
                }

                if let Some(st) = ptr.as_mut() {
                    if code == BN_CLICKED
                        && let Some(slot) = HotkeySlot::from_control_id(id)
                    {
                        hotkey::toggle_capture(hwnd, st, slot);
                        return LRESULT(0);
                    }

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
                        (IDC_SYS_AUDIO, BN_CLICKED)
                        | (IDC_MIC_AUDIO, BN_CLICKED)
                        | (IDC_SEPARATE_TRACKS, BN_CLICKED) => {
                            tab_audio::sync_audio_enabled(hwnd);
                            let cfg = collect_config(hwnd, st);
                            tab_video::update_ram_estimate(hwnd, st, &cfg);
                            return LRESULT(0);
                        }
                        (IDC_RATE_CONTROL, CBN_SELCHANGE) => {
                            tab_video::sync_rate_control_enabled(hwnd);
                            let cfg = collect_config(hwnd, st);
                            tab_video::update_ram_estimate(hwnd, st, &cfg);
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
                            let cfg = collect_config(hwnd, st);
                            tab_video::update_ram_estimate(hwnd, st, &cfg);
                            return LRESULT(0);
                        }
                        (IDC_THEME, CBN_SELCHANGE) => {
                            let theme_pref = tab_system::read_theme(hwnd);
                            apply_live_theme(hwnd, st, theme_pref);
                            return LRESULT(0);
                        }
                        (IDC_LANGUAGE, CBN_SELCHANGE) => {
                            let lang = tab_system::read_language(hwnd);
                            populate_localized_strings(hwnd, st, lang, true);
                            let cfg = collect_config(hwnd, st);
                            tab_video::update_ram_estimate(hwnd, st, &cfg);
                            return LRESULT(0);
                        }
                        (IDC_CHECK_UPDATES, BN_CLICKED) => {
                            tab_system::start_settings_update_check(hwnd, st);
                            return LRESULT(0);
                        }
                        (IDC_INSTALL_UPDATE, BN_CLICKED) => {
                            tab_system::start_settings_update_download(hwnd, st);
                            return LRESULT(0);
                        }
                        (IDC_OPEN_LOG, BN_CLICKED) => {
                            util::open_log_file();
                            return LRESULT(0);
                        }
                        (IDC_RESET_DEFAULTS, BN_CLICKED) => {
                            let defaults = Config::default();
                            st.base_cfg = defaults.clone();
                            populate_localized_strings(hwnd, st, defaults.language, false);
                            apply_config_to_controls(hwnd, st, &defaults);
                            tab_audio::sync_audio_enabled(hwnd);
                            tab_video::sync_rate_control_enabled(hwnd);
                            apply_live_theme(hwnd, st, defaults.theme);
                            let cfg = collect_config(hwnd, st);
                            tab_video::update_ram_estimate(hwnd, st, &cfg);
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
