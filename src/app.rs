//! Native Win32 system tray application, global hotkey handler, non-blocking replay saver,
//! auto-pause (Lock/Sleep & Games Only mode), clipboard integration, update checker,
//! and lifecycle owner for the capture pipeline and ring buffer.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIIF_NOSOUND, NIIF_WARNING,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFY_ICON_INFOTIP_FLAGS,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos,
    GetMessageW, GetWindowLongPtrW, HICON, HMENU, IDYES, IsDialogMessageW, IsWindow, KillTimer,
    MB_ICONINFORMATION, MB_YESNO, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED,
    MSG, MSGFLT_ALLOW, MessageBoxW, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
    PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow,
    SetTimer, SetWindowLongPtrW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu,
    TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_COMMAND, WM_DESTROY, WM_DISPLAYCHANGE, WM_HOTKEY,
    WM_LBUTTONDBLCLK, WM_NCDESTROY, WM_NULL, WM_POWERBROADCAST, WM_RBUTTONUP, WM_TIMER,
    WM_WTSSESSION_CHANGE, WNDCLASSEXW, WS_OVERLAPPED, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
use windows::core::{PCWSTR, w};

use crate::clock::SECOND;
use crate::config::{Config, LanguagePref};
use crate::pipeline::Pipeline;
use crate::ring::RingBuffer;
use crate::settings;
use crate::util::{self, TrayIconState, UpdateCheckResult};

pub const WINDOW_CLASS: PCWSTR = w!("altf10.TrayWindow");
pub const WM_SHOW_SETTINGS: u32 = WM_APP + 10;
pub const WM_SELF_UPDATE_QUIT: u32 = WM_APP + 11;
pub const WM_IPC_SAVE: u32 = WM_APP + 12;

/// Startup behavior options parsed from CLI flags in `main.rs`.
#[derive(Clone, Copy, Debug, Default)]
pub struct StartOptions {
    pub first_run: bool,
    pub open_settings: bool,
    pub start_paused: bool,
}

const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_SAVE_DONE: u32 = WM_APP + 2;
const WM_APPLY_CONFIG: u32 = WM_APP + 3;
const WM_UPDATE_RESULT: u32 = WM_APP + 4;
const WM_UPDATE_DOWNLOAD_DONE: u32 = WM_APP + 5;

const TRAY_ICON_ID: u32 = 1;
const HOTKEY_SAVE: i32 = 1;
const HOTKEY_MIC_MUTE: i32 = 2;
const HOTKEY_PAUSE: i32 = 3;
const HOTKEY_SHORT_CLIP: i32 = 4;

const TIMER_STATUS: usize = 1;
const TIMER_FLASH_RESET: usize = 2;
const TIMER_DISPLAY_CHANGE: usize = 3;

const IDM_SAVE: usize = 2001;
const IDM_SAVE_SHORT: usize = 2011;
const IDM_PAUSE_RESUME: usize = 2002;
const IDM_MUTE_MIC: usize = 2003;
const IDM_OPEN_LAST_CLIP: usize = 2004;
const IDM_COPY_LAST_CLIP: usize = 2009;
const IDM_TRIM_LAST_CLIP: usize = 2010;
const IDM_OPEN_FOLDER: usize = 2005;
const IDM_SETTINGS: usize = 2006;
const IDM_CHECK_UPDATES: usize = 2008;
const IDM_QUIT: usize = 2007;

/// Grace period before auto-pausing in Games Only mode (allows quick Alt+Tab without losing buffer).
const GAMES_ONLY_GRACE_SECS: u64 = 15;

/// Warn user when available free space on the output drive falls below 1 GiB.
const LOW_DISK_THRESHOLD_BYTES: u64 = 1024 * 1024 * 1024;

enum SaveResult {
    Saved {
        path: PathBuf,
        duration_secs: u32,
        file_bytes: u64,
        low_disk_free_bytes: Option<u64>,
    },
    Empty,
    Error(String),
}

#[derive(Clone, Debug)]
enum BalloonAction {
    None,
    RevealClip(PathBuf),
    OpenReleasePage,
    OpenSettings,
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
    manual_paused: bool,
    session_locked: bool,
    system_suspended: bool,
    games_only_paused: bool,
    non_game_since: Option<Instant>,
    icon_active: HICON,
    icon_saving: HICON,
    icon_paused: HICON,
    icon_error: HICON,
    taskbar_created_msg: u32,
    hotkey_registered: bool,
    hotkey_mic_mute_registered: bool,
    hotkey_pause_registered: bool,
    hotkey_short_clip_registered: bool,
    saving_in_progress: bool,
    checking_updates: bool,
    downloading_update: bool,
    status_tick: u64,
    flash_saving: bool,
    last_icon_state: TrayIconState,
    last_tooltip: String,
    last_saved_path: Option<PathBuf>,
    last_balloon_action: BalloonAction,
    /// `cfg.mic_muted` captured when the Settings window was opened, so a tray mute toggle while
    /// Settings is open is preserved if Settings did not explicitly change `mic_muted`.
    settings_opened_mic_muted: Option<bool>,
}

impl AppState {
    fn is_fr(&self) -> bool {
        self.cfg.language == LanguagePref::Fr
    }

    fn is_effectively_paused(&self) -> bool {
        self.manual_paused
            || self.session_locked
            || self.system_suspended
            || self.games_only_paused
    }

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
pub fn run(opts: StartOptions) {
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

        // Allow CLI IPC (`--save`, `--open-settings`) from unelevated processes even if this
        // instance runs elevated (UIPI).
        let _ = ChangeWindowMessageFilterEx(hwnd, WM_IPC_SAVE, MSGFLT_ALLOW, None);
        let _ = ChangeWindowMessageFilterEx(hwnd, WM_SHOW_SETTINGS, MSGFLT_ALLOW, None);

        // Subscribe to Windows Lock/Unlock session notifications (`C1`).
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);

        let (cfg, loaded_default) = Config::load_or_default();
        if loaded_default
            && let Err(e) = cfg.save()
        {
            crate::log_info!("Failed to write initial config.toml: {e}");
        }
        if cfg.autostart {
            util::set_autostart(true);
        }

        let ring = Arc::new(Mutex::new(RingBuffer::new(
            cfg.replay_seconds,
            cfg.ring_max_bytes(),
        )));

        // Honor `--paused` first; otherwise, if Games Only mode is enabled at launch and no
        // fullscreen game is active, start paused cleanly with 0% GPU until a game takes focus.
        let start_manual_paused = opts.start_paused;
        let start_games_paused =
            !start_manual_paused && cfg.games_only && !util::is_fullscreen_game_active(&cfg);
        let pipeline = if start_manual_paused {
            crate::log_info!("Started paused (--paused) — GPU and buffer memory released");
            None
        } else if start_games_paused {
            crate::log_info!("Games Only mode enabled — waiting for fullscreen game (0% GPU)");
            None
        } else {
            Some(Pipeline::start(&cfg, Arc::clone(&ring)))
        };

