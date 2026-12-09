//! Native Win32 utility helpers: paths, smarter game detection, fullscreen game detection,
//! clipboard file copy (`CF_HDROP`), disk space check, WinHTTP GitHub update checker,
//! autostart registry, procedural tray icon rendering, in-memory chime synthesis,
//! theme detection, and shell actions.

use std::ffi::c_void;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_SUCCESS, GlobalFree, HANDLE, HWND, LPARAM, POINT, RECT,
};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_CLOAKED, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DWMWINDOWATTRIBUTE, DwmGetWindowAttribute,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, GetMonitorInfoW, HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow,
};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen,
    WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::System::ProcessStatus::EmptyWorkingSet;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_DWORD,
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, SetThreadInformation,
    SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_POWER_THROTTLING_CURRENT_VERSION,
    THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
    THREAD_PRIORITY_BELOW_NORMAL, ThreadPowerThrottling,
};
use windows::Win32::UI::Controls::SetWindowTheme;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyNameTextW, MAPVK_VK_TO_VSC, MapVirtualKeyW,
};
use windows::Win32::UI::Shell::{
    DROPFILES, FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, EnumChildWindows, GetClassNameW, GetForegroundWindow, GetSystemMetrics,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, HICON, ICONINFO, IsIconic,
    IsWindowVisible, MONITORINFOF_PRIMARY, SM_CMONITORS, SW_SHOWNORMAL,
};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

use crate::config::{Config, LanguagePref, ThemePref};
pub use crate::util_pure::format_duration_short;
use crate::util_pure::{
    Sha256, build_chime_wav, clean_batch_path, clean_exe_stem, clean_window_title,
    default_desktop_folder, exe_list_matches, extract_json_string,
    extract_release_checksum_asset_url, extract_release_commit_sha, format_hotkey_with,
    is_generic_pe_name, is_generic_runtime, is_known_non_game_exe, known_game_name,
    parse_expected_sha256, parse_https_url, sanitize_folder_name_with_fallback, sanitize_slug,
    strip_verbatim_prefix,
};

/// Short 7-character git commit SHA embedded at compile time by `build.rs`.
pub const BUILD_GIT_SHA: &str = env!("ALTF10_GIT_SHA");

/// Public GitHub release page opened when a newer build is available.
pub const RELEASE_PAGE_URL: &str = "https://github.com/gabbackx/altf10/releases/tag/latest";

/// Direct download URL for the latest Windows executable published on GitHub Releases.
pub const RELEASE_EXE_URL: &str =
    "https://github.com/gabbackx/altf10/releases/download/latest/altf10.exe";

/// Result of checking GitHub Releases for a newer build of `altf10`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpToDate { current_sha: String },
    UpdateAvailable { latest_sha: String, url: String },
    Error(String),
}

/// RAII wrapper for a Win32 `HANDLE`.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// RAII wrapper for a Win32 registry `HKEY`.
struct OwnedHKey(HKEY);

impl Drop for OwnedHKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// RAII wrapper for a GDI object (`HBITMAP`, `HFONT`, `HBRUSH`, etc.).
struct OwnedGdiObj(HGDIOBJ);

impl Drop for OwnedGdiObj {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.0);
            }
        }
    }
}

/// RAII wrapper for a WinHTTP `HINTERNET` handle (`*mut c_void`).
struct OwnedWinHttp(*mut c_void);

impl Drop for OwnedWinHttp {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// Encode a Rust `&str` as a null-terminated UTF-16 vector for Win32 `W` APIs.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Copy a UTF-8 string into a fixed-size UTF-16 Win32 buffer, always null-terminating.
pub fn copy_wide_trunc(dst: &mut [u16], s: &str) {
    if dst.is_empty() {
        return;
    }
    dst.fill(0);
    let max_units = dst.len() - 1;
    let mut i = 0;
    for unit in s.encode_utf16() {
        if i >= max_units {
            break;
        }
        dst[i] = unit;
        i += 1;
    }
    dst[i] = 0;
}

/// Resolve the default clips directory (`<Videos>\altf10`) via `SHGetKnownFolderPath(FOLDERID_Videos)`.
pub fn default_videos_dir() -> PathBuf {
    unsafe {
        if let Ok(pwstr) = SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) {
            let result = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const c_void));
            if let Some(dir) = result
                && !dir.is_empty()
            {
                return PathBuf::from(dir).join("altf10");
            }
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.is_empty()
    {
        return PathBuf::from(profile).join("Videos").join("altf10");
    }
    PathBuf::from("altf10_clips")
}

/// Return `configured` if non-empty, otherwise `default_videos_dir()`.
pub fn resolve_output_dir(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        default_videos_dir()
    } else {
        PathBuf::from(trimmed)
    }
}

/// Query available free disk space in bytes for `dir` (or its nearest existing ancestor).
pub fn free_disk_space_bytes(dir: &Path) -> Option<u64> {
    let probe = dir
        .ancestors()
        .find(|p| !p.as_os_str().is_empty() && p.exists())
        .unwrap_or(dir);
    let wide_dir = wide(&probe.to_string_lossy());
    let mut free_avail = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide_dir.as_ptr()),
            Some(&mut free_avail),
            None,
            None,
        )
        .ok()?;
    }
    Some(free_avail)
}

/// Copy a file path to the Windows clipboard as `CF_HDROP` so the user can press `Ctrl+V`
/// directly into Discord, File Explorer, Slack, etc.
pub fn copy_file_to_clipboard(path: &Path, owner: Option<HWND>) -> bool {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let clean_str = strip_verbatim_prefix(&abs);

    // Double-null-terminated UTF-16 string list required by `DROPFILES`.
    let wide_list: Vec<u16> = clean_str
        .encode_utf16()
        .chain([0u16, 0u16])
        .collect();
    let header_size = std::mem::size_of::<DROPFILES>();
    let list_bytes = wide_list.len() * std::mem::size_of::<u16>();
    let total_bytes = header_size + list_bytes;

    unsafe {
        let Ok(hglobal) = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes) else {
            return false;
        };

        let locked = GlobalLock(hglobal);
        if locked.is_null() {
            let _ = GlobalFree(Some(hglobal));
            return false;
        }

        let df = DROPFILES {
            pFiles: header_size as u32,
            pt: POINT::default(),
            fNC: BOOL(0),
            fWide: BOOL(1),
        };
        std::ptr::copy_nonoverlapping(&df as *const DROPFILES as *const u8, locked as *mut u8, header_size);
        std::ptr::copy_nonoverlapping(
            wide_list.as_ptr() as *const u8,
            (locked as *mut u8).add(header_size),
            list_bytes,
        );
        let _ = GlobalUnlock(hglobal);

        // Retry briefly when another process momentarily holds the clipboard open.
        const OPEN_RETRIES: usize = 5;
        let mut opened = false;
        for attempt in 0..OPEN_RETRIES {
            if OpenClipboard(owner).is_ok() {
                opened = true;
                break;
            }
            if attempt + 1 < OPEN_RETRIES {
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        }
        if !opened {
            let _ = GlobalFree(Some(hglobal));
            return false;
        }

        let _ = EmptyClipboard();
        let set_ok = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hglobal.0))).is_ok();
        let _ = CloseClipboard();

        // Free `hglobal` ONLY on failure; on success Windows owns the global memory block.
        if !set_ok {
            let _ = GlobalFree(Some(hglobal));
        }
        set_ok
    }
}

