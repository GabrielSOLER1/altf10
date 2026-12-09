//! Windows event-driven WASAPI audio capture (system loopback + microphone),
//! QPC-synchronized mixer, and Media Foundation AAC-LC encoder.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE,
    EDataFlow, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    IMMNotificationClient, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    eCapture, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::MediaFoundation::{
    AACMFTEncoder, IMFActivate, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_VERSION, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Audio, MFSTARTUP_LITE, MFShutdown, MFStartup,
    MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx,
};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{HSTRING, PCWSTR};

use crate::audio_dsp::*;
use crate::clock;
use crate::log_info;
use crate::ring::RingBuffer;
use crate::types::{
    AAC_FRAME_SAMPLES, AUDIO_BITRATE, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, AudioCaptureConfig,
    AudioDeviceInfo,
};

/// Mixer runs slightly behind wall-clock QPC so late WASAPI packets arrive in time.
const MIX_DELAY_TICKS: i64 = 80 * clock::MILLISECOND;

/// Requested WASAPI shared-mode buffer duration (50 ms).
const WASAPI_BUFFER_DURATION_TICKS: i64 = 50 * clock::MILLISECOND;

/// Wait timeouts for event-driven WASAPI capture threads.
const LOOPBACK_EVENT_TIMEOUT_MS: u32 = 20;
const MIC_EVENT_TIMEOUT_MS: u32 = 50;
const POLLING_FALLBACK_SLEEP_MS: u64 = 15;

/// AAC-LC Level 2 profile/level indication for Media Foundation (`0x29`).
const AAC_PROFILE_LEVEL_LC: u32 = 0x29;

// ---------------------------------------------------------------------------
// RAII Guards (COM, Media Foundation, Win32 HANDLE, CoTaskMem, IAudioClient)
// ---------------------------------------------------------------------------

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn new() -> windows::core::Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(windows::core::Error::from(hr))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

struct MfGuard;

impl MfGuard {
    fn new() -> windows::core::Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE)? };
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

struct EventHandle(HANDLE);

impl EventHandle {
    fn new() -> windows::core::Result<Self> {
        let h = unsafe { CreateEventW(None, false, false, PCWSTR::null())? };
        Ok(Self(h))
    }

    #[inline]
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct CoTaskMemGuard<T>(*mut T);

impl<T> CoTaskMemGuard<T> {
    #[inline]
    fn as_ptr(&self) -> *const T {
        self.0
    }
}

impl<T> Drop for CoTaskMemGuard<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0 as *const c_void)) };
        }
    }
}

struct StartedAudioClient(IAudioClient);

impl Drop for StartedAudioClient {
    fn drop(&mut self) {
        let _ = unsafe { self.0.Stop() };
    }
}

struct LockedMediaBuffer<'a>(&'a IMFMediaBuffer);

impl Drop for LockedMediaBuffer<'_> {
    fn drop(&mut self) {
        let _ = unsafe { self.0.Unlock() };
    }
}

struct CaptureThreadsGuard {
    local_stop: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl Drop for CaptureThreadsGuard {
    fn drop(&mut self) {
        self.local_stop.store(true, Ordering::SeqCst);
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

struct MicLevelResetGuard<'a>(&'a AtomicU32);

impl Drop for MicLevelResetGuard<'_> {
    fn drop(&mut self) {
        self.0.store(0.0f32.to_bits(), Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Hot Default Audio Device Tracking (`IMMNotificationClient`)
// ---------------------------------------------------------------------------

// Scoped module silences `dead_code` on the macro-generated `into_static` helper.
#[allow(dead_code)]
mod device_watcher {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, IMMNotificationClient,
        IMMNotificationClient_Impl, eCapture, eConsole, eMultimedia, eRender,
    };
    use windows::core::PCWSTR;

    #[windows::core::implement(IMMNotificationClient)]
    pub(super) struct DefaultDeviceWatcher {
        pub(super) render_changed: Arc<AtomicBool>,
        pub(super) capture_changed: Arc<AtomicBool>,
    }

    impl IMMNotificationClient_Impl for DefaultDeviceWatcher_Impl {
        fn OnDeviceStateChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            dwnewstate: DEVICE_STATE,
        ) -> windows::core::Result<()> {
            // Wake capture threads when an endpoint becomes active again (e.g. USB replug)
            // so a thread running on a fallback device can recover its preferred `device_id`.
            if dwnewstate == DEVICE_STATE_ACTIVE {
                self.render_changed.store(true, Ordering::SeqCst);
                self.capture_changed.store(true, Ordering::SeqCst);
            }
            Ok(())
        }

        fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
            self.render_changed.store(true, Ordering::SeqCst);
            self.capture_changed.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
            Ok(())
        }

        fn OnDefaultDeviceChanged(
            &self,
            flow: EDataFlow,
            role: ERole,
            _pwstrdefaultdeviceid: &PCWSTR,
        ) -> windows::core::Result<()> {
            if role == eConsole || role == eMultimedia {
                if flow == eRender {
                    self.render_changed.store(true, Ordering::SeqCst);
                } else if flow == eCapture {
                    self.capture_changed.store(true, Ordering::SeqCst);
                }
            }
            Ok(())
        }

        fn OnPropertyValueChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _key: &PROPERTYKEY,
        ) -> windows::core::Result<()> {
            Ok(())
        }
    }
}