        let icon_active = util::create_tray_icon(TrayIconState::Active);
        let icon_saving = util::create_tray_icon(TrayIconState::Saving);
        let icon_paused = util::create_tray_icon(TrayIconState::Paused);
        let icon_error = util::create_tray_icon(TrayIconState::Error);
        let taskbar_created_msg = RegisterWindowMessageW(w!("TaskbarCreated"));

        let mut state = Box::new(AppState {
            hwnd,
            cfg,
            ring,
            pipeline,
            manual_paused: start_manual_paused,
            session_locked: false,
            system_suspended: false,
            games_only_paused: start_games_paused,
            non_game_since: None,
            icon_active,
            icon_saving,
            icon_paused,
            icon_error,
            taskbar_created_msg,
            hotkey_registered: false,
            hotkey_mic_mute_registered: false,
            hotkey_pause_registered: false,
            hotkey_short_clip_registered: false,
            saving_in_progress: false,
            checking_updates: false,
            downloading_update: false,
            status_tick: 0,
            flash_saving: false,
            last_icon_state: TrayIconState::Active,
            last_tooltip: String::new(),
            last_saved_path: None,
            last_balloon_action: BalloonAction::None,
            settings_opened_mic_muted: None,
        });

        add_tray_icon(&mut state);
        register_hotkeys(&mut state, true);
        refresh_tray_status(&mut state, true);
        SetTimer(Some(hwnd), TIMER_STATUS, 1000, None);

        if opts.first_run {
            let hk = util::format_hotkey(state.cfg.hotkey_mods, state.cfg.hotkey_vk);
            let dur = util::format_duration_short(state.cfg.replay_seconds);
            if state.is_fr() {
                show_balloon(
                    &mut state,
                    "altf10 est actif",
                    &format!(
                        "Appuyez sur {hk} pour enregistrer les dernières {dur}. Clic droit sur l'icône pour les Paramètres."
                    ),
                    NIIF_INFO,
                    BalloonAction::OpenSettings,
                );
            } else {
                show_balloon(
                    &mut state,
                    "altf10 is running",
                    &format!(
                        "Press {hk} anytime to save the last {dur}. Right-click the tray icon for Settings."
                    ),
                    NIIF_INFO,
                    BalloonAction::OpenSettings,
                );
            }
        }

