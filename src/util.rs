//! Native Win32 utility helpers: paths, foreground app detection, autostart registry,
//! procedural tray icon rendering, in-memory chime synthesis, theme detection, and shell actions.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HWND};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DWMWINDOWATTRIBUTE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HGDIOBJ,
};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_DWORD,
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Controls::SetWindowTheme;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyNameTextW, MAPVK_VK_TO_VSC, MapVirtualKeyW,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId, HICON,
    ICONINFO, SW_SHOWNORMAL,
};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

use crate::config::{MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, ThemePref};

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

/// Format a duration in seconds compactly, e.g. `150 -> "2m30"`, `60 -> "1m"`, `45 -> "45s"`.
pub fn format_duration_short(secs: u32) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{}m{:02}", secs / 60, secs % 60)
    }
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

/// Detect the active game/application folder name and filename-safe slug at trigger time.
/// Returns `("Bureau", "bureau")` when the user is on the Windows desktop or shell UI.
pub fn foreground_app_folder_and_slug() -> (String, String) {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return ("Bureau".to_string(), "bureau".to_string());
        }

        // Desktop / shell window classes -> always "Bureau".
        let mut class_buf = [0u16; 128];
        let class_len = GetClassNameW(hwnd, &mut class_buf);
        if class_len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);
            if matches!(
                class_name.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
            ) {
                return ("Bureau".to_string(), "bureau".to_string());
            }
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return ("Bureau".to_string(), "bureau".to_string());
        }
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return ("Bureau".to_string(), "bureau".to_string());
        };
        let _guard = OwnedHandle(handle);

        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        if QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
            .is_err()
            || len == 0
        {
            return ("Bureau".to_string(), "bureau".to_string());
        }

        let full_path = String::from_utf16_lossy(&buf[..len as usize]);
        let stem = Path::new(&full_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let lower_stem = stem.to_ascii_lowercase();

        if matches!(
            lower_stem.as_str(),
            "" | "explorer"
                | "searchhost"
                | "startmenuexperiencehost"
                | "shellexperiencehost"
                | "lockapp"
                | "altf10"
        ) {
            return ("Bureau".to_string(), "bureau".to_string());
        }

        // Prefer human-readable PE metadata (`ProductName` / `FileDescription`) when non-generic,
        // falling back to a cleaned executable stem (stripping `-Win64-Shipping`, `_BE`, etc.).
        let display = pe_display_name(&full_path)
            .filter(|name| !is_generic_pe_name(name))
            .unwrap_or_else(|| clean_exe_stem(stem));

        let folder = sanitize_folder_name(&display);
        let slug = sanitize_slug(&folder);
        (folder, slug)
    }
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

fn is_generic_pe_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower.contains("unreal engine")
        || lower.contains("unrealengine")
        || lower.contains("bootstrappackagedgame")
        || lower == "unity"
        || lower == "unityplayer"
        || lower == "shipping"
        || lower == "game"
        || lower == "application"
        || lower.contains("windows operating system")
}

fn clean_exe_stem(stem: &str) -> String {
    let mut s = stem.trim().to_string();
    for suffix in [
        "-Win64-Shipping",
        "-Win32-Shipping",
        "_Win64_Shipping",
        "-Shipping",
        "_Shipping",
        "_Win64",
        "-Win64",
        "_x64",
        "-x64",
        "_BE",
        "_EAC",
    ] {
        if s.len() > suffix.len()
            && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        {
            s.truncate(s.len() - suffix.len());
        }
    }
    let cleaned = s.trim_matches(|c: char| c == '-' || c == '_' || c.is_whitespace());
    if cleaned.is_empty() {
        stem.trim().to_string()
    } else {
        cleaned.to_string()
    }
}