use device_watcher::DefaultDeviceWatcher;

struct DeviceWatcherGuard {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl DeviceWatcherGuard {
    fn register(
        render_changed: Arc<AtomicBool>,
        capture_changed: Arc<AtomicBool>,
    ) -> windows::core::Result<Self> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let client: IMMNotificationClient = DefaultDeviceWatcher {
            render_changed,
            capture_changed,
        }
        .into();
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client)? };
        Ok(Self { enumerator, client })
    }
}

impl Drop for DeviceWatcherGuard {
    fn drop(&mut self) {
        let _ = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.client)
        };
    }
}

fn device_id_string(dev: &IMMDevice) -> Option<String> {
    let id_pwstr = unsafe { dev.GetId() }.ok()?;
    let _id_guard = CoTaskMemGuard(id_pwstr.0);
    let id = unsafe { id_pwstr.to_string() }.ok()?;
    (!id.is_empty()).then_some(id)
}

fn default_endpoint_id(is_loopback: bool) -> Option<String> {
    let flow = if is_loopback { eRender } else { eCapture };
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
    let dev = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }.ok()?;
    device_id_string(&dev)
}

fn is_device_active(device_id: &str) -> bool {
    if device_id.is_empty() {
        return false;
    }
    let Ok(enumerator) = (unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }) else {
        return false;
    };
    let wide_id = HSTRING::from(device_id);
    let Ok(dev) = (unsafe { enumerator.GetDevice(&wide_id) }) else {
        return false;
    };
    (unsafe { dev.GetState() }) == Ok(DEVICE_STATE_ACTIVE)
}

// ---------------------------------------------------------------------------
// Public Device Enumeration API
// ---------------------------------------------------------------------------

/// Enumerate active Windows audio output (render) endpoints for system loopback capture.
pub fn list_output_devices() -> Vec<AudioDeviceInfo> {
    list_devices(eRender)
}

/// Enumerate active Windows audio input (capture) endpoints for microphone capture.
pub fn list_input_devices() -> Vec<AudioDeviceInfo> {
    list_devices(eCapture)
}

fn list_devices(flow: EDataFlow) -> Vec<AudioDeviceInfo> {
    let Ok(_com) = ComGuard::new() else {
        return Vec::new();
    };

    let Ok(enumerator) = (unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }) else {
        return Vec::new();
    };

    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) })
    else {
        return Vec::new();
    };

    let Ok(count) = (unsafe { collection.GetCount() }) else {
        return Vec::new();
    };

    let mut devices = Vec::with_capacity(count as usize);
    for i in 0..count {
        let Ok(dev) = (unsafe { collection.Item(i) }) else {
            continue;
        };

        let Some(id) = device_id_string(&dev) else {
            continue;
        };

        let name = unsafe { dev.OpenPropertyStore(STGM_READ) }
            .and_then(|store| unsafe { store.GetValue(&PKEY_Device_FriendlyName) })
            .map(|prop| prop.to_string())
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());

        devices.push(AudioDeviceInfo { id, name });
    }

    devices
}

// ---------------------------------------------------------------------------
// Win32 WAVEFORMATEX / WAVEFORMATEXTENSIBLE Parsing
// ---------------------------------------------------------------------------

fn parse_wave_format(raw: *const WAVEFORMATEX) -> Option<WaveFormatInfo> {
    if raw.is_null() {
        return None;
    }
    let base = unsafe { ptr::read_unaligned(raw) };
    let channels = base.nChannels;
    let sample_rate = base.nSamplesPerSec;
    let bits = base.wBitsPerSample;
    let tag = base.wFormatTag as u32;

    if channels == 0 || sample_rate == 0 {
        return None;
    }

    let (encoding, valid_bits, channel_mask) = if tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
        (SampleEncoding::F32, 32, 0)
    } else if tag == WAVE_FORMAT_PCM {
        let enc = match bits {
            16 => SampleEncoding::I16,
            24 => SampleEncoding::I24,
            32 => SampleEncoding::I32,
            _ => return None,
        };
        (enc, bits, 0)
    } else if tag == WAVE_FORMAT_EXTENSIBLE && base.cbSize >= 22 {
        let ext = unsafe { ptr::read_unaligned(raw as *const WAVEFORMATEXTENSIBLE) };
        let sub = ext.SubFormat;
        let valid = unsafe { ext.Samples.wValidBitsPerSample };
        let mask = ext.dwChannelMask;
        let enc = if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
            SampleEncoding::F32
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            match bits {
                16 => SampleEncoding::I16,
                24 => SampleEncoding::I24,
                32 => SampleEncoding::I32,
                _ => return None,
            }
        } else {
            return None;
        };
        (enc, valid, mask)
    } else {
        return None;
    };

    Some(WaveFormatInfo::new(
        sample_rate,
        channels,
        encoding,
        valid_bits,
        channel_mask,
    ))
}

// ---------------------------------------------------------------------------
// Event-Driven WASAPI Capture Thread
// ---------------------------------------------------------------------------

