//! Windows GPU screen capture (WGC primary, DXGI Desktop Duplication fallback),
//! zero-shader GPU BGRA->NV12 color conversion & scaling via `ID3D11VideoProcessor`,
//! VFR idle frame skipping, and hardware video encoding loop.

use std::ffi::c_void;
use std::mem::{ManuallyDrop, size_of};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{
    CloseHandle, E_FAIL, HANDLE, HMODULE, LUID, POINT, RECT, TRUE, WAIT_OBJECT_0,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
    IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, INFINITE,
    SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows::core::{Error, IInspectable, Interface, PCWSTR, Result};

use crate::clock::{self, MILLISECOND, SECOND};
use crate::config::CaptureBackendPref;
use crate::cursor_gpu::GpuCursorOverlay;
use crate::encoder::{EncoderParams, HardwareEncoder};
use crate::log_info;
use crate::ring::RingBuffer;
use crate::types::{MonitorInfo, PipelineStatus, VideoCaptureConfig, VideoFormat};

const NV12_POOL_SIZE: usize = 3;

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

/// Hardware fixed-function BGRA -> NV12 converter & scaler via `ID3D11VideoProcessor`.
/// Uses zero 3D shaders and keeps all pixel data 100% on GPU.
struct VideoProcessorConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    nv12_pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    fallback_bgra: Option<ID3D11Texture2D>,
    next_slot: usize,
    last_slot: Option<usize>,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
}

