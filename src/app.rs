//! Native Win32 system tray application, global hotkey handler, non-blocking replay saver,
//! and lifecycle owner for the capture pipeline and ring buffer.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIIF_NOSOUND, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFY_ICON_INFOTIP_FLAGS, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    HICON, HMENU, IsWindow, KillTimer, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    MF_UNCHECKED, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
    SetForegroundWindow, SetTimer, SetWindowLongPtrW, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_COMMAND,
    WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_NCDESTROY, WM_NULL, WM_RBUTTONUP, WM_TIMER,
    WNDCLASSEXW, WS_OVERLAPPED,
};
use windows::core::{PCWSTR, w};

use crate::clock::SECOND;
use crate::config::Config;
use crate::pipeline::Pipeline;
use crate::ring::RingBuffer;
use crate::settings;
use crate::util::{self, TrayIconState};

pub const WINDOW_CLASS: PCWSTR = w!("altf10.TrayWindow");
pub const WM_SHOW_SETTINGS: u32 = WM_APP + 10;

const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_SAVE_DONE: u32 = WM_APP + 2;
const WM_APPLY_CONFIG: u32 = WM_APP + 3;

const TRAY_ICON_ID: u32 = 1;
const HOTKEY_ID: i32 = 1;

const TIMER_STATUS: usize = 1;
const TIMER_FLASH_RESET: usize = 2;

const IDM_SAVE: usize = 2001;
const IDM_PAUSE_RESUME: usize = 2002;
const IDM_MUTE_MIC: usize = 2003;
const IDM_OPEN_LAST_CLIP: usize = 2004;
const IDM_OPEN_FOLDER: usize = 2005;
const IDM_SETTINGS: usize = 2006;
const IDM_QUIT: usize = 2007;

enum SaveResult {
    Saved {
        path: PathBuf,
        duration_secs: u32,
        file_bytes: u64,
    },
    Empty,
    Error(String),
}

struct OwnedMenu(HMENU);

impl Drop for OwnedMenu {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DestroyMenu(self.0);
            }
        }
    }
}

struct AppState {
    hwnd: HWND,
    cfg: Config,
    ring: Arc<Mutex<RingBuffer>>,
    pipeline: Option<Pipeline>,
    paused: bool,
    icon_active: HICON,
    icon_saving: HICON,
    icon_paused: HICON,
    icon_error: HICON,
    taskbar_created_msg: u32,
    hotkey_registered: bool,
    saving_in_progress: bool,
    flash_saving: bool,
    last_icon_state: TrayIconState,
    last_tooltip: String,
    last_saved_path: Option<PathBuf>,
}

impl AppState {
    fn icon_for(&self, state: TrayIconState) -> HICON {
        match state {
            TrayIconState::Active => self.icon_active,
            TrayIconState::Saving => self.icon_saving,
            TrayIconState::Paused => self.icon_paused,
            TrayIconState::Error => self.icon_error,
        }
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        if let Some(pipeline) = self.pipeline.take() {
            pipeline.stop();
        }
        unsafe {
            for icon in [
                self.icon_active,
                self.icon_saving,
                self.icon_paused,
                self.icon_error,
            ] {
                if !icon.is_invalid() {
                    let _ = DestroyIcon(icon);
                }
            }
        }
    }
}