struct CaptureSession {
    _client: StartedAudioClient,
    capture: IAudioCaptureClient,
    format: WaveFormatInfo,
    event: Option<EventHandle>,
    wait_ms: u32,
    active_device_id: String,
}

fn open_device(
    enumerator: &IMMDeviceEnumerator,
    is_loopback: bool,
    device_id: &str,
) -> windows::core::Result<IMMDevice> {
    let flow = if is_loopback { eRender } else { eCapture };
    if !device_id.is_empty() {
        let wide_id = HSTRING::from(device_id);
        match unsafe { enumerator.GetDevice(&wide_id) } {
            Ok(dev) => {
                if unsafe { dev.GetState() } == Ok(DEVICE_STATE_ACTIVE) {
                    return Ok(dev);
                }
                log_info!(
                    "audio: requested {} device is not active (unplugged/disabled), falling back to default",
                    if is_loopback { "output" } else { "input" }
                );
            }
            Err(e) => {
                log_info!(
                    "audio: requested {} device not found ({}), falling back to default",
                    if is_loopback { "output" } else { "input" },
                    e
                );
            }
        }
    }
    unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
}

fn open_capture_session(is_loopback: bool, device_id: &str) -> Result<CaptureSession, String> {
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
    .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator): {e}"))?;

    let device = open_device(&enumerator, is_loopback, device_id)
        .map_err(|e| format!("open_device: {e}"))?;
    let active_device_id = device_id_string(&device).unwrap_or_default();

    let mut client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("Activate(IAudioClient): {e}"))?;

    let raw_fmt = unsafe { client.GetMixFormat() }.map_err(|e| format!("GetMixFormat: {e}"))?;
    let fmt_guard = CoTaskMemGuard(raw_fmt);
    let format = parse_wave_format(fmt_guard.as_ptr())
        .ok_or_else(|| "unsupported WASAPI mix format".to_string())?;

    let base_flags = if is_loopback {
        AUDCLNT_STREAMFLAGS_LOOPBACK
    } else {
        0
    };

    // Try event-driven capture first (`AUDCLNT_STREAMFLAGS_EVENTCALLBACK`).
    // For loopback, some Windows builds/drivers reject EVENTCALLBACK; fall back cleanly to polling.
    let mut event_handle: Option<EventHandle> = None;
    let init_event_res = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            base_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            WASAPI_BUFFER_DURATION_TICKS,
            0,
            fmt_guard.as_ptr(),
            None,
        )
    };

    if init_event_res.is_ok()
        && let Ok(ev) = EventHandle::new()
        && unsafe { client.SetEventHandle(ev.raw()) }.is_ok()
    {
        event_handle = Some(ev);
    }

    if event_handle.is_none() {
        // Reactivate a clean IAudioClient after a failed Initialize/SetEventHandle attempt.
        client = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| format!("Activate(IAudioClient fallback): {e}"))?;
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                base_flags,
                WASAPI_BUFFER_DURATION_TICKS,
                0,
                fmt_guard.as_ptr(),
                None,
            )
        }
        .map_err(|e| format!("IAudioClient::Initialize(fallback): {e}"))?;
    }

    let capture: IAudioCaptureClient = unsafe { client.GetService() }
        .map_err(|e| format!("GetService(IAudioCaptureClient): {e}"))?;

    unsafe { client.Start() }.map_err(|e| format!("IAudioClient::Start: {e}"))?;

    let wait_ms = if is_loopback {
        LOOPBACK_EVENT_TIMEOUT_MS
    } else {
        MIC_EVENT_TIMEOUT_MS
    };

    Ok(CaptureSession {
        _client: StartedAudioClient(client),
        capture,
        format,
        event: event_handle,
        wait_ms,
        active_device_id,
    })
}

fn interruptible_sleep(stop: &AtomicBool, wake_on: Option<&AtomicBool>, total_ms: u64) {
    let mut remaining = total_ms;
    while remaining > 0 && !stop.load(Ordering::Relaxed) {
        if wake_on.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            break;
        }
        let step = remaining.min(50);
        thread::sleep(Duration::from_millis(step));
        remaining -= step;
    }
}

