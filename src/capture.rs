//! Windows GPU screen capture (DXGI Desktop Duplication primary, WGC fallback),
//! zero-shader GPU BGRA->NV12 color conversion & scaling via `ID3D11VideoProcessor`,
//! VFR idle frame skipping, and hardware video encoding loop.

use std::ffi::c_void;
use std::mem::{ManuallyDrop, size_of};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SCALING_ASPECTRATIOCENTEREDMAX,
    DISPLAYCONFIG_SCALING_CENTERED, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TARGET_PREFERRED_MODE, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{
    CloseHandle, E_FAIL, ERROR_SUCCESS, HANDLE, HMODULE, LUID, POINT, RECT, TRUE, WAIT_OBJECT_0,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_DRIVER_INTERNAL_ERROR, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
    IDXGIAdapter1, IDXGIDevice, IDXGIDevice1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_REGISTRY_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, HMONITOR, MONITORINFO,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, GetCurrentThread,
    INFINITE, ResetEvent, SetEvent, SetThreadPriority, SetWaitableTimer,
    THREAD_PRIORITY_BELOW_NORMAL, TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows::core::{Error, HRESULT, IInspectable, Interface, PCWSTR, Result};

use crate::clock::{self, MILLISECOND, SECOND};
use crate::config::CaptureBackendPref;
use crate::cursor_gpu::GpuCursorOverlay;
use crate::encoder::{EncoderParams, HardwareEncoder};
use crate::log_info;
use crate::ring::RingBuffer;
use crate::types::{MonitorInfo, PipelineStatus, VideoCaptureConfig, VideoCodec, VideoFormat};

const NV12_POOL_SIZE: usize = 4;

/// RAII wrapper around a Win32 kernel `HANDLE` (Event or Waitable Timer).
struct OwnedHandle(HANDLE);

// Win32 Event and WaitableTimer kernel handles are thread-safe for signaling/waiting.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    fn create_event(manual_reset: bool, initial_state: bool) -> Result<Self> {
        let handle =
            unsafe { CreateEventW(None, manual_reset, initial_state, PCWSTR::null())? };
        Ok(Self(handle))
    }

    fn create_high_res_timer() -> Result<Self> {
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .or_else(|_| unsafe {
            // Fallback for Windows 10 builds earlier than 1803.
            CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0)
        })?;
        Ok(Self(handle))
    }

    #[inline]
    fn raw(&self) -> HANDLE {
        self.0
    }

    #[inline]
    fn set_event(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    #[inline]
    fn reset_event(&self) {
        unsafe {
            let _ = ResetEvent(self.0);
        }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// High-resolution Win32 waitable timer for sub-millisecond frame pacing without spin-waiting.
struct HighResTimer {
    handle: OwnedHandle,
}

impl HighResTimer {
    fn new() -> Option<Self> {
        OwnedHandle::create_high_res_timer()
            .ok()
            .map(|handle| Self { handle })
    }

    /// Sleep for `duration_100ns` ticks (in 100-ns units), waking early if `stop` is signaled.
    fn sleep_100ns(&self, mut remaining_100ns: i64, stop: &AtomicBool) {
        const MAX_SLICE: i64 = 50 * MILLISECOND;
        while remaining_100ns > 0 && !stop.load(Ordering::Relaxed) {
            let slice = remaining_100ns.min(MAX_SLICE);
            let due_time = -slice; // negative = relative interval in 100-ns ticks
            let ok = unsafe {
                SetWaitableTimer(self.handle.raw(), &due_time, 0, None, None, false).is_ok()
            };
            if ok {
                unsafe {
                    let _ = WaitForSingleObject(self.handle.raw(), INFINITE);
                }
            } else {
                let ms = (slice / MILLISECOND).max(1) as u64;
                thread::sleep(Duration::from_millis(ms));
            }
            remaining_100ns -= slice;
        }
    }
}

/// RAII guard for WinRT/COM MTA initialization on the capture thread.
struct ComWinRtGuard {
    uninit_ro: bool,
    uninit_com: bool,
}

impl ComWinRtGuard {
    fn init() -> Self {
        if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok() {
            return Self {
                uninit_ro: true,
                uninit_com: false,
            };
        }
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            uninit_ro: false,
            uninit_com: hr.is_ok(),
        }
    }
}

impl Drop for ComWinRtGuard {
    fn drop(&mut self) {
        if self.uninit_ro {
            unsafe { RoUninitialize() };
        }
        if self.uninit_com {
            unsafe { CoUninitialize() };
        }
    }
}

/// Enumerated DXGI output + parent adapter metadata.
struct OutputTarget {
    adapter: IDXGIAdapter1,
    adapter_luid: LUID,
    output: IDXGIOutput,
    hmonitor: HMONITOR,
    gdi_device_name: [u16; 32],
    info: MonitorInfo,
}

/// Enumerate all desktop-attached hardware DXGI outputs in a deterministic order.
fn enumerate_dxgi_outputs() -> Vec<OutputTarget> {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Vec::new();
    };

    let mut targets = Vec::new();
    let mut adapter_idx = 0u32;

    while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
        adapter_idx += 1;
        let Ok(adapter_desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if (adapter_desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
            continue;
        }

        let mut output_idx = 0u32;
        while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
            output_idx += 1;
            let Ok(desc) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }

            let width = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).unsigned_abs();
            let height = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).unsigned_abs();
            if width == 0 || height == 0 {
                continue;
            }

            let primary = is_primary_monitor(desc.Monitor, &desc.DesktopCoordinates);
            let name = format_output_name(&desc.DeviceName, targets.len());
            let index = targets.len();

            targets.push(OutputTarget {
                adapter: adapter.clone(),
                adapter_luid: adapter_desc.AdapterLuid,
                output,
                hmonitor: desc.Monitor,
                gdi_device_name: desc.DeviceName,
                info: MonitorInfo {
                    index,
                    name,
                    width,
                    height,
                    primary,
                },
            });
        }
    }

    targets
}

fn is_primary_monitor(hmonitor: HMONITOR, rect: &RECT) -> bool {
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmonitor, &mut mi) }.as_bool() {
        (mi.dwFlags & MONITORINFOF_PRIMARY) != 0
    } else {
        rect.left == 0 && rect.top == 0
    }
}

fn format_output_name(raw_utf16: &[u16; 32], fallback_index: usize) -> String {
    let nul_pos = raw_utf16
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(raw_utf16.len());
    let s = String::from_utf16_lossy(&raw_utf16[..nul_pos]);
    let cleaned = s.trim_start_matches(r"\\.\").trim();
    if cleaned.is_empty() {
        format!("Monitor {}", fallback_index + 1)
    } else {
        cleaned.to_string()
    }
}

/// Enumerate all active monitors in consistent DXGI order with primary detection.
pub fn list_monitors() -> Vec<MonitorInfo> {
    enumerate_dxgi_outputs()
        .into_iter()
        .map(|t| t.info)
        .collect()
}

fn create_d3d11_device(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut dev_opt: Option<ID3D11Device> = None;
    let mut ctx_opt: Option<ID3D11DeviceContext> = None;

    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let res = unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev_opt),
            None,
            Some(&mut ctx_opt),
        )
    };

    if res.is_err() {
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut dev_opt),
                None,
                Some(&mut ctx_opt),
            )?;
        }
    }

    let device = dev_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;
    let context = ctx_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;

    // Required because Media Foundation's hardware MFT shares this D3D11 device across threads.
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }

    // Lowest GPU thread priority (-7) + frame latency 1 so games always preempt VideoProcessorBlt
    // on WDDM/HAGS and our capture command queue never backs up.
    let gpu_prio_ok = device
        .cast::<IDXGIDevice>()
        .ok()
        .and_then(|dxgi_dev| unsafe { dxgi_dev.SetGPUThreadPriority(-7) }.ok())
        .is_some();
    let max_lat_ok = device
        .cast::<IDXGIDevice1>()
        .ok()
        .and_then(|dxgi_dev1| unsafe { dxgi_dev1.SetMaximumFrameLatency(1) }.ok())
        .is_some();
    log_info!(
        "D3D11 device tuned for low-impact capture (gpu_priority=-7:{gpu_prio_ok}, max_frame_latency=1:{max_lat_ok})"
    );

    Ok((device, context))
}

/// Compute target even output dimensions, preserving aspect ratio when downscaling.
fn compute_output_size(src_w: u32, src_h: u32, target_height: u32) -> (u32, u32) {
    let (w, h) = if target_height > 0 && target_height < src_h {
        let h = target_height & !1;
        let w = ((src_w as u64 * h as u64) / src_h.max(1) as u64) as u32 & !1;
        (w, h)
    } else {
        (src_w & !1, src_h & !1)
    };
    (w.max(2), h.max(2))
}

fn utf16_cstr_eq(a: &[u16], b: &[u16]) -> bool {
    let a_len = a.iter().position(|&c| c == 0).unwrap_or(a.len());
    let b_len = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    a[..a_len] == b[..b_len]
}

#[inline]
fn round_mod4(v: u32) -> u32 {
    v.saturating_add(2) & !3
}

/// Detect when a landscape monitor is running a non-native stretched resolution
/// (e.g. 4:3 1280x960 or 1440x1080 stretched onto a 16:9 1920x1080 or 2560x1440 panel)
/// and return the effective panel-aspect desktop dimensions so `VideoProcessorConverter`
/// stretches the video output to match what the player sees on screen.
///
/// Works even when the Generic PnP Monitor driver is disabled in Device Manager (the common
/// Valorant/CS2 "True Stretched" setup) via a 4-level fallback cascade:
///   1. `DISPLAYCONFIG_TARGET_PREFERRED_MODE` (panel EDID when monitor driver is active)
///   2. `targetVideoSignalInfo.activeSize` (physical GPU DP/HDMI output signal — survives disabled monitor driver)
///   3. `ENUM_REGISTRY_SETTINGS` (Windows desktop resolution)
///   4. 16:9 fallback for classic 4:3/5:4 stretched sources (`aspect < 1.55`) under display scaling
fn stretched_source_size(
    gdi_name: &[u16; 32],
    src_w: u32,
    src_h: u32,
    target_height: u32,
) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 || src_w <= src_h {
        return None;
    }

    let src_ar = src_w as f64 / src_h as f64;

    // Query DisplayConfig for (1) panel preferred EDID mode and (2) active GPU signal mode.
    let mut preferred_size: Option<(u32, u32)> = None;
    let mut signal_size: Option<(u32, u32)> = None;

    let mut num_paths = 0u32;
    let mut num_modes = 0u32;
    if unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes)
    } == ERROR_SUCCESS
        && num_paths > 0
    {
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); num_paths as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); num_modes as usize];
        if unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut num_paths,
                paths.as_mut_ptr(),
                &mut num_modes,
                modes.as_mut_ptr(),
                None,
            )
        } == ERROR_SUCCESS
        {
            paths.truncate(num_paths as usize);
            modes.truncate(num_modes as usize);

            for path in &paths {
                let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                    header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                        size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                        adapterId: path.sourceInfo.adapterId,
                        id: path.sourceInfo.id,
                    },
                    ..Default::default()
                };
                if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) }
                    != ERROR_SUCCESS.0 as i32
                    || !utf16_cstr_eq(&src_name.viewGdiDeviceName, gdi_name)
                {
                    continue;
                }

                // Respect explicit centered / aspect-ratio-preserved (black bars) GPU scaling modes
                // so we never stretch a mode the user intentionally configured with black bars.
                let scaling = path.targetInfo.scaling;
                if scaling == DISPLAYCONFIG_SCALING_CENTERED
                    || scaling == DISPLAYCONFIG_SCALING_ASPECTRATIOCENTEREDMAX
                {
                    log_info!(
                        "Display scaling mode is centered/aspect-preserved ({}); keeping source aspect ratio",
                        scaling.0
                    );
                    return None;
                }

                // Level 1: EDID preferred panel mode.
                let mut pref = DISPLAYCONFIG_TARGET_PREFERRED_MODE {
                    header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
                        size: size_of::<DISPLAYCONFIG_TARGET_PREFERRED_MODE>() as u32,
                        adapterId: path.targetInfo.adapterId,
                        id: path.targetInfo.id,
                    },
                    ..Default::default()
                };
                if unsafe { DisplayConfigGetDeviceInfo(&mut pref.header) }
                    == ERROR_SUCCESS.0 as i32
                    && pref.width > pref.height
                {
                    preferred_size = Some((pref.width, pref.height));
                }

                // Level 2: Active GPU physical output signal (`targetVideoSignalInfo.activeSize`).
                let target_idx = unsafe { path.targetInfo.Anonymous.modeInfoIdx } as usize;
                if let Some(m) = modes.get(target_idx)
                    && m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET
                {
                    let active = unsafe { m.Anonymous.targetMode.targetVideoSignalInfo.activeSize };
                    if active.cx > active.cy && active.cy > 0 {
                        signal_size = Some((active.cx, active.cy));
                    }
                }
                break;
            }
        }
    }

    // Level 3: Registered Windows desktop resolution.
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let desktop_size = if unsafe {
        EnumDisplaySettingsW(
            PCWSTR(gdi_name.as_ptr()),
            ENUM_REGISTRY_SETTINGS,
            &mut mode,
        )
    }
    .as_bool()
        && mode.dmPelsWidth > mode.dmPelsHeight
        && mode.dmPelsHeight > 0
    {
        Some((mode.dmPelsWidth, mode.dmPelsHeight))
    } else {
        None
    };

    // Pick the first candidate whose aspect ratio differs meaningfully from the captured source.
    let panel_candidate = [preferred_size, signal_size, desktop_size]
        .into_iter()
        .flatten()
        .find(|&(pw, ph)| {
            let ar = pw as f64 / ph as f64;
            (src_ar - ar).abs() >= 0.05
        });

    let (panel_w, panel_h, base_h, is_level4) = if let Some((pw, ph)) = panel_candidate {
        let base_h = desktop_size.map(|(_, dh)| dh).unwrap_or(ph);
        // If desktop itself was switched to the 4:3 resolution (True Stretched desktop),
        // prefer the physical panel/signal height (e.g. 1080/1440) when larger than src_h.
        let eff_h = if base_h == src_h && ph > src_h { ph } else { base_h };
        (pw, ph, eff_h, false)
    } else if src_ar < 1.55 {
        // Level 4: Classic 4:3 / 5:4 stretched source with display scaling & disabled monitor driver.
        // Honor `cfg.height` when configured (e.g. 1080p -> exact 1920x1080 instead of 1706x960).
        let eff_h = if target_height > 0 {
            target_height
        } else {
            desktop_size.map(|(_, dh)| dh).unwrap_or(src_h).max(src_h)
        };
        (16u32, 9u32, eff_h, true)
    } else {
        return None;
    };

    let (stretched_w, stretched_h) = if is_level4 {
        let sh = round_mod4(base_h).max(4);
        let raw_w = ((sh as u64 * panel_w as u64 + (panel_h as u64 / 2)) / panel_h as u64) as u32;
        let sw = round_mod4(raw_w).max(4);
        (sw, sh)
    } else {
        let sh = (base_h & !1).max(2);
        let sw = (((sh as u64 * panel_w as u64) / panel_h as u64) as u32 & !1).max(2);
        (sw, sh)
    };
    if stretched_w == src_w && stretched_h == src_h {
        return None;
    }
    Some((stretched_w, stretched_h))
}