/// Run the Win32 tray message loop until the user chooses Quit.
pub fn run(first_run: bool) {
    unsafe {
        let hinstance = HINSTANCE(GetModuleHandleW(None).unwrap_or_default().0);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: WINDOW_CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        // Hidden top-level window (NOT HWND_MESSAGE) so `FindWindowW(WINDOW_CLASS, None)`
        // in main.rs finds the running instance on a second launch.
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            WINDOW_CLASS,
            w!("altf10"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        ) else {
            crate::log_info!("Failed to create hidden tray window");
            return;
        };

        let (cfg, loaded_default) = Config::load_or_default();
        if (first_run || loaded_default)
            && let Err(e) = cfg.save()
        {
            crate::log_info!("Failed to write initial config.toml: {e}");
        }

        let ring = Arc::new(Mutex::new(RingBuffer::new(
            cfg.replay_seconds,
            cfg.ring_max_bytes(),
        )));
        let pipeline = Pipeline::start(&cfg, Arc::clone(&ring));

        let icon_active = util::create_tray_icon(TrayIconState::Active);
        let icon_saving = util::create_tray_icon(TrayIconState::Saving);
        let icon_paused = util::create_tray_icon(TrayIconState::Paused);
        let icon_error = util::create_tray_icon(TrayIconState::Error);
        let taskbar_created_msg = RegisterWindowMessageW(w!("TaskbarCreated"));

        let mut state = Box::new(AppState {
            hwnd,
            cfg,
            ring,
            pipeline: Some(pipeline),
            paused: false,
            icon_active,
            icon_saving,
            icon_paused,
            icon_error,
            taskbar_created_msg,
            hotkey_registered: false,
            saving_in_progress: false,
            flash_saving: false,
            last_icon_state: TrayIconState::Active,
            last_tooltip: String::new(),
            last_saved_path: None,
        });

        add_tray_icon(&mut state);
        register_hotkey(&mut state, true);
        SetTimer(Some(hwnd), TIMER_STATUS, 2000, None);

        if first_run {
            let hk = util::format_hotkey(state.cfg.hotkey_mods, state.cfg.hotkey_vk);
            let dur = util::format_duration_short(state.cfg.replay_seconds);
            show_balloon(
                hwnd,
                "altf10 is running",
                &format!(
                    "Press {hk} anytime to save the last {dur}. Right-click the tray icon for Settings."
                ),
                NIIF_INFO,
            );
        }

        let ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppState;

        if let Some(st) = ptr.as_mut()
            && st.taskbar_created_msg != 0
            && msg == st.taskbar_created_msg
        {
            add_tray_icon(st);
            refresh_tray_status(st, true);
            return LRESULT(0);
        }

        match msg {
            WM_HOTKEY => {
                if wparam.0 as i32 == HOTKEY_ID
                    && let Some(st) = ptr.as_mut()
                {
                    trigger_save(st);
                }
                return LRESULT(0);
            }
            WM_TRAY_ICON => {
                let event = (lparam.0 & 0xFFFF) as u32;
                if let Some(st) = ptr.as_mut() {
                    match event {
                        WM_RBUTTONUP => show_context_menu(st),
                        WM_LBUTTONDBLCLK => open_settings(st),
                        NIN_BALLOONUSERCLICK => {
                            if let Some(path) = st.last_saved_path.clone() {
                                util::reveal_file_in_explorer(&path);
                            }
                        }
                        _ => {}
                    }
                }
                return LRESULT(0);
            }
            WM_SHOW_SETTINGS => {
                if let Some(st) = ptr.as_mut() {
                    open_settings(st);
                }
                return LRESULT(0);
            }
            WM_COMMAND => {
                let id = wparam.0 & 0xFFFF;
                if let Some(st) = ptr.as_mut() {
                    match id {
                        IDM_SAVE => trigger_save(st),
                        IDM_PAUSE_RESUME => toggle_pause(st),
                        IDM_MUTE_MIC => toggle_mic_mute(st),
                        IDM_OPEN_LAST_CLIP => {
                            if let Some(path) = st.last_saved_path.clone() {
                                util::reveal_file_in_explorer(&path);
                            }
                        }
                        IDM_OPEN_FOLDER => {
                            let dir = util::resolve_output_dir(&st.cfg.output_dir);
                            util::open_folder(&dir);
                        }
                        IDM_SETTINGS => open_settings(st),
                        IDM_QUIT => {
                            let _ = DestroyWindow(hwnd);
                        }
                        _ => {}
                    }
                }
                return LRESULT(0);
            }
            WM_TIMER => {
                if let Some(st) = ptr.as_mut() {
                    match wparam.0 {
                        TIMER_STATUS => refresh_tray_status(st, false),
                        TIMER_FLASH_RESET => {
                            let _ = KillTimer(Some(hwnd), TIMER_FLASH_RESET);
                            st.flash_saving = false;
                            refresh_tray_status(st, true);
                        }
                        _ => {}
                    }
                }
                return LRESULT(0);
            }
            WM_SAVE_DONE => {
                let result_ptr = lparam.0 as *mut SaveResult;
                if !result_ptr.is_null() {
                    let result = Box::from_raw(result_ptr);
                    if let Some(st) = ptr.as_mut() {
                        handle_save_done(st, *result);
                    }
                }
                return LRESULT(0);
            }
            WM_APPLY_CONFIG => {
                let cfg_ptr = lparam.0 as *mut Config;
                if !cfg_ptr.is_null() {
                    let new_cfg = Box::from_raw(cfg_ptr);
                    if let Some(st) = ptr.as_mut() {
                        apply_new_config(st, *new_cfg);
                    }
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), TIMER_STATUS);
                let _ = KillTimer(Some(hwnd), TIMER_FLASH_RESET);
                if let Some(st) = ptr.as_mut() {
                    if st.hotkey_registered {
                        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
                        st.hotkey_registered = false;
                    }
                    remove_tray_icon(hwnd);
                    if let Some(pipeline) = st.pipeline.take() {
                        pipeline.stop();
                    }
                }
                PostQuitMessage(0);
                return LRESULT(0);
            }
            WM_NCDESTROY => {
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

unsafe fn add_tray_icon(st: &mut AppState) {
    let initial_state = if st.paused {
        TrayIconState::Paused
    } else {
        TrayIconState::Active
    };
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: st.hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY_ICON,
        hIcon: st.icon_for(initial_state),
        ..Default::default()
    };
    let tip = if st.paused {
        "altf10 — Paused (0% GPU)"
    } else {
        "altf10 — Starting..."
    };
    util::copy_wide_trunc(&mut nid.szTip, tip);
    st.last_tooltip = tip.to_string();
    st.last_icon_state = initial_state;
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

unsafe fn show_balloon(
    hwnd: HWND,
    title: &str,
    body: &str,
    flags: NOTIFY_ICON_INFOTIP_FLAGS,
) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_INFO,
        dwInfoFlags: flags,
        ..Default::default()
    };
    util::copy_wide_trunc(&mut nid.szInfoTitle, title);
    util::copy_wide_trunc(&mut nid.szInfo, body);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

unsafe fn register_hotkey(st: &mut AppState, notify_on_failure: bool) {
    unsafe {
        if st.hotkey_registered {
            let _ = UnregisterHotKey(Some(st.hwnd), HOTKEY_ID);
            st.hotkey_registered = false;
        }
        let mods = MOD_NOREPEAT | HOT_KEY_MODIFIERS(st.cfg.hotkey_mods);
        match RegisterHotKey(Some(st.hwnd), HOTKEY_ID, mods, st.cfg.hotkey_vk) {
            Ok(()) => {
                st.hotkey_registered = true;
                crate::log_info!(
                    "Registered global hotkey: {}",
                    util::format_hotkey(st.cfg.hotkey_mods, st.cfg.hotkey_vk)
                );
            }
            Err(e) => {
                let hk = util::format_hotkey(st.cfg.hotkey_mods, st.cfg.hotkey_vk);
                crate::log_info!("Failed to register hotkey {hk}: {e}");
                if notify_on_failure && st.cfg.show_notification {
                    show_balloon(
                        st.hwnd,
                        "Hotkey unavailable",
                        &format!(
                            "Could not register {hk} (another app may use it). Change it in Settings."
                        ),
                        NIIF_ERROR,
                    );
                }
            }
        }
    }
}

unsafe fn toggle_pause(st: &mut AppState) {
    if !st.paused {
        st.paused = true;
        st.flash_saving = false;
        if let Some(pipeline) = st.pipeline.take() {
            pipeline.stop();
        }
        if let Ok(mut ring) = st.ring.lock() {
            ring.clear_and_shrink();
        }
        crate::log_info!("Replay buffer paused — GPU and buffer memory released");
    } else {
        st.paused = false;
        st.pipeline = Some(Pipeline::start(&st.cfg, Arc::clone(&st.ring)));
        crate::log_info!("Replay buffer resumed");
    }
    unsafe {
        refresh_tray_status(st, true);
    }
}

unsafe fn toggle_mic_mute(st: &mut AppState) {
    if !st.cfg.record_mic {
        return;
    }
    st.cfg.mic_muted = !st.cfg.mic_muted;
    if let Some(ref pipeline) = st.pipeline {
        pipeline.set_mic_muted(st.cfg.mic_muted);
    }
    if let Err(e) = st.cfg.save() {
        crate::log_info!("Failed to save config.toml after mic mute toggle: {e}");
    }
    crate::log_info!(
        "Microphone in clips: {}",
        if st.cfg.mic_muted { "muted" } else { "unmuted" }
    );
    unsafe {
        refresh_tray_status(st, true);
    }
}

fn truncate_filename(name: &str, max_chars: usize) -> String {
    if name.chars().count() <= max_chars {
        return name.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let prefix: String = name.chars().take(keep).collect();
    format!("{prefix}…")
}

unsafe fn show_context_menu(st: &AppState) {
    unsafe {
        let Ok(hmenu) = CreatePopupMenu() else {
            return;
        };
        let _guard = OwnedMenu(hmenu);

        let dur = util::format_duration_short(st.cfg.replay_seconds);
        let hk = util::format_hotkey(st.cfg.hotkey_mods, st.cfg.hotkey_vk);
        let save_w = util::wide(&format!("Save replay ({dur}) — {hk}"));
        let save_flags = if st.paused || st.saving_in_progress {
            MF_STRING | MF_GRAYED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(hmenu, save_flags, IDM_SAVE, PCWSTR(save_w.as_ptr()));

        let pause_label = if st.paused {
            w!("Resume replay buffer")
        } else {
            w!("Pause replay buffer")
        };
        let _ = AppendMenuW(hmenu, MF_STRING, IDM_PAUSE_RESUME, pause_label);

        if st.cfg.record_mic {
            let mic_flags = MF_STRING
                | if st.cfg.mic_muted {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                };
            let _ = AppendMenuW(hmenu, mic_flags, IDM_MUTE_MIC, w!("Mute mic in clips"));
        }

        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

        if let Some(ref last_path) = st.last_saved_path {
            let fname = last_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("clip.mp4");
            let short = truncate_filename(fname, 36);
            let open_last_w = util::wide(&format!("Open last clip ({short})"));
            let _ = AppendMenuW(
                hmenu,
                MF_STRING,
                IDM_OPEN_LAST_CLIP,
                PCWSTR(open_last_w.as_ptr()),
            );
        }

        let _ = AppendMenuW(hmenu, MF_STRING, IDM_OPEN_FOLDER, w!("Open clips folder"));
        let _ = AppendMenuW(hmenu, MF_STRING, IDM_SETTINGS, w!("Settings..."));
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(hmenu, MF_STRING, IDM_QUIT, w!("Quit"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(st.hwnd);
        let _ = TrackPopupMenu(
            hmenu,
            TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_LEFTALIGN,
            pt.x,
            pt.y,
            None,
            st.hwnd,
            None,
        );
        let _ = PostMessageW(Some(st.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    }
}

fn live_status_text(st: &AppState) -> String {
    let ram_mb = process_ram_mb();
    if st.paused {
        return match ram_mb {
            Some(mb) => format!("⏸ Paused — GPU & buffer released • {mb} MB RAM"),
            None => "⏸ Paused — GPU & buffer released".to_string(),
        };
    }

    let status = st
        .pipeline
        .as_ref()
        .map(Pipeline::status)
        .unwrap_or_default();

    let (buffered_secs, ring_alloc_mb, fmt_opt) = st
        .ring
        .lock()
        .map(|r| {
            (
                r.buffered_seconds(),
                r.allocated_bytes() / (1024 * 1024),
                r.format().cloned(),
            )
        })
        .unwrap_or((0, 0, None));

    let mem_mb = ram_mb.unwrap_or(ring_alloc_mb);

    if status.active {
        let codec = status
            .codec
            .or_else(|| fmt_opt.as_ref().map(|f| f.codec))
            .map(|c| c.as_str())
            .unwrap_or("Video");
        let encoder_tag = if status.backend.is_empty() {
            codec.to_string()
        } else {
            format!("{codec}, {}", status.backend)
        };
        let geom = if let Some(fmt) = fmt_opt {
            format!("{}x{} @ {} fps", fmt.width, fmt.height, fmt.fps)
        } else if st.cfg.resolution > 0 {
            format!("{}p @ {} fps", st.cfg.resolution, st.cfg.fps)
        } else {
            format!("Native @ {} fps", st.cfg.fps)
        };
        let target_dur = util::format_duration_short(st.cfg.replay_seconds);
        let dur_str = if buffered_secs + 2 >= st.cfg.replay_seconds {
            target_dur
        } else {
            format!("{}/{}", util::format_duration_short(buffered_secs), target_dur)
        };
        let mic_tag = if st.cfg.record_mic && st.cfg.mic_muted {
            " • Mic muted"
        } else {
            ""
        };
        format!("● Active — {geom} ({encoder_tag}) • {dur_str} • {mem_mb} MB RAM{mic_tag}")
    } else if !status.message.is_empty() {
        format!("● {} • {mem_mb} MB RAM", status.message)
    } else {
        format!("● Initializing capture pipeline... • {mem_mb} MB RAM")
    }
}

unsafe fn open_settings(st: &AppState) {
    let hwnd_raw = st.hwnd.0 as usize;
    let current = st.cfg.clone();
    let live_status = live_status_text(st);
    settings::open_or_focus(
        st.hwnd,
        current,
        live_status,
        Box::new(move |new_cfg| {
            let target = HWND(hwnd_raw as *mut c_void);
            unsafe {
                if IsWindow(Some(target)).as_bool() {
                    let raw = Box::into_raw(Box::new(new_cfg));
                    if PostMessageW(
                        Some(target),
                        WM_APPLY_CONFIG,
                        WPARAM(0),
                        LPARAM(raw as isize),
                    )
                    .is_err()
                    {
                        drop(Box::from_raw(raw));
                    }
                }
            }
        }),
    );
}

unsafe fn refresh_tray_status(st: &mut AppState, force: bool) {
    let (tooltip, icon_state) = if st.saving_in_progress {
        ("altf10 — Saving clip...".to_string(), TrayIconState::Saving)
    } else if st.paused {
        (
            "altf10 — Paused (0% GPU)".to_string(),
            TrayIconState::Paused,
        )
    } else {
        let status = st
            .pipeline
            .as_ref()
            .map(Pipeline::status)
            .unwrap_or_default();

        let (buffered_secs, ring_alloc_mb) = st
            .ring
            .lock()
            .map(|r| (r.buffered_seconds(), r.allocated_bytes() / (1024 * 1024)))
            .unwrap_or((0, 0));

        let ram_mb = process_ram_mb().unwrap_or(ring_alloc_mb);

        let tip = if status.active {
            let codec = status.codec.map(|c| c.as_str()).unwrap_or("Video");
            let target_dur = util::format_duration_short(st.cfg.replay_seconds);
            let dur_str = if buffered_secs + 2 >= st.cfg.replay_seconds {
                target_dur
            } else {
                format!("{}/{}", util::format_duration_short(buffered_secs), target_dur)
            };
            let mic_tag = if st.cfg.record_mic && st.cfg.mic_muted {
                " • Mic muted"
            } else {
                ""
            };
            format!("altf10 — {codec} • {dur_str} • {ram_mb} MB RAM{mic_tag}")
        } else if !status.message.is_empty() {
            format!("altf10 — {}", status.message)
        } else {
            "altf10 — Inactive".to_string()
        };

        let state = if st.flash_saving {
            TrayIconState::Saving
        } else if status.active {
            TrayIconState::Active
        } else {
            TrayIconState::Error
        };
        (tip, state)
    };

    if !force && icon_state == st.last_icon_state && tooltip == st.last_tooltip {
        return;
    }

    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: st.hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_ICON | NIF_TIP,
        hIcon: st.icon_for(icon_state),
        ..Default::default()
    };
    util::copy_wide_trunc(&mut nid.szTip, &tooltip);
    st.last_icon_state = icon_state;
    st.last_tooltip = tooltip;

    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn process_ram_mb() -> Option<usize> {
    unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb).ok()?;
        Some(pmc.WorkingSetSize / (1024 * 1024))
    }
}

unsafe fn trigger_save(st: &mut AppState) {
    if st.paused {
        unsafe {
            show_balloon(
                st.hwnd,
                "Replay buffer paused",
                "Replay buffer is paused — resume from the tray icon to save clips",
                NIIF_INFO | NIIF_NOSOUND,
            );
        }
        return;
    }
    if st.saving_in_progress {
        return;
    }
    st.saving_in_progress = true;
    st.flash_saving = true;
    unsafe {
        refresh_tray_status(st, true);
    }

    // Resolve output path on the trigger instant so game/Bureau detection matches the active app.
    let path = util::build_clip_path(&st.cfg.output_dir, st.cfg.sort_by_game_folder);
    let replay_seconds = st.cfg.replay_seconds;
    let ring = Arc::clone(&st.ring);
    let hwnd_raw = st.hwnd.0 as usize;

    let spawn_res = thread::Builder::new()
        .name("altf10-save".to_string())
        .spawn(move || {
            let clip_opt = ring.lock().ok().and_then(|r| r.snapshot(replay_seconds));
            let result = match clip_opt {
                None => SaveResult::Empty,
                Some(clip) => {
                    let duration_secs = match (clip.video.first(), clip.video.last()) {
                        (Some(first), Some(last)) if last.pts > first.pts => {
                            ((last.pts - first.pts) / SECOND).max(1) as u32
                        }
                        _ => 0,
                    };
                    match crate::mux::write_clip_mp4(&clip, &path) {
                        Ok(()) => {
                            let file_bytes =
                                std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                            SaveResult::Saved {
                                path,
                                duration_secs,
                                file_bytes,
                            }
                        }
                        Err(e) => SaveResult::Error(e.to_string()),
                    }
                }
            };

            let target = HWND(hwnd_raw as *mut c_void);
            unsafe {
                if IsWindow(Some(target)).as_bool() {
                    let raw = Box::into_raw(Box::new(result));
                    if PostMessageW(
                        Some(target),
                        WM_SAVE_DONE,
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

    if let Err(e) = spawn_res {
        st.saving_in_progress = false;
        st.flash_saving = false;
        crate::log_info!("Failed to spawn save worker thread: {e}");
        unsafe {
            refresh_tray_status(st, true);
        }
    }
}

unsafe fn handle_save_done(st: &mut AppState, result: SaveResult) {
    st.saving_in_progress = false;

    match result {
        SaveResult::Saved {
            path,
            duration_secs,
            file_bytes,
        } => {
            let fname = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("clip.mp4")
                .to_string();
            let dur = util::format_duration_short(duration_secs);
            let size_str = if file_bytes >= 1024 * 1024 {
                format!("{} MB", (file_bytes + 524_288) / (1024 * 1024))
            } else {
                format!("{} KB", (file_bytes / 1024).max(1))
            };
            crate::log_info!("Clip saved: {} ({dur}, {size_str})", path.display());
            st.last_saved_path = Some(path);

            if st.cfg.play_sound {
                util::play_save_chime();
            }
            if st.cfg.show_notification {
                let flags = if st.cfg.play_sound {
                    NIIF_INFO | NIIF_NOSOUND
                } else {
                    NIIF_INFO
                };
                unsafe {
                    show_balloon(
                        st.hwnd,
                        "Clip saved",
                        &format!("{fname} ({dur}, {size_str})"),
                        flags,
                    );
                }
            }
            // Keep emerald flash briefly so the user gets visual feedback on the tray icon.
            unsafe {
                SetTimer(Some(st.hwnd), TIMER_FLASH_RESET, 1200, None);
            }
        }
        SaveResult::Empty => {
            st.flash_saving = false;
            crate::log_info!("Save skipped: replay buffer has no keyframes yet");
            if st.cfg.show_notification {
                unsafe {
                    show_balloon(
                        st.hwnd,
                        "Nothing to save yet",
                        "Replay buffer is still warming up.",
                        NIIF_INFO,
                    );
                }
            }
            unsafe {
                refresh_tray_status(st, true);
            }
        }
        SaveResult::Error(err) => {
            st.flash_saving = false;
            crate::log_info!("Failed to save clip: {err}");
            if st.cfg.show_notification {
                unsafe {
                    show_balloon(st.hwnd, "Failed to save clip", &err, NIIF_ERROR);
                }
            }
            unsafe {
                refresh_tray_status(st, true);
            }
        }
    }
}

unsafe fn apply_new_config(st: &mut AppState, new_cfg: Config) {
    let old_cfg = st.cfg.clone();
    if let Err(e) = new_cfg.save() {
        crate::log_info!("Failed to save config.toml: {e}");
    }

    if new_cfg.autostart != old_cfg.autostart {
        util::set_autostart(new_cfg.autostart);
    }

    let hotkey_changed =
        new_cfg.hotkey_mods != old_cfg.hotkey_mods || new_cfg.hotkey_vk != old_cfg.hotkey_vk;
    let pipeline_changed = pipeline_needs_restart(&old_cfg, &new_cfg);
    let mic_mute_changed = new_cfg.mic_muted != old_cfg.mic_muted;

    st.cfg = new_cfg;

    if hotkey_changed {
        unsafe {
            register_hotkey(st, true);
        }
    }

    if !st.paused {
        if pipeline_changed {
            crate::log_info!("Configuration changed; restarting capture pipeline");
            if let Some(old_pipeline) = st.pipeline.take() {
                old_pipeline.stop();
            }
            st.pipeline = Some(Pipeline::start(&st.cfg, Arc::clone(&st.ring)));
        } else if mic_mute_changed
            && let Some(ref pipeline) = st.pipeline
        {
            pipeline.set_mic_muted(st.cfg.mic_muted);
        }
    }

    unsafe {
        refresh_tray_status(st, true);
    }
}

fn pipeline_needs_restart(old: &Config, new: &Config) -> bool {
    old.replay_seconds != new.replay_seconds
        || old.monitor != new.monitor
        || old.resolution != new.resolution
        || old.fps != new.fps
        || old.codec != new.codec
        || old.rate_control != new.rate_control
        || old.bitrate_mbps != new.bitrate_mbps
        || old.quality_preset != new.quality_preset
        || old.quality_level != new.quality_level
        || old.gop_seconds != new.gop_seconds
        || old.capture_cursor != new.capture_cursor
        || old.idle_frame_skip != new.idle_frame_skip
        || old.capture_backend != new.capture_backend
        || old.record_system_audio != new.record_system_audio
        || old.system_audio_device != new.system_audio_device
        || old.record_mic != new.record_mic
        || old.mic_device != new.mic_device
        || old.mic_volume != new.mic_volume
        || old.separate_audio_tracks != new.separate_audio_tracks
}