fn capture_thread_main(
    is_loopback: bool,
    device_id: String,
    source_buf: Arc<Mutex<SourceBuffer>>,
    stop: Arc<AtomicBool>,
    device_changed: Option<Arc<AtomicBool>>,
) {
    let label = if is_loopback { "system" } else { "mic" };
    let Ok(_com) = ComGuard::new() else {
        log_info!("audio({label}): CoInitializeEx failed");
        return;
    };

    let mut decoded_scratch: Vec<f32> = Vec::with_capacity(4096);
    let mut resampled_scratch: Vec<f32> = Vec::with_capacity(4096);

    while !stop.load(Ordering::Relaxed) {
        if let Some(ref changed) = device_changed {
            changed.store(false, Ordering::SeqCst);
        }

        let session = match open_capture_session(is_loopback, &device_id) {
            Ok(s) => {
                log_info!(
                    "audio({label}): opened {} Hz, {} ch, {:?}, mode={}",
                    s.format.sample_rate,
                    s.format.channels,
                    s.format.encoding,
                    if s.event.is_some() { "event" } else { "poll" }
                );
                s
            }
            Err(err) => {
                log_info!("audio({label}): open failed ({err}), retrying");
                interruptible_sleep(&stop, device_changed.as_deref(), 500);
                continue;
            }
        };

        // Always instantiate `CubicResampler` (even at 48 kHz) so smooth PI fractional rate
        // nudging tracks crystal clock drift click-free across all hardware sample rates.
        let mut resampler = CubicResampler::new(session.format.sample_rate);

        let mut invalidated = false;
        while !stop.load(Ordering::Relaxed) {
            if let Some(ref ev) = session.event {
                unsafe { WaitForSingleObject(ev.raw(), session.wait_ms) };
            } else {
                thread::sleep(Duration::from_millis(POLLING_FALLBACK_SLEEP_MS));
            }

            if stop.load(Ordering::Relaxed) {
                break;
            }

            // Hot device tracking:
            // - Default device mode (`device_id.is_empty()`): follow Windows default endpoint switches.
            // - Specific device mode: if currently running on a fallback endpoint because the preferred
            //   device was unplugged, immediately switch back once the preferred device becomes active again.
            if let Some(ref changed) = device_changed
                && changed.swap(false, Ordering::SeqCst)
            {
                if device_id.is_empty() {
                    let new_default = default_endpoint_id(is_loopback);
                    let same_device = !session.active_device_id.is_empty()
                        && new_default.as_deref() == Some(session.active_device_id.as_str());
                    if !same_device {
                        log_info!(
                            "audio: default {} device changed — switching cleanly",
                            if is_loopback { "output" } else { "input" }
                        );
                        break;
                    }
                } else if !session.active_device_id.eq_ignore_ascii_case(&device_id)
                    && is_device_active(&device_id)
                {
                    log_info!(
                        "audio({label}): preferred device reconnected — switching back cleanly"
                    );
                    break;
                }
            }

            loop {
                let next_frames = match unsafe { session.capture.GetNextPacketSize() } {
                    Ok(n) => n,
                    Err(e) => {
                        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                            log_info!("audio({label}): device invalidated, reopening");
                        } else {
                            log_info!("audio({label}): GetNextPacketSize failed ({e}), reopening");
                        }
                        invalidated = true;
                        break;
                    }
                };

                if next_frames == 0 {
                    break;
                }

                let mut data_ptr: *mut u8 = ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags: u32 = 0;
                let mut qpc_pos: u64 = 0;

                if let Err(e) = unsafe {
                    session.capture.GetBuffer(
                        &mut data_ptr,
                        &mut num_frames,
                        &mut flags,
                        None,
                        Some(&mut qpc_pos),
                    )
                } {
                    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        log_info!("audio({label}): device invalidated on GetBuffer, reopening");
                    } else {
                        log_info!("audio({label}): GetBuffer failed ({e}), reopening");
                    }
                    invalidated = true;
                    break;
                }

                let frames = num_frames as usize;
                let is_discontinuity =
                    (flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32)) != 0;
                let is_timestamp_error =
                    (flags & (AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32)) != 0 || qpc_pos == 0;

                let pkt_pts = if !is_timestamp_error {
                    clock::qpc_to_ticks(qpc_pos as i64)
                } else {
                    let dur_ticks = ((frames as i128 * clock::SECOND as i128)
                        / session.format.sample_rate as i128)
                        as i64;
                    clock::now() - dur_ticks
                };

                let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                    || data_ptr.is_null();

                if frames > 0 {
                    if is_silent {
                        decoded_scratch.clear();
                        decoded_scratch.resize(frames * 2, 0.0);
                    } else {
                        let byte_len = frames * session.format.frame_bytes();
                        let raw_slice = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                        decode_to_stereo_f32(raw_slice, frames, &session.format, &mut decoded_scratch);
                    }
                }

                // Always release the WASAPI buffer immediately after copying/decoding.
                if let Err(e) = unsafe { session.capture.ReleaseBuffer(num_frames) } {
                    log_info!("audio({label}): ReleaseBuffer failed ({e}), reopening");
                    invalidated = true;
                    break;
                }

                if frames > 0 {
                    if is_discontinuity {
                        // Avoid interpolating or filtering across a capture glitch boundary.
                        resampler.reset();
                    }

                    let final_pts =
                        resampler.process(&decoded_scratch, pkt_pts, &mut resampled_scratch);

                    if !resampled_scratch.is_empty()
                        && let Ok(mut guard) = source_buf.lock()
                    {
                        let rate_adjust = guard.push_with_flags(
                            final_pts,
                            &resampled_scratch,
                            is_discontinuity,
                            is_timestamp_error,
                        );
                        resampler.set_rate_adjust(rate_adjust);
                    }
                }
            }

            if invalidated {
                break;
            }
        }

        drop(session);
        if invalidated && !stop.load(Ordering::Relaxed) {
            interruptible_sleep(&stop, device_changed.as_deref(), 250);
        }
    }
}

// ---------------------------------------------------------------------------
// Media Foundation AAC-LC Encoder MFT
// ---------------------------------------------------------------------------

struct AacEncoder {
    mft: IMFTransform,
    mft_provides_samples: bool,
    in_sample: IMFSample,
    in_buffer: IMFMediaBuffer,
    out_sample: Option<IMFSample>,
    out_buffer: Option<IMFMediaBuffer>,
}