fn resolve_output_size(
    cfg: &VideoCaptureConfig,
    gdi_name: &[u16; 32],
    src_w: u32,
    src_h: u32,
) -> (u32, u32) {
    let (eff_w, eff_h) = if cfg.keep_stretched {
        if let Some((sw, sh)) = stretched_source_size(gdi_name, src_w, src_h, cfg.height) {
            log_info!(
                "Stretched resolution detected ({src_w}x{src_h} -> {sw}x{sh}); stretching output to native panel aspect ratio"
            );
            (sw, sh)
        } else {
            (src_w, src_h)
        }
    } else {
        (src_w, src_h)
    };
    compute_output_size(eff_w, eff_h, cfg.height)
}

/// Hardware fixed-function BGRA -> NV12/P010 converter & scaler via `ID3D11VideoProcessor`.
/// Uses zero 3D shaders and keeps all pixel data 100% on GPU.
struct VideoProcessorConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    nv12_pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    vpiv_cache: Vec<(usize, ID3D11VideoProcessorInputView)>,
    fallback_bgra: Option<ID3D11Texture2D>,
    fallback_vpiv: Option<ID3D11VideoProcessorInputView>,
    next_slot: usize,
    last_slot: Option<usize>,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
}

impl VideoProcessorConverter {
    #[allow(clippy::too_many_arguments)]
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        fps: u32,
        ten_bit: bool,
    ) -> Result<Self> {
        let video_device: ID3D11VideoDevice = device.cast()?;
        let video_context: ID3D11VideoContext = context.cast()?;

        let rate = DXGI_RATIONAL {
            Numerator: fps.max(1),
            Denominator: 1,
        };
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: src_w,
            InputHeight: src_h,
            OutputFrameRate: rate,
            OutputWidth: dst_w,
            OutputHeight: dst_h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc)? };

        let out_format = if ten_bit {
            DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        };
        if ten_bit {
            let support = unsafe { enumerator.CheckVideoProcessorFormat(out_format)? };
            if (support & (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32)) == 0 {
                log_info!(
                    "D3D11 VideoProcessor does not support P010 output on this adapter (flags={support:#x})"
                );
                return Err(Error::from_hresult(E_FAIL));
            }
        }

        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0)? };

        // Configure progressive stream, BT.709 color space, and exact source/dest rects.
        // Prefer ID3D11VideoContext1 DXGI color spaces (required for accurate 10-bit P010
        // conversion on modern drivers), falling back to legacy D3D11.0 color-space bitfields.
        let src_rect = RECT {
            left: 0,
            top: 0,
            right: src_w as i32,
            bottom: src_h as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: dst_w as i32,
            bottom: dst_h as i32,
        };

        unsafe {
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
                vc1.VideoProcessorSetStreamColorSpace1(
                    &processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vc1.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            } else {
                // D3D11_VIDEO_PROCESSOR_COLOR_SPACE bitfield layout:
                //   bit 2     : YCbCr_Matrix (0 = BT.601, 1 = BT.709)
                //   bits 4..5 : Nominal_Range (1 = 16-235 studio, 2 = 0-255 full)
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (2 << 4),
                };
                let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (1 << 4),
                };
                video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
                video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            }
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
        }

        // Allocate a small pool of NV12/P010 textures so the async hardware encoder can read the
        // previous frame while VideoProcessorBlt writes the next one without stalling the GPU.
        // For P010, include SHADER_RESOURCE when accepted so hardware MFTs that bind input
        // surfaces as SRVs never reject them at ProcessInput time.
        let mut nv12_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_w,
            Height: dst_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: out_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: if ten_bit {
                (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32
            } else {
                D3D11_BIND_RENDER_TARGET.0 as u32
            },
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };

        let mut nv12_pool = Vec::with_capacity(NV12_POOL_SIZE);
        for slot_idx in 0..NV12_POOL_SIZE {
            let mut tex_opt: Option<ID3D11Texture2D> = None;
            let create_res =
                unsafe { device.CreateTexture2D(&nv12_desc, None, Some(&mut tex_opt)) };
            if create_res.is_err() && ten_bit && slot_idx == 0 {
                nv12_desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
                unsafe { device.CreateTexture2D(&nv12_desc, None, Some(&mut tex_opt))? };
            } else {
                create_res?;
            }
            let tex = tex_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;
            let res: ID3D11Resource = tex.cast()?;
            let mut vpov_opt: Option<ID3D11VideoProcessorOutputView> = None;
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &res,
                    &enumerator,
                    &vpov_desc,
                    Some(&mut vpov_opt),
                )?;
            }
            let vpov = vpov_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;
            nv12_pool.push((tex, vpov));
        }

        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            video_device,
            video_context,
            enumerator,
            processor,
            nv12_pool,
            vpiv_cache: Vec::with_capacity(4),
            fallback_bgra: None,
            fallback_vpiv: None,
            next_slot: 0,
            last_slot: None,
            src_w,
            src_h,
            dst_w,
            dst_h,
        })
    }

    fn clear_input_view_cache(&mut self) {
        self.vpiv_cache.clear();
    }

    fn convert(
        &mut self,
        src_bgra: &ID3D11Texture2D,
        cache_view: bool,
    ) -> Result<&ID3D11Texture2D> {
        let vpiv = self.get_or_create_input_view(src_bgra, cache_view)?;
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % self.nv12_pool.len();

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: TRUE,
            pInputSurface: ManuallyDrop::new(Some(vpiv)),
            ..Default::default()
        };

        let blt_res = unsafe {
            self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.nv12_pool[slot].1,
                0,
                std::slice::from_ref(&stream),
            )
        };
        // Always release the ManuallyDrop input view to prevent COM leaks.
        let _ = ManuallyDrop::into_inner(stream.pInputSurface);
        blt_res?;

        self.last_slot = Some(slot);
        Ok(&self.nv12_pool[slot].0)
    }

    fn last_nv12(&self) -> Option<&ID3D11Texture2D> {
        self.last_slot.map(|idx| &self.nv12_pool[idx].0)
    }

    fn get_or_create_input_view(
        &mut self,
        src_bgra: &ID3D11Texture2D,
        cache_view: bool,
    ) -> Result<ID3D11VideoProcessorInputView> {
        let tex_ptr = src_bgra.as_raw() as usize;
        if cache_view
            && let Some((_, cached)) = self.vpiv_cache.iter().find(|(ptr, _)| *ptr == tex_ptr)
        {
            return Ok(cached.clone());
        }

        let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };

        let src_res: ID3D11Resource = src_bgra.cast()?;
        let mut vpiv_opt: Option<ID3D11VideoProcessorInputView> = None;
        if unsafe {
            self.video_device.CreateVideoProcessorInputView(
                &src_res,
                &self.enumerator,
                &vpiv_desc,
                Some(&mut vpiv_opt),
            )
        }
        .is_ok()
            && let Some(vpiv) = vpiv_opt
        {
            if cache_view {
                if self.vpiv_cache.len() >= 4 {
                    self.vpiv_cache.remove(0);
                }
                self.vpiv_cache.push((tex_ptr, vpiv.clone()));
            }
            return Ok(vpiv);
        }

        // Driver rejected VPIV directly on the captured texture (rare): copy once on GPU.
        if self.fallback_bgra.is_none() || self.fallback_vpiv.is_none() {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: self.src_w,
                Height: self.src_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex_opt: Option<ID3D11Texture2D> = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex_opt))? };
            let copy_tex = tex_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;
            let copy_res: ID3D11Resource = copy_tex.cast()?;
            let mut fb_vpiv: Option<ID3D11VideoProcessorInputView> = None;
            unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    &copy_res,
                    &self.enumerator,
                    &vpiv_desc,
                    Some(&mut fb_vpiv),
                )?;
            }
            self.fallback_vpiv = Some(fb_vpiv.ok_or_else(|| Error::from_hresult(E_FAIL))?);
            self.fallback_bgra = Some(copy_tex);
        }

        let copy_tex = self
            .fallback_bgra
            .as_ref()
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;
        let copy_res: ID3D11Resource = copy_tex.cast()?;

        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_bgra.GetDesc(&mut src_desc) };
        if src_desc.Width == self.src_w && src_desc.Height == self.src_h {
            unsafe {
                self.context.CopyResource(&copy_res, &src_res);
            }
        } else {
            let copy_w = src_desc.Width.min(self.src_w);
            let copy_h = src_desc.Height.min(self.src_h);
            if copy_w > 0 && copy_h > 0 {
                let src_box = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: copy_w,
                    bottom: copy_h,
                    back: 1,
                };
                unsafe {
                    self.context.CopySubresourceRegion(
                        &copy_res,
                        0,
                        0,
                        0,
                        0,
                        &src_res,
                        0,
                        Some(&src_box),
                    );
                }
            }
        }

        self.fallback_vpiv
            .clone()
            .ok_or_else(|| Error::from_hresult(E_FAIL))
    }
}

/// Captured GPU BGRA frame ready for `VideoProcessorConverter::convert`.
struct CapturedFrame {
    tex: ID3D11Texture2D,
    width: u32,
    height: u32,
    /// Whether `tex` belongs to a persistent pool/canvas whose VPIV may be cached.
    /// Must be `false` for ephemeral DXGI desktop textures (released before `ReleaseFrame`)
    /// and for old WGC frames emitted right as the WGC pool is recreated on resize.
    cache_view: bool,
    /// Optional DXGI `ReleaseFrame` guard for zero-copy direct desktop capture.
    /// MUST be declared AFTER `tex` so Rust's declaration-order field drop guarantees
    /// `tex` is released strictly BEFORE `IDXGIOutputDuplication::ReleaseFrame`.
    dupl_guard: Option<DuplFrameGuard>,
}