fn sanitize_folder_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(60));
    let mut prev_space = false;
    for ch in raw.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            continue;
        }
        if ch.is_whitespace() {
            if !out.is_empty() && !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
        if out.len() >= 60 {
            break;
        }
    }
    let trimmed = out.trim().trim_end_matches('.');
    if trimmed.is_empty()
        || matches!(
            trimmed.to_ascii_uppercase().as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "LPT1"
        )
    {
        "Bureau".to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_slug(raw: &str) -> String {
    let mut slug = String::with_capacity(raw.len().min(40));
    let mut prev_sep = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            prev_sep = false;
        } else if (lower == '-' || lower == '_' || lower == ' ') && !slug.is_empty() && !prev_sep {
            slug.push(if lower == ' ' { '-' } else { lower });
            prev_sep = true;
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let trimmed = slug.trim_matches(|c| c == '-' || c == '_');
    if trimmed.is_empty() {
        "clip".to_string()
    } else {
        trimmed.to_string()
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

/// Build a collision-free MP4 clip path, optionally organized into `<output_dir>\<Game or Bureau>\`.
pub fn build_clip_path(output_dir: &str, sort_by_game_folder: bool) -> PathBuf {
    let base_dir = resolve_output_dir(output_dir);
    let (folder, slug) = foreground_app_folder_and_slug();
    let dir = if sort_by_game_folder {
        resolve_game_subfolder(&base_dir, &folder)
    } else {
        base_dir
    };
    let _ = std::fs::create_dir_all(&dir);

    let st = unsafe { GetLocalTime() };
    let base = format!(
        "{slug} {:04}-{:02}-{:02} {:02}-{:02}-{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    );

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

/// Synthesize a crisp, gentle 180 ms 16-bit PCM mono 44.1 kHz two-note chime (C6 -> E6).
fn build_chime_wav() -> Vec<u8> {
    const SAMPLE_RATE: u32 = 44_100;
    const DURATION_MS: u32 = 185;
    const NUM_SAMPLES: usize = (SAMPLE_RATE * DURATION_MS / 1000) as usize;
    const DATA_BYTES: u32 = (NUM_SAMPLES * 2) as u32;

    let mut wav = Vec::with_capacity(44 + DATA_BYTES as usize);
    // RIFF header
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + DATA_BYTES).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    // fmt chunk
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    // data chunk
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&DATA_BYTES.to_le_bytes());

    let tau = std::f64::consts::TAU;
    let f1 = 1046.50; // C6
    let f2 = 1318.51; // E6
    let second_start = 0.068; // 68 ms overlap

    for i in 0..NUM_SAMPLES {
        let t = i as f64 / SAMPLE_RATE as f64;
        let mut s = 0.0f64;

        // First note: soft sine + subtle octave shimmer
        if t < 0.135 {
            let env = (1.0 - (-t / 0.006).exp()) * (-t / 0.042).exp();
            s += env * (0.85 * (tau * f1 * t).sin() + 0.15 * (tau * f1 * 2.0 * t).sin());
        }

        // Second note: bright warm resolution
        if t >= second_start {
            let t2 = t - second_start;
            let env2 = (1.0 - (-t2 / 0.006).exp()) * (-t2 / 0.052).exp();
            s += env2 * (0.88 * (tau * f2 * t2).sin() + 0.12 * (tau * f2 * 2.0 * t2).sin());
        }

        // Smooth fade-out on the final 8 ms to guarantee zero pop
        let rem = (NUM_SAMPLES - 1 - i) as f64 / SAMPLE_RATE as f64;
        if rem < 0.008 {
            s *= rem / 0.008;
        }

        let sample = (s * 0.22 * i16::MAX as f64).clamp(i16::MIN as f64, i16::MAX as f64) as i16;
        wav.extend_from_slice(&sample.to_le_bytes());
    }

    wav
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
    let mut parts: Vec<String> = Vec::with_capacity(5);
    if mods & MOD_CONTROL != 0 {
        parts.push("Ctrl".to_string());
    }
    if mods & MOD_ALT != 0 {
        parts.push("Alt".to_string());
    }
    if mods & MOD_SHIFT != 0 {
        parts.push("Shift".to_string());
    }
    if mods & MOD_WIN != 0 {
        parts.push("Win".to_string());
    }
    parts.push(vk_to_name(vk));
    parts.join("+")
}

fn vk_to_name(vk: u32) -> String {
    match vk {
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x30..=0x39 => ((vk as u8) as char).to_string(),
        0x41..=0x5A => ((vk as u8) as char).to_string(),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        0x20 => "Space".to_string(),
        0x21 => "PageUp".to_string(),
        0x22 => "PageDown".to_string(),
        0x23 => "End".to_string(),
        0x24 => "Home".to_string(),
        0x25 => "Left".to_string(),
        0x26 => "Up".to_string(),
        0x27 => "Right".to_string(),
        0x28 => "Down".to_string(),
        0x2C => "PrintScreen".to_string(),
        0x2D => "Insert".to_string(),
        0x2E => "Delete".to_string(),
        0x13 => "Pause".to_string(),
        0x91 => "ScrollLock".to_string(),
        0x6A => "Num*".to_string(),
        0x6B => "Num+".to_string(),
        0x6D => "Num-".to_string(),
        0x6E => "Num.".to_string(),
        0x6F => "Num/".to_string(),
        0xC0 => "`".to_string(),
        0xBD => "-".to_string(),
        0xBB => "=".to_string(),
        0xDB => "[".to_string(),
        0xDD => "]".to_string(),
        0xDC => "\\".to_string(),
        0xBA => ";".to_string(),
        0xDE => "'".to_string(),
        0xBC => ",".to_string(),
        0xBE => ".".to_string(),
        0xBF => "/".to_string(),
        _ => unsafe {
            let sc = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC);
            if sc != 0 {
                let mut buf = [0u16; 64];
                let len = GetKeyNameTextW((sc << 16) as i32, &mut buf);
                if len > 0 {
                    return String::from_utf16_lossy(&buf[..len as usize]);
                }
            }
            format!("0x{vk:02X}")
        },
    }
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
    let args = format!("/select,\"{}\"", path.to_string_lossy());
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

/// Open `%APPDATA%\altf10\altf10.log` in the user's default viewer (creating it if needed,
/// and falling back to Notepad if `.log` has no file association).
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