impl AacEncoder {
    fn new() -> windows::core::Result<Self> {
        let mft = create_aac_mft()?;

        let in_type = create_pcm_input_type()?;
        let out_type = create_aac_output_type()?;

        // Microsoft's AAC Encoder MFT expects Output Type first, then Input Type.
        // Fall back to Input-then-Output in case an alternate MFT prefers that order.
        let configured = unsafe {
            mft.SetOutputType(0, &out_type, 0)
                .and_then(|()| mft.SetInputType(0, &in_type, 0))
        };
        if configured.is_err() {
            unsafe {
                mft.SetInputType(0, &in_type, 0)?;
                mft.SetOutputType(0, &out_type, 0)?;
            }
        }

        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        let (mft_provides_samples, out_buf_size) = query_output_stream_info(&mft)?;

        let in_bytes = (AAC_FRAME_FLOATS * std::mem::size_of::<i16>()) as u32;
        let in_buffer = unsafe { MFCreateMemoryBuffer(in_bytes)? };
        let in_sample = unsafe { MFCreateSample()? };
        unsafe { in_sample.AddBuffer(&in_buffer)? };

        let (out_sample, out_buffer) = if mft_provides_samples {
            (None, None)
        } else {
            let buf = unsafe { MFCreateMemoryBuffer(out_buf_size)? };
            let sample = unsafe { MFCreateSample()? };
            unsafe { sample.AddBuffer(&buf)? };
            (Some(sample), Some(buf))
        };

        Ok(Self {
            mft,
            mft_provides_samples,
            in_sample,
            in_buffer,
            out_sample,
            out_buffer,
        })
    }

    fn encode(
        &mut self,
        pcm_i16: &[i16; AAC_FRAME_FLOATS],
        pts: i64,
        mut on_packet: impl FnMut(i64, &[u8]),
    ) {
        let byte_len = std::mem::size_of_val(pcm_i16) as u32;

        // Fill reusable input buffer with interleaved little-endian i16 PCM.
        unsafe {
            let mut dst_ptr: *mut u8 = ptr::null_mut();
            if self.in_buffer.Lock(&mut dst_ptr, None, None).is_err() {
                return;
            }
            {
                let _unlock = LockedMediaBuffer(&self.in_buffer);
                if dst_ptr.is_null() {
                    return;
                }
                ptr::copy_nonoverlapping(pcm_i16.as_ptr().cast::<u8>(), dst_ptr, byte_len as usize);
            }

            if self.in_buffer.SetCurrentLength(byte_len).is_err() {
                return;
            }
            let _ = self.in_sample.SetSampleTime(pts);
            let _ = self.in_sample.SetSampleDuration(AAC_FRAME_DURATION_TICKS);

            if let Err(e) = self.mft.ProcessInput(0, &self.in_sample, 0) {
                log_info!("audio: AAC ProcessInput failed: {e}");
                return;
            }
        }

        // Drain all available compressed AAC frames from the MFT.
        const MAX_STREAM_CHANGE_RETRIES: u32 = 4;
        const MAX_DRAIN_ITERS: u32 = 64;
        let mut stream_change_retries = 0u32;

        for _ in 0..MAX_DRAIN_ITERS {
            let supplied_sample = if self.mft_provides_samples {
                None
            } else {
                if let Some(ref buf) = self.out_buffer {
                    let _ = unsafe { buf.SetCurrentLength(0) };
                }
                self.out_sample.clone()
            };

            let mut out_bufs = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(supplied_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status: u32 = 0;

            let res = unsafe { self.mft.ProcessOutput(0, &mut out_bufs, &mut status) };

            // Always reclaim ManuallyDrop COM references so nothing leaks on either Ok or Err.
            let produced_sample = unsafe { ManuallyDrop::take(&mut out_bufs[0].pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut out_bufs[0].pEvents) };

            match res {
                Ok(()) => {
                    if let Some(sample) = produced_sample {
                        let out_pts = unsafe { sample.GetSampleTime() }.unwrap_or(pts);
                        with_sample_bytes(&sample, |slice| {
                            on_packet(out_pts, slice);
                        });
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    break;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    stream_change_retries += 1;
                    if stream_change_retries > MAX_STREAM_CHANGE_RETRIES {
                        log_info!(
                            "audio: AAC MFT exceeded stream-change retry limit ({MAX_STREAM_CHANGE_RETRIES}), aborting drain"
                        );
                        break;
                    }
                    if let Err(err) = renegotiate_aac_output_type(&self.mft) {
                        log_info!("audio: AAC output type renegotiation failed: {err}");
                        break;
                    }
                    if let Ok((provides, buf_size)) = query_output_stream_info(&self.mft) {
                        self.mft_provides_samples = provides;
                        if provides {
                            self.out_buffer = None;
                            self.out_sample = None;
                        } else if let (Ok(buf), Ok(sample)) =
                            (unsafe { MFCreateMemoryBuffer(buf_size) }, unsafe {
                                MFCreateSample()
                            })
                            && unsafe { sample.AddBuffer(&buf) }.is_ok()
                        {
                            self.out_buffer = Some(buf);
                            self.out_sample = Some(sample);
                        }
                    }
                }
                Err(e) => {
                    log_info!("audio: AAC ProcessOutput failed: {e}");
                    break;
                }
            }
        }
    }
}

/// Renegotiate output media type after `MF_E_TRANSFORM_STREAM_CHANGE` per Media Foundation MFT contract.
fn renegotiate_aac_output_type(mft: &IMFTransform) -> windows::core::Result<()> {
    let mut fallback: Option<IMFMediaType> = None;
    for type_idx in 0..32u32 {
        let Ok(candidate) = (unsafe { mft.GetOutputAvailableType(0, type_idx) }) else {
            break;
        };
        let subtype_ok = unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }
            .is_ok_and(|g| g == MFAudioFormat_AAC);
        let rate_ok = unsafe { candidate.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) }
            .is_ok_and(|r| r == AUDIO_SAMPLE_RATE);
        let ch_ok = unsafe { candidate.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) }
            .is_ok_and(|c| c == AUDIO_CHANNELS as u32);
        let payload_ok = unsafe { candidate.GetUINT32(&MF_MT_AAC_PAYLOAD_TYPE) }
            .map(|p| p == 0)
            .unwrap_or(true);