impl VideoProcessorConverter {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_w: u32,
        src_h: u32,
        target_height: u32,
        fps: u32,
    ) -> Result<Self> {
        let (dst_w, dst_h) = compute_output_size(src_w, src_h, target_height);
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
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0)? };

        // Configure progressive stream, BT.709 color space, and exact source/dest rects.
        // D3D11_VIDEO_PROCESSOR_COLOR_SPACE bitfield layout:
        //   bit 0     : Usage (0 = playback)
        //   bit 1     : RGB_Range (0 = 0-255 full range, 1 = 16-235)
        //   bit 2     : YCbCr_Matrix (0 = BT.601, 1 = BT.709)
        //   bit 3     : YCbCr_xvYCC (0 = conventional)
        //   bits 4..5 : Nominal_Range (1 = 16-235 studio, 2 = 0-255 full)
        let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: (1 << 2) | (2 << 4), // Full-range RGB input with BT.709 matrix
        };
        let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: (1 << 2) | (1 << 4), // BT.709 limited-range NV12 output (standard MP4)
        };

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
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
        }

        // Allocate a small pool of NV12 textures so the async hardware encoder can read the
        // previous frame while VideoProcessorBlt writes the next one without stalling the GPU.
        let nv12_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_w,
            Height: dst_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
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
        for _ in 0..NV12_POOL_SIZE {
            let mut tex_opt: Option<ID3D11Texture2D> = None;
            unsafe { device.CreateTexture2D(&nv12_desc, None, Some(&mut tex_opt))? };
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
            fallback_bgra: None,
            next_slot: 0,
            last_slot: None,
            src_w,
            src_h,
            dst_w,
            dst_h,
        })
    }

    fn convert(&mut self, src_bgra: &ID3D11Texture2D) -> Result<&ID3D11Texture2D> {
        let vpiv = self.create_input_view(src_bgra)?;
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

    fn create_input_view(
        &mut self,
        src_bgra: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView> {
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
        {
            if let Some(vpiv) = vpiv_opt {
                return Ok(vpiv);
            }
        }

        // Driver rejected VPIV directly on the captured texture (rare): copy once on GPU.
        if self.fallback_bgra.is_none() {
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
            self.fallback_bgra = tex_opt;
        }

        let copy_tex = self
            .fallback_bgra
            .as_ref()
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;
        let copy_res: ID3D11Resource = copy_tex.cast()?;
        unsafe {
            self.context.CopyResource(&copy_res, &src_res);
            self.video_device.CreateVideoProcessorInputView(
                &copy_res,
                &self.enumerator,
                &vpiv_desc,
                Some(&mut vpiv_opt),
            )?;
        }
        vpiv_opt.ok_or_else(|| Error::from_hresult(E_FAIL))
    }
}

/// Unified event produced by either capture backend.
enum CaptureEvent {
    Frame {
        tex: ID3D11Texture2D,
        width: u32,
        height: u32,
    },
    Timeout,
    NeedReset(String),
}

/// Primary Windows 11 / Win10 21H2+ capture backend using `Windows.Graphics.Capture`.
struct WgcBackend {
    winrt_device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_event: Arc<OwnedHandle>,
    item_closed: Arc<AtomicBool>,
    pool_size: SizeInt32,
    active_frame: Option<Direct3D11CaptureFrame>,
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

        session.StartCapture()?;

        Ok(Self {
            winrt_device,
            _item: item,
            frame_pool,
            session,
            frame_event,
            item_closed,
            pool_size: size,
            active_frame: None,
        })
    }

    fn initial_size(&self) -> (u32, u32) {
        (self.pool_size.Width as u32, self.pool_size.Height as u32)
    }

    fn acquire(&mut self, timeout_ms: u32) -> CaptureEvent {
        // Return the previous frame to the 2-buffer pool before pulling the next one.
        self.release_active_frame();

        if self.item_closed.load(Ordering::Acquire) {
            return CaptureEvent::NeedReset("WGC capture item closed".to_string());
        }

        if let Some(ev) = self.drain_latest_frame() {
            return ev;
        }

        if timeout_ms == 0 {
            return CaptureEvent::Timeout;
        }

        let wait = unsafe { WaitForSingleObject(self.frame_event.raw(), timeout_ms) };
        if self.item_closed.load(Ordering::Acquire) {
            return CaptureEvent::NeedReset("WGC capture item closed".to_string());
        }
        if wait != WAIT_OBJECT_0 {
            return CaptureEvent::Timeout;
        }

        self.drain_latest_frame().unwrap_or(CaptureEvent::Timeout)
    }

    /// Non-blocking check for a newer queued frame without releasing `active_frame` unless
    /// a replacement frame is actually available.
    fn try_acquire_newer(&mut self) -> Option<CaptureEvent> {
        if self.item_closed.load(Ordering::Acquire) {
            return Some(CaptureEvent::NeedReset(
                "WGC capture item closed".to_string(),
            ));
        }
        let first = self.frame_pool.TryGetNextFrame().ok()?;
        let mut latest = first;
        while let Ok(frame) = self.frame_pool.TryGetNextFrame() {
            let _ = latest.Close();
            latest = frame;
        }
        self.release_active_frame();
        self.finish_frame(latest)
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
        Some(CaptureEvent::Frame { tex, width, height })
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

/// Fallback capture backend using DXGI Desktop Duplication (`IDXGIOutputDuplication`).
struct DxgiBackend {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    width: u32,
    height: u32,
    capture_cursor: bool,
    desktop_bgra: Option<ID3D11Texture2D>,
    composited_bgra: Option<ID3D11Texture2D>,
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
            desktop_bgra: None,
            composited_bgra: None,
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
        })
    }

    fn initial_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn acquire(&mut self, timeout_ms: u32) -> CaptureEvent {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource_opt: Option<IDXGIResource> = None;

        let res = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource_opt)
        };

        match res {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return CaptureEvent::Timeout,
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

        let release_guard = DuplFrameGuard(self.duplication.clone());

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
                if unsafe {
                    self.duplication.GetFramePointerShape(
                        frame_info.PointerShapeBufferSize,
                        self.cursor_shape_buf.as_mut_ptr().cast::<c_void>(),
                        &mut required,
                        &mut shape_info,
                    )
                }
                .is_ok()
                {
                    self.cursor_shape_buf.truncate(required as usize);
                    self.cursor_shape_info = shape_info;
                    self.has_cursor_shape = true;
                    if let Some(gpu) = self.gpu_cursor.as_mut() {
                        if let Err(e) = gpu.upload_shape(&self.cursor_shape_info, &self.cursor_shape_buf) {
                            log_info!("GPU cursor upload failed ({e})");
                        }
                    }
                }
            }
        }

        if desktop_updated {
            if let Some(res) = resource_opt {
                if let Ok(tex) = res.cast::<ID3D11Texture2D>() {
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { tex.GetDesc(&mut desc) };
                    if desc.Width != self.width || desc.Height != self.height {
                        self.width = desc.Width;
                        self.height = desc.Height;
                        self.desktop_bgra = None;
                        self.composited_bgra = None;
                        if let Some(gpu) = self.gpu_cursor.as_mut() {
                            gpu.invalidate_surface_views();
                        }
                    }
                    if let Err(e) = self.copy_to_desktop_cache(&tex) {
                        return CaptureEvent::NeedReset(format!(
                            "DXGI desktop copy failed: {e}"
                        ));
                    }
                }
            }
        }

        // Release the DXGI acquired frame immediately after copying out of it.
        drop(release_guard);

        if !desktop_updated && !(self.capture_cursor && mouse_updated) {
            return CaptureEvent::Timeout;
        }

        let Some(desktop_tex) = self.desktop_bgra.clone() else {
            return CaptureEvent::Timeout;
        };

        if self.capture_cursor && self.cursor_visible && self.has_cursor_shape {
            match self.composite_cursor() {
                Ok(tex) => CaptureEvent::Frame {
                    tex,
                    width: self.width,
                    height: self.height,
                },
                Err(_) => CaptureEvent::Frame {
                    tex: desktop_tex,
                    width: self.width,
                    height: self.height,
                },
            }
        } else {
            CaptureEvent::Frame {
                tex: desktop_tex,
                width: self.width,
                height: self.height,
            }
        }
    }

    fn copy_to_desktop_cache(&mut self, src: &ID3D11Texture2D) -> Result<()> {
        if self.desktop_bgra.is_none() {
            self.desktop_bgra = Some(create_bgra_texture(&self.device, self.width, self.height)?);
        }
        let dst = self
            .desktop_bgra
            .as_ref()
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;
        let dst_res: ID3D11Resource = dst.cast()?;
        let src_res: ID3D11Resource = src.cast()?;
        unsafe {
            self.context.CopyResource(&dst_res, &src_res);
        }
        Ok(())
    }

    /// Composite the hardware cursor onto a GPU copy of the desktop by reading/updating
    /// ONLY the tiny cursor bounding box (typically 32x32) with zero HLSL shaders.
    fn composite_cursor(&mut self) -> Result<ID3D11Texture2D> {
        let desktop = self
            .desktop_bgra
            .as_ref()
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;

        if self.composited_bgra.is_none() {
            self.composited_bgra =
                Some(create_bgra_texture(&self.device, self.width, self.height)?);
        }
        let composited = self
            .composited_bgra
            .as_ref()
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;

        let comp_res: ID3D11Resource = composited.cast()?;
        let desk_res: ID3D11Resource = desktop.cast()?;
        unsafe {
            self.context.CopyResource(&comp_res, &desk_res);
        }

        // Fast path: 100% GPU quad shader (zero CPU readback, zero Map(READ) stall).
        if let Some(gpu) = self.gpu_cursor.as_mut() {
            gpu.draw(
                desktop,
                composited,
                self.width,
                self.height,
                self.cursor_pos.x,
                self.cursor_pos.y,
            )?;
            return Ok(composited.clone());
        }

        let shape_type = self.cursor_shape_info.Type as i32;
        let shape_w = self.cursor_shape_info.Width;
        let shape_h = if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 {
            self.cursor_shape_info.Height / 2
        } else {
            self.cursor_shape_info.Height
        };

        if shape_w == 0 || shape_h == 0 {
            return Ok(composited.clone());
        }

        let left = self.cursor_pos.x;
        let top = self.cursor_pos.y;
        let x0 = left.max(0);
        let y0 = top.max(0);
        let x1 = (left + shape_w as i32).min(self.width as i32);
        let y1 = (top + shape_h as i32).min(self.height as i32);
        if x1 <= x0 || y1 <= y0 {
            return Ok(composited.clone());
        }

        let rw = (x1 - x0) as u32;
        let rh = (y1 - y0) as u32;
        let src_off_x = (x0 - left) as u32;
        let src_off_y = (y0 - top) as u32;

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

        let src_box = D3D11_BOX {
            left: x0 as u32,
            top: y0 as u32,
            front: 0,
            right: x1 as u32,
            bottom: y1 as u32,
            back: 1,
        };
        unsafe {
            self.context.CopySubresourceRegion(
                &staging_res,
                0,
                0,
                0,
                0,
                &desk_res,
                0,
                Some(&src_box),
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
            shape_h,
            &self.cursor_shape_buf,
        );

        unsafe {
            self.context.UpdateSubresource(
                &comp_res,
                0,
                Some(&src_box),
                self.patch_rgba.as_ptr().cast::<c_void>(),
                rw * 4,
                0,
            );
        }

        Ok(composited.clone())
    }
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
    Dxgi(DxgiBackend),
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
                    Ok(dxgi) => Ok(Self::Dxgi(dxgi)),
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
            CaptureBackendPref::Dxgi => Ok(Self::Dxgi(DxgiBackend::new(
                device,
                context,
                &target.output,
                capture_cursor,
            )?)),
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

    fn try_acquire_newer(&mut self) -> Option<CaptureEvent> {
        match self {
            Self::Wgc(w) => w.try_acquire_newer(),
            Self::Dxgi(d) => match d.acquire(0) {
                CaptureEvent::Timeout => None,
                other => Some(other),
            },
        }
    }
}