/// Check whether `hwnd` is DWM-cloaked (e.g. UWP suspended/background shell frame or other virtual desktop).
unsafe fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    res.is_ok() && cloaked != 0
}

/// Resolve the target capture `HMONITOR` matching `capture.rs::select_target` when multi-monitor is active.
unsafe fn target_capture_hmonitor(
    follow_primary: bool,
    requested_monitor: usize,
) -> Option<HMONITOR> {
    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory1>().ok()?;
        let mut outputs: Vec<(HMONITOR, bool)> = Vec::new();
        let mut adapter_idx = 0u32;

        while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
            adapter_idx += 1;
            let Ok(adapter_desc) = adapter.GetDesc1() else {
                continue;
            };
            if (adapter_desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
                continue;
            }
            let mut output_idx = 0u32;
            while let Ok(output) = adapter.EnumOutputs(output_idx) {
                output_idx += 1;
                let Ok(desc) = output.GetDesc() else {
                    continue;
                };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let width =
                    (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).unsigned_abs();
                let height =
                    (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).unsigned_abs();
                if width == 0 || height == 0 {
                    continue;
                }
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                let primary = if GetMonitorInfoW(desc.Monitor, &mut mi).as_bool() {
                    (mi.dwFlags & MONITORINFOF_PRIMARY) != 0
                } else {
                    desc.DesktopCoordinates.left == 0 && desc.DesktopCoordinates.top == 0
                };
                outputs.push((desc.Monitor, primary));
            }
        }

        if outputs.is_empty() {
            return None;
        }
        if !follow_primary
            && let Some(&(hmon, _)) = outputs.get(requested_monitor)
        {
            return Some(hmon);
        }
        outputs
            .iter()
            .find(|&&(_, primary)| primary)
            .or_else(|| outputs.first())
            .map(|&(hmon, _)| hmon)
    }
}

unsafe fn is_on_target_capture_monitor(hmon: HMONITOR, mi: &MONITORINFO, cfg: &Config) -> bool {
    unsafe {
        if GetSystemMetrics(SM_CMONITORS) <= 1 {
            return true;
        }
        if cfg.follow_primary {
            return (mi.dwFlags & MONITORINFOF_PRIMARY) != 0;
        }
        match target_capture_hmonitor(false, cfg.monitor as usize) {
            Some(target) => target == hmon,
            None => (mi.dwFlags & MONITORINFOF_PRIMARY) != 0,
        }
    }
}

/// Return `true` when the active foreground window looks like an exclusive or borderless
/// fullscreen game on the target capture monitor, resolving UWP / Microsoft Store / Xbox Game Pass
/// `ApplicationFrameHost.exe` children, skipping cloaked windows, and honoring
/// `cfg.games_include` and `cfg.games_exclude`.
pub fn is_fullscreen_game_active(cfg: &Config) -> bool {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || is_window_cloaked(hwnd)
        {
            return false;
        }

        if is_shell_window_class(hwnd) {
            return false;
        }

        let Some(full_path) = window_process_image_path(hwnd) else {
            return false;
        };
        let lower_stem = Path::new(&full_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        if lower_stem.is_empty() {
            return false;
        }

        if exe_list_matches(&cfg.games_exclude, &lower_stem) {
            return false;
        }

        let force_include = exe_list_matches(&cfg.games_include, &lower_stem);
        if !force_include && is_known_non_game_exe(&lower_stem) {
            return false;
        }

        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmon.is_invalid() {
            return false;
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return false;
        }

        if !is_on_target_capture_monitor(hmon, &mi, cfg) {
            return false;
        }

        if force_include {
            return true;
        }

        let mut win_rc = RECT::default();
        if GetWindowRect(hwnd, &mut win_rc).is_err() {
            return false;
        }

        let win_w = (win_rc.right - win_rc.left).max(0) as i64;
        let win_h = (win_rc.bottom - win_rc.top).max(0) as i64;
        let mon_w = (mi.rcMonitor.right - mi.rcMonitor.left).max(1) as i64;
        let mon_h = (mi.rcMonitor.bottom - mi.rcMonitor.top).max(1) as i64;

        win_w * 100 >= mon_w * 95 && win_h * 100 >= mon_h * 95
    }
}

unsafe fn is_shell_window_class(hwnd: HWND) -> bool {
    unsafe {
        let mut class_buf = [0u16; 128];
        let class_len = GetClassNameW(hwnd, &mut class_buf);
        if class_len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);
            return matches!(
                class_name.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            );
        }
        false
    }
}

struct UwpChildSearch {
    host_pid: u32,
    core_window_pid: Option<u32>,
}

unsafe extern "system" fn uwp_child_enum_proc(child: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let ctx = &mut *(lparam.0 as *mut UwpChildSearch);
        let mut child_pid = 0u32;
        GetWindowThreadProcessId(child, Some(&mut child_pid));
        if child_pid == 0 || child_pid == ctx.host_pid {
            return BOOL(1);
        }
        let mut class_buf = [0u16; 128];
        let len = GetClassNameW(child, &mut class_buf);
        if len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..len as usize]);
            if class_name == "Windows.UI.Core.CoreWindow" {
                ctx.core_window_pid = Some(child_pid);
                return BOOL(0);
            }
        }
        BOOL(1)
    }
}