impl CapturedFrame {
    /// Convert `self.tex` into `converter`'s NV12/P010 pool via `VideoProcessorBlt`,
    /// then strictly drop `self.tex` (and any ephemeral input view) BEFORE `dupl_guard`
    /// invokes `IDXGIOutputDuplication::ReleaseFrame()`.
    fn convert_and_release(
        self,
        converter: &mut VideoProcessorConverter,
    ) -> Result<ID3D11Texture2D> {
        let Self {
            tex,
            cache_view,
            dupl_guard,
            ..
        } = self;
        let cache_view = cache_view && dupl_guard.is_none();
        let nv12_res = converter.convert(&tex, cache_view).cloned();
        drop(tex);
        drop(dupl_guard);
        nv12_res
    }
}

/// Unified event produced by either capture backend.
enum CaptureEvent {
    Frame(CapturedFrame),
    Timeout,
    NeedReset(String),
}

/// Fallback Windows 11 / Win10 21H2+ capture backend using `Windows.Graphics.Capture`.
struct WgcBackend {
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_event: Arc<OwnedHandle>,
    item_closed: Arc<AtomicBool>,
    pool_size: SizeInt32,
    active_frame: Option<Direct3D11CaptureFrame>,
    textures_invalidated: bool,
}

impl WgcBackend {
    fn new(
        device: &ID3D11Device,
        hmonitor: HMONITOR,
        capture_cursor: bool,
        allow_border_fallback: bool,
    ) -> Result<Self> {
        let interop: IGraphicsCaptureItemInterop =
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(hmonitor)? };

        let size = item.Size()?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err(Error::from_hresult(E_FAIL));
        }

        let dxgi_device: IDXGIDevice = device.cast()?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? };
        let winrt_device: IDirect3DDevice = inspectable.cast()?;

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;

        let frame_event = Arc::new(OwnedHandle::create_event(false, false)?);
        let item_closed = Arc::new(AtomicBool::new(false));

        {
            let ev = Arc::clone(&frame_event);
            frame_pool.FrameArrived(&TypedEventHandler::<
                Direct3D11CaptureFramePool,
                IInspectable,
            >::new(move |_, _| {
                ev.set_event();
                Ok(())
            }))?;
        }

        {
            let ev = Arc::clone(&frame_event);
            let closed = Arc::clone(&item_closed);
            let _ = item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
                move |_, _| {
                    closed.store(true, Ordering::Release);
                    ev.set_event();
                    Ok(())
                },
            ));
        }

        let session = frame_pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(capture_cursor);

        if let Err(e) = session.SetIsBorderRequired(false) {
            if allow_border_fallback {
                log_info!(
                    "WGC SetIsBorderRequired(false) unsupported ({e}); falling back to DXGI"
                );
                let _ = session.Close();
                let _ = frame_pool.Close();
                return Err(e);
            }
            log_info!(
                "WGC SetIsBorderRequired(false) unsupported ({e}); continuing with explicit WGC"
            );
        }

        if let Err(e) = session.StartCapture() {
            let _ = session.Close();
            let _ = frame_pool.Close();
            return Err(e);
        }

        Ok(Self {
            winrt_device,
            _item: item,
            frame_pool,
            session,
            frame_event,
            item_closed,
            pool_size: size,
            active_frame: None,
            textures_invalidated: false,
        })
    }

    fn initial_size(&self) -> (u32, u32) {
        (self.pool_size.Width as u32, self.pool_size.Height as u32)
    }

    fn take_textures_invalidated(&mut self) -> bool {
        std::mem::take(&mut self.textures_invalidated)
    }

    fn acquire(&mut self, timeout_ms: u32) -> CaptureEvent {
        // Return the previous frame to the 2-buffer pool before pulling the next one.
        self.release_active_frame();

        if self.item_closed.load(Ordering::Acquire) {
            return CaptureEvent::NeedReset("WGC capture item closed".to_string());
        }

        // Clear any stale signal left by a previously consumed frame BEFORE draining, so
        // any concurrent or subsequent FrameArrived/Closed signal is never lost.
        self.frame_event.reset_event();
        if self.item_closed.load(Ordering::Acquire) {
            return CaptureEvent::NeedReset("WGC capture item closed".to_string());
        }

        if let Some(ev) = self.drain_latest_frame() {
            return ev;
        }

        if timeout_ms == 0 {
            return CaptureEvent::Timeout;
        }

        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return CaptureEvent::Timeout;
            }
            let wait_ms = remaining.as_millis().clamp(1, u32::MAX as u128) as u32;

            let wait = unsafe { WaitForSingleObject(self.frame_event.raw(), wait_ms) };
            if self.item_closed.load(Ordering::Acquire) {
                return CaptureEvent::NeedReset("WGC capture item closed".to_string());
            }
            if wait != WAIT_OBJECT_0 {
                return CaptureEvent::Timeout;
            }

            if let Some(ev) = self.drain_latest_frame() {
                return ev;
            }
            // Spurious wake from a signal whose frame was already drained above; keep waiting
            // until the remaining timeout deadline expires.
        }
    }

    fn drain_latest_frame(&mut self) -> Option<CaptureEvent> {
        let mut latest: Option<Direct3D11CaptureFrame> = None;
        while let Ok(frame) = self.frame_pool.TryGetNextFrame() {
            if let Some(prev) = latest.replace(frame) {
                let _ = prev.Close();
            }
        }
        self.finish_frame(latest?)
    }

    fn finish_frame(&mut self, frame: Direct3D11CaptureFrame) -> Option<CaptureEvent> {
        let content_size = match frame.ContentSize() {
            Ok(s) if s.Width > 0 && s.Height > 0 => s,
            _ => {
                let _ = frame.Close();
                return Some(CaptureEvent::Timeout);
            }
        };

        let mut pool_recreated = false;
        if content_size.Width != self.pool_size.Width
            || content_size.Height != self.pool_size.Height
        {
            log_info!(
                "WGC content size changed: {}x{} -> {}x{}",
                self.pool_size.Width,
                self.pool_size.Height,
                content_size.Width,
                content_size.Height
            );
            if let Err(e) = self.frame_pool.Recreate(
                &self.winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                content_size,
            ) {
                let _ = frame.Close();
                return Some(CaptureEvent::NeedReset(format!(
                    "WGC frame pool Recreate failed: {e}"
                )));
            }
            self.pool_size = content_size;
            self.textures_invalidated = true;
            pool_recreated = true;
        }

        let surface = match frame.Surface() {
            Ok(s) => s,
            Err(e) => {
                let _ = frame.Close();
                return Some(CaptureEvent::NeedReset(format!("WGC Surface failed: {e}")));
            }
        };

        let access: IDirect3DDxgiInterfaceAccess = match surface.cast() {
            Ok(a) => a,
            Err(e) => {
                let _ = frame.Close();
                return Some(CaptureEvent::NeedReset(format!(
                    "WGC DXGI interface cast failed: {e}"
                )));
            }
        };

        let tex: ID3D11Texture2D = match unsafe { access.GetInterface() } {
            Ok(t) => t,
            Err(e) => {
                let _ = frame.Close();
                return Some(CaptureEvent::NeedReset(format!(
                    "WGC GetInterface<ID3D11Texture2D> failed: {e}"
                )));
            }
        };

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };

        let width = (content_size.Width as u32).min(desc.Width);
        let height = (content_size.Height as u32).min(desc.Height);

        self.active_frame = Some(frame);
        Some(CaptureEvent::Frame(CapturedFrame {
            tex,
            width,
            height,
            cache_view: !pool_recreated,
            dupl_guard: None,
        }))
    }

    fn release_active_frame(&mut self) {
        if let Some(frame) = self.active_frame.take() {
            let _ = frame.Close();
        }
    }
}

impl Drop for WgcBackend {
    fn drop(&mut self) {
        self.release_active_frame();
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

/// RAII guard guaranteeing `IDXGIOutputDuplication::ReleaseFrame` is always called.
struct DuplFrameGuard(IDXGIOutputDuplication);

impl Drop for DuplFrameGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.ReleaseFrame();
        }
    }
}

/// Primary capture backend using DXGI Desktop Duplication (`IDXGIOutputDuplication`).
struct DxgiBackend {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    width: u32,
    height: u32,
    capture_cursor: bool,
    /// Single full-screen BGRA canvas used only while the hardware cursor is visible.
    composited_bgra: Option<ID3D11Texture2D>,
    composited_valid: bool,
    /// Tiny GPU texture saving only the clean background patch under `prev_cursor_rect`
    /// so we never need a second full-screen desktop copy (cuts cursor VRAM & bandwidth in half).
    saved_patch_tex: Option<ID3D11Texture2D>,
    saved_patch_w: u32,
    saved_patch_h: u32,
    prev_cursor_rect: Option<D3D11_BOX>,
    gpu_cursor: Option<GpuCursorOverlay>,
    patch_staging: Option<ID3D11Texture2D>,
    patch_staging_w: u32,
    patch_staging_h: u32,
    patch_rgba: Vec<u8>,
    cursor_shape_buf: Vec<u8>,
    cursor_shape_info: DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    has_cursor_shape: bool,
    cursor_pos: POINT,
    cursor_visible: bool,
    cursor_hidden_since: Option<Instant>,
    has_emitted_frame: bool,
    textures_invalidated: bool,
}