        if subtype_ok && rate_ok && ch_ok && payload_ok {
            let _ = unsafe {
                candidate.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_BITRATE / 8)
            };
            let _ = unsafe { candidate.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0) };
            let _ = unsafe {
                candidate.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, AAC_PROFILE_LEVEL_LC)
            };
            if unsafe { mft.SetOutputType(0, &candidate, 0) }.is_ok() {
                return Ok(());
            }
        }
        if fallback.is_none() && subtype_ok {
            fallback = Some(candidate);
        }
    }

    if let Some(fb) = fallback
        && unsafe { mft.SetOutputType(0, &fb, 0) }.is_ok()
    {
        return Ok(());
    }

    let fresh = create_aac_output_type()?;
    unsafe { mft.SetOutputType(0, &fresh, 0) }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        let _ = unsafe { self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0) };
    }
}

fn create_aac_mft() -> windows::core::Result<IMFTransform> {
    if let Ok(mft) = unsafe { CoCreateInstance::<_, IMFTransform>(&AACMFTEncoder, None, CLSCTX_ALL) }
    {
        return Ok(mft);
    }

    // Fallback: enumerate registered AAC audio encoders via MFTEnumEx.
    let output_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_AAC,
    };
    let flags = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
    );

    let mut activates_ptr: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count: u32 = 0;

    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            flags,
            None,
            Some(&output_info),
            &mut activates_ptr,
            &mut count,
        )?;
    }

    let mut found: Option<IMFTransform> = None;
    if !activates_ptr.is_null() {
        let slice = unsafe { std::slice::from_raw_parts_mut(activates_ptr, count as usize) };
        for slot in slice.iter_mut() {
            if let Some(activate) = slot.take()
                && found.is_none()
                && let Ok(mft) = unsafe { activate.ActivateObject::<IMFTransform>() }
            {
                found = Some(mft);
            }
        }
        unsafe { CoTaskMemFree(Some(activates_ptr as *const c_void)) };
    }

    found.ok_or_else(|| {
        windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            "No Media Foundation AAC encoder MFT available",
        )
    })
}

fn create_pcm_input_type() -> windows::core::Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType()? };
    let channels = AUDIO_CHANNELS as u32;
    let block_align = channels * 2;
    let avg_bytes_per_sec = AUDIO_SAMPLE_RATE * block_align;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)?;
        mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes_per_sec)?;
    }
    Ok(mt)
}

fn create_aac_output_type() -> windows::core::Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType()? };
    let channels = AUDIO_CHANNELS as u32;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_BITRATE / 8)?;
        mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        mt.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, AAC_PROFILE_LEVEL_LC)?;
    }
    Ok(mt)
}

fn query_output_stream_info(mft: &IMFTransform) -> windows::core::Result<(bool, u32)> {
    let info = unsafe { mft.GetOutputStreamInfo(0)? };
    let provides_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
    let mft_provides = (info.dwFlags & provides_mask) != 0;
    let buf_size = info.cbSize.max(8192);
    Ok((mft_provides, buf_size))
}

/// Borrow the contiguous locked bytes of an `IMFSample` without heap allocation.
fn with_sample_bytes(sample: &IMFSample, mut f: impl FnMut(&[u8])) {
    let Ok(buf) = (unsafe { sample.ConvertToContiguousBuffer() }) else {
        return;
    };
    let mut ptr_data: *mut u8 = ptr::null_mut();
    let mut cur_len: u32 = 0;
    if unsafe { buf.Lock(&mut ptr_data, None, Some(&mut cur_len)) }.is_err() {
        return;
    }
    let _unlock = LockedMediaBuffer(&buf);
    if !ptr_data.is_null() && cur_len > 0 {
        let slice = unsafe { std::slice::from_raw_parts(ptr_data, cur_len as usize) };
        f(slice);
    }
}

// ---------------------------------------------------------------------------
// Main Audio Pipeline Entry Point (Mixer + Per-Track AAC Encoders)
// ---------------------------------------------------------------------------