/// Active GPU conversion + hardware encoding state tied to a concrete source resolution.
struct EncodeSession {
    converter: VideoProcessorConverter,
    encoder: HardwareEncoder,
    src_w: u32,
    src_h: u32,
    last_extradata_len: usize,
}

impl EncodeSession {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        adapter_luid: LUID,
        cfg: &VideoCaptureConfig,
        src_w: u32,
        src_h: u32,
    ) -> Result<Self> {
        let converter =
            VideoProcessorConverter::new(device, context, src_w, src_h, cfg.height, cfg.fps)?;
        let params = EncoderParams {
            width: converter.dst_w,
            height: converter.dst_h,
            fps: cfg.fps.max(1),
            codec: cfg.codec,
            rate_control: cfg.rate_control,
            bitrate_bps: cfg.bitrate_bps,
            quality_preset: cfg.quality_preset,
            quality_level: cfg.quality_level,
            gop_seconds: cfg.gop_seconds,
        };
        let encoder = HardwareEncoder::new(device, adapter_luid, &params)?;
        let last_extradata_len = encoder.extradata().len();

        Ok(Self {
            converter,
            encoder,
            src_w,
            src_h,
            last_extradata_len,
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

    fn drain_into(&mut self, ring: &Arc<Mutex<RingBuffer>>) {
        let packets = self.encoder.drain();
        if !packets.is_empty() {
            if let Ok(mut guard) = ring.lock() {
                for pkt in packets {
                    guard.push_video(pkt);
                }
            }
        }
    }
}

fn update_status(
    status: &Arc<Mutex<PipelineStatus>>,
    active: bool,
    backend: &str,
    encoder_name: &str,
    codec: Option<crate::types::VideoCodec>,
    message: String,
) {
    if let Ok(mut guard) = status.lock() {
        guard.active = active;
        guard.backend = backend.to_string();
        guard.encoder_name = encoder_name.to_string();
        guard.codec = codec;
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
    let _com_guard = ComWinRtGuard::init();
    let timer = HighResTimer::new();

    log_info!(
        "Video pipeline starting: monitor={}, height={}, fps={}, codec={:?}, idle_skip={}, backend={:?}",
        cfg.monitor,
        cfg.height,
        cfg.fps,
        cfg.codec,
        cfg.idle_frame_skip,
        cfg.backend
    );

    while !stop.load(Ordering::Relaxed) {
        update_status(
            &status,
            false,
            "",
            "",
            None,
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
                "No monitor detected".to_string(),
            );
            sleep_interruptible(1000, &stop);
            continue;
        }

        let target = select_target(&targets, cfg.monitor);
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
                    format!("GPU init failed: {e}"),
                );
                sleep_interruptible(1000, &stop);
                continue;
            }
        };

        let mut backend = match CaptureBackend::open(
            cfg.backend,
            &device,
            &context,
            target,
            cfg.capture_cursor,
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
            &cfg,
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
                    format!("Encoder init failed: {e}"),
                );
                sleep_interruptible(1000, &stop);
                continue;
            }
        };

        session.publish_format(&ring, cfg.fps.max(1));
        update_status(
            &status,
            true,
            backend.name(),
            session.encoder.name(),
            Some(session.encoder.codec()),
            format!(
                "Active — {}x{} @ {} fps ({}, {})",
                session.converter.dst_w,
                session.converter.dst_h,
                cfg.fps,
                session.encoder.codec().as_str(),
                backend.name()
            ),
        );

        let reset_reason = run_capture_loop(
            &cfg,
            &device,
            &context,
            target.adapter_luid,
            &mut backend,
            &mut session,
            &ring,
            &stop,
            &status,
            timer.as_ref(),
        );

        session.drain_into(&ring);

        if stop.load(Ordering::Relaxed) {
            break;
        }

        if let Some(reason) = reset_reason {
            log_info!("Capture session resetting: {reason}");
            sleep_interruptible(250, &stop);
        }
    }

    update_status(&status, false, "", "", None, "Stopped".to_string());
    log_info!("Video pipeline stopped");
}