impl DxgiBackend {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        output: &IDXGIOutput,
        capture_cursor: bool,
    ) -> Result<Self> {
        let output1: IDXGIOutput1 = output.cast()?;
        let duplication = unsafe { output1.DuplicateOutput(device)? };
        let desc = unsafe { duplication.GetDesc() };
        let gpu_cursor = if capture_cursor {
            match GpuCursorOverlay::new(device, context) {
                Ok(g) => Some(g),
                Err(e) => {
                    log_info!("GPU cursor shader unavailable ({e}); using CPU patch fallback");
                    None
                }
            }
        } else {
            None
        };

        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            duplication,
            width: desc.ModeDesc.Width,
            height: desc.ModeDesc.Height,
            capture_cursor,
            composited_bgra: None,
            composited_valid: false,
            saved_patch_tex: None,
            saved_patch_w: 0,
            saved_patch_h: 0,
            prev_cursor_rect: None,
            gpu_cursor,
            patch_staging: None,
            patch_staging_w: 0,
            patch_staging_h: 0,
            patch_rgba: Vec::new(),
            cursor_shape_buf: Vec::new(),
            cursor_shape_info: DXGI_OUTDUPL_POINTER_SHAPE_INFO::default(),
            has_cursor_shape: false,
            cursor_pos: POINT::default(),
            cursor_visible: false,
            cursor_hidden_since: None,
            has_emitted_frame: false,
            textures_invalidated: false,
        })
    }

    fn initial_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn take_textures_invalidated(&mut self) -> bool {
        std::mem::take(&mut self.textures_invalidated)
    }

    fn clear_cursor_shape(&mut self) {
        self.has_cursor_shape = false;
        self.cursor_shape_buf.clear();
        self.cursor_shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        if let Some(gpu) = self.gpu_cursor.as_mut() {
            gpu.clear_shape();
        }
    }

    fn acquire(&mut self, timeout_ms: u32) -> CaptureEvent {
        let deadline =
            (timeout_ms > 0).then(|| Instant::now() + Duration::from_millis(timeout_ms as u64));

        loop {
            let wait_ms = match deadline {
                Some(dl) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return CaptureEvent::Timeout;
                    }
                    rem.as_millis().clamp(1, u32::MAX as u128) as u32
                }
                None => 0,
            };

            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource_opt: Option<IDXGIResource> = None;

            let res = unsafe {
                self.duplication
                    .AcquireNextFrame(wait_ms, &mut frame_info, &mut resource_opt)
            };

            match res {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if !(self.capture_cursor && self.cursor_visible && self.has_cursor_shape) {
                        self.maybe_release_idle_cursor_textures();
                    }
                    return CaptureEvent::Timeout;
                }
                Err(e)
                    if e.code() == DXGI_ERROR_ACCESS_LOST
                        || e.code() == DXGI_ERROR_DEVICE_REMOVED
                        || e.code() == DXGI_ERROR_DEVICE_RESET =>
                {
                    return CaptureEvent::NeedReset(format!("DXGI duplication lost: {e}"));
                }
                Err(e) => {
                    return CaptureEvent::NeedReset(format!("DXGI AcquireNextFrame error: {e}"));
                }
            }

            // Bind `release_guard` BEFORE `acquired_tex` and immediately move out of `resource_opt`
            // so that even on early returns, `acquired_tex` is always dropped BEFORE `ReleaseFrame`.
            let release_guard = DuplFrameGuard(self.duplication.clone());
            let acquired_tex: Option<ID3D11Texture2D> = resource_opt
                .take()
                .and_then(|res| res.cast::<ID3D11Texture2D>().ok());

            let desktop_updated = frame_info.LastPresentTime != 0;
            let mouse_updated = frame_info.LastMouseUpdateTime != 0;

            if self.capture_cursor && mouse_updated {
                self.cursor_pos = frame_info.PointerPosition.Position;
                self.cursor_visible = frame_info.PointerPosition.Visible.as_bool();

                if frame_info.PointerShapeBufferSize > 0 {
                    let needed = frame_info.PointerShapeBufferSize as usize;
                    self.cursor_shape_buf.resize(needed, 0);
                    let mut required = 0u32;
                    let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                    match unsafe {
                        self.duplication.GetFramePointerShape(
                            frame_info.PointerShapeBufferSize,
                            self.cursor_shape_buf.as_mut_ptr().cast::<c_void>(),
                            &mut required,
                            &mut shape_info,
                        )
                    } {
                        Ok(()) => {
                            let shape_type = shape_info.Type as i32;
                            let shape_h =
                                if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
                                    shape_info.Height / 2
                                } else {
                                    shape_info.Height
                                };
                            if shape_info.Width == 0 || shape_h == 0 {
                                self.clear_cursor_shape();
                            } else {
                                self.cursor_shape_buf.truncate(required as usize);
                                self.cursor_shape_info = shape_info;
                                self.has_cursor_shape = true;
                                if let Some(gpu) = self.gpu_cursor.as_mut()
                                    && let Err(e) = gpu.upload_shape(
                                        &self.cursor_shape_info,
                                        &self.cursor_shape_buf,
                                    )
                                {
                                    log_info!("GPU cursor upload failed ({e}); clearing cursor shape");
                                    self.clear_cursor_shape();
                                }
                            }
                        }
                        Err(e) => {
                            log_info!("DXGI GetFramePointerShape failed ({e}); clearing cursor shape");
                            self.clear_cursor_shape();
                        }
                    }
                }
            }

            let need_cursor_composite =
                self.capture_cursor && self.cursor_visible && self.has_cursor_shape;

            if need_cursor_composite {
                self.cursor_hidden_since = None;
                if !desktop_updated && !mouse_updated {
                    drop(acquired_tex);
                    drop(release_guard);
                    if deadline.is_some() {
                        continue;
                    }
                    return CaptureEvent::Timeout;
                }

                // Populate or refresh the single full-screen `composited_bgra` canvas whenever
                // the desktop updated OR the canvas was invalidated while cursor was hidden.
                let mut refreshed_desktop = false;
                if (desktop_updated || !self.composited_valid || self.composited_bgra.is_none())
                    && let Some(tex) = acquired_tex.as_ref()
                {
                    self.sync_dimensions_from_tex(tex);
                    if let Err(e) = self.copy_to_composited_canvas(tex) {
                        drop(acquired_tex);
                        drop(release_guard);
                        return CaptureEvent::NeedReset(format!("DXGI desktop copy failed: {e}"));
                    }
                    self.composited_valid = true;
                    self.prev_cursor_rect = None;
                    refreshed_desktop = true;
                }

                // Release the acquired DXGI texture strictly BEFORE calling ReleaseFrame().
                drop(acquired_tex);
                drop(release_guard);

                if !self.composited_valid || self.composited_bgra.is_none() {
                    if deadline.is_some() {
                        continue;
                    }
                    return CaptureEvent::Timeout;
                }

                match self.composite_cursor(refreshed_desktop) {
                    Ok(tex) => {
                        self.has_emitted_frame = true;
                        return CaptureEvent::Frame(CapturedFrame {
                            tex,
                            width: self.width,
                            height: self.height,
                            cache_view: true,
                            dupl_guard: None,
                        });
                    }
                    Err(_) => {
                        // `composite_cursor` restores the saved patch on draw failure, so
                        // `composited_bgra` still holds a clean desktop image we can emit.
                        let Some(clean_tex) = self.composited_bgra.clone() else {
                            return CaptureEvent::Timeout;
                        };
                        self.has_emitted_frame = true;
                        return CaptureEvent::Frame(CapturedFrame {
                            tex: clean_tex,
                            width: self.width,
                            height: self.height,
                            cache_view: true,
                            dupl_guard: None,
                        });
                    }
                }
            } else {
                // Cursor is hidden, disabled, or shape unavailable: zero-copy direct DXGI path!
                // Pass the acquired DXGI texture straight to `VideoProcessorConverter::convert`
                // without any full-screen `CopyResource`.
                self.maybe_release_idle_cursor_textures();
                let cursor_just_hid = self.capture_cursor && mouse_updated && self.composited_valid;
                let cold_start_prime =
                    !self.has_emitted_frame && mouse_updated && acquired_tex.is_some();
                if !desktop_updated && !cursor_just_hid && !cold_start_prime {
                    drop(acquired_tex);
                    drop(release_guard);
                    if deadline.is_some() {
                        continue;
                    }
                    return CaptureEvent::Timeout;
                }

                if let Some(tex) = acquired_tex {
                    self.sync_dimensions_from_tex(&tex);
                    self.composited_valid = false;
                    self.prev_cursor_rect = None;
                    self.has_emitted_frame = true;
                    return CaptureEvent::Frame(CapturedFrame {
                        tex,
                        width: self.width,
                        height: self.height,
                        cache_view: false,
                        dupl_guard: Some(release_guard),
                    });
                }

                drop(release_guard);
                if self.composited_valid
                    && let Some(clean_tex) = self.composited_bgra.clone()
                {
                    // Erase the previously drawn cursor from the canvas before emitting.
                    self.restore_saved_cursor_patch();
                    self.has_emitted_frame = true;
                    return CaptureEvent::Frame(CapturedFrame {
                        tex: clean_tex,
                        width: self.width,
                        height: self.height,
                        cache_view: true,
                        dupl_guard: None,
                    });
                }
                if deadline.is_some() {
                    continue;
                }
                return CaptureEvent::Timeout;
            }
        }
    }

    fn maybe_release_idle_cursor_textures(&mut self) {
        if self.composited_bgra.is_some() || self.saved_patch_tex.is_some() {
            let since = *self.cursor_hidden_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(5) {
                self.composited_bgra = None;
                self.composited_valid = false;
                self.saved_patch_tex = None;
                self.saved_patch_w = 0;
                self.saved_patch_h = 0;
                self.patch_staging = None;
                self.prev_cursor_rect = None;
                self.cursor_hidden_since = None;
                self.textures_invalidated = true;
                if let Some(gpu) = self.gpu_cursor.as_mut() {
                    gpu.invalidate_surface_views();
                }
                log_info!("Released idle DXGI cursor compositing textures after 5s hidden cursor");
            }
        }
    }

    fn sync_dimensions_from_tex(&mut self, tex: &ID3D11Texture2D) {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        if desc.Width != self.width || desc.Height != self.height {
            self.width = desc.Width;
            self.height = desc.Height;
            self.composited_bgra = None;
            self.composited_valid = false;
            self.saved_patch_tex = None;
            self.saved_patch_w = 0;
            self.saved_patch_h = 0;
            self.prev_cursor_rect = None;
            self.cursor_hidden_since = None;
            self.has_emitted_frame = false;
            self.textures_invalidated = true;
            if let Some(gpu) = self.gpu_cursor.as_mut() {
                gpu.invalidate_surface_views();
            }
        }
    }

    fn copy_to_composited_canvas(&mut self, src: &ID3D11Texture2D) -> Result<()> {
        if self.composited_bgra.is_none() {
            self.composited_bgra =
                Some(create_bgra_texture(&self.device, self.width, self.height)?);
        }
        let dst = self
            .composited_bgra
            .as_ref()
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;
        let dst_res: ID3D11Resource = dst.cast()?;
        let src_res: ID3D11Resource = src.cast()?;
        unsafe {
            self.context.CopyResource(&dst_res, &src_res);
        }
        Ok(())
    }

    fn restore_saved_cursor_patch(&mut self) {
        let Some(prev_box) = self.prev_cursor_rect.take() else {
            return;
        };
        let (Some(composited), Some(patch)) =
            (self.composited_bgra.as_ref(), self.saved_patch_tex.as_ref())
        else {
            return;
        };
        let pw = prev_box.right.saturating_sub(prev_box.left);
        let ph = prev_box.bottom.saturating_sub(prev_box.top);
        if pw == 0 || ph == 0 {
            return;
        }
        let (Ok(comp_res), Ok(patch_res)) = (
            composited.cast::<ID3D11Resource>(),
            patch.cast::<ID3D11Resource>(),
        ) else {
            return;
        };
        let patch_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: pw,
            bottom: ph,
            back: 1,
        };
        unsafe {
            self.context.CopySubresourceRegion(
                &comp_res,
                0,
                prev_box.left,
                prev_box.top,
                0,
                &patch_res,
                0,
                Some(&patch_box),
            );
        }
    }

    fn ensure_saved_patch_tex(&mut self, rw: u32, rh: u32) -> Result<()> {
        if self.saved_patch_tex.is_some() && self.saved_patch_w >= rw && self.saved_patch_h >= rh {
            return Ok(());
        }
        let sw = rw.max(64);
        let sh = rh.max(64);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: sw,
            Height: sh,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex_opt))? };
        self.saved_patch_tex = tex_opt;
        self.saved_patch_w = sw;
        self.saved_patch_h = sh;
        Ok(())
    }

    /// Composite the hardware cursor onto the single full-screen `composited_bgra` canvas.
    ///
    /// - When `desktop_updated == true`, `composited_bgra` already holds the clean updated desktop
    ///   (1 full-screen GPU copy total instead of 2).
    /// - When `desktop_updated == false`, restores ONLY the tiny `prev_cursor_rect` background
    ///   from `saved_patch_tex` via `CopySubresourceRegion`.
    /// - Before drawing the new cursor, saves ONLY the tiny `new_box` clean background into
    ///   `saved_patch_tex` and uses `saved_patch_tex` as the background SRV for the cursor shader.
    fn composite_cursor(&mut self, desktop_updated: bool) -> Result<ID3D11Texture2D> {
        // Restore previous cursor patch BEFORE reallocating/overwriting `saved_patch_tex`.
        if !desktop_updated {
            self.restore_saved_cursor_patch();
        } else {
            self.prev_cursor_rect = None;
        }

        let (cw, ch) = if let Some(gpu) = self.gpu_cursor.as_ref() {
            gpu.cursor_size()
        } else {
            let shape_type = self.cursor_shape_info.Type as i32;
            let sh = if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
                self.cursor_shape_info.Height / 2
            } else {
                self.cursor_shape_info.Height
            };
            (self.cursor_shape_info.Width, sh)
        };

        let Some(new_box) = compute_cursor_box(
            self.cursor_pos.x,
            self.cursor_pos.y,
            cw,
            ch,
            self.width,
            self.height,
        ) else {
            self.prev_cursor_rect = None;
            self.composited_valid = true;
            return self
                .composited_bgra
                .clone()
                .ok_or_else(|| Error::from_hresult(E_FAIL));
        };

        let rw = new_box.right - new_box.left;
        let rh = new_box.bottom - new_box.top;
        self.ensure_saved_patch_tex(rw, rh)?;

        let composited = self
            .composited_bgra
            .as_ref()
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;
        let saved_patch = self
            .saved_patch_tex
            .as_ref()
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;
        let comp_res: ID3D11Resource = composited.cast()?;
        let patch_res: ID3D11Resource = saved_patch.cast()?;

        // Save the clean desktop pixels under the new cursor rect into `saved_patch_tex[0..rw, 0..rh]`.
        unsafe {
            self.context.CopySubresourceRegion(
                &patch_res,
                0,
                0,
                0,
                0,
                &comp_res,
                0,
                Some(&new_box),
            );
        }

        // Fast path: 100% GPU quad shader reading `saved_patch` as SRV and writing `composited` as RTV.
        if let Some(gpu) = self.gpu_cursor.as_mut() {
            if let Err(e) = gpu.draw(
                saved_patch,
                composited,
                self.width,
                self.height,
                self.cursor_pos.x,
                self.cursor_pos.y,
                new_box.left,
                new_box.top,
                rw,
                rh,
            ) {
                // Restore clean background under `new_box` so `composited_bgra` stays uncorrupted.
                self.prev_cursor_rect = Some(new_box);
                self.restore_saved_cursor_patch();
                return Err(e);
            }
            self.prev_cursor_rect = Some(new_box);
            self.composited_valid = true;
            return Ok(composited.clone());
        }

        // CPU patch fallback path (only when GPU shader is unavailable).
        let shape_type = self.cursor_shape_info.Type as i32;
        let src_off_x = (new_box.left as i32 - self.cursor_pos.x) as u32;
        let src_off_y = (new_box.top as i32 - self.cursor_pos.y) as u32;

        // Ensure our tiny CPU-read staging patch texture is large enough.
        if self.patch_staging.is_none() || self.patch_staging_w < rw || self.patch_staging_h < rh {
            let sw = rw.max(64);
            let sh = rh.max(64);
            let st_desc = D3D11_TEXTURE2D_DESC {
                Width: sw,
                Height: sh,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut st_opt: Option<ID3D11Texture2D> = None;
            unsafe { self.device.CreateTexture2D(&st_desc, None, Some(&mut st_opt))? };
            self.patch_staging = st_opt;
            self.patch_staging_w = sw;
            self.patch_staging_h = sh;
        }

        let staging = self
            .patch_staging
            .as_ref()
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;
        let staging_res: ID3D11Resource = staging.cast()?;
        let patch_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: rw,
            bottom: rh,
            back: 1,
        };

        unsafe {
            self.context.CopySubresourceRegion(
                &staging_res,
                0,
                0,
                0,
                0,
                &patch_res,
                0,
                Some(&patch_box),
            );
        }

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        }

        let row_bytes = (rw as usize) * 4;
        self.patch_rgba.resize(row_bytes * (rh as usize), 0);

        // Copy tiny background patch out of mapped staging texture and unmap immediately.
        let src_pitch = mapped.RowPitch as usize;
        let base_ptr = mapped.pData as *const u8;
        if !base_ptr.is_null() {
            for row in 0..(rh as usize) {
                let src_row =
                    unsafe { std::slice::from_raw_parts(base_ptr.add(row * src_pitch), row_bytes) };
                let dst_row = &mut self.patch_rgba[row * row_bytes..(row + 1) * row_bytes];
                dst_row.copy_from_slice(src_row);
            }
        }
        unsafe {
            self.context.Unmap(&staging_res, 0);
        }

        blend_cursor_patch(
            &mut self.patch_rgba,
            rw,
            rh,
            src_off_x,
            src_off_y,
            shape_type,
            self.cursor_shape_info.Pitch,
            ch,
            &self.cursor_shape_buf,
        );

        unsafe {
            self.context.UpdateSubresource(
                &comp_res,
                0,
                Some(&new_box),
                self.patch_rgba.as_ptr().cast::<c_void>(),
                rw * 4,
                0,
            );
        }

        self.prev_cursor_rect = Some(new_box);
        self.composited_valid = true;
        Ok(composited.clone())
    }
}

