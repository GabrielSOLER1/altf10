#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    use altf10::app;
    use altf10::config::Config;
    use altf10::logging;
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, LPARAM, WPARAM};
    use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::Controls::{ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx};
    use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};
    use windows::core::w;

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        // Single instance guard: a second launch brings up the running instance's settings window.
        // ERROR_ACCESS_DENIED means the mutex exists but was created by a process with a different
        // integrity level (e.g. an elevated instance), so another instance is already running too.
        let mutex = CreateMutexW(None, true, w!("Local\\altf10.SingleInstance"));
        let last_error = GetLastError();
        let already_running = last_error == ERROR_ALREADY_EXISTS
            || (mutex.is_err() && last_error == ERROR_ACCESS_DENIED)
            || matches!(&mutex, Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult());
        let _mutex = mutex;
        if already_running {
            if let Ok(hwnd) = FindWindowW(app::WINDOW_CLASS, None) {
                let _ = PostMessageW(Some(hwnd), app::WM_SHOW_SETTINGS, WPARAM(0), LPARAM(0));
            }
            return;
        }

        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dir = Config::dir();
        let _ = std::fs::create_dir_all(&dir);
        let first_run = !Config::path().exists();
        logging::init(&dir.join("altf10.log"));
        altf10::log_info!("altf10 {} starting", env!("CARGO_PKG_VERSION"));

        // Clean up any leftover staging binary from an interrupted self-update.
        if let Ok(cur_exe) = std::env::current_exe()
            && let Some(exe_dir) = cur_exe.parent()
        {
            let stale_new = exe_dir.join("altf10.exe.new");
            if stale_new.exists() {
                let _ = std::fs::remove_file(&stale_new);
            }
        }

        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
            altf10::log_info!("Media Foundation unavailable: {e}");
            CoUninitialize();
            return;
        }

        let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_STANDARD_CLASSES,
        });

        app::run(first_run);

        let _ = MFShutdown();
        CoUninitialize();
        altf10::log_info!("altf10 exiting");
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("altf10 targets Windows 10/11 (run `cargo test` to execute platform-independent tests, or `cargo check --target x86_64-pc-windows-msvc` to type-check the Windows build).");
}