/// Run the WASAPI capture threads, QPC-synchronized mixer, and AAC-LC encoders until `stop` is set.
/// Audio threads intentionally stay at default `NORMAL` priority for glitch-free real-time capture.
pub fn run(
    cfg: AudioCaptureConfig,
    ring: Arc<Mutex<RingBuffer>>,
    stop: Arc<AtomicBool>,
    mic_muted: Arc<AtomicBool>,
    mic_level: Arc<AtomicU32>,
) {
    let _mic_level_guard = MicLevelResetGuard(&mic_level);

    if !cfg.record_system && !cfg.record_mic {
        return;
    }

    // Declaration order guarantees capture threads, watcher, and encoders drop before MFShutdown and CoUninitialize.
    let _com = match ComGuard::new() {
        Ok(g) => g,
        Err(e) => {
            log_info!("audio: CoInitializeEx failed: {e}");
            return;
        }
    };
    let _mf = match MfGuard::new() {
        Ok(g) => g,
        Err(e) => {
            log_info!("audio: MFStartup failed: {e}");
            return;
        }
    };

    // Match exact track ordering from `AudioCaptureConfig::track_names()`.
    let track_roles = track_roles_for_config(&cfg);

    let mut encoders: Vec<AacEncoder> = Vec::with_capacity(track_roles.len());
    for idx in 0..track_roles.len() {
        match AacEncoder::new() {
            Ok(enc) => encoders.push(enc),
            Err(e) => {
                log_info!("audio: failed to create AAC encoder for track {idx}: {e}");
                return;
            }
        }
    }

    // Register endpoint notification watcher for both default-device tracking and preferred-device
    // unplug/replug recovery (`OnDeviceStateChanged` / `OnDeviceAdded`).
    let render_changed = Arc::new(AtomicBool::new(false));
    let capture_changed = Arc::new(AtomicBool::new(false));
    let _device_watcher = match DeviceWatcherGuard::register(
        Arc::clone(&render_changed),
        Arc::clone(&capture_changed),
    ) {
        Ok(guard) => Some(guard),
        Err(e) => {
            log_info!("audio: failed to register audio device watcher ({e})");
            None
        }
    };

    let mut origin_pts = clock::now() - MIX_DELAY_TICKS;
    let mut mix_sample_cursor: i64 = 0;

    let sys_buf = cfg
        .record_system
        .then(|| Arc::new(Mutex::new(SourceBuffer::new(origin_pts))));
    let mic_buf = cfg
        .record_mic
        .then(|| Arc::new(Mutex::new(SourceBuffer::new(origin_pts))));

    let local_stop = Arc::new(AtomicBool::new(false));
    let mut thread_guard = CaptureThreadsGuard {
        local_stop: Arc::clone(&local_stop),
        handles: Vec::with_capacity(2),
    };

    if let Some(ref buf) = sys_buf {
        let dev_id = cfg.system_device_id.clone();
        let changed = _device_watcher.is_some().then(|| Arc::clone(&render_changed));
        let buf = Arc::clone(buf);
        let thread_stop = Arc::clone(&local_stop);
        if let Ok(handle) = thread::Builder::new()
            .name("altf10-wasapi-sys".to_string())
            .spawn(move || capture_thread_main(true, dev_id, buf, thread_stop, changed))
        {
            thread_guard.handles.push(handle);
        }
    }

    if let Some(ref buf) = mic_buf {
        let dev_id = cfg.mic_device_id.clone();
        let changed = _device_watcher.is_some().then(|| Arc::clone(&capture_changed));
        let buf = Arc::clone(buf);
        let thread_stop = Arc::clone(&local_stop);
        if let Ok(handle) = thread::Builder::new()
            .name("altf10-wasapi-mic".to_string())
            .spawn(move || capture_thread_main(false, dev_id, buf, thread_stop, changed))
        {
            thread_guard.handles.push(handle);
        }
    }

    let mic_gain = cfg.mic_volume as f32 / 100.0;
    let mut mic_highpass = HighPass80Hz::new(AUDIO_SAMPLE_RATE as f32);
    let mut mic_noise_gate = NoiseGate::new(cfg.mic_noise_gate_db, AUDIO_SAMPLE_RATE as f32);
    let mut auto_ducker = AutoDucker::with_defaults(cfg.auto_ducking, AUDIO_SAMPLE_RATE as f32);

    if cfg.record_mic {
        log_info!(
            "audio(mic): DSP config volume={}%, highpass={}, noise_gate_db={} ({})",
            cfg.mic_volume,
            if cfg.mic_highpass { "80Hz" } else { "off" },
            cfg.mic_noise_gate_db,
            if mic_noise_gate.is_enabled() {
                "active"
            } else {
                "off"
            }
        );
    }

    let mut mic_meter_smoothed = 0.0f32;
    let mut sys_frame = [0.0f32; AAC_FRAME_FLOATS];
    let mut mic_frame = [0.0f32; AAC_FRAME_FLOATS];
    let mut mix_frame = [0.0f32; AAC_FRAME_FLOATS];
    let mut pcm_frame = [0i16; AAC_FRAME_FLOATS];

    while !stop.load(Ordering::Relaxed) {
        let now = clock::now();
        let target_pts = now - MIX_DELAY_TICKS;

        let next_frame_end =
            origin_pts + samples_to_ticks(mix_sample_cursor + AAC_FRAME_SAMPLES as i64);

        // If wall-clock jumped far ahead (e.g. PC woke from sleep), resync timeline cleanly.
        if target_pts - next_frame_end > MAX_GAP_FILL_TICKS {
            origin_pts = target_pts;
            mix_sample_cursor = 0;
            mic_highpass.reset();
            mic_noise_gate.reset();
            auto_ducker.reset();
            if let Some(ref buf) = sys_buf
                && let Ok(mut guard) = buf.lock()
            {
                guard.reset_origin(origin_pts);
            }
            if let Some(ref buf) = mic_buf
                && let Ok(mut guard) = buf.lock()
            {
                guard.reset_origin(origin_pts);
            }
            continue;
        }

        let mut produced_frames = 0u32;
        while produced_frames < 8 {
            let frame_start_pts = origin_pts + samples_to_ticks(mix_sample_cursor);
            let frame_end_pts =
                origin_pts + samples_to_ticks(mix_sample_cursor + AAC_FRAME_SAMPLES as i64);

            if clock::now() - MIX_DELAY_TICKS < frame_end_pts {
                break;
            }

            if let Some(ref buf) = sys_buf
                && let Ok(mut guard) = buf.lock()
            {
                guard.pop_frame(mix_sample_cursor, &mut sys_frame, false);
            } else {
                sys_frame.fill(0.0);
            }

            // Protect `TrackRole::System` (as well as `TrackRole::Mix`) against hard clipping
            // from floating-point WASAPI peaks or multichannel downmix overshoots.
            if cfg.record_system {
                for s in sys_frame.iter_mut() {
                    *s = soft_clip(*s);
                }
            }

            // Instant hot microphone mute: always drain `mic_buf` so timestamps stay locked,
            // while replacing samples with silence before mixing and separate-track encoding.
            let is_mic_muted = mic_muted.load(Ordering::Relaxed);
            if let Some(ref buf) = mic_buf
                && let Ok(mut guard) = buf.lock()
            {
                guard.pop_frame(mix_sample_cursor, &mut mic_frame, is_mic_muted);
            } else {
                mic_frame.fill(0.0);
            }

            if !cfg.record_mic || is_mic_muted {
                mic_highpass.reset();
                mic_noise_gate.reset();
                mic_meter_smoothed = 0.0;
                mic_level.store(0.0f32.to_bits(), Ordering::Relaxed);
            } else {
                mic_meter_smoothed = process_mic_dsp(
                    &mut mic_frame,
                    mic_gain,
                    cfg.mic_highpass,
                    &mut mic_highpass,
                    &mut mic_noise_gate,
                    mic_meter_smoothed,
                );
                mic_level.store(mic_meter_smoothed.to_bits(), Ordering::Relaxed);
            }

            // Build Mix track when both sources are active (with optional sidechain auto-ducking
            // and smooth tanh soft clipping above 0.9, leaving `sys_frame` clean for `TrackRole::System`).
            if cfg.record_system && cfg.record_mic {
                auto_ducker.mix_ducked(&sys_frame, &mic_frame, &mut mix_frame);
            }

            for (track_idx, role) in track_roles.iter().copied().enumerate() {
                let src = match role {
                    TrackRole::Mix => &mix_frame,
                    TrackRole::System => &sys_frame,
                    TrackRole::Mic => &mic_frame,
                };
                convert_f32_frame_to_i16(src, &mut pcm_frame);

                encoders[track_idx].encode(&pcm_frame, frame_start_pts, |pts, slice| {
                    if let Ok(mut guard) = ring.lock() {
                        guard.push_audio_slice(track_idx, pts, true, slice);
                    }
                });
            }

            mix_sample_cursor += AAC_FRAME_SAMPLES as i64;
            produced_frames += 1;
        }

        // Sleep until 2 AAC frames (~42.6 ms) are ready (capped to 42 ms for responsive shutdown).
        let next_due =
            origin_pts + samples_to_ticks(mix_sample_cursor + (AAC_FRAME_SAMPLES as i64) * 2);
        let remaining_ticks = next_due - (clock::now() - MIX_DELAY_TICKS);
        let sleep_ms = if remaining_ticks <= 0 {
            1
        } else {
            (remaining_ticks as u64)
                .div_ceil(clock::MILLISECOND as u64)
                .clamp(1, 42)
        };
        thread::sleep(Duration::from_millis(sleep_ms));
    }

    // Explicitly stop and join capture threads before dropping watcher, encoders, MF, and COM.
    drop(thread_guard);
    drop(_device_watcher);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_wave_format_extensible_24_in_32() {
        let ext_24_in_32 = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            Samples: windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 24,
            },
            dwChannelMask: SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
            SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
        };
        let fmt = parse_wave_format(&ext_24_in_32.Format as *const WAVEFORMATEX)
            .expect("valid 24-in-32 WAVEFORMATEXTENSIBLE");
        assert_eq!(fmt.valid_bits, 24);
        assert_eq!(fmt.downmix_mode, DownmixMode::StereoDirect);
        assert_eq!(fmt.encoding, SampleEncoding::I32);
    }
}