/// Compute the exact clamped screen-space `D3D11_BOX` covered by a cursor of size
/// `(cursor_w, cursor_h)` positioned at `(cursor_x, cursor_y)`, or `None` if off-screen.
fn compute_cursor_box(
    cursor_x: i32,
    cursor_y: i32,
    cursor_w: u32,
    cursor_h: u32,
    screen_w: u32,
    screen_h: u32,
) -> Option<D3D11_BOX> {
    if cursor_w == 0 || cursor_h == 0 || screen_w == 0 || screen_h == 0 {
        return None;
    }
    let x0 = cursor_x.max(0);
    let y0 = cursor_y.max(0);
    let x1 = cursor_x.saturating_add(cursor_w as i32).min(screen_w as i32);
    let y1 = cursor_y.saturating_add(cursor_h as i32).min(screen_h as i32);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(D3D11_BOX {
        left: x0 as u32,
        top: y0 as u32,
        front: 0,
        right: x1 as u32,
        bottom: y1 as u32,
        back: 1,
    })
}

#[allow(clippy::too_many_arguments)]
fn blend_cursor_patch(
    dst_bgra: &mut [u8],
    rw: u32,
    rh: u32,
    off_x: u32,
    off_y: u32,
    shape_type: i32,
    shape_pitch: u32,
    shape_h: u32,
    shape_buf: &[u8],
) {
    let pitch = shape_pitch as usize;
    if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 {
        for y in 0..rh {
            let sy = (y + off_y) as usize;
            for x in 0..rw {
                let sx = (x + off_x) as usize;
                let sidx = sy * pitch + sx * 4;
                if sidx + 4 > shape_buf.len() {
                    continue;
                }
                let a = shape_buf[sidx + 3] as u32;
                if a == 0 {
                    continue;
                }
                let didx = ((y * rw + x) * 4) as usize;
                if a == 255 {
                    dst_bgra[didx..didx + 3].copy_from_slice(&shape_buf[sidx..sidx + 3]);
                } else {
                    let inv = 255 - a;
                    for c in 0..3 {
                        let s = shape_buf[sidx + c] as u32;
                        let d = dst_bgra[didx + c] as u32;
                        dst_bgra[didx + c] = ((s * a + d * inv + 127) / 255) as u8;
                    }
                }
            }
        }
    } else if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 {
        for y in 0..rh {
            let sy = (y + off_y) as usize;
            for x in 0..rw {
                let sx = (x + off_x) as usize;
                let sidx = sy * pitch + sx * 4;
                if sidx + 4 > shape_buf.len() {
                    continue;
                }
                let mask = shape_buf[sidx + 3];
                let didx = ((y * rw + x) * 4) as usize;
                if mask == 0 {
                    dst_bgra[didx..didx + 3].copy_from_slice(&shape_buf[sidx..sidx + 3]);
                } else {
                    for c in 0..3 {
                        dst_bgra[didx + c] ^= shape_buf[sidx + c];
                    }
                }
            }
        }
    } else if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
        let xor_base = (shape_h as usize) * pitch;
        for y in 0..rh {
            let sy = (y + off_y) as usize;
            for x in 0..rw {
                let sx = (x + off_x) as usize;
                let byte_idx = sy * pitch + (sx / 8);
                let bit_mask = 0x80u8 >> (sx % 8);
                if xor_base + byte_idx >= shape_buf.len() {
                    continue;
                }
                let and_bit = (shape_buf[byte_idx] & bit_mask) != 0;
                let xor_bit = (shape_buf[xor_base + byte_idx] & bit_mask) != 0;
                let didx = ((y * rw + x) * 4) as usize;
                match (and_bit, xor_bit) {
                    (false, false) => {
                        dst_bgra[didx] = 0;
                        dst_bgra[didx + 1] = 0;
                        dst_bgra[didx + 2] = 0;
                    }
                    (false, true) => {
                        dst_bgra[didx] = 255;
                        dst_bgra[didx + 1] = 255;
                        dst_bgra[didx + 2] = 255;
                    }
                    (true, true) => {
                        dst_bgra[didx] ^= 255;
                        dst_bgra[didx + 1] ^= 255;
                        dst_bgra[didx + 2] ^= 255;
                    }
                    (true, false) => {}
                }
            }
        }
    }
}

fn create_bgra_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex_opt: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex_opt))? };
    tex_opt.ok_or_else(|| Error::from_hresult(E_FAIL))
}

enum CaptureBackend {
    Wgc(WgcBackend),
    Dxgi(Box<DxgiBackend>),
}

impl CaptureBackend {
    fn open(
        pref: CaptureBackendPref,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        target: &OutputTarget,
        capture_cursor: bool,
    ) -> Result<Self> {
        match pref {
            CaptureBackendPref::Auto => {
                match DxgiBackend::new(device, context, &target.output, capture_cursor) {
                    Ok(dxgi) => Ok(Self::Dxgi(Box::new(dxgi))),
                    Err(e) => {
                        log_info!(
                            "DXGI Desktop Duplication unavailable ({e}); falling back to WGC"
                        );
                        Ok(Self::Wgc(WgcBackend::new(
                            device,
                            target.hmonitor,
                            capture_cursor,
                            false,
                        )?))
                    }
                }
            }
            CaptureBackendPref::Wgc => Ok(Self::Wgc(WgcBackend::new(
                device,
                target.hmonitor,
                capture_cursor,
                false,
            )?)),
            CaptureBackendPref::Dxgi => Ok(Self::Dxgi(Box::new(DxgiBackend::new(
                device,
                context,
                &target.output,
                capture_cursor,
            )?))),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Wgc(_) => "WGC",
            Self::Dxgi(_) => "DXGI",
        }
    }

    fn initial_size(&self) -> (u32, u32) {
        match self {
            Self::Wgc(w) => w.initial_size(),
            Self::Dxgi(d) => d.initial_size(),
        }
    }

    fn acquire(&mut self, timeout_ms: u32) -> CaptureEvent {
        match self {
            Self::Wgc(w) => w.acquire(timeout_ms),
            Self::Dxgi(d) => d.acquire(timeout_ms),
        }
    }

    fn release_active_frame(&mut self) {
        if let Self::Wgc(w) = self {
            w.release_active_frame();
        }
    }

    fn take_textures_invalidated(&mut self) -> bool {
        match self {
            Self::Wgc(w) => w.take_textures_invalidated(),
            Self::Dxgi(d) => d.take_textures_invalidated(),
        }
    }
}

/// Reason a capture/encode session exited `run_capture_loop` and needs a reset.
enum ResetReason {
    Capture(String),
    EncodeOrConvert { message: String, hr: HRESULT },
}

impl ResetReason {
    fn message(&self) -> &str {
        match self {
            Self::Capture(msg) | Self::EncodeOrConvert { message: msg, .. } => msg,
        }
    }
}

fn is_device_loss_hr(hr: HRESULT) -> bool {
    matches!(
        hr,
        DXGI_ERROR_DEVICE_REMOVED
            | DXGI_ERROR_DEVICE_RESET
            | DXGI_ERROR_DEVICE_HUNG
            | DXGI_ERROR_DRIVER_INTERNAL_ERROR
            | DXGI_ERROR_ACCESS_LOST
    )
}

/// Active GPU conversion + hardware encoding state tied to a concrete source resolution.
struct EncodeSession {
    converter: VideoProcessorConverter,
    encoder: HardwareEncoder,
    src_w: u32,
    src_h: u32,
    last_extradata_len: usize,
    last_keyframe_pts: Option<i64>,
}