#[allow(clippy::too_many_arguments)]
fn run_capture_loop(
    cfg: &VideoCaptureConfig,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    adapter_luid: LUID,
    backend: &mut CaptureBackend,
    session: &mut EncodeSession,
    ring: &Arc<Mutex<RingBuffer>>,
    stop: &AtomicBool,
    status: &Arc<Mutex<PipelineStatus>>,
    timer: Option<&HighResTimer>,
) -> Option<String> {
    let fps = cfg.fps.max(1);
    let frame_interval = SECOND / fps as i64;
    let keepalive_interval = SECOND;

    let mut last_encode_pts: i64 = 0;
    let mut has_encoded = false;
    let mut next_cfr_tick = clock::now();

    while !stop.load(Ordering::Relaxed) {
        if cfg.idle_frame_skip {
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

            match backend.acquire(timeout_ms) {
                CaptureEvent::Frame {
                    mut tex,
                    mut width,
                    mut height,
                } => {
                    // Pace to at most `cfg.fps`: if this frame arrived early (e.g. 144Hz monitor
                    // recording at 60fps), wait cleanly until the next tick and pick up any newer
                    // frame before running VideoProcessorBlt + encode.
                    if has_encoded {
                        let next_allowed = last_encode_pts + frame_interval;
                        let now = clock::now();
                        if now + 1_000 < next_allowed {
                            sleep_100ns_with_timer(next_allowed - now, timer, stop);
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            match backend.try_acquire_newer() {
                                Some(CaptureEvent::Frame {
                                    tex: newer_tex,
                                    width: nw,
                                    height: nh,
                                }) => {
                                    tex = newer_tex;
                                    width = nw;
                                    height = nh;
                                }
                                Some(CaptureEvent::NeedReset(reason)) => return Some(reason),
                                _ => {}
                            }
                        }
                    }

                    if width != session.src_w || height != session.src_h {
                        if let Err(reason) = recreate_session(
                            device,
                            context,
                            adapter_luid,
                            cfg,
                            backend.name(),
                            width,
                            height,
                            session,
                            ring,
                            status,
                        ) {
                            return Some(reason);
                        }
                    }

                    let pts = clock::now();
                    if let Err(e) = encode_bgra_frame(session, &tex, pts, frame_interval, ring, fps)
                    {
                        return Some(format!("Encode failed: {e}"));
                    }
                    last_encode_pts = pts;
                    has_encoded = true;
                }
                CaptureEvent::Timeout => {
                    // Keepalive re-encode once per second when desktop is completely static so
                    // GOP keyframes and 2m30 replay duration tracking stay exact.
                    if has_encoded && (clock::now() - last_encode_pts) >= keepalive_interval {
                        let pts = clock::now();
                        if let Err(e) =
                            encode_keepalive_frame(session, pts, keepalive_interval, ring, fps)
                        {
                            return Some(format!("Keepalive encode failed: {e}"));
                        }
                        last_encode_pts = pts;
                    }
                }
                CaptureEvent::NeedReset(reason) => return Some(reason),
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

            let poll_ms = if has_encoded { 0 } else { 16 };
            match backend.acquire(poll_ms) {
                CaptureEvent::Frame { tex, width, height } => {
                    if width != session.src_w || height != session.src_h {
                        if let Err(reason) = recreate_session(
                            device,
                            context,
                            adapter_luid,
                            cfg,
                            backend.name(),
                            width,
                            height,
                            session,
                            ring,
                            status,
                        ) {
                            return Some(reason);
                        }
                    }

                    let pts = clock::now();
                    if let Err(e) = encode_bgra_frame(session, &tex, pts, frame_interval, ring, fps)
                    {
                        return Some(format!("Encode failed: {e}"));
                    }
                    last_encode_pts = pts;
                    has_encoded = true;
                }
                CaptureEvent::Timeout => {
                    if has_encoded {
                        let pts = clock::now();
                        if let Err(e) =
                            encode_keepalive_frame(session, pts, frame_interval, ring, fps)
                        {
                            return Some(format!("CFR repeat encode failed: {e}"));
                        }
                        last_encode_pts = pts;
                    }
                }
                CaptureEvent::NeedReset(reason) => return Some(reason),
            }

            next_cfr_tick += frame_interval;
            let after = clock::now();
            if after - next_cfr_tick > frame_interval * 2 {
                next_cfr_tick = after;
            }
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
fn recreate_session(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    adapter_luid: LUID,
    cfg: &VideoCaptureConfig,
    backend_name: &str,
    new_w: u32,
    new_h: u32,
    session: &mut EncodeSession,
    ring: &Arc<Mutex<RingBuffer>>,
    status: &Arc<Mutex<PipelineStatus>>,
) -> std::result::Result<(), String> {
    log_info!(
        "Resolution changed ({}x{} -> {}x{}); recreating converter and encoder",
        session.src_w,
        session.src_h,
        new_w,
        new_h
    );
    session.drain_into(ring);
    let mut new_session = EncodeSession::new(device, context, adapter_luid, cfg, new_w, new_h)
        .map_err(|e| format!("Failed to recreate encoder for {new_w}x{new_h}: {e}"))?;
    new_session.publish_format(ring, cfg.fps.max(1));
    update_status(
        status,
        true,
        backend_name,
        new_session.encoder.name(),
        Some(new_session.encoder.codec()),
        format!(
            "Active — {}x{} @ {} fps ({}, {})",
            new_session.converter.dst_w,
            new_session.converter.dst_h,
            cfg.fps,
            new_session.encoder.codec().as_str(),
            backend_name
        ),
    );
    *session = new_session;
    Ok(())
}

fn encode_bgra_frame(
    session: &mut EncodeSession,
    bgra_tex: &ID3D11Texture2D,
    pts_100ns: i64,
    duration_100ns: i64,
    ring: &Arc<Mutex<RingBuffer>>,
    fps: u32,
) -> Result<()> {
    let nv12 = session.converter.convert(bgra_tex)?.clone();
    let packets = session.encoder.encode(&nv12, pts_100ns, duration_100ns)?;
    session.maybe_refresh_extradata(ring, fps);
    if !packets.is_empty() {
        if let Ok(mut guard) = ring.lock() {
            for pkt in packets {
                guard.push_video(pkt);
            }
        }
    }
    Ok(())
}

fn encode_keepalive_frame(
    session: &mut EncodeSession,
    pts_100ns: i64,
    duration_100ns: i64,
    ring: &Arc<Mutex<RingBuffer>>,
    fps: u32,
) -> Result<()> {
    let Some(last_nv12) = session.converter.last_nv12().cloned() else {
        return Ok(());
    };
    let packets = session
        .encoder
        .encode(&last_nv12, pts_100ns, duration_100ns)?;
    session.maybe_refresh_extradata(ring, fps);
    if !packets.is_empty() {
        if let Ok(mut guard) = ring.lock() {
            for pkt in packets {
                guard.push_video(pkt);
            }
        }
    }
    Ok(())
}

fn select_target(targets: &[OutputTarget], requested: usize) -> &OutputTarget {
    if let Some(t) = targets.get(requested) {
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