        let ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);

        if opts.open_settings {
            let _ = PostMessageW(Some(hwnd), WM_SHOW_SETTINGS, WPARAM(0), LPARAM(0));
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if settings::active_dialog_hwnds()
                .into_iter()
                .flatten()
                .any(|dlg| IsDialogMessageW(dlg, &msg).as_bool())
            {
                continue;
            }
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
                if let Some(st) = ptr.as_mut() {
                    match wparam.0 as i32 {
                        HOTKEY_SAVE => trigger_save(st, st.cfg.replay_seconds),
                        HOTKEY_MIC_MUTE => toggle_mic_mute(st),
                        HOTKEY_PAUSE => toggle_pause(st),
                        HOTKEY_SHORT_CLIP => {
                            let secs = st
                                .cfg
                                .short_clip_seconds
                                .clamp(5, 120)
                                .min(st.cfg.replay_seconds);
                            trigger_save(st, secs);
                        }
                        _ => {}
                    }
                }
                return LRESULT(0);
            }
            WM_WTSSESSION_CHANGE => {
                if let Some(st) = ptr.as_mut() {
                    match wparam.0 as u32 {
                        WTS_SESSION_LOCK if !st.session_locked => {
                            st.session_locked = true;
                            crate::log_info!(
                                "Windows session locked — pausing replay buffer (0% GPU)"
                            );
                            sync_pipeline_state(st);
                            refresh_tray_status(st, true);
                        }
                        WTS_SESSION_UNLOCK if st.session_locked => {
                            st.session_locked = false;
                            st.non_game_since = None;
                            crate::log_info!("Windows session unlocked");
                            sync_pipeline_state(st);
                            refresh_tray_status(st, true);
                        }
                        _ => {}
                    }
                }
                return LRESULT(0);
            }
            WM_POWERBROADCAST => {
                if let Some(st) = ptr.as_mut() {
                    match wparam.0 as u32 {
                        PBT_APMSUSPEND if !st.system_suspended => {
                            st.system_suspended = true;
                            crate::log_info!(
                                "System suspending — pausing replay buffer cleanly"
                            );
                            sync_pipeline_state(st);
                            refresh_tray_status(st, true);
                        }
                        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND if st.system_suspended => {
                            st.system_suspended = false;
                            st.non_game_since = None;
                            crate::log_info!("System resumed from sleep");
                            sync_pipeline_state(st);
                            refresh_tray_status(st, true);
                        }
                        _ => {}
                    }
                }
                return LRESULT(1);
            }
            WM_TRAY_ICON => {
                let event = (lparam.0 & 0xFFFF) as u32;
                if let Some(st) = ptr.as_mut() {
                    match event {
                        WM_RBUTTONUP => show_context_menu(st),
                        WM_LBUTTONDBLCLK => open_settings(st),
                        NIN_BALLOONUSERCLICK => match st.last_balloon_action.clone() {
                            BalloonAction::None => {}
                            BalloonAction::RevealClip(path) => {
                                util::reveal_file_in_explorer(&path);
                            }
                            BalloonAction::OpenReleasePage => {
                                util::open_url(util::RELEASE_PAGE_URL);
                            }
                            BalloonAction::OpenSettings => {
                                open_settings(st);
                            }
                        },
                        _ => {}
                    }
                }
                return LRESULT(0);
            }
            WM_DISPLAYCHANGE => {
                // Coalesce rapid display topology switches (e.g. virtual monitor attach/detach or game resolution changes).
                SetTimer(Some(hwnd), TIMER_DISPLAY_CHANGE, 500, None);
                return LRESULT(0);
            }
            WM_SHOW_SETTINGS => {
                if let Some(st) = ptr.as_mut() {
                    open_settings(st);
                }
                return LRESULT(0);
            }
            WM_IPC_SAVE => {
                if let Some(st) = ptr.as_mut() {
                    trigger_save(st, st.cfg.replay_seconds);
                }
                return LRESULT(0);
            }
            WM_SELF_UPDATE_QUIT => {
                crate::log_info!("Self-update staged; exiting cleanly for binary swap");
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            WM_COMMAND => {
                let id = wparam.0 & 0xFFFF;
                if id == IDM_QUIT {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                if let Some(st) = ptr.as_mut() {
                    match id {
                        IDM_SAVE => trigger_save(st, st.cfg.replay_seconds),
                        IDM_SAVE_SHORT => {
                            let secs = st
                                .cfg
                                .short_clip_seconds
                                .clamp(5, 120)
                                .min(st.cfg.replay_seconds);
                            trigger_save(st, secs);
                        }
                        IDM_PAUSE_RESUME => toggle_pause(st),
                        IDM_MUTE_MIC => toggle_mic_mute(st),
                        IDM_OPEN_LAST_CLIP => {
                            if let Some(path) = st.last_saved_path.clone() {
                                util::reveal_file_in_explorer(&path);
                            }
                        }
                        IDM_COPY_LAST_CLIP => copy_last_clip(st),
                        IDM_TRIM_LAST_CLIP => {
                            if let Some(path) = st.last_saved_path.clone()
                                && path.exists()
                            {
                                settings::open_trim_dialog(
                                    st.hwnd,
                                    path,
                                    st.cfg.theme,
                                    st.cfg.language,
                                    st.cfg.copy_to_clipboard,
                                );
                            }
                        }
                        IDM_OPEN_FOLDER => {
                            let dir = util::resolve_output_dir(&st.cfg.output_dir);
                            util::open_folder(&dir);
                        }
                        IDM_SETTINGS => open_settings(st),
                        IDM_CHECK_UPDATES => trigger_update_check(st),
                        _ => {}
                    }
                }
                return LRESULT(0);
            }
            WM_TIMER => {
                if let Some(st) = ptr.as_mut() {
                    match wparam.0 {
                        TIMER_STATUS => {
                            st.status_tick = st.status_tick.wrapping_add(1);
                            if settings::is_open() {
                                settings::update_live_status(&live_status_text(st));
                            }
                            if st.status_tick.is_multiple_of(2) {
                                tick_games_only(st);
                                refresh_tray_status(st, false);
                            }
                        }
                        TIMER_FLASH_RESET => {
                            let _ = KillTimer(Some(hwnd), TIMER_FLASH_RESET);
                            st.flash_saving = false;
                            refresh_tray_status(st, true);
                        }
                        TIMER_DISPLAY_CHANGE => {
                            let _ = KillTimer(Some(hwnd), TIMER_DISPLAY_CHANGE);
                            if !st.is_effectively_paused() && st.pipeline.is_some() {
                                crate::log_info!(
                                    "Display topology changed (WM_DISPLAYCHANGE); restarting capture pipeline"
                                );
                                restart_pipeline(st);
                                refresh_tray_status(st, true);
                                if settings::is_open() {
                                    settings::update_live_status(&live_status_text(st));
                                }
                            }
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
            WM_UPDATE_RESULT => {
                let res_ptr = lparam.0 as *mut UpdateCheckResult;
                if !res_ptr.is_null() {
                    let result = Box::from_raw(res_ptr);
                    // Handle modal prompt without holding a live `&mut AppState` across `MessageBoxW`.
                    let modal_prompt = if let Some(st) = ptr.as_mut() {
                        handle_update_result(st, *result)
                    } else {
                        None
                    };
                    if let Some((title, prompt)) = modal_prompt {
                        let choice = MessageBoxW(
                            Some(hwnd),
                            PCWSTR(prompt.as_ptr()),
                            PCWSTR(title.as_ptr()),
                            MB_YESNO | MB_ICONINFORMATION,
                        );
                        if choice == IDYES && IsWindow(Some(hwnd)).as_bool() {
                            let fresh_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppState;
                            if let Some(st) = fresh_ptr.as_mut() {
                                start_tray_update_download(st);
                            }
                        }
                    }
                }
                return LRESULT(0);
            }
            WM_UPDATE_DOWNLOAD_DONE => {
                let res_ptr = lparam.0 as *mut Result<PathBuf, String>;
                if !res_ptr.is_null() {
                    let outcome = Box::from_raw(res_ptr);
                    let should_destroy = if let Some(st) = ptr.as_mut() {
                        handle_update_download_done(st, *outcome)
                    } else {
                        false
                    };
                    if should_destroy {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), TIMER_STATUS);
                let _ = KillTimer(Some(hwnd), TIMER_FLASH_RESET);
                let _ = KillTimer(Some(hwnd), TIMER_DISPLAY_CHANGE);
                let _ = WTSUnRegisterSessionNotification(hwnd);
                if let Some(st) = ptr.as_mut() {
                    unregister_all_hotkeys(st);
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

/// Stop the active pipeline (if any), start a fresh one, and sync the Settings VU handle if open.
fn restart_pipeline(st: &mut AppState) {
    if let Some(old_pipeline) = st.pipeline.take() {
        old_pipeline.stop();
    }
    st.pipeline = Some(Pipeline::start(&st.cfg, Arc::clone(&st.ring)));
    if settings::is_open()
        && let Some(ref pipeline) = st.pipeline
    {
        unsafe {
            settings::update_mic_level_handle(pipeline.mic_level_handle());
        }
    }
}

/// Reconcile the live `Pipeline` against all pause flags without ever clobbering `manual_paused`.
fn sync_pipeline_state(st: &mut AppState) {
    if st.is_effectively_paused() {
        if st.pipeline.is_some() {
            st.flash_saving = false;
            if let Some(pipeline) = st.pipeline.take() {
                pipeline.stop();
            }
            if let Ok(mut ring) = st.ring.lock() {
                ring.clear_and_shrink();
            }
            util::trim_working_set();
        }
    } else if st.pipeline.is_none() {
        restart_pipeline(st);
    }
}

/// Evaluate "Games Only" mode every 2 seconds with a 15-second Alt+Tab grace period (`C2`).
fn tick_games_only(st: &mut AppState) {
    if !st.cfg.games_only || st.manual_paused || st.session_locked || st.system_suspended {
        st.non_game_since = None;
        return;
    }

    if util::is_fullscreen_game_active(&st.cfg) {
        st.non_game_since = None;
        if st.games_only_paused {
            st.games_only_paused = false;
            crate::log_info!("Fullscreen game active — resuming replay buffer");
            sync_pipeline_state(st);
        }
    } else if !st.games_only_paused {
        let since = *st.non_game_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= Duration::from_secs(GAMES_ONLY_GRACE_SECS) {
            st.games_only_paused = true;
            crate::log_info!(
                "Desktop idle for {GAMES_ONLY_GRACE_SECS}s (Games Only) — pausing replay buffer (0% GPU)"
            );
            sync_pipeline_state(st);
        }
    }
}

unsafe fn add_tray_icon(st: &mut AppState) {
    let initial_state = if st.is_effectively_paused() {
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
    let tip = if st.games_only_paused {
        if st.is_fr() {
            "altf10 — En pause (mode Jeux, 0% GPU)"
        } else {
            "altf10 — Auto-paused (Games Only, 0% GPU)"
        }
    } else if st.is_effectively_paused() {
        if st.is_fr() {
            "altf10 — En pause (0% GPU)"
        } else {
            "altf10 — Paused (0% GPU)"
        }
    } else if st.is_fr() {
        "altf10 — Démarrage..."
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
    st: &mut AppState,
    title: &str,
    body: &str,
    flags: NOTIFY_ICON_INFOTIP_FLAGS,
    action: BalloonAction,
) {
    st.last_balloon_action = action;
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: st.hwnd,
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

unsafe fn unregister_all_hotkeys(st: &mut AppState) {
    unsafe {
        if st.hotkey_registered {
            let _ = UnregisterHotKey(Some(st.hwnd), HOTKEY_SAVE);
            st.hotkey_registered = false;
        }
        if st.hotkey_mic_mute_registered {
            let _ = UnregisterHotKey(Some(st.hwnd), HOTKEY_MIC_MUTE);
            st.hotkey_mic_mute_registered = false;
        }
        if st.hotkey_pause_registered {
            let _ = UnregisterHotKey(Some(st.hwnd), HOTKEY_PAUSE);
            st.hotkey_pause_registered = false;
        }
        if st.hotkey_short_clip_registered {
            let _ = UnregisterHotKey(Some(st.hwnd), HOTKEY_SHORT_CLIP);
            st.hotkey_short_clip_registered = false;
        }
    }
}

unsafe fn register_optional_hotkey(
    hwnd: HWND,
    id: i32,
    mods: u32,
    vk: u32,
    label: &str,
) -> (bool, Option<String>) {
    if vk == 0 {
        return (false, None);
    }
    let hk = util::format_hotkey(mods, vk);
    let win_mods = MOD_NOREPEAT | HOT_KEY_MODIFIERS(mods);
    match unsafe { RegisterHotKey(Some(hwnd), id, win_mods, vk) } {
        Ok(()) => {
            crate::log_info!("Registered global {label} hotkey: {hk}");
            (true, None)
        }
        Err(e) => {
            crate::log_info!("Failed to register {label} hotkey {hk}: {e}");
            (false, Some(hk))
        }
    }
}

unsafe fn register_hotkeys(st: &mut AppState, notify_on_failure: bool) {
    unsafe {
        unregister_all_hotkeys(st);

        let mut failed_optional: Vec<String> = Vec::new();
        let mods = MOD_NOREPEAT | HOT_KEY_MODIFIERS(st.cfg.hotkey_mods);
        match RegisterHotKey(Some(st.hwnd), HOTKEY_SAVE, mods, st.cfg.hotkey_vk) {
            Ok(()) => {
                st.hotkey_registered = true;
                crate::log_info!(
                    "Registered global save hotkey: {}",
                    util::format_hotkey(st.cfg.hotkey_mods, st.cfg.hotkey_vk)
                );
            }
            Err(e) => {
                let hk = util::format_hotkey(st.cfg.hotkey_mods, st.cfg.hotkey_vk);
                crate::log_info!("Failed to register save hotkey {hk}: {e}");
                if notify_on_failure && st.cfg.show_notification {
                    if st.is_fr() {
                        show_balloon(
                            st,
                            "Raccourci indisponible",
                            &format!(
                                "Impossible d'enregistrer {hk} (utilisé par une autre application). Modifiez-le dans les Paramètres."
                            ),
                            NIIF_ERROR,
                            BalloonAction::OpenSettings,
                        );
                    } else {
                        show_balloon(
                            st,
                            "Hotkey unavailable",
                            &format!(
                                "Could not register {hk} (another app may use it). Change it in Settings."
                            ),
                            NIIF_ERROR,
                            BalloonAction::OpenSettings,
                        );
                    }
                }
            }
        }

        let (mic_ok, mic_fail) = register_optional_hotkey(
            st.hwnd,
            HOTKEY_MIC_MUTE,
            st.cfg.hotkey_mic_mute_mods,
            st.cfg.hotkey_mic_mute_vk,
            "mic mute",
        );
        st.hotkey_mic_mute_registered = mic_ok;
        if let Some(hk) = mic_fail {
            failed_optional.push(hk);
        }

        let (pause_ok, pause_fail) = register_optional_hotkey(
            st.hwnd,
            HOTKEY_PAUSE,
            st.cfg.hotkey_pause_mods,
            st.cfg.hotkey_pause_vk,
            "pause",
        );
        st.hotkey_pause_registered = pause_ok;
        if let Some(hk) = pause_fail {
            failed_optional.push(hk);
        }

        let (short_ok, short_fail) = register_optional_hotkey(
            st.hwnd,
            HOTKEY_SHORT_CLIP,
            st.cfg.hotkey_short_clip_mods,
            st.cfg.hotkey_short_clip_vk,
            "short clip",
        );
        st.hotkey_short_clip_registered = short_ok;
        if let Some(hk) = short_fail {
            failed_optional.push(hk);
        }

        if notify_on_failure
            && st.hotkey_registered
            && !failed_optional.is_empty()
            && st.cfg.show_notification
        {
            let list = failed_optional.join(", ");
            if st.is_fr() {
                show_balloon(
                    st,
                    "Raccourci secondaire indisponible",
                    &format!(
                        "Impossible d'enregistrer {list} (utilisé par une autre application). Modifiez-le dans les Paramètres."
                    ),
                    NIIF_WARNING,
                    BalloonAction::OpenSettings,
                );
            } else {
                show_balloon(
                    st,
                    "Secondary hotkey unavailable",
                    &format!(
                        "Could not register {list} (another app may use it). Change it in Settings."
                    ),
                    NIIF_WARNING,
                    BalloonAction::OpenSettings,
                );
            }
        }
    }
}

unsafe fn toggle_pause(st: &mut AppState) {
    if !st.manual_paused {
        st.manual_paused = true;
        crate::log_info!("Replay buffer paused manually — GPU and buffer memory released");
    } else {
        st.manual_paused = false;
        st.games_only_paused = false;
        st.non_game_since = None;
        crate::log_info!("Replay buffer resumed manually");
    }
    sync_pipeline_state(st);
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

unsafe fn copy_last_clip(st: &mut AppState) {
    let Some(path) = st.last_saved_path.clone() else {
        return;
    };
    let ok = util::copy_file_to_clipboard(&path, Some(st.hwnd));
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clip.mp4")
        .to_string();
    unsafe {
        if ok {
            if st.is_fr() {
                show_balloon(
                    st,
                    "Clip copié",
                    &format!("{fname} prêt à coller (Ctrl+V)"),
                    NIIF_INFO | NIIF_NOSOUND,
                    BalloonAction::None,
                );
            } else {
                show_balloon(
                    st,
                    "Clip copied",
                    &format!("{fname} ready to paste (Ctrl+V)"),
                    NIIF_INFO | NIIF_NOSOUND,
                    BalloonAction::None,
                );
            }
        } else if st.is_fr() {
            show_balloon(
                st,
                "Échec de la copie",
                "Impossible de copier le fichier dans le presse-papiers.",
                NIIF_ERROR,
                BalloonAction::None,
            );
        } else {
            show_balloon(
                st,
                "Copy failed",
                "Could not copy clip file to the Windows clipboard.",
                NIIF_ERROR,
                BalloonAction::None,
            );
        }
    }
}

unsafe fn trigger_update_check(st: &mut AppState) {
    if st.checking_updates {
        return;
    }
    st.checking_updates = true;
    let hwnd_raw = st.hwnd.0 as usize;

    let res = thread::Builder::new()
        .name("altf10-update".to_string())
        .spawn(move || {
            let outcome = util::check_for_updates();
            let target = HWND(hwnd_raw as *mut c_void);
            unsafe {
                if IsWindow(Some(target)).as_bool() {
                    let raw = Box::into_raw(Box::new(outcome));
                    if PostMessageW(
                        Some(target),
                        WM_UPDATE_RESULT,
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

    if let Err(e) = res {
        st.checking_updates = false;
        crate::log_info!("Failed to spawn update check thread: {e}");
    }
}

/// Returns `Some((title, prompt))` when a modal confirmation dialog should be shown after
/// releasing the `&mut AppState` borrow in `tray_wnd_proc`.
unsafe fn handle_update_result(
    st: &mut AppState,
    result: UpdateCheckResult,
) -> Option<(Vec<u16>, Vec<u16>)> {
    st.checking_updates = false;
    unsafe {
        match result {
            UpdateCheckResult::UpToDate { current_sha } => {
                crate::log_info!("Update check: up to date ({current_sha})");
                if st.is_fr() {
                    show_balloon(
                        st,
                        "altf10 est à jour",
                        &format!("Vous utilisez déjà la dernière version ({current_sha})."),
                        NIIF_INFO | NIIF_NOSOUND,
                        BalloonAction::None,
                    );
                } else {
                    show_balloon(
                        st,
                        "altf10 is up to date",
                        &format!("You are already running the latest build ({current_sha})."),
                        NIIF_INFO | NIIF_NOSOUND,
                        BalloonAction::None,
                    );
                }
                None
            }
            UpdateCheckResult::UpdateAvailable { latest_sha, url } => {
                crate::log_info!("Update check: newer build {latest_sha} available at {url}");
                let fr = st.is_fr();
                let title = if fr {
                    util::wide("Mise à jour disponible")
                } else {
                    util::wide("Update available")
                };
                let prompt = if fr {
                    util::wide(&format!(
                        "Une nouvelle version d'altf10 ({latest_sha}) est disponible.\n\n\
                         Voulez-vous la télécharger et l'installer automatiquement maintenant ?\n\
                         (altf10 redémarrera automatiquement après l'installation.)"
                    ))
                } else {
                    util::wide(&format!(
                        "A newer build of altf10 ({latest_sha}) is available.\n\n\
                         Download and install it automatically now?\n\
                         (altf10 will restart automatically after installation.)"
                    ))
                };
                Some((title, prompt))
            }
            UpdateCheckResult::Error(err) => {
                crate::log_info!("Update check failed: {err}");
                if st.is_fr() {
                    show_balloon(
                        st,
                        "Vérification impossible",
                        &format!("Impossible de vérifier les mises à jour : {err}"),
                        NIIF_ERROR,
                        BalloonAction::OpenReleasePage,
                    );
                } else {
                    show_balloon(
                        st,
                        "Update check failed",
                        &format!("Could not check for updates: {err}"),
                        NIIF_ERROR,
                        BalloonAction::OpenReleasePage,
                    );
                }
                None
            }
        }
    }
}

unsafe fn start_tray_update_download(st: &mut AppState) {
    if st.downloading_update {
        return;
    }
    st.downloading_update = true;
    unsafe {
        if st.is_fr() {
            show_balloon(
                st,
                "Téléchargement en cours",
                "Téléchargement de la nouvelle version d'altf10...",
                NIIF_INFO | NIIF_NOSOUND,
                BalloonAction::None,
            );
        } else {
            show_balloon(
                st,
                "Downloading update",
                "Downloading the latest altf10 build...",
                NIIF_INFO | NIIF_NOSOUND,
                BalloonAction::None,
            );
        }
    }
    let hwnd_raw = st.hwnd.0 as usize;
    let res = thread::Builder::new()
        .name("altf10-update-dl".to_string())
        .spawn(move || {
            let outcome = util::download_update_binary();
            let target = HWND(hwnd_raw as *mut c_void);
            unsafe {
                if IsWindow(Some(target)).as_bool() {
                    let raw = Box::into_raw(Box::new(outcome));
                    if PostMessageW(
                        Some(target),
                        WM_UPDATE_DOWNLOAD_DONE,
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
    if let Err(e) = res {
        st.downloading_update = false;
        crate::log_info!("Failed to spawn update download thread: {e}");
    }
}

/// Returns `true` when the tray window should be destroyed after releasing the `&mut AppState` borrow.
unsafe fn handle_update_download_done(st: &mut AppState, outcome: Result<PathBuf, String>) -> bool {
    st.downloading_update = false;
    let fr = st.is_fr();
    unsafe {
        match outcome {
            Ok(new_exe) => match util::launch_self_update_script(&new_exe) {
                Ok(()) => {
                    crate::log_info!("Self-update script launched; closing altf10 for swap");
                    true
                }
                Err(err) => {
                    crate::log_info!("Failed to launch self-update script: {err}");
                    let title = if fr {
                        "Échec de la mise à jour"
                    } else {
                        "Update failed"
                    };
                    show_balloon(st, title, &err, NIIF_ERROR, BalloonAction::OpenReleasePage);
                    false
                }
            },
            Err(err) => {
                crate::log_info!("Update download failed: {err}");
                let title = if fr {
                    "Échec du téléchargement"
                } else {
                    "Download failed"
                };
                show_balloon(st, title, &err, NIIF_ERROR, BalloonAction::OpenReleasePage);
                false
            }
        }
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
        let fr = st.is_fr();

        let dur = util::format_duration_short(st.cfg.replay_seconds);
        let hk = util::format_hotkey(st.cfg.hotkey_mods, st.cfg.hotkey_vk);
        let save_label = match (fr, st.hotkey_registered) {
            (true, true) => format!("Enregistrer le replay ({dur}) — {hk}"),
            (false, true) => format!("Save replay ({dur}) — {hk}"),
            (true, false) => format!("Enregistrer le replay ({dur}) — ⚠ {hk} indisponible"),
            (false, false) => format!("Save replay ({dur}) — ⚠ {hk} unavailable"),
        };
        let save_w = util::wide(&save_label);
        let save_flags = if st.is_effectively_paused() || st.saving_in_progress {
            MF_STRING | MF_GRAYED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(hmenu, save_flags, IDM_SAVE, PCWSTR(save_w.as_ptr()));

        if st.cfg.hotkey_short_clip_vk != 0 {
            let short_secs = st
                .cfg
                .short_clip_seconds
                .clamp(5, 120)
                .min(st.cfg.replay_seconds);
            let short_dur = util::format_duration_short(short_secs);
            let short_hk =
                util::format_hotkey(st.cfg.hotkey_short_clip_mods, st.cfg.hotkey_short_clip_vk);
            let short_label = match (fr, st.hotkey_short_clip_registered) {
                (true, true) => format!("Enregistrer un clip court ({short_dur}) — {short_hk}"),
                (false, true) => format!("Save short clip ({short_dur}) — {short_hk}"),
                (true, false) => format!("Enregistrer un clip court ({short_dur}) — ⚠ {short_hk}"),
                (false, false) => format!("Save short clip ({short_dur}) — ⚠ {short_hk}"),
            };
            let short_w = util::wide(&short_label);
            let _ = AppendMenuW(hmenu, save_flags, IDM_SAVE_SHORT, PCWSTR(short_w.as_ptr()));
        }

        let pause_base = if st.manual_paused {
            if fr {
                "Reprendre le replay buffer"
            } else {
                "Resume replay buffer"
            }
        } else if fr {
            "Mettre en pause le replay buffer"
        } else {
            "Pause replay buffer"
        };
        let pause_label = if st.cfg.hotkey_pause_vk != 0 {
            let phk = util::format_hotkey(st.cfg.hotkey_pause_mods, st.cfg.hotkey_pause_vk);
            if st.hotkey_pause_registered {
                format!("{pause_base} — {phk}")
            } else {
                format!("{pause_base} — ⚠ {phk}")
            }
        } else {
            pause_base.to_string()
        };
        let pause_w = util::wide(&pause_label);
        let _ = AppendMenuW(
            hmenu,
            MF_STRING,
            IDM_PAUSE_RESUME,
            PCWSTR(pause_w.as_ptr()),
        );

        if st.cfg.record_mic {
            let mic_flags = MF_STRING
                | if st.cfg.mic_muted {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                };
            let mic_base = if fr {
                "Couper le micro dans les clips"
            } else {
                "Mute mic in clips"
            };
            let mic_label = if st.cfg.hotkey_mic_mute_vk != 0 {
                let mhk =
                    util::format_hotkey(st.cfg.hotkey_mic_mute_mods, st.cfg.hotkey_mic_mute_vk);
                if st.hotkey_mic_mute_registered {
                    format!("{mic_base} — {mhk}")
                } else {
                    format!("{mic_base} — ⚠ {mhk}")
                }
            } else {
                mic_base.to_string()
            };
            let mic_w = util::wide(&mic_label);
            let _ = AppendMenuW(hmenu, mic_flags, IDM_MUTE_MIC, PCWSTR(mic_w.as_ptr()));
        }

        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

        if let Some(ref last_path) = st.last_saved_path {
            let fname = last_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("clip.mp4");
            let short = truncate_filename(fname, 34);
            let open_last_label = if fr {
                format!("Ouvrir le dernier clip ({short})")
            } else {
                format!("Open last clip ({short})")
            };
            let open_last_w = util::wide(&open_last_label);
            let _ = AppendMenuW(
                hmenu,
                MF_STRING,
                IDM_OPEN_LAST_CLIP,
                PCWSTR(open_last_w.as_ptr()),
            );

            let copy_label = if fr {
                w!("Copier le dernier clip")
            } else {
                w!("Copy last clip")
            };
            let _ = AppendMenuW(hmenu, MF_STRING, IDM_COPY_LAST_CLIP, copy_label);

            let trim_label = if fr {
                w!("Découper le dernier clip...")
            } else {
                w!("Trim last clip...")
            };
            let trim_flags = if last_path.exists() {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            let _ = AppendMenuW(hmenu, trim_flags, IDM_TRIM_LAST_CLIP, trim_label);
        }

        let folder_label = if fr {
            w!("Ouvrir le dossier des clips")
        } else {
            w!("Open clips folder")
        };
        let _ = AppendMenuW(hmenu, MF_STRING, IDM_OPEN_FOLDER, folder_label);

        let settings_label = if fr {
            w!("Paramètres...")
        } else {
            w!("Settings...")
        };
        let _ = AppendMenuW(hmenu, MF_STRING, IDM_SETTINGS, settings_label);

        let update_label = if fr {
            w!("Vérifier les mises à jour...")
        } else {
            w!("Check for updates...")
        };
        let update_flags = if st.checking_updates || st.downloading_update {
            MF_STRING | MF_GRAYED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(hmenu, update_flags, IDM_CHECK_UPDATES, update_label);

        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

        let quit_label = if fr { w!("Quitter") } else { w!("Quit") };
        let _ = AppendMenuW(hmenu, MF_STRING, IDM_QUIT, quit_label);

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
    let fr = st.is_fr();
    let ram_mb = process_ram_mb();
    let ram_unit = if fr { "Mo RAM" } else { "MB RAM" };
    let hotkey_warn = if !st.hotkey_registered {
        let hk = util::format_hotkey(st.cfg.hotkey_mods, st.cfg.hotkey_vk);
        if fr {
            format!(" • ⚠ Raccourci {hk} indisponible")
        } else {
            format!(" • ⚠ Hotkey {hk} unavailable")
        }
    } else {
        String::new()
    };

    if st.manual_paused {
        let base = match ram_mb {
            Some(mb) if fr => format!("⏸ En pause — GPU & buffer libérés • {mb} {ram_unit}"),
            Some(mb) => format!("⏸ Paused — GPU & buffer released • {mb} {ram_unit}"),
            None if fr => "⏸ En pause — GPU & buffer libérés".to_string(),
            None => "⏸ Paused — GPU & buffer released".to_string(),
        };
        return format!("{base}{hotkey_warn}");
    }
    if st.session_locked || st.system_suspended {
        let base = match ram_mb {
            Some(mb) if fr => format!("⏸ Pause auto (session verrouillée) • {mb} {ram_unit}"),
            Some(mb) => format!("⏸ Auto-paused (session locked) • {mb} {ram_unit}"),
            None if fr => "⏸ Pause auto (session verrouillée)".to_string(),
            None => "⏸ Auto-paused (session locked)".to_string(),
        };
        return format!("{base}{hotkey_warn}");
    }
    if st.games_only_paused {
        let base = match ram_mb {
            Some(mb) if fr => format!("⏸ Pause auto (bureau — mode Jeux) • {mb} {ram_unit}"),
            Some(mb) => format!("⏸ Auto-paused (desktop — Games Only) • {mb} {ram_unit}"),
            None if fr => "⏸ Pause auto (bureau — mode Jeux)".to_string(),
            None => "⏸ Auto-paused (desktop — Games Only)".to_string(),
        };
        return format!("{base}{hotkey_warn}");
    }

    let status = st
        .pipeline
        .as_ref()
        .map(Pipeline::status)
        .unwrap_or_default();

    let (buffered_secs, ring_alloc_mb, ring_max_mb, avg_mbps, fmt_opt) = st
        .ring
        .lock()
        .map(|r| {
            (
                r.buffered_seconds(),
                r.allocated_bytes() / (1024 * 1024),
                r.max_bytes() / (1024 * 1024),
                r.average_bitrate_mbps(),
                r.format().cloned(),
            )
        })
        .unwrap_or((0, 0, 0, 0.0, None));

    let mem_mb = ram_mb.unwrap_or(ring_alloc_mb);

    let base = if status.active {
        let codec = status
            .codec
            .or_else(|| fmt_opt.as_ref().map(|f| f.codec))
            .map(|c| c.as_str())
            .unwrap_or(if fr { "Vidéo" } else { "Video" });
        let bit_tag = if status.ten_bit || fmt_opt.as_ref().is_some_and(|f| f.ten_bit) {
            " 10-bit"
        } else {
            ""
        };
        let encoder_tag = if status.backend.is_empty() {
            format!("{codec}{bit_tag}")
        } else {
            format!("{codec}{bit_tag}, {}", status.backend)
        };
        let res_tag = if let Some(ref fmt) = fmt_opt {
            format!("{}p", fmt.height)
        } else if st.cfg.resolution > 0 {
            format!("{}p", st.cfg.resolution)
        } else {
            "Native".to_string()
        };
        let fps_str = if status.actual_fps == 0 {
            if fr {
                "0 fps (veille)".to_string()
            } else {
                "0 fps (idle)".to_string()
            }
        } else {
            format!("{} fps", status.actual_fps)
        };
        let bitrate_tag = if avg_mbps > 0.05 {
            format!(" • {avg_mbps:.1} Mbps")
        } else {
            String::new()
        };
        let target_dur = util::format_duration_short(st.cfg.replay_seconds);
        let dur_str = if buffered_secs + 2 >= st.cfg.replay_seconds {
            target_dur
        } else {
            format!("{}/{}", util::format_duration_short(buffered_secs), target_dur)
        };
        let est_cap = st.cfg.estimate_ram_mb() as usize;
        let cap_mb = if est_cap > 0 {
            est_cap
        } else {
            ring_max_mb.max(1)
        };
        let buf_unit = if fr { "Mo" } else { "MB" };
        let mic_tag = if st.cfg.record_mic && st.cfg.mic_muted {
            if fr { " • Micro coupé" } else { " • Mic muted" }
        } else {
            ""
        };
        let active_word = if fr { "Actif" } else { "Active" };
        format!(
            "● {active_word} — {res_tag} • {fps_str}{bitrate_tag} ({encoder_tag}) • {dur_str} • {ring_alloc_mb}/{cap_mb} {buf_unit}{mic_tag}"
        )
    } else if !status.message.is_empty() {
        format!("● {} • {mem_mb} {ram_unit}", status.message)
    } else if fr {
        format!("● Initialisation de la capture... • {mem_mb} {ram_unit}")
    } else {
        format!("● Initializing capture pipeline... • {mem_mb} {ram_unit}")
    };
    format!("{base}{hotkey_warn}")
}

unsafe fn open_settings(st: &mut AppState) {
    if !settings::is_open() {
        st.settings_opened_mic_muted = Some(st.cfg.mic_muted);
    }
    let hwnd_raw = st.hwnd.0 as usize;
    let current = st.cfg.clone();
    let live_status = live_status_text(st);
    let mic_level = st
        .pipeline
        .as_ref()
        .map(Pipeline::mic_level_handle)
        .unwrap_or_else(|| Arc::new(AtomicU32::new(0.0f32.to_bits())));
    settings::open_or_focus(
        st.hwnd,
        current,
        live_status,
        mic_level,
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
    let fr = st.is_fr();
    let (tooltip, icon_state) = if st.saving_in_progress {
        (
            if fr {
                "altf10 — Enregistrement du clip...".to_string()
            } else {
                "altf10 — Saving clip...".to_string()
            },
            TrayIconState::Saving,
        )
    } else if st.manual_paused {
        (
            if fr {
                "altf10 — En pause (0% GPU)".to_string()
            } else {
                "altf10 — Paused (0% GPU)".to_string()
            },
            TrayIconState::Paused,
        )
    } else if st.session_locked || st.system_suspended {
        (
            if fr {
                "altf10 — Verrouillé (0% GPU)".to_string()
            } else {
                "altf10 — Locked (0% GPU)".to_string()
            },
            TrayIconState::Paused,
        )
    } else if st.games_only_paused {
        (
            if fr {
                "altf10 — Pause auto (bureau, 0% GPU)".to_string()
            } else {
                "altf10 — Auto-paused (desktop, 0% GPU)".to_string()
            },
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
        let ram_unit = if fr { "Mo RAM" } else { "MB RAM" };

        let tip = if status.active {
            let codec = status
                .codec
                .map(|c| c.as_str())
                .unwrap_or(if fr { "Vidéo" } else { "Video" });
            let target_dur = util::format_duration_short(st.cfg.replay_seconds);
            let dur_str = if buffered_secs + 2 >= st.cfg.replay_seconds {
                target_dur
            } else {
                format!("{}/{}", util::format_duration_short(buffered_secs), target_dur)
            };
            let mic_tag = if st.cfg.record_mic && st.cfg.mic_muted {
                if fr { " • Micro coupé" } else { " • Mic muted" }
            } else {
                ""
            };
            format!("altf10 — {codec} • {dur_str} • {ram_mb} {ram_unit}{mic_tag}")
        } else if !status.message.is_empty() {
            format!("altf10 — {}", status.message)
        } else if fr {
            "altf10 — Inactif".to_string()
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

    let tooltip = if !st.saving_in_progress && !st.hotkey_registered {
        if fr {
            format!("{tooltip} • ⚠ Raccourci indisponible")
        } else {
            format!("{tooltip} • ⚠ Hotkey unavailable")
        }
    } else {
        tooltip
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

unsafe fn trigger_save(st: &mut AppState, clip_seconds: u32) {
    let fr = st.is_fr();
    if st.is_effectively_paused() {
        unsafe {
            if st.games_only_paused {
                if fr {
                    show_balloon(
                        st,
                        "Pause auto (mode Jeux)",
                        "Le replay buffer est en pause sur le bureau et reprend automatiquement en jeu plein écran.",
                        NIIF_INFO | NIIF_NOSOUND,
                        BalloonAction::None,
                    );
                } else {
                    show_balloon(
                        st,
                        "Auto-paused (Games Only)",
                        "Replay buffer is paused on desktop and resumes automatically in fullscreen games.",
                        NIIF_INFO | NIIF_NOSOUND,
                        BalloonAction::None,
                    );
                }
            } else if fr {
                show_balloon(
                    st,
                    "Replay buffer en pause",
                    "Le replay buffer est en pause — reprenez-le depuis l'icône système pour enregistrer.",
                    NIIF_INFO | NIIF_NOSOUND,
                    BalloonAction::None,
                );
            } else {
                show_balloon(
                    st,
                    "Replay buffer paused",
                    "Replay buffer is paused — resume from the tray icon to save clips.",
                    NIIF_INFO | NIIF_NOSOUND,
                    BalloonAction::None,
                );
            }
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

    // Capture foreground window metadata & timestamp synchronously (zero disk/PE I/O) so game
    // detection matches the exact window active on the hotkey instant while keeping the UI thread responsive.
    let fg_snapshot = util::capture_foreground_window_snapshot();
    let output_dir = st.cfg.output_dir.clone();
    let sort_by_game_folder = st.cfg.sort_by_game_folder;
    let language = st.cfg.language;
    let ring = Arc::clone(&st.ring);
    let hwnd_raw = st.hwnd.0 as usize;

    let spawn_res = thread::Builder::new()
        .name("altf10-save".to_string())
        .spawn(move || {
            // Lower worker priority + enable EcoQoS & background I/O so MP4 muxing & disk flush never cause frame-time spikes in games.
            util::enable_background_save_thread_qos();

            let clip_opt = ring.lock().ok().and_then(|r| r.snapshot(clip_seconds));
            let result = match clip_opt {
                None => SaveResult::Empty,
                Some(clip) => {
                    let path = util::build_clip_path_from_snapshot(
                        &output_dir,
                        sort_by_game_folder,
                        language,
                        &fg_snapshot,
                    );
                    let duration_secs = match (clip.video.first(), clip.video.last()) {
                        (Some(first), Some(last)) if last.pts > first.pts => {
                            ((last.pts - first.pts) / SECOND).max(1) as u32
                        }
                        (Some(_), Some(_)) => 1,
                        _ => 0,
                    };
                    match crate::mux::write_clip_mp4(&clip, &path) {
                        Ok(()) => {
                            let file_bytes =
                                std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                            let check_dir = path.parent().unwrap_or(&path);
                            let low_disk_free_bytes = util::free_disk_space_bytes(check_dir)
                                .filter(|&b| b < LOW_DISK_THRESHOLD_BYTES);
                            SaveResult::Saved {
                                path,
                                duration_secs,
                                file_bytes,
                                low_disk_free_bytes,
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
    let fr = st.is_fr();

    match result {
        SaveResult::Saved {
            path,
            duration_secs,
            file_bytes,
            low_disk_free_bytes,
        } => {
            let fname = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("clip.mp4")
                .to_string();
            let dur = util::format_duration_short(duration_secs);
            let size_str = if file_bytes >= 1024 * 1024 {
                let mb = (file_bytes + 524_288) / (1024 * 1024);
                if fr { format!("{mb} Mo") } else { format!("{mb} MB") }
            } else {
                let kb = (file_bytes / 1024).max(1);
                if fr { format!("{kb} Ko") } else { format!("{kb} KB") }
            };

            let copied = if st.cfg.copy_to_clipboard {
                util::copy_file_to_clipboard(&path, Some(st.hwnd))
            } else {
                false
            };

            crate::log_info!(
                "Clip saved: {} ({dur}, {size_str}{})",
                path.display(),
                if copied { ", copied to clipboard" } else { "" }
            );
            if let Some(free) = low_disk_free_bytes {
                crate::log_info!(
                    "Low disk space warning on output drive: {} MiB remaining",
                    free / (1024 * 1024)
                );
            }
            st.last_saved_path = Some(path.clone());

            if st.cfg.play_sound {
                util::play_save_chime();
            }
            if st.cfg.show_notification || low_disk_free_bytes.is_some() {
                let base_flags = if low_disk_free_bytes.is_some() {
                    NIIF_WARNING
                } else {
                    NIIF_INFO
                };
                let flags = if st.cfg.play_sound {
                    base_flags | NIIF_NOSOUND
                } else {
                    base_flags
                };

                let copied_tag = if copied {
                    if fr { " • Copié (Ctrl+V)" } else { " • Copied (Ctrl+V)" }
                } else {
                    ""
                };

                let mut body = format!("{fname} ({dur}, {size_str}{copied_tag})");
                if let Some(free) = low_disk_free_bytes {
                    let free_mb = free / (1024 * 1024);
                    if fr {
                        body.push_str(&format!("\n⚠ Espace disque faible ({free_mb} Mo restants)"));
                    } else {
                        body.push_str(&format!("\n⚠ Low disk space ({free_mb} MB left)"));
                    }
                }

                let title = if fr { "Clip enregistré" } else { "Clip saved" };
                unsafe {
                    show_balloon(st, title, &body, flags, BalloonAction::RevealClip(path));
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
                    if fr {
                        show_balloon(
                            st,
                            "Rien à enregistrer",
                            "Le replay buffer est encore en cours d'initialisation.",
                            NIIF_INFO,
                            BalloonAction::None,
                        );
                    } else {
                        show_balloon(
                            st,
                            "Nothing to save yet",
                            "Replay buffer is still warming up.",
                            NIIF_INFO,
                            BalloonAction::None,
                        );
                    }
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
                let title = if fr {
                    "Échec de l'enregistrement"
                } else {
                    "Failed to save clip"
                };
                unsafe {
                    show_balloon(st, title, &err, NIIF_ERROR, BalloonAction::None);
                }
            }
            unsafe {
                refresh_tray_status(st, true);
            }
        }
    }
}

unsafe fn apply_new_config(st: &mut AppState, mut new_cfg: Config) {
    if let Some(opened_muted) = st.settings_opened_mic_muted.take()
        && new_cfg.mic_muted == opened_muted
        && st.cfg.mic_muted != opened_muted
    {
        // Preserve live tray mic mute toggle made while Settings was open.
        new_cfg.mic_muted = st.cfg.mic_muted;
    }

    let old_cfg = st.cfg.clone();
    if let Err(e) = new_cfg.save() {
        crate::log_info!("Failed to save config.toml: {e}");
    }

    if new_cfg.autostart != old_cfg.autostart {
        util::set_autostart(new_cfg.autostart);
    }

    let hotkey_changed = new_cfg.hotkey_mods != old_cfg.hotkey_mods
        || new_cfg.hotkey_vk != old_cfg.hotkey_vk
        || new_cfg.hotkey_mic_mute_mods != old_cfg.hotkey_mic_mute_mods
        || new_cfg.hotkey_mic_mute_vk != old_cfg.hotkey_mic_mute_vk
        || new_cfg.hotkey_pause_mods != old_cfg.hotkey_pause_mods
        || new_cfg.hotkey_pause_vk != old_cfg.hotkey_pause_vk
        || new_cfg.hotkey_short_clip_mods != old_cfg.hotkey_short_clip_mods
        || new_cfg.hotkey_short_clip_vk != old_cfg.hotkey_short_clip_vk;
    let pipeline_changed = pipeline_needs_restart(&old_cfg, &new_cfg);
    let mic_mute_changed = new_cfg.mic_muted != old_cfg.mic_muted;
    let games_only_changed = new_cfg.games_only != old_cfg.games_only
        || new_cfg.games_include != old_cfg.games_include
        || new_cfg.games_exclude != old_cfg.games_exclude;

    st.cfg = new_cfg;

    if hotkey_changed {
        unsafe {
            register_hotkeys(st, true);
        }
    }

    if games_only_changed {
        st.non_game_since = None;
        if !st.cfg.games_only {
            st.games_only_paused = false;
        }
    }

    if !st.is_effectively_paused() {
        if pipeline_changed || st.pipeline.is_none() {
            crate::log_info!("Configuration changed; restarting capture pipeline");
            restart_pipeline(st);
        } else if mic_mute_changed
            && let Some(ref pipeline) = st.pipeline
        {
            pipeline.set_mic_muted(st.cfg.mic_muted);
        }
    } else {
        sync_pipeline_state(st);
    }

    unsafe {
        refresh_tray_status(st, true);
        if settings::is_open() {
            settings::update_live_status(&live_status_text(st));
        }
    }
}

fn pipeline_needs_restart(old: &Config, new: &Config) -> bool {
    old.replay_seconds != new.replay_seconds
        || old.follow_primary != new.follow_primary
        || old.monitor != new.monitor
        || old.resolution != new.resolution
        || old.fps != new.fps
        || old.codec != new.codec
        || old.rate_control != new.rate_control
        || old.bitrate_mbps != new.bitrate_mbps
        || old.quality_preset != new.quality_preset
        || old.quality_level != new.quality_level
        || old.gop_seconds != new.gop_seconds
        || old.ten_bit != new.ten_bit
        || old.keep_stretched != new.keep_stretched
        || old.capture_cursor != new.capture_cursor
        || old.idle_frame_skip != new.idle_frame_skip
        || old.capture_backend != new.capture_backend
        || old.record_system_audio != new.record_system_audio
        || old.system_audio_device != new.system_audio_device
        || old.record_mic != new.record_mic
        || old.mic_device != new.mic_device
        || old.mic_volume != new.mic_volume
        || old.mic_noise_gate_db != new.mic_noise_gate_db
        || old.mic_highpass != new.mic_highpass
        || old.mic_auto_ducking != new.mic_auto_ducking
        || old.separate_audio_tracks != new.separate_audio_tracks
}