impl EncodeSession {
    #[allow(clippy::too_many_arguments)]
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        adapter_luid: LUID,
        gdi_name: &[u16; 32],
        cfg: &VideoCaptureConfig,
        src_w: u32,
        src_h: u32,
    ) -> Result<Self> {
        let (dst_w, dst_h) = resolve_output_size(cfg, gdi_name, src_w, src_h);
        let mut params = EncoderParams {
            width: dst_w,
            height: dst_h,
            fps: cfg.fps.max(1),
            codec: cfg.codec,
            rate_control: cfg.rate_control,
            bitrate_bps: cfg.bitrate_bps,
            quality_preset: cfg.quality_preset,
            quality_level: cfg.quality_level,
            gop_seconds: cfg.gop_seconds,
            ten_bit: cfg.ten_bit,
        };
        let mut encoder = HardwareEncoder::new(device, adapter_luid, &params)?;
        let converter = if encoder.is_ten_bit() {
            match VideoProcessorConverter::new(
                device, context, src_w, src_h, dst_w, dst_h, cfg.fps, true,
            ) {
                Ok(conv) => conv,
                Err(e) => {
                    log_info!(
                        "10-bit P010 VideoProcessor pool unavailable ({e}); reopening encoder in 8-bit NV12"
                    );
                    drop(encoder);
                    params.ten_bit = false;
                    encoder = HardwareEncoder::new(device, adapter_luid, &params)?;
                    VideoProcessorConverter::new(
                        device, context, src_w, src_h, dst_w, dst_h, cfg.fps, false,
                    )?
                }
            }
        } else {
            VideoProcessorConverter::new(
                device, context, src_w, src_h, dst_w, dst_h, cfg.fps, false,
            )?
        };
        let last_extradata_len = encoder.extradata().len();

        Ok(Self {
            converter,
            encoder,
            src_w,
            src_h,
            last_extradata_len,
            last_keyframe_pts: None,
        })
    }

    fn publish_format(&mut self, ring: &Arc<Mutex<RingBuffer>>, fps: u32) {
        let extradata = self.encoder.extradata().to_vec();
        self.last_extradata_len = extradata.len();
        if let Ok(mut guard) = ring.lock() {
            guard.set_format(VideoFormat {
                codec: self.encoder.codec(),
                width: self.converter.dst_w,
                height: self.converter.dst_h,
                fps,
                ten_bit: self.encoder.is_ten_bit(),
                extradata,
            });
        }
    }

    fn maybe_refresh_extradata(&mut self, ring: &Arc<Mutex<RingBuffer>>, fps: u32) {
        let cur_len = self.encoder.extradata().len();
        if cur_len > 0 && cur_len != self.last_extradata_len {
            self.publish_format(ring, fps);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_nv12_into_ring(
        &mut self,
        nv12: &ID3D11Texture2D,
        pts_100ns: i64,
        duration_100ns: i64,
        ring: &Arc<Mutex<RingBuffer>>,
        fps: u32,
        gop_seconds: u32,
        stop: &AtomicBool,
    ) -> Result<bool> {
        let codec = self.encoder.codec();
        let ten_bit = self.encoder.is_ten_bit();
        let width = self.converter.dst_w;
        let height = self.converter.dst_h;
        let mut need_extradata = self.last_extradata_len == 0;
        let mut captured_extradata_len = 0usize;
        let mut last_kf = self.last_keyframe_pts;

        // Drain already-ready MFT outputs FIRST so any natural keyframe that finished on the
        // previous frame updates `last_keyframe_pts` before we decide whether to force an IDR.
        self.encoder
            .drain_ready_into(|pts, is_keyframe, data| {
                push_encoded_packet(
                    ring,
                    codec,
                    width,
                    height,
                    fps,
                    ten_bit,
                    pts,
                    is_keyframe,
                    data,
                    &mut need_extradata,
                    &mut captured_extradata_len,
                    &mut last_kf,
                );
            })?;

        // Enforce wall-clock GOP keyframe spacing so VFR idle keepalives (1 fps) and low-fps
        // captures always produce a keyframe at least every `gop_seconds`.
        let gop_interval = (gop_seconds.max(1) as i64).saturating_mul(SECOND);
        let mut forced_keyframe = false;
        if let Some(prev_kf) = last_kf
            && pts_100ns.saturating_sub(prev_kf) >= gop_interval
        {
            self.encoder.force_keyframe();
            forced_keyframe = true;
        }

        let submitted = self.encoder.encode_into(
            nv12,
            pts_100ns,
            duration_100ns,
            stop,
            |pts, is_keyframe, data| {
                push_encoded_packet(
                    ring,
                    codec,
                    width,
                    height,
                    fps,
                    ten_bit,
                    pts,
                    is_keyframe,
                    data,
                    &mut need_extradata,
                    &mut captured_extradata_len,
                    &mut last_kf,
                );
            },
        )?;

        if submitted && (forced_keyframe || last_kf.is_none()) {
            last_kf = Some(last_kf.map_or(pts_100ns, |prev| prev.max(pts_100ns)));
        }
        self.last_keyframe_pts = last_kf;

        if captured_extradata_len > 0 {
            self.last_extradata_len = captured_extradata_len;
        }
        self.maybe_refresh_extradata(ring, fps);
        Ok(submitted)
    }

    fn drain_into(&mut self, ring: &Arc<Mutex<RingBuffer>>, stop: &AtomicBool) {
        let mut last_kf = self.last_keyframe_pts;
        self.encoder.drain_into(stop, |pts, is_keyframe, data| {
            if is_keyframe {
                last_kf = Some(last_kf.map_or(pts, |prev| prev.max(pts)));
            }
            if let Ok(mut guard) = ring.lock() {
                guard.push_video_slice(pts, is_keyframe, data);
            }
        });
        self.last_keyframe_pts = last_kf;
    }
}

#[allow(clippy::too_many_arguments)]
fn push_encoded_packet(
    ring: &Arc<Mutex<RingBuffer>>,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    ten_bit: bool,
    pts: i64,
    is_keyframe: bool,
    data: &[u8],
    need_extradata: &mut bool,
    captured_extradata_len: &mut usize,
    last_kf: &mut Option<i64>,
) {
    if is_keyframe {
        *last_kf = Some(last_kf.map_or(pts, |prev| prev.max(pts)));
    }
    if let Ok(mut guard) = ring.lock() {
        if *need_extradata && is_keyframe {
            let extra = extract_keyframe_extradata(codec, data);
            if !extra.is_empty() {
                *captured_extradata_len = extra.len();
                *need_extradata = false;
                guard.set_format(VideoFormat {
                    codec,
                    width,
                    height,
                    fps,
                    ten_bit,
                    extradata: extra,
                });
            }
        }
        guard.push_video_slice(pts, is_keyframe, data);
    }
}

fn format_active_status(
    dst_w: u32,
    dst_h: u32,
    fps: u32,
    codec: VideoCodec,
    ten_bit: bool,
    backend_name: &str,
) -> String {
    if ten_bit {
        format!(
            "Active — {dst_w}x{dst_h} @ {fps} fps ({} 10-bit, {backend_name})",
            codec.as_str()
        )
    } else {
        format!(
            "Active — {dst_w}x{dst_h} @ {fps} fps ({}, {backend_name})",
            codec.as_str()
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn update_status(
    status: &Arc<Mutex<PipelineStatus>>,
    active: bool,
    backend: &str,
    encoder_name: &str,
    codec: Option<VideoCodec>,
    ten_bit: bool,
    message: String,
) {
    if let Ok(mut guard) = status.lock() {
        guard.active = active;
        guard.paused = false;
        guard.backend = backend.to_string();
        guard.encoder_name = encoder_name.to_string();
        guard.codec = codec;
        guard.ten_bit = ten_bit;
        if !active {
            guard.actual_fps = 0;
        }
        guard.message = message;
    }
}

/// Main video capture + hardware encoding thread entry point.
pub fn run(
    cfg: VideoCaptureConfig,
    ring: Arc<Mutex<RingBuffer>>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<PipelineStatus>>,
) {
    // Keep the video capture/encode thread below normal priority so it never preempts games.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }

    let _com_guard = ComWinRtGuard::init();
    let timer = HighResTimer::new();

    log_info!(
        "Video pipeline starting: follow_primary={}, monitor={}, height={}, fps={}, codec={:?}, ten_bit={}, keep_stretched={}, idle_skip={}, backend={:?}",
        cfg.follow_primary,
        cfg.monitor,
        cfg.height,
        cfg.fps,
        cfg.codec,
        cfg.ten_bit,
        cfg.keep_stretched,
        cfg.idle_frame_skip,
        cfg.backend
    );

    let mut effective_cfg = cfg;

    while !stop.load(Ordering::Relaxed) {
        update_status(
            &status,
            false,
            "",
            "",
            None,
            false,
            "Initializing capture...".to_string(),
        );

        let targets = enumerate_dxgi_outputs();
        if targets.is_empty() {
            log_info!("No active DXGI monitors found; retrying in 1s");
            update_status(
                &status,
                false,
                "",
                "",
                None,
                false,
                "No monitor detected".to_string(),
            );
            sleep_interruptible(1000, &stop);
            continue;
        }

        let target = select_target(&targets, effective_cfg.follow_primary, effective_cfg.monitor);
        let (device, context) = match create_d3d11_device(&target.adapter) {
            Ok(pair) => pair,
            Err(e) => {
                log_info!("D3D11CreateDevice failed ({e}); retrying in 1s");
                update_status(
                    &status,
                    false,
                    "",
                    "",
                    None,
                    false,
                    format!("GPU init failed: {e}"),
                );
                sleep_interruptible(1000, &stop);
                continue;
            }
        };

        let mut backend = match CaptureBackend::open(
            effective_cfg.backend,
            &device,
            &context,
            target,
            effective_cfg.capture_cursor,
        ) {
            Ok(b) => b,
            Err(e) => {
                log_info!("Capture backend init failed ({e}); retrying in 1s");
                update_status(
                    &status,
                    false,
                    "",
                    "",
                    None,
                    false,
                    format!("Capture init failed: {e}"),
                );
                sleep_interruptible(1000, &stop);
                continue;
            }
        };

        let (init_w, init_h) = backend.initial_size();
        let src_w = if init_w > 0 { init_w } else { target.info.width };
        let src_h = if init_h > 0 { init_h } else { target.info.height };

        let mut session = match EncodeSession::new(
            &device,
            &context,
            target.adapter_luid,
            &target.gdi_device_name,
            &effective_cfg,
            src_w,
            src_h,
        ) {
            Ok(s) => s,
            Err(e) => {
                log_info!("Hardware encoder init failed ({e}); retrying in 1s");
                update_status(
                    &status,
                    false,
                    backend.name(),
                    "",
                    None,
                    false,
                    format!("Encoder init failed: {e}"),
                );
                sleep_interruptible(1000, &stop);
                continue;
            }
        };

        let session_was_ten_bit = session.encoder.is_ten_bit();
        session.publish_format(&ring, effective_cfg.fps.max(1));
        update_status(
            &status,
            true,
            backend.name(),
            session.encoder.name(),
            Some(session.encoder.codec()),
            session_was_ten_bit,
            format_active_status(
                session.converter.dst_w,
                session.converter.dst_h,
                effective_cfg.fps,
                session.encoder.codec(),
                session_was_ten_bit,
                backend.name(),
            ),
        );

        let reset_reason = run_capture_loop(
            &effective_cfg,
            &device,
            &context,
            target.adapter_luid,
            &target.gdi_device_name,
            &mut backend,
            &mut session,
            &ring,
            &stop,
            &status,
            timer.as_ref(),
        );

        if let Ok(mut guard) = status.lock() {
            guard.actual_fps = 0;
        }

        if stop.load(Ordering::Relaxed) {
            break;
        }

        session.drain_into(&ring, &stop);

        if stop.load(Ordering::Relaxed) {
            break;
        }

        if let Some(reason) = reset_reason {
            // Only permanently fall back from 10-bit P010 to 8-bit NV12 when a convert/encode
            // call failed on a healthy D3D11 device (not during a transient GPU TDR / device loss).
            let device_lost = unsafe { device.GetDeviceRemovedReason() }.is_err();
            let disable_ten_bit = matches!(
                reason,
                ResetReason::EncodeOrConvert { hr, .. } if !device_lost && !is_device_loss_hr(hr)
            );
            if session_was_ten_bit && effective_cfg.ten_bit && disable_ten_bit {
                log_info!(
                    "10-bit P010 failed at runtime ({}); permanently falling back to 8-bit NV12 for this session",
                    reason.message()
                );
                effective_cfg.ten_bit = false;
            } else {
                log_info!("Capture session resetting: {}", reason.message());
            }
            sleep_interruptible(250, &stop);
        }
    }

    update_status(&status, false, "", "", None, false, "Stopped".to_string());
    log_info!("Video pipeline stopped");
}

#[allow(clippy::too_many_arguments)]
fn run_capture_loop(
    cfg: &VideoCaptureConfig,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    adapter_luid: LUID,
    gdi_name: &[u16; 32],
    backend: &mut CaptureBackend,
    session: &mut EncodeSession,
    ring: &Arc<Mutex<RingBuffer>>,
    stop: &AtomicBool,
    status: &Arc<Mutex<PipelineStatus>>,
    timer: Option<&HighResTimer>,
) -> Option<ResetReason> {
    let fps = cfg.fps.max(1);
    let gop_seconds = cfg.gop_seconds.max(1);
    let frame_interval = SECOND / fps as i64;
    let keepalive_interval = SECOND;

    let mut last_encode_pts: i64 = 0;
    let mut has_encoded = false;
    let mut next_cfr_tick = clock::now();
    let mut fps_window_start = Instant::now();
    let mut fps_encoded_count: u32 = 0;
    let mut last_reported_fps: u32 = 0;

    while !stop.load(Ordering::Relaxed) {
        if cfg.idle_frame_skip {
            // Pace to at most `cfg.fps` BEFORE acquiring the next frame so we never hold a
            // DXGI acquired frame (or WGC pool buffer) across a sleep and avoid double-acquiring.
            if has_encoded {
                let next_allowed = last_encode_pts + frame_interval;
                let now = clock::now();
                if now + 1_000 < next_allowed {
                    sleep_100ns_with_timer(next_allowed - now, timer, stop);
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                }
            }

            let timeout_ms = if !has_encoded {
                50u32
            } else {
                let until_keepalive = (last_encode_pts + keepalive_interval) - clock::now();
                if until_keepalive <= 0 {
                    0
                } else {
                    ((until_keepalive / MILLISECOND).clamp(1, 50)) as u32
                }
            };

            let ev = backend.acquire(timeout_ms);
            if backend.take_textures_invalidated() {
                session.converter.clear_input_view_cache();
            }

            match ev {
                CaptureEvent::Frame(frame) => {
                    if (frame.width != session.src_w || frame.height != session.src_h)
                        && let Err(reason) = recreate_session(
                            device,
                            context,
                            adapter_luid,
                            gdi_name,
                            cfg,
                            backend.name(),
                            frame.width,
                            frame.height,
                            session,
                            ring,
                            stop,
                            status,
                        )
                    {
                        drop(frame);
                        backend.release_active_frame();
                        return Some(ResetReason::Capture(reason));
                    }

                    let pts = clock::now();
                    match convert_and_encode_frame(
                        backend,
                        session,
                        frame,
                        pts,
                        frame_interval,
                        ring,
                        fps,
                        gop_seconds,
                        stop,
                    ) {
                        Ok(true) => {
                            last_encode_pts = pts;
                            has_encoded = true;
                            fps_encoded_count = fps_encoded_count.saturating_add(1);
                        }
                        Ok(false) => {}
                        Err(reason) => return Some(reason),
                    }
                }
                CaptureEvent::Timeout => {
                    // On cold start, if a frame was already converted to NV12 (e.g. first encode
                    // timed out before the MFT requested input), prime the encoder cleanly once
                    // ready. Once primed, keepalive re-encodes once per second on a static desktop
                    // (intentionally excluded from `fps_encoded_count` so static desktop shows 0 fps).
                    if !has_encoded {
                        if session.converter.last_nv12().is_some() {
                            let pts = clock::now();
                            match encode_keepalive_frame(
                                session,
                                pts,
                                frame_interval,
                                ring,
                                fps,
                                gop_seconds,
                                stop,
                            ) {
                                Ok(true) => {
                                    last_encode_pts = pts;
                                    has_encoded = true;
                                }
                                Ok(false) => {}
                                Err(e) => {
                                    return Some(ResetReason::EncodeOrConvert {
                                        message: format!("Keepalive encode failed: {e}"),
                                        hr: e.code(),
                                    });
                                }
                            }
                        }
                    } else if (clock::now() - last_encode_pts) >= keepalive_interval {
                        let pts = clock::now();
                        match encode_keepalive_frame(
                            session,
                            pts,
                            keepalive_interval,
                            ring,
                            fps,
                            gop_seconds,
                            stop,
                        ) {
                            Ok(true) => {
                                last_encode_pts = pts;
                            }
                            Ok(false) => {}
                            Err(e) => {
                                return Some(ResetReason::EncodeOrConvert {
                                    message: format!("Keepalive encode failed: {e}"),
                                    hr: e.code(),
                                });
                            }
                        }
                    }
                }
                CaptureEvent::NeedReset(reason) => return Some(ResetReason::Capture(reason)),
            }
        } else {
            // Constant frame rate mode using high-resolution waitable timer.
            let now = clock::now();
            if now < next_cfr_tick {
                sleep_100ns_with_timer(next_cfr_tick - now, timer, stop);
                if stop.load(Ordering::Relaxed) {
                    break;
                }
            }

            let poll_ms = if has_encoded { 0 } else { 50 };
            let ev = backend.acquire(poll_ms);
            if backend.take_textures_invalidated() {
                session.converter.clear_input_view_cache();
            }

            match ev {
                CaptureEvent::Frame(frame) => {
                    if (frame.width != session.src_w || frame.height != session.src_h)
                        && let Err(reason) = recreate_session(
                            device,
                            context,
                            adapter_luid,
                            gdi_name,
                            cfg,
                            backend.name(),
                            frame.width,
                            frame.height,
                            session,
                            ring,
                            stop,
                            status,
                        )
                    {
                        drop(frame);
                        backend.release_active_frame();
                        return Some(ResetReason::Capture(reason));
                    }

                    let pts = clock::now();
                    match convert_and_encode_frame(
                        backend,
                        session,
                        frame,
                        pts,
                        frame_interval,
                        ring,
                        fps,
                        gop_seconds,
                        stop,
                    ) {
                        Ok(true) => {
                            last_encode_pts = pts;
                            has_encoded = true;
                            fps_encoded_count = fps_encoded_count.saturating_add(1);
                        }
                        Ok(false) => {}
                        Err(reason) => return Some(reason),
                    }
                }
                CaptureEvent::Timeout => {
                    if !has_encoded {
                        if session.converter.last_nv12().is_some() {
                            let pts = clock::now();
                            match encode_keepalive_frame(
                                session,
                                pts,
                                frame_interval,
                                ring,
                                fps,
                                gop_seconds,
                                stop,
                            ) {
                                Ok(true) => {
                                    last_encode_pts = pts;
                                    has_encoded = true;
                                    fps_encoded_count = fps_encoded_count.saturating_add(1);
                                }
                                Ok(false) => {}
                                Err(e) => {
                                    return Some(ResetReason::EncodeOrConvert {
                                        message: format!("CFR repeat encode failed: {e}"),
                                        hr: e.code(),
                                    });
                                }
                            }
                        }
                    } else {
                        let pts = clock::now();
                        match encode_keepalive_frame(
                            session,
                            pts,
                            frame_interval,
                            ring,
                            fps,
                            gop_seconds,
                            stop,
                        ) {
                            Ok(true) => {
                                last_encode_pts = pts;
                                fps_encoded_count = fps_encoded_count.saturating_add(1);
                            }
                            Ok(false) => {}
                            Err(e) => {
                                return Some(ResetReason::EncodeOrConvert {
                                    message: format!("CFR repeat encode failed: {e}"),
                                    hr: e.code(),
                                });
                            }
                        }
                    }
                }
                CaptureEvent::NeedReset(reason) => return Some(ResetReason::Capture(reason)),
            }

            if has_encoded {
                next_cfr_tick += frame_interval;
                let after = clock::now();
                if after - next_cfr_tick > frame_interval * 2 {
                    next_cfr_tick = after;
                }
            } else {
                next_cfr_tick = clock::now();
            }
        }

        let elapsed = fps_window_start.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let actual_fps = (fps_encoded_count as f64 / elapsed.as_secs_f64()).round() as u32;
            if actual_fps != last_reported_fps {
                if let Ok(mut guard) = status.lock() {
                    guard.actual_fps = actual_fps;
                }
                last_reported_fps = actual_fps;
            }
            fps_encoded_count = 0;
            fps_window_start = Instant::now();
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
fn recreate_session(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    adapter_luid: LUID,
    gdi_name: &[u16; 32],
    cfg: &VideoCaptureConfig,
    backend_name: &str,
    new_w: u32,
    new_h: u32,
    session: &mut EncodeSession,
    ring: &Arc<Mutex<RingBuffer>>,
    stop: &AtomicBool,
    status: &Arc<Mutex<PipelineStatus>>,
) -> std::result::Result<(), String> {
    let (new_dst_w, new_dst_h) = resolve_output_size(cfg, gdi_name, new_w, new_h);
    if new_dst_w == session.converter.dst_w && new_dst_h == session.converter.dst_h {
        log_info!(
            "Source resolution changed ({}x{} -> {}x{}) with unchanged output {}x{}; recreating converter only (encoder & replay buffer preserved)",
            session.src_w,
            session.src_h,
            new_w,
            new_h,
            new_dst_w,
            new_dst_h
        );
        let new_converter = VideoProcessorConverter::new(
            device,
            context,
            new_w,
            new_h,
            new_dst_w,
            new_dst_h,
            cfg.fps,
            session.encoder.is_ten_bit(),
        )
        .map_err(|e| format!("Failed to recreate converter for {new_w}x{new_h}: {e}"))?;
        session.converter = new_converter;
        session.encoder.clear_input_sample_cache();
        session.src_w = new_w;
        session.src_h = new_h;
        return Ok(());
    }

    log_info!(
        "Resolution changed ({}x{} -> {}x{}, output {}x{} -> {}x{}); recreating converter and encoder",
        session.src_w,
        session.src_h,
        new_w,
        new_h,
        session.converter.dst_w,
        session.converter.dst_h,
        new_dst_w,
        new_dst_h
    );
    session.drain_into(ring, stop);
    let mut new_session =
        EncodeSession::new(device, context, adapter_luid, gdi_name, cfg, new_w, new_h)
            .map_err(|e| format!("Failed to recreate encoder for {new_w}x{new_h}: {e}"))?;
    new_session.publish_format(ring, cfg.fps.max(1));
    update_status(
        status,
        true,
        backend_name,
        new_session.encoder.name(),
        Some(new_session.encoder.codec()),
        new_session.encoder.is_ten_bit(),
        format_active_status(
            new_session.converter.dst_w,
            new_session.converter.dst_h,
            cfg.fps,
            new_session.encoder.codec(),
            new_session.encoder.is_ten_bit(),
            backend_name,
        ),
    );
    *session = new_session;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn convert_and_encode_frame(
    backend: &mut CaptureBackend,
    session: &mut EncodeSession,
    frame: CapturedFrame,
    pts_100ns: i64,
    duration_100ns: i64,
    ring: &Arc<Mutex<RingBuffer>>,
    fps: u32,
    gop_seconds: u32,
    stop: &AtomicBool,
) -> std::result::Result<bool, ResetReason> {
    // Convert on GPU via `VideoProcessorBlt`, then immediately release the acquired
    // DXGI texture + `ReleaseFrame()` (or WGC pool frame) BEFORE invoking the encoder.
    let conv_res = frame.convert_and_release(&mut session.converter);
    backend.release_active_frame();
    let nv12 = conv_res.map_err(|e| ResetReason::EncodeOrConvert {
        message: format!("VideoProcessorBlt failed: {e}"),
        hr: e.code(),
    })?;
    session
        .encode_nv12_into_ring(&nv12, pts_100ns, duration_100ns, ring, fps, gop_seconds, stop)
        .map_err(|e| ResetReason::EncodeOrConvert {
            message: format!("Encode failed: {e}"),
            hr: e.code(),
        })
}

fn encode_keepalive_frame(
    session: &mut EncodeSession,
    pts_100ns: i64,
    duration_100ns: i64,
    ring: &Arc<Mutex<RingBuffer>>,
    fps: u32,
    gop_seconds: u32,
    stop: &AtomicBool,
) -> Result<bool> {
    let Some(last_nv12) = session.converter.last_nv12().cloned() else {
        return Ok(false);
    };
    session.encode_nv12_into_ring(
        &last_nv12,
        pts_100ns,
        duration_100ns,
        ring,
        fps,
        gop_seconds,
        stop,
    )
}

/// Extract compact codec configuration parameter sets from a keyframe payload when the
/// hardware MFT did not populate `MF_MT_MPEG_SEQUENCE_HEADER`:
/// - H.264: Annex-B SPS (7) + PPS (8)
/// - HEVC: Annex-B VPS (32) + SPS (33) + PPS (34)
/// - AV1: Sequence Header OBU (type 1)
fn extract_keyframe_extradata(codec: VideoCodec, data: &[u8]) -> Vec<u8> {
    match codec {
        VideoCodec::H264 => {
            let mut out = Vec::new();
            for nal in crate::nal::split_annex_b(data) {
                if !nal.is_empty() && matches!(nal[0] & 0x1F, 7 | 8) {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(nal);
                }
            }
            out
        }
        VideoCodec::Hevc => {
            let mut out = Vec::new();
            for nal in crate::nal::split_annex_b(data) {
                if nal.len() >= 2 && matches!((nal[0] >> 1) & 0x3F, 32..=34) {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(nal);
                }
            }
            out
        }
        VideoCodec::Av1 => extract_av1_sequence_header_obu(data).unwrap_or_default(),
    }
}

fn extract_av1_sequence_header_obu(data: &[u8]) -> Option<Vec<u8>> {
    let mut pos = 0usize;
    while pos < data.len() {
        let start = pos;
        let header = data[pos];
        pos += 1;
        if (header & 0x80) != 0 {
            return None;
        }
        let obu_type = (header >> 3) & 0x0F;
        let has_extension = (header & 0x04) != 0;
        let has_size_field = (header & 0x02) != 0;

        if has_extension {
            if pos >= data.len() {
                return None;
            }
            pos += 1;
        }

        let end = if has_size_field {
            let (payload_len, leb_bytes) = read_uleb128(&data[pos..])?;
            pos += leb_bytes;
            let end = pos.checked_add(payload_len)?;
            if end > data.len() {
                return None;
            }
            end
        } else {
            data.len()
        };

        if obu_type == 1 && (has_size_field || end - start <= 1024) {
            return Some(data[start..end].to_vec());
        }
        pos = end;
    }
    None
}

fn read_uleb128(data: &[u8]) -> Option<(usize, usize)> {
    let mut val = 0u64;
    for (i, &b) in data.iter().take(8).enumerate() {
        val |= u64::from(b & 0x7F) << (i * 7);
        if (b & 0x80) == 0 {
            return usize::try_from(val).ok().map(|v| (v, i + 1));
        }
    }
    None
}

fn select_target(
    targets: &[OutputTarget],
    follow_primary: bool,
    requested: usize,
) -> &OutputTarget {
    if !follow_primary
        && let Some(t) = targets.get(requested)
    {
        return t;
    }
    targets
        .iter()
        .find(|t| t.info.primary)
        .unwrap_or(&targets[0])
}

fn sleep_100ns_with_timer(duration_100ns: i64, timer: Option<&HighResTimer>, stop: &AtomicBool) {
    if duration_100ns <= 0 {
        return;
    }
    if let Some(t) = timer {
        t.sleep_100ns(duration_100ns, stop);
    } else {
        let ms = (duration_100ns / MILLISECOND).max(1) as u64;
        sleep_interruptible(ms, stop);
    }
}

fn sleep_interruptible(mut total_ms: u64, stop: &AtomicBool) {
    while total_ms > 0 && !stop.load(Ordering::Relaxed) {
        let step = total_ms.min(50);
        thread::sleep(Duration::from_millis(step));
        total_ms -= step;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_output_size_clamps_even_preserves_aspect_and_never_upscales() {
        // target_height == 0 uses source dimensions clamped to even.
        assert_eq!(compute_output_size(1920, 1080, 0), (1920, 1080));
        assert_eq!(compute_output_size(1921, 1081, 0), (1920, 1080));

        // target_height >= src_h never upscales.
        assert_eq!(compute_output_size(1920, 1080, 1080), (1920, 1080));
        assert_eq!(compute_output_size(1920, 1080, 1440), (1920, 1080));
        assert_eq!(compute_output_size(1921, 1081, 1440), (1920, 1080));

        // Downscaling preserves aspect ratio and clamps both dims even.
        assert_eq!(compute_output_size(1920, 1080, 720), (1280, 720));
        assert_eq!(compute_output_size(2560, 1440, 721), (1280, 720));
        assert_eq!(compute_output_size(3440, 1440, 1080), (2580, 1080));
        // Odd source width with odd target height rounds down to even on both axes.
        assert_eq!(compute_output_size(1366, 768, 721), (1280, 720));

        // Minimum output dimensions are clamped to (2, 2).
        assert_eq!(compute_output_size(1, 1, 0), (2, 2));
        assert_eq!(compute_output_size(1000, 3000, 1), (2, 2));
    }

    #[test]
    fn compute_cursor_box_clamps_edges_and_rejects_offscreen_or_zero() {
        // Zero cursor or screen dimensions return None.
        assert!(compute_cursor_box(10, 10, 0, 32, 1920, 1080).is_none());
        assert!(compute_cursor_box(10, 10, 32, 0, 1920, 1080).is_none());
        assert!(compute_cursor_box(10, 10, 32, 32, 0, 1080).is_none());
        assert!(compute_cursor_box(10, 10, 32, 32, 1920, 0).is_none());

        // Fully offscreen on all 4 sides -> None.
        assert!(compute_cursor_box(-32, 100, 32, 32, 1920, 1080).is_none());
        assert!(compute_cursor_box(100, -32, 32, 32, 1920, 1080).is_none());
        assert!(compute_cursor_box(1920, 100, 32, 32, 1920, 1080).is_none());
        assert!(compute_cursor_box(100, 1080, 32, 32, 1920, 1080).is_none());

        // Negative top-left coordinates clamp to (0, 0).
        let tl = compute_cursor_box(-10, -5, 32, 32, 1920, 1080).expect("top-left visible");
        assert_eq!(tl.left, 0);
        assert_eq!(tl.top, 0);
        assert_eq!(tl.right, 22);
        assert_eq!(tl.bottom, 27);
        assert_eq!(tl.front, 0);
        assert_eq!(tl.back, 1);

        // Bottom-right clamping against screen bounds.
        let br = compute_cursor_box(1900, 1060, 32, 32, 1920, 1080).expect("bottom-right visible");
        assert_eq!(br.left, 1900);
        assert_eq!(br.top, 1060);
        assert_eq!(br.right, 1920);
        assert_eq!(br.bottom, 1080);
    }

    #[test]
    fn blend_cursor_patch_color_masked_monochrome_and_oob_safety() {
        // 1. COLOR mode: alpha=0 (transparent), alpha=255 (opaque), alpha=128 (blended), plus pitch & OOB.
        let mut dst = vec![
            100, 100, 100, 255, // (0,0): will get alpha=0 -> unchanged
            100, 100, 100, 255, // (1,0): will get alpha=255 -> opaque
            100, 150, 200, 255, // (0,1): will get alpha=128 -> blended
            10, 20, 30, 255, // (1,1): OOB in truncated shape_buf -> unchanged
        ];
        // Source is 3x3 with pitch = 16 (extra 4-byte padding per row), cropped at off_x=1, off_y=1.
        // Only supply enough bytes through row 2 col 1 (truncating row 2 col 2 -> (1,1) in dst).
        let mut shape_color = vec![0u8; 16 * 2 + 8];
        // row 1, col 1 (dst 0,0): alpha=0
        shape_color[16 + 4..16 + 8].copy_from_slice(&[10, 20, 30, 0]);
        // row 1, col 2 (dst 1,0): alpha=255
        shape_color[16 + 8..16 + 12].copy_from_slice(&[11, 22, 33, 255]);
        // row 2, col 1 (dst 0,1): alpha=128
        shape_color[32 + 4..32 + 8].copy_from_slice(&[200, 50, 100, 128]);
        // row 2, col 2 (dst 1,1): intentionally truncated/OOB!
        blend_cursor_patch(
            &mut dst,
            2,
            2,
            1,
            1,
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0,
            16,
            3,
            &shape_color,
        );
        assert_eq!(&dst[0..4], &[100, 100, 100, 255]);
        assert_eq!(&dst[4..8], &[11, 22, 33, 255]);
        assert_eq!(
            &dst[8..12],
            &[
                ((200 * 128 + 100 * 127 + 127) / 255) as u8,
                ((50 * 128 + 150 * 127 + 127) / 255) as u8,
                ((100 * 128 + 200 * 127 + 127) / 255) as u8,
                255,
            ]
        );
        assert_eq!(&dst[12..16], &[10, 20, 30, 255]);

        // 2. MASKED_COLOR mode: mask=0 replaces RGB, mask!=0 XORs RGB, truncated pixel safe.
        let mut dst_masked = vec![
            0x12, 0x34, 0x56, 0xFF, // (0,0) replace
            0x0F, 0xF0, 0xAA, 0xFF, // (1,0) XOR
            0x77, 0x88, 0x99, 0xFF, // (0,1) truncated OOB
            0x00, 0x00, 0x00, 0xFF, // (1,1) truncated OOB
        ];
        let shape_masked = [
            0xAA, 0xBB, 0xCC, 0x00, // mask=0 -> replace with AA BB CC
            0xFF, 0x0F, 0x55, 0xFF, // mask=FF -> XOR with 0F,F0,AA => F0,FF,FF
        ];
        blend_cursor_patch(
            &mut dst_masked,
            2,
            2,
            0,
            0,
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0,
            8,
            2,
            &shape_masked,
        );
        assert_eq!(&dst_masked[0..4], &[0xAA, 0xBB, 0xCC, 0xFF]);
        assert_eq!(&dst_masked[4..8], &[0xF0, 0xFF, 0xFF, 0xFF]);
        assert_eq!(&dst_masked[8..12], &[0x77, 0x88, 0x99, 0xFF]);

        // 3. MONOCHROME mode: all 4 states (0,0)=black, (0,1)=white, (1,1)=invert, (1,0)=transparent.
        let mut dst_mono = vec![
            40, 50, 60, 255, // x=0: (and=0, xor=0) -> 0,0,0
            40, 50, 60, 255, // x=1: (and=0, xor=1) -> 255,255,255
            40, 50, 60, 255, // x=2: (and=1, xor=1) -> 215,205,195
            40, 50, 60, 255, // x=3: (and=1, xor=0) -> unchanged (40,50,60)
        ];
        // Bit order is MSB first: x=0 is bit 7 (0x80), x=1 is bit 6 (0x40), x=2 is bit 5 (0x20), x=3 is bit 4 (0x10).
        // AND: x=0:0, x=1:0, x=2:1, x=3:1 => 0b0011_0000 = 0x30
        // XOR: x=0:0, x=1:1, x=2:1, x=3:0 => 0b0110_0000 = 0x60
        let mono_shape = [0x30u8, 0x60u8];
        blend_cursor_patch(
            &mut dst_mono,
            4,
            1,
            0,
            0,
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0,
            1,
            1,
            &mono_shape,
        );
        assert_eq!(
            dst_mono,
            vec![
                0, 0, 0, 255, // black
                255, 255, 255, 255, // white
                215, 205, 195, 255, // inverted
                40, 50, 60, 255, // transparent
            ]
        );

        // Truncated monochrome buffer does not panic and leaves pixels untouched.
        let before = dst_mono.clone();
        blend_cursor_patch(
            &mut dst_mono,
            4,
            1,
            0,
            0,
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0,
            1,
            1,
            &[0x00], // missing XOR plane
        );
        assert_eq!(dst_mono, before);
    }

    #[test]
    fn extract_keyframe_extradata_av1_seq_obu_and_read_uleb128() {
        // read_uleb128: valid single/multi-byte & malformed cases.
        assert_eq!(read_uleb128(&[]), None);
        assert_eq!(read_uleb128(&[0x00]), Some((0, 1)));
        assert_eq!(read_uleb128(&[0x7F]), Some((127, 1)));
        assert_eq!(read_uleb128(&[0x80, 0x01]), Some((128, 2)));
        assert_eq!(read_uleb128(&[0xE5, 0x8E, 0x26]), Some((624_485, 3)));
        assert_eq!(read_uleb128(&[0x80; 8]), None);

        // H.264 extradata extracts SPS (7) + PPS (8) and strips AUD (9) & IDR (5).
        let h264_au = [
            0, 0, 0, 1, 0x09, 0x10, // AUD
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, // SPS
            0, 0, 1, 0x68, 0xEB, 0xE3, // PPS
            0, 0, 0, 1, 0x65, 0x88, 0x84, // IDR
        ];
        assert_eq!(
            extract_keyframe_extradata(VideoCodec::H264, &h264_au),
            vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0, 0, 0, 1, 0x68, 0xEB, 0xE3]
        );
        assert!(extract_keyframe_extradata(VideoCodec::H264, &[0, 0, 1, 0x41, 0x9A]).is_empty());

        // HEVC extradata extracts VPS (32), SPS (33), PPS (34) and ignores 1-byte NALs/slices.
        let hevc_au = [
            0, 0, 1, 32 << 1, // 1-byte truncated VPS -> ignored
            0, 0, 0, 1, 32 << 1, 0x01, 0x0C, // VPS
            0, 0, 1, 33 << 1, 0x01, 0xAA, 0xBB, // SPS
            0, 0, 1, 34 << 1, 0x01, 0xCC, // PPS
            0, 0, 0, 1, 19 << 1, 0x01, 0xFF, // IDR
        ];
        assert_eq!(
            extract_keyframe_extradata(VideoCodec::Hevc, &hevc_au),
            vec![
                0, 0, 0, 1, 32 << 1, 0x01, 0x0C,
                0, 0, 0, 1, 33 << 1, 0x01, 0xAA, 0xBB,
                0, 0, 0, 1, 34 << 1, 0x01, 0xCC,
            ]
        );

        // AV1 Sequence Header OBU extraction (valid with TD + extension + size, unsized, and malformed).
        let td = [0x12u8, 0x00]; // TD, has_size=1, size=0
        let seq = [0x0Eu8, 0x55, 0x03, 0x01, 0x02, 0x03]; // type=1, ext=1, has_size=1, payload=3 bytes
        let frame = [0x32u8, 0x02, 0x00, 0xFF];
        let mut av1_au = Vec::new();
        av1_au.extend_from_slice(&td);
        av1_au.extend_from_slice(&seq);
        av1_au.extend_from_slice(&frame);
        assert_eq!(
            extract_av1_sequence_header_obu(&av1_au),
            Some(seq.to_vec())
        );
        assert_eq!(
            extract_keyframe_extradata(VideoCodec::Av1, &av1_au),
            seq.to_vec()
        );

        // Un-sized Sequence Header OBU <= 1024 bytes succeeds; > 1024 bytes is rejected.
        let unsized_seq = [0x08u8, 0x11, 0x22, 0x33];
        assert_eq!(
            extract_av1_sequence_header_obu(&unsized_seq),
            Some(unsized_seq.to_vec())
        );
        let mut oversized_unsized = vec![0x08u8];
        oversized_unsized.resize(1025, 0xAA);
        assert_eq!(extract_av1_sequence_header_obu(&oversized_unsized), None);

        // Malformed AV1 bitstreams return None / empty extradata.
        assert_eq!(extract_av1_sequence_header_obu(&[0x8A, 0x01, 0x00]), None); // forbidden bit set
        assert_eq!(extract_av1_sequence_header_obu(&[0x0C]), None); // missing extension byte
        assert_eq!(extract_av1_sequence_header_obu(&[0x0A, 0x10, 0x00]), None); // size exceeds len
        assert_eq!(extract_av1_sequence_header_obu(&frame), None); // no seq header
        assert!(extract_keyframe_extradata(VideoCodec::Av1, &[0x8A, 0x01, 0x00]).is_empty());
    }
}