unsafe fn process_image_path_from_pid(pid: u32) -> Option<String> {
    unsafe {
        if pid == 0 {
            return None;
        }
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let _guard = OwnedHandle(handle);

        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
            .ok()?;
        if len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// Resolve the owning process image path for `hwnd`.
/// When `hwnd` belongs to `ApplicationFrameHost.exe` (UWP / Microsoft Store / Xbox Game Pass),
/// enumerates child windows to resolve the real `Windows.UI.Core.CoreWindow` process.
unsafe fn window_process_image_path(hwnd: HWND) -> Option<String> {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let host_path = process_image_path_from_pid(pid)?;
        let host_stem = Path::new(&host_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if host_stem.eq_ignore_ascii_case("applicationframehost") {
            let mut search = UwpChildSearch {
                host_pid: pid,
                core_window_pid: None,
            };
            let _ = EnumChildWindows(
                Some(hwnd),
                Some(uwp_child_enum_proc),
                LPARAM(&mut search as *mut UwpChildSearch as isize),
            );
            if let Some(real_pid) = search.core_window_pid
                && let Some(real_path) = process_image_path_from_pid(real_pid)
            {
                return Some(real_path);
            }
        }
        Some(host_path)
    }
}

/// Lightweight snapshot of the active foreground window and trigger local time captured
/// synchronously on the Win32 UI thread (zero disk or PE version resource I/O).
#[derive(Clone, Debug)]
pub struct ForegroundWindowSnapshot {
    pub is_desktop: bool,
    pub exe_path: Option<String>,
    pub window_title: Option<String>,
    pub timestamp: [u16; 6],
}

/// Capture the foreground window metadata and local timestamp synchronously on the trigger instant
/// without performing any disk I/O or PE version reads.
pub fn capture_foreground_window_snapshot() -> ForegroundWindowSnapshot {
    unsafe {
        let st = GetLocalTime();
        let timestamp = [
            st.wYear,
            st.wMonth,
            st.wDay,
            st.wHour,
            st.wMinute,
            st.wSecond,
        ];
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() || is_shell_window_class(hwnd) {
            return ForegroundWindowSnapshot {
                is_desktop: true,
                exe_path: None,
                window_title: None,
                timestamp,
            };
        }

        let exe_path = window_process_image_path(hwnd);
        let mut title_buf = [0u16; 256];
        let title_len = GetWindowTextW(hwnd, &mut title_buf);
        let window_title = if title_len > 0 {
            let raw = String::from_utf16_lossy(&title_buf[..title_len as usize]);
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        } else {
            None
        };

        ForegroundWindowSnapshot {
            is_desktop: false,
            exe_path,
            window_title,
            timestamp,
        }
    }
}

/// Resolve the game/application folder name and filename-safe slug from a previously captured
/// `ForegroundWindowSnapshot`. May read PE version metadata from disk; safe to call on a worker thread.
/// Returns `("Bureau", "bureau")` (FR) or `("Desktop", "desktop")` (EN) on desktop or shell UI.
pub fn resolve_app_folder_and_slug(
    snap: &ForegroundWindowSnapshot,
    language: LanguagePref,
) -> (String, String) {
    let (desktop_folder, desktop_slug) = default_desktop_folder(language);
    if snap.is_desktop {
        return (desktop_folder.to_string(), desktop_slug.to_string());
    }

    let Some(ref full_path) = snap.exe_path else {
        return (desktop_folder.to_string(), desktop_slug.to_string());
    };

    let stem = Path::new(full_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let lower_stem = stem.to_ascii_lowercase();

    if matches!(
        lower_stem.as_str(),
        "" | "explorer"
            | "searchhost"
            | "searchapp"
            | "startmenuexperiencehost"
            | "shellexperiencehost"
            | "textinputhost"
            | "lockapp"
            | "altf10"
    ) {
        return (desktop_folder.to_string(), desktop_slug.to_string());
    }

    let cleaned_title = snap
        .window_title
        .as_deref()
        .and_then(|t| clean_window_title(t, desktop_folder));

    if lower_stem == "applicationframehost" {
        return match cleaned_title {
            Some(title) => {
                let folder = sanitize_folder_name_with_fallback(&title, desktop_folder);
                let slug = sanitize_slug(&folder);
                (folder, slug)
            }
            None => (desktop_folder.to_string(), desktop_slug.to_string()),
        };
    }

    // 1. Curated popular game lookup table.
    let display = if let Some(known) = known_game_name(&lower_stem) {
        known.to_string()
    } else if is_generic_runtime(&lower_stem) {
        // 2. Generic runtimes & emulators -> prefer cleaned foreground window title.
        cleaned_title.unwrap_or_else(|| clean_exe_stem(stem))
    } else if let Some(pe) =
        unsafe { pe_display_name(full_path) }.filter(|name| !is_generic_pe_name(name))
    {
        // 3. Human-readable non-generic PE metadata (`ProductName` / `FileDescription`).
        pe
    } else {
        // 4. Fallback to foreground window title, then cleaned exe stem.
        cleaned_title.unwrap_or_else(|| clean_exe_stem(stem))
    };

    let folder = sanitize_folder_name_with_fallback(&display, desktop_folder);
    let slug = sanitize_slug(&folder);
    (folder, slug)
}

/// Detect the active game/application folder name and filename-safe slug at trigger time.
/// Returns `("Bureau", "bureau")` when the user is on the Windows desktop or shell UI.
pub fn foreground_app_folder_and_slug() -> (String, String) {
    let snap = capture_foreground_window_snapshot();
    resolve_app_folder_and_slug(&snap, LanguagePref::Fr)
}

/// Inspect the foreground window's executable name and return a lowercase filename-safe slug.
pub fn foreground_app_slug() -> String {
    foreground_app_folder_and_slug().1
}

/// Read `ProductName` (or `FileDescription`) from a Windows PE file's version resource.
unsafe fn pe_display_name(exe_path: &str) -> Option<String> {
    unsafe {
        let wide_path = wide(exe_path);
        let size = GetFileVersionInfoSizeW(PCWSTR(wide_path.as_ptr()), None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        if GetFileVersionInfoW(
            PCWSTR(wide_path.as_ptr()),
            Some(0),
            size,
            data.as_mut_ptr() as *mut c_void,
        )
        .is_err()
        {
            return None;
        }

        // Query translation table `(lang, codepage)` first, falling back to US English UTF-16.
        let mut trans_ptr: *mut c_void = std::ptr::null_mut();
        let mut trans_len = 0u32;
        let (lang, cp) = if VerQueryValueW(
            data.as_ptr() as *const c_void,
            w!("\\VarFileInfo\\Translation"),
            &mut trans_ptr,
            &mut trans_len,
        )
        .as_bool()
            && !trans_ptr.is_null()
            && trans_len >= 4
        {
            let pair = std::slice::from_raw_parts(trans_ptr as *const u16, 2);
            (pair[0], pair[1])
        } else {
            (0x0409u16, 0x04B0u16)
        };

        for field in ["ProductName", "FileDescription"] {
            let query = wide(&format!("\\StringFileInfo\\{lang:04x}{cp:04x}\\{field}"));
            let mut val_ptr: *mut c_void = std::ptr::null_mut();
            let mut val_len = 0u32;
            if VerQueryValueW(
                data.as_ptr() as *const c_void,
                PCWSTR(query.as_ptr()),
                &mut val_ptr,
                &mut val_len,
            )
            .as_bool()
                && !val_ptr.is_null()
                && val_len > 1
            {
                let slice = std::slice::from_raw_parts(val_ptr as *const u16, val_len as usize);
                let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                let text = String::from_utf16_lossy(&slice[..end]).trim().to_string();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
        None
    }
}

/// If a subfolder matching `target_name` already exists (case-insensitively) inside `base_dir`,
/// reuse its existing directory path; otherwise return `base_dir.join(target_name)`.
fn resolve_game_subfolder(base_dir: &Path, target_name: &str) -> PathBuf {
    if let Ok(entries) = std::fs::read_dir(base_dir) {
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && let Some(name) = entry.file_name().to_str()
                && name.eq_ignore_ascii_case(target_name)
            {
                return entry.path();
            }
        }
    }
    base_dir.join(target_name)
}

/// Build a collision-free MP4 clip path from a pre-captured `ForegroundWindowSnapshot`,
/// optionally organized into `<output_dir>\<Game or Bureau/Desktop>\`.
/// Performs all disk/PE version I/O so it should run on the background save worker thread.
pub fn build_clip_path_from_snapshot(
    output_dir: &str,
    sort_by_game_folder: bool,
    language: LanguagePref,
    snap: &ForegroundWindowSnapshot,
) -> PathBuf {
    let base_dir = resolve_output_dir(output_dir);
    let (folder, slug) = resolve_app_folder_and_slug(snap, language);
    let dir = if sort_by_game_folder {
        resolve_game_subfolder(&base_dir, &folder)
    } else {
        base_dir
    };
    let _ = std::fs::create_dir_all(&dir);

    let [year, month, day, hour, minute, second] = snap.timestamp;
    let base = format!("{slug} {year:04}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}");

    let first = dir.join(format!("{base}.mp4"));
    if !first.exists() {
        return first;
    }
    for n in 2u32..1000 {
        let candidate = dir.join(format!("{base}-{n}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

/// Build a collision-free MP4 clip path, optionally organized into `<output_dir>\<Game or Bureau>\`.
pub fn build_clip_path(output_dir: &str, sort_by_game_folder: bool) -> PathBuf {
    let snap = capture_foreground_window_snapshot();
    build_clip_path_from_snapshot(output_dir, sort_by_game_folder, LanguagePref::Fr, &snap)
}

const RELEASE_API_URL: &str = "https://api.github.com/repos/gabbackx/altf10/releases/tags/latest";

/// Apply `WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP` to a WinHTTP request handle
/// so HTTPS redirects (e.g. GitHub -> `objects.githubusercontent.com`) are followed without ever
/// allowing a downgrade to plaintext HTTP.
unsafe fn disallow_https_to_http_redirects(req: *mut c_void) {
    let redirect_policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
    unsafe {
        let policy_bytes = std::slice::from_raw_parts(
            &redirect_policy as *const u32 as *const u8,
            std::mem::size_of::<u32>(),
        );
        let _ = WinHttpSetOption(
            Some(req),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(policy_bytes),
        );
    }
}

/// Fetch a small HTTPS resource over native WinHTTP with a strict byte cap and
/// `WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP`.
fn winhttp_get_bytes(
    url: &str,
    accept_header: Option<&str>,
    max_bytes: usize,
    timeout_ms: i32,
) -> Result<Vec<u8>, String> {
    let (host, rel_path) = parse_https_url(url)?;
    let host_w = wide(host);
    let path_w = wide(&rel_path);

    unsafe {
        let session = OwnedWinHttp(WinHttpOpen(
            w!("altf10"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        if session.0.is_null() {
            return Err("WinHttpOpen failed".to_string());
        }

        let _ = WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);

        let conn = OwnedWinHttp(WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), 443, 0));
        if conn.0.is_null() {
            return Err("WinHttpConnect failed".to_string());
        }

        let req = OwnedWinHttp(WinHttpOpenRequest(
            conn.0,
            w!("GET"),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if req.0.is_null() {
            return Err("WinHttpOpenRequest failed".to_string());
        }

        disallow_https_to_http_redirects(req.0);

        let headers_w = accept_header.map(wide);
        let headers_slice = headers_w.as_ref().map(|h| &h[..h.len() - 1]);
        if WinHttpSendRequest(req.0, headers_slice, None, 0, 0, 0).is_err() {
            return Err("Network request failed".to_string());
        }

        if WinHttpReceiveResponse(req.0, std::ptr::null_mut()).is_err() {
            return Err("No response from GitHub".to_string());
        }

        let mut status_code = 0u32;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        if WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status_code as *mut u32 as *mut c_void),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .is_err()
        {
            return Err("Failed to query HTTP status".to_string());
        }
        if status_code != 200 {
            return Err(format!("GitHub HTTP {status_code}"));
        }

        let mut body = Vec::with_capacity(max_bytes.min(8192));
        let mut chunk = [0u8; 4096];
        while body.len() < max_bytes {
            let mut read = 0u32;
            let to_read = (max_bytes - body.len()).min(chunk.len()) as u32;
            if WinHttpReadData(req.0, chunk.as_mut_ptr() as *mut c_void, to_read, &mut read)
                .is_err()
            {
                return Err("Failed to read response".to_string());
            }
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read as usize]);
        }

        Ok(body)
    }
}

/// Check GitHub Releases (`latest` tag) over native WinHTTP (zero external crates).
/// Safe to invoke from a background thread; enforces 5-second timeouts and a 64 KiB read cap.
pub fn check_for_updates() -> UpdateCheckResult {
    const MAX_BODY_BYTES: usize = 64 * 1024;

    let body = match winhttp_get_bytes(
        RELEASE_API_URL,
        Some("Accept: application/vnd.github+json\r\n"),
        MAX_BODY_BYTES,
        5_000,
    ) {
        Ok(b) => b,
        Err(e) => return UpdateCheckResult::Error(e),
    };

    let text = String::from_utf8_lossy(&body);
    let Some(latest_sha) = extract_release_commit_sha(&text) else {
        return UpdateCheckResult::Error("Release commit hash not found".to_string());
    };
    let url = extract_json_string(&text, "html_url")
        .filter(|u| u.starts_with("https://"))
        .unwrap_or_else(|| RELEASE_PAGE_URL.to_string());

    if BUILD_GIT_SHA.eq_ignore_ascii_case("dev")
        || !latest_sha.eq_ignore_ascii_case(BUILD_GIT_SHA)
    {
        UpdateCheckResult::UpdateAvailable { latest_sha, url }
    } else {
        UpdateCheckResult::UpToDate {
            current_sha: BUILD_GIT_SHA.to_string(),
        }
    }
}

/// Download the latest `altf10.exe` release asset via native WinHTTP (following GitHub's HTTPS
/// redirect to `objects.githubusercontent.com`, never downgrading to HTTP) into
/// `<exe_dir>\altf10.exe.new`.
/// Checks directory writeability first, verifies HTTP 200, size > 100 KiB, PE `MZ` header, and
/// SHA-256 checksum (whenever `altf10.exe.sha256` or `sha256sums.txt` is published on the release)
/// before staging `altf10.exe.new`.
pub fn download_update_binary() -> Result<PathBuf, String> {
    const MIN_EXE_BYTES: u64 = 100 * 1024;
    const MAX_EXE_BYTES: u64 = 50 * 1024 * 1024;
    const MAX_META_BYTES: usize = 64 * 1024;

    let cur_exe =
        std::env::current_exe().map_err(|e| format!("Failed to resolve current exe: {e}"))?;
    let exe_dir = cur_exe
        .parent()
        .ok_or_else(|| "Failed to resolve executable directory".to_string())?;

    // Check writeability of the install directory before spending bandwidth downloading the binary.
    let probe_path = exe_dir.join(format!(".altf10_write_probe_{}.tmp", std::process::id()));
    match std::fs::File::create(&probe_path) {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe_path);
        }
        Err(e) => {
            return Err(format!(
                "Install folder is not writable ({}): {e}",
                exe_dir.display()
            ));
        }
    }

    // Look for a published SHA-256 checksum asset on the release (`altf10.exe.sha256` or
    // `sha256sums.txt`). If present, enforce strict SHA-256 verification before staging.
    let expected_sha256: Option<String> = match winhttp_get_bytes(
        RELEASE_API_URL,
        Some("Accept: application/vnd.github+json\r\n"),
        MAX_META_BYTES,
        5_000,
    ) {
        Ok(meta_bytes) => {
            let meta_text = String::from_utf8_lossy(&meta_bytes);
            if let Some((asset_name, checksum_url)) = extract_release_checksum_asset_url(&meta_text)
            {
                let sum_bytes = winhttp_get_bytes(&checksum_url, None, MAX_META_BYTES, 10_000)
                    .map_err(|e| format!("Failed to download {asset_name}: {e}"))?;
                let sum_text = String::from_utf8_lossy(&sum_bytes);
                let expected = parse_expected_sha256(&sum_text, &asset_name)
                    .ok_or_else(|| format!("Invalid SHA-256 checksum in {asset_name}"))?;
                Some(expected)
            } else {
                crate::log_info!(
                    "Self-update: no SHA-256 checksum asset on release; proceeding with MZ/size checks"
                );
                None
            }
        }
        Err(e) => {
            crate::log_info!(
                "Self-update: could not fetch release metadata for SHA-256 check ({e}); proceeding with MZ/size checks"
            );
            None
        }
    };

    let part_exe = exe_dir.join("altf10.exe.part");
    let new_exe = exe_dir.join("altf10.exe.new");
    let _ = std::fs::remove_file(&part_exe);
    let _ = std::fs::remove_file(&new_exe);

    let (host, rel_path) = parse_https_url(RELEASE_EXE_URL)?;
    let host_w = wide(host);
    let path_w = wide(&rel_path);

    unsafe {
        let session = OwnedWinHttp(WinHttpOpen(
            w!("altf10"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        if session.0.is_null() {
            return Err("WinHttpOpen failed".to_string());
        }

        let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000);

        let conn = OwnedWinHttp(WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), 443, 0));
        if conn.0.is_null() {
            return Err("WinHttpConnect failed".to_string());
        }

        let req = OwnedWinHttp(WinHttpOpenRequest(
            conn.0,
            w!("GET"),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if req.0.is_null() {
            return Err("WinHttpOpenRequest failed".to_string());
        }

        // Follow GitHub's HTTPS 302 redirect to `objects.githubusercontent.com` without allowing
        // any HTTPS -> HTTP downgrade.
        disallow_https_to_http_redirects(req.0);

        if WinHttpSendRequest(req.0, None, None, 0, 0, 0).is_err() {
            return Err("Network request failed".to_string());
        }

        if WinHttpReceiveResponse(req.0, std::ptr::null_mut()).is_err() {
            return Err("No response from GitHub".to_string());
        }

        let mut status_code = 0u32;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        if WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status_code as *mut u32 as *mut c_void),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .is_err()
        {
            return Err("Failed to query HTTP status".to_string());
        }
        if status_code != 200 {
            return Err(format!("GitHub HTTP {status_code}"));
        }

        let mut file = std::fs::File::create(&part_exe)
            .map_err(|e| format!("Failed to create staging binary: {e}"))?;
        let mut chunk = vec![0u8; 32 * 1024];
        let mut total_bytes = 0u64;
        let mut magic = [0u8; 2];
        let mut magic_filled = 0usize;
        let mut hasher = Sha256::new();

        loop {
            let mut read = 0u32;
            if WinHttpReadData(
                req.0,
                chunk.as_mut_ptr() as *mut c_void,
                chunk.len() as u32,
                &mut read,
            )
            .is_err()
            {
                drop(file);
                let _ = std::fs::remove_file(&part_exe);
                return Err("Failed while downloading binary".to_string());
            }
            if read == 0 {
                break;
            }
            let slice = &chunk[..read as usize];
            if magic_filled < 2 {
                let take = (2 - magic_filled).min(slice.len());
                magic[magic_filled..magic_filled + take].copy_from_slice(&slice[..take]);
                magic_filled += take;
            }
            total_bytes = total_bytes.saturating_add(slice.len() as u64);
            if total_bytes > MAX_EXE_BYTES {
                drop(file);
                let _ = std::fs::remove_file(&part_exe);
                return Err("Downloaded binary exceeds safety limit".to_string());
            }
            hasher.update(slice);
            if let Err(e) = file.write_all(slice) {
                drop(file);
                let _ = std::fs::remove_file(&part_exe);
                return Err(format!("Failed writing staging binary: {e}"));
            }
        }

        if let Err(e) = file.flush() {
            drop(file);
            let _ = std::fs::remove_file(&part_exe);
            return Err(format!("Failed flushing staging binary: {e}"));
        }
        drop(file);

        if total_bytes <= MIN_EXE_BYTES || &magic != b"MZ" {
            let _ = std::fs::remove_file(&part_exe);
            return Err(format!(
                "Invalid downloaded executable ({total_bytes} bytes)"
            ));
        }

        if let Some(expected) = expected_sha256 {
            let actual = hasher.finalize_hex();
            if actual != expected {
                let _ = std::fs::remove_file(&part_exe);
                crate::log_info!(
                    "Self-update SHA-256 mismatch: expected {expected}, got {actual}"
                );
                return Err("Downloaded executable failed SHA-256 verification".to_string());
            }
            crate::log_info!("Self-update SHA-256 verified ({actual})");
        }

        if let Err(e) = std::fs::rename(&part_exe, &new_exe) {
            let _ = std::fs::remove_file(&part_exe);
            return Err(format!("Failed to stage downloaded binary: {e}"));
        }

        Ok(new_exe)
    }
}

/// Spawn a detached, windowless `.cmd` helper that waits for the current PID to exit,
/// atomically swaps `new_exe` over the running executable (with retries), relaunches it
/// (falling back to relaunching the existing executable if the swap fails), and deletes itself.
pub fn launch_self_update_script(new_exe: &Path) -> Result<(), String> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    let cur_exe =
        std::env::current_exe().map_err(|e| format!("Failed to resolve current exe: {e}"))?;
    let cur_str = clean_batch_path(&cur_exe)?;
    let new_str = clean_batch_path(new_exe)?;
    let pid = std::process::id();

    let script_path = std::env::temp_dir().join(format!("altf10_update_{pid}.cmd"));
    let script = format!(
        "@echo off\r\n\
         setlocal DisableDelayedExpansion\r\n\
         set \"PID={pid}\"\r\n\
         set \"NEW_EXE={new_str}\"\r\n\
         set \"CUR_EXE={cur_str}\"\r\n\
         set /a TRIES=0\r\n\
         :wait_exit\r\n\
         tasklist /FI \"PID eq %PID%\" 2>NUL | find \"%PID%\" >NUL\r\n\
         if %ERRORLEVEL%==0 (\r\n\
           set /a TRIES+=1\r\n\
           if %TRIES% GEQ 15 goto do_swap\r\n\
           ping -n 2 127.0.0.1 >NUL\r\n\
           goto wait_exit\r\n\
         )\r\n\
         :do_swap\r\n\
         set /a SWAPS=0\r\n\
         :retry_swap\r\n\
         move /Y \"%NEW_EXE%\" \"%CUR_EXE%\" >NUL 2>&1\r\n\
         if %ERRORLEVEL%==0 goto launch_new\r\n\
         set /a SWAPS+=1\r\n\
         if %SWAPS% GEQ 5 goto swap_failed\r\n\
         ping -n 2 127.0.0.1 >NUL\r\n\
         goto retry_swap\r\n\
         :swap_failed\r\n\
         del /F /Q \"%NEW_EXE%\" >NUL 2>&1\r\n\
         :launch_new\r\n\
         start \"\" \"%CUR_EXE%\"\r\n\
         :cleanup\r\n\
         (goto) 2>nul & del \"%~f0\"\r\n"
    );

    std::fs::write(&script_path, script)
        .map_err(|e| format!("Failed to write update script: {e}"))?;

    Command::new("cmd.exe")
        .arg("/C")
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .map_err(|e| format!("Failed to launch update script: {e}"))?;

    Ok(())
}

/// Open a URL in the user's default browser via `ShellExecuteW("open")`.
pub fn open_url(url: &str) {
    let url_w = wide(url);
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(url_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Register or remove `altf10` under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub fn set_autostart(enabled: bool) {
    unsafe {
        let mut hkey = HKEY::default();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        );
        if status != ERROR_SUCCESS {
            crate::log_info!("Failed to open Run registry key: {:?}", status);
            return;
        }
        let _guard = OwnedHKey(hkey);

        if enabled {
            let mut exe_buf = [0u16; 1024];
            let len = GetModuleFileNameW(None, &mut exe_buf) as usize;
            if len == 0 || len >= exe_buf.len() {
                return;
            }
            let exe_path = String::from_utf16_lossy(&exe_buf[..len]);
            let value_w = wide(&format!("\"{exe_path}\""));
            let bytes = std::slice::from_raw_parts(
                value_w.as_ptr() as *const u8,
                value_w.len() * std::mem::size_of::<u16>(),
            );
            let _ = RegSetValueExW(hkey, w!("altf10"), None, REG_SZ, Some(bytes));
        } else {
            let _ = RegDeleteValueW(hkey, w!("altf10"));
        }
    }
}

/// Play a soft ~180 ms two-note in-memory sine chime asynchronously (zero external audio files).
pub fn play_save_chime() {
    static CHIME_WAV: OnceLock<Vec<u8>> = OnceLock::new();
    let wav = CHIME_WAV.get_or_init(build_chime_wav);
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(wav.as_ptr() as *const u16),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

/// Check whether Windows is configured for Dark Mode (`AppsUseLightTheme == 0`).
pub fn is_system_dark_mode() -> bool {
    unsafe {
        let mut value = 1u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut c_void),
            Some(&mut size),
        );
        status == ERROR_SUCCESS && value == 0
    }
}

/// Resolve whether dark mode should be used for the given theme preference.
pub fn effective_dark_mode(theme: ThemePref) -> bool {
    match theme {
        ThemePref::System => is_system_dark_mode(),
        ThemePref::Dark => true,
        ThemePref::Light => false,
    }
}

/// Visual state for the procedurally rendered system tray icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayIconState {
    Active,
    Saving,
    Paused,
    Error,
}

/// Apply Windows 10/11 immersive dark titlebar (`DWMWA_USE_IMMERSIVE_DARK_MODE`)
/// and Windows 11 rounded corners (`DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND`).
pub fn apply_window_theme(hwnd: HWND, theme: ThemePref) {
    let dark = BOOL::from(effective_dark_mode(theme));
    unsafe {
        let res = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const BOOL as *const c_void,
            std::mem::size_of::<BOOL>() as u32,
        );
        if res.is_err() {
            // Fallback attribute ID 19 for older Windows 10 1903/1909 builds.
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWINDOWATTRIBUTE(19),
                &dark as *const BOOL as *const c_void,
                std::mem::size_of::<BOOL>() as u32,
            );
        }

        // Request Windows 11 native rounded corners (gracefully ignored on Windows 10).
        let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const DWM_WINDOW_CORNER_PREFERENCE as *const c_void,
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
    }
}

/// Apply native Windows 10/11 dark or light visual styling to a Win32 child control.
/// Uses `DarkMode_CFD` for ComboBoxes and `DarkMode_Explorer` for Buttons/Checkboxes/Edits.
pub fn apply_control_theme(hwnd: HWND, dark: bool, is_combobox: bool) {
    if hwnd.0.is_null() {
        return;
    }
    let subapp = if dark {
        if is_combobox {
            w!("DarkMode_CFD")
        } else {
            w!("DarkMode_Explorer")
        }
    } else {
        w!("Explorer")
    };
    unsafe {
        let _ = SetWindowTheme(hwnd, subapp, PCWSTR::null());
    }
}

/// Procedurally render a crisp 32x32 RGBA system tray icon for the given `TrayIconState`.
/// - `Active`: crisp indigo/purple badge + replay ring
/// - `Saving`: bright emerald badge + check/flash ring
/// - `Paused`: warm amber/slate badge + clean `||` pause bars
/// - `Error`: muted red/gray badge + replay ring
///
/// The caller owns the returned `HICON` and must destroy it with `DestroyIcon`.
pub fn create_tray_icon(state: TrayIconState) -> HICON {
    const SIZE: i32 = 32;
    const W: usize = SIZE as usize;

    // Choose background gradient (top -> bottom) and foreground glyph color
    let (bg_top, bg_bot, fg_col): ([f32; 3], [f32; 3], [f32; 3]) = match state {
        TrayIconState::Active => (
            [129.0, 104.0, 248.0],
            [79.0, 70.0, 229.0],
            [255.0, 255.0, 255.0],
        ),
        TrayIconState::Saving => (
            [16.0, 185.0, 129.0],
            [5.0, 150.0, 105.0],
            [255.0, 255.0, 255.0],
        ),
        TrayIconState::Paused => (
            [217.0, 146.0, 54.0],
            [140.0, 92.0, 44.0],
            [255.0, 255.0, 255.0],
        ),
        TrayIconState::Error => (
            [178.0, 78.0, 86.0],
            [106.0, 62.0, 68.0],
            [240.0, 226.0, 228.0],
        ),
    };

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    unsafe {
        let mut bits: *mut c_void = std::ptr::null_mut();
        let Ok(hbm_color) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return HICON::default();
        };
        let _color_guard = OwnedGdiObj(HGDIOBJ(hbm_color.0));

        if !bits.is_null() {
            let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, W * W * 4);

            for y in 0..W {
                for x in 0..W {
                    let fx = x as f32 + 0.5;
                    let fy = y as f32 + 0.5;
                    let dx = fx - 16.0;
                    let dy = fy - 16.0;

                    // Rounded-square SDF (half-extent 14.0, corner radius 6.5)
                    let bx = dx.abs() - 7.5;
                    let by = dy.abs() - 7.5;
                    let sdf_box = bx.max(0.0).hypot(by.max(0.0)) + bx.max(by).min(0.0) - 6.5;
                    let bg_alpha = (0.7 - sdf_box).clamp(0.0, 1.0);

                    if bg_alpha <= 0.001 {
                        let idx = (y * W + x) * 4;
                        pixels[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
                        continue;
                    }

                    // Subtle vertical gradient across the badge
                    let grad = (fy / 32.0).clamp(0.0, 1.0);
                    let mut r = bg_top[0] * (1.0 - grad) + bg_bot[0] * grad;
                    let mut g = bg_top[1] * (1.0 - grad) + bg_bot[1] * grad;
                    let mut b = bg_top[2] * (1.0 - grad) + bg_bot[2] * grad;

                    let fg_alpha = match state {
                        TrayIconState::Active | TrayIconState::Error => {
                            // Replay circular arc (radius ~8.0, thickness ~3.1) with gap in top-left for arrow head
                            let dist = dx.hypot(dy);
                            let angle = dy.atan2(dx);
                            let ring_sdf = (dist - 8.0).abs() - 1.55;
                            let in_gap = angle > -2.45 && angle < -1.55;
                            let mut a = if !in_gap {
                                (0.65 - ring_sdf).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };

                            // Counter-clockwise replay arrow head
                            let tri =
                                triangle_coverage(fx, fy, (11.5, 8.2), (16.2, 4.6), (16.4, 11.4));
                            a = a.max(tri);

                            // Center solid record/replay dot
                            let dot_sdf = dist - 2.75;
                            a.max((0.65 - dot_sdf).clamp(0.0, 1.0))
                        }
                        TrayIconState::Saving => {
                            // Crisp flash ring around a bold centered checkmark
                            let dist = dx.hypot(dy);
                            let ring_sdf = (dist - 9.2).abs() - 1.25;
                            let ring_a = (0.65 - ring_sdf).clamp(0.0, 1.0) * 0.88;

                            let d1 = segment_sdf((dx, dy), (-4.2, 0.3), (-1.1, 3.5));
                            let d2 = segment_sdf((dx, dy), (-1.1, 3.5), (4.8, -3.3));
                            let check_sdf = d1.min(d2) - 1.55;
                            let check_a = (0.65 - check_sdf).clamp(0.0, 1.0);
                            ring_a.max(check_a)
                        }
                        TrayIconState::Paused => {
                            // Clean rounded `||` pause bars centered in the badge
                            let bar_l = rounded_rect_sdf(dx + 3.8, dy, 1.9, 6.2, 1.1);
                            let bar_r = rounded_rect_sdf(dx - 3.8, dy, 1.9, 6.2, 1.1);
                            (0.65 - bar_l.min(bar_r)).clamp(0.0, 1.0)
                        }
                    };

                    // Composite foreground over badge
                    let inv = 1.0 - fg_alpha;
                    r = r * inv + fg_col[0] * fg_alpha;
                    g = g * inv + fg_col[1] * fg_alpha;
                    b = b * inv + fg_col[2] * fg_alpha;

                    // Slight crisp edge shadow on badge perimeter
                    if sdf_box > -1.2 {
                        let rim = ((sdf_box + 1.2) / 1.2).clamp(0.0, 1.0) * 0.14;
                        r *= 1.0 - rim;
                        g *= 1.0 - rim;
                        b *= 1.0 - rim;
                    }

                    // Store BGRA (premultiplied alpha for layered/tray rendering)
                    let a = (bg_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
                    let idx = (y * W + x) * 4;
                    pixels[idx] = (b * bg_alpha).round().clamp(0.0, 255.0) as u8;
                    pixels[idx + 1] = (g * bg_alpha).round().clamp(0.0, 255.0) as u8;
                    pixels[idx + 2] = (r * bg_alpha).round().clamp(0.0, 255.0) as u8;
                    pixels[idx + 3] = a;
                }
            }
        }

        // Monochrome 1-bpp AND mask (all 0s since 32-bit DIB supplies per-pixel alpha)
        let hbm_mask = CreateBitmap(SIZE, SIZE, 1, 1, None);
        if hbm_mask.is_invalid() {
            return HICON::default();
        }
        let _mask_guard = OwnedGdiObj(HGDIOBJ(hbm_mask.0));

        let info = ICONINFO {
            fIcon: BOOL(1),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };

        CreateIconIndirect(&info).unwrap_or_default()
    }
}

/// Signed distance to a rounded rectangle centered at `(0, 0)` with half-extents `(hx, hy)` and corner radius `r`.
fn rounded_rect_sdf(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = px.abs() - (hx - r);
    let qy = py.abs() - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// Unsigned distance from point `p` to line segment `a..b`.
fn segment_sdf(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let pax = p.0 - a.0;
    let pay = p.1 - a.1;
    let bax = b.0 - a.0;
    let bay = b.1 - a.1;
    let denom = (bax * bax + bay * bay).max(1e-6);
    let h = ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0);
    (pax - bax * h).hypot(pay - bay * h)
}

/// Simple 2D supersampled triangle coverage helper for the procedural replay arrow head.
fn triangle_coverage(px: f32, py: f32, a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    let mut hits = 0u32;
    let offsets = [-0.25f32, 0.25f32];
    for ox in offsets {
        for oy in offsets {
            if point_in_tri(px + ox, py + oy, a, b, c) {
                hits += 1;
            }
        }
    }
    hits as f32 / 4.0
}

fn point_in_tri(px: f32, py: f32, a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> bool {
    let sign = |p1: (f32, f32), p2: (f32, f32), p3: (f32, f32)| -> f32 {
        (p1.0 - p3.0) * (p2.1 - p3.1) - (p2.0 - p3.0) * (p1.1 - p3.1)
    };
    let d1 = sign((px, py), a, b);
    let d2 = sign((px, py), b, c);
    let d3 = sign((px, py), c, a);
    let has_neg = (d1 < 0.0) || (d2 < 0.0) || (d3 < 0.0);
    let has_pos = (d1 > 0.0) || (d2 > 0.0) || (d3 > 0.0);
    !(has_neg && has_pos)
}

/// Format a Win32 hotkey `(mods, vk)` into a human-readable label like `"Alt+F10"` or `"Ctrl+Alt+F9"`.
pub fn format_hotkey(mods: u32, vk: u32) -> String {
    format_hotkey_with(mods, vk, |k| unsafe {
        let sc = MapVirtualKeyW(k, MAPVK_VK_TO_VSC);
        if sc != 0 {
            let mut buf = [0u16; 64];
            let len = GetKeyNameTextW((sc << 16) as i32, &mut buf);
            if len > 0 {
                return String::from_utf16_lossy(&buf[..len as usize]);
            }
        }
        format!("0x{k:02X}")
    })
}

/// Open a folder in Windows File Explorer. Creates the folder first if it does not yet exist.
pub fn open_folder(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    let path_w = wide(&path.to_string_lossy());
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Open Windows File Explorer and highlight a saved clip file (`/select,"<path>"`).
pub fn reveal_file_in_explorer(path: &Path) {
    let clean = strip_verbatim_prefix(path);
    let args = format!("/select,\"{clean}\"");
    let args_w = wide(&args);
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            w!("explorer.exe"),
            PCWSTR(args_w.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Open `altf10.log` (in `Config::dir()`, i.e. exe dir in portable mode or `%APPDATA%\altf10`)
/// in the user's default viewer (creating it if needed, and falling back to Notepad if `.log`
/// has no file association).
pub fn open_log_file() {
    let dir = crate::config::Config::dir();
    let _ = std::fs::create_dir_all(&dir);
    let log_path = dir.join("altf10.log");
    if !log_path.exists() {
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path);
    }
    let path_str = log_path.to_string_lossy();
    let path_w = wide(&path_str);
    unsafe {
        let hinst = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        // ShellExecuteW returns a value > 32 on success; fall back to notepad.exe otherwise.
        if (hinst.0 as isize) <= 32 {
            let quoted = wide(&format!("\"{path_str}\""));
            let _ = ShellExecuteW(
                None,
                w!("open"),
                w!("notepad.exe"),
                PCWSTR(quoted.as_ptr()),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
    }
}

/// Trim the process working set to reclaim cold pages back to Windows.
///
/// Call ONLY on pause, session lock, system suspend, or settings UI close — NEVER during active gaming!
pub fn trim_working_set() {
    unsafe {
        let _ = EmptyWorkingSet(GetCurrentProcess());
    }
}

/// Enable background CPU/I/O priority and Windows 11 EcoQoS on the calling save worker thread
/// so MP4 muxing and disk writes never contend with game asset streaming or P-cores.
pub fn enable_background_save_thread_qos() {
    unsafe {
        let thread = GetCurrentThread();
        if SetThreadPriority(thread, THREAD_MODE_BACKGROUND_BEGIN).is_err() {
            let _ = SetThreadPriority(thread, THREAD_PRIORITY_BELOW_NORMAL);
        }

        let throttling = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        };
        let _ = SetThreadInformation(
            thread,
            ThreadPowerThrottling,
            &throttling as *const THREAD_POWER_THROTTLING_STATE as *const c_void,
            std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_folder_respects_language_pref() {
        let desktop_snap = ForegroundWindowSnapshot {
            is_desktop: true,
            exe_path: None,
            window_title: None,
            timestamp: [2026, 12, 9, 10, 0, 0],
        };
        assert_eq!(
            resolve_app_folder_and_slug(&desktop_snap, LanguagePref::Fr),
            ("Bureau".to_string(), "bureau".to_string())
        );
        assert_eq!(
            resolve_app_folder_and_slug(&desktop_snap, LanguagePref::En),
            ("Desktop".to_string(), "desktop".to_string())
        );
    }
}
