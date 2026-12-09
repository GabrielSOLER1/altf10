//! Windows event-driven WASAPI audio capture (system loopback + microphone),
//! QPC-synchronized mixer, and Media Foundation AAC-LC encoder.

use std::collections::VecDeque;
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

use crate::clock;
use crate::log_info;
use crate::ring::RingBuffer;
use crate::types::{
    AAC_FRAME_SAMPLES, AUDIO_BITRATE, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, AudioCaptureConfig,
    AudioDeviceInfo,
};

/// Mixer runs slightly behind wall-clock QPC so late WASAPI packets arrive in time.
const MIX_DELAY_TICKS: i64 = 80 * clock::MILLISECOND;

/// Below this drift threshold, smooth PI fractional rate nudging tracks QPC clock drift
/// click-free without inserting silence or dropping samples. Beyond this safety threshold,
/// hard resync (silence pad / overlap trim / cursor snap) recovers from real stalls or silence gaps.
const HARD_RESYNC_THRESHOLD_TICKS: i64 = 150 * clock::MILLISECOND;

/// Immediate alignment threshold when WASAPI explicitly reports `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`.
const DISCONTINUITY_RESYNC_TICKS: i64 = 15 * clock::MILLISECOND;

/// Gaps larger than this (e.g. system sleep/wake or long silence) snap the cursor rather than padding.
const MAX_GAP_FILL_TICKS: i64 = 2 * clock::SECOND;

/// Maximum PI adaptive resampling rate nudge (±0.25% = ±2500 ppm, below pitch perception threshold).
const MAX_RATE_ADJUST: f64 = 0.0025;

/// Low-pass smoothing time constant (seconds) for measured QPC packet drift before the PI loop.
const DRIFT_ERR_TAU_SECS: f64 = 0.20;

/// Critically/slightly overdamped PI drift controller gains (`zeta = kp / (2*sqrt(ki)) ≈ 1.10`).
const DRIFT_PI_KP: f64 = 0.12;
const DRIFT_PI_KI: f64 = 0.003;

/// Hard cap on per-source jitter buffer depth (2 seconds of 48 kHz stereo audio).
const MAX_SOURCE_BUFFER_FRAMES: usize = AUDIO_SAMPLE_RATE as usize * 2;

/// Requested WASAPI shared-mode buffer duration (50 ms).
const WASAPI_BUFFER_DURATION_TICKS: i64 = 50 * clock::MILLISECOND;

/// Wait timeouts for event-driven WASAPI capture threads.
const LOOPBACK_EVENT_TIMEOUT_MS: u32 = 20;
const MIC_EVENT_TIMEOUT_MS: u32 = 50;
const POLLING_FALLBACK_SLEEP_MS: u64 = 15;

/// Number of stereo sample frames per AAC-LC frame.
const AAC_FRAME_SIZE: usize = AAC_FRAME_SAMPLES as usize;

/// Number of interleaved f32/i16 values per AAC-LC frame (1024 * 2).
const AAC_FRAME_FLOATS: usize = AAC_FRAME_SIZE * AUDIO_CHANNELS as usize;

/// Exact nominal duration of a 1024-sample frame at 48 kHz in 100-ns ticks (213,333).
const AAC_FRAME_DURATION_TICKS: i64 =
    (AAC_FRAME_SAMPLES as i64 * clock::SECOND) / AUDIO_SAMPLE_RATE as i64;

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
// Audio Format Decoding (`dwChannelMask` + `wValidBitsPerSample`) &
// 4-Tap Catmull-Rom Cubic Resampler with Anti-Aliasing Pre-Filter
// ---------------------------------------------------------------------------

const SPEAKER_FRONT_LEFT: u32 = 0x1;
const SPEAKER_FRONT_RIGHT: u32 = 0x2;
const SPEAKER_FRONT_CENTER: u32 = 0x4;
const SPEAKER_LOW_FREQUENCY: u32 = 0x8;
const SPEAKER_BACK_LEFT: u32 = 0x10;
const SPEAKER_BACK_RIGHT: u32 = 0x20;
const SPEAKER_FRONT_LEFT_OF_CENTER: u32 = 0x40;
const SPEAKER_FRONT_RIGHT_OF_CENTER: u32 = 0x80;
const SPEAKER_BACK_CENTER: u32 = 0x100;
const SPEAKER_SIDE_LEFT: u32 = 0x200;
const SPEAKER_SIDE_RIGHT: u32 = 0x400;
const SPEAKER_TOP_CENTER: u32 = 0x800;
const SPEAKER_TOP_FRONT_LEFT: u32 = 0x1000;
const SPEAKER_TOP_FRONT_CENTER: u32 = 0x2000;
const SPEAKER_TOP_FRONT_RIGHT: u32 = 0x4000;
const SPEAKER_TOP_BACK_LEFT: u32 = 0x8000;
const SPEAKER_TOP_BACK_CENTER: u32 = 0x1_0000;
const SPEAKER_TOP_BACK_RIGHT: u32 = 0x2_0000;

const MAX_DOWNMIX_CHANNELS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SampleEncoding {
    F32,
    I16,
    I24,
    I32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DownmixMode {
    Mono,
    StereoDirect,
    Matrix,
}

#[derive(Clone, Copy, Debug)]
struct WaveFormatInfo {
    sample_rate: u32,
    channels: u16,
    encoding: SampleEncoding,
    valid_bits: u16,
    #[allow(dead_code)]
    channel_mask: u32,
    downmix_mode: DownmixMode,
    downmix_count: usize,
    downmix_weights: [[f32; 2]; MAX_DOWNMIX_CHANNELS],
}

fn speaker_bit_weights(bit: u32) -> [f32; 2] {
    use std::f32::consts::FRAC_1_SQRT_2;
    match bit {
        SPEAKER_FRONT_LEFT => [1.0, 0.0],
        SPEAKER_FRONT_RIGHT => [0.0, 1.0],
        SPEAKER_FRONT_CENTER => [FRAC_1_SQRT_2, FRAC_1_SQRT_2],
        // Exclude LFE from stereo downmix per ITU-R BS.775 to avoid low-end muddiness/clipping.
        SPEAKER_LOW_FREQUENCY => [0.0, 0.0],
        SPEAKER_BACK_LEFT | SPEAKER_SIDE_LEFT => [0.5, 0.0],
        SPEAKER_BACK_RIGHT | SPEAKER_SIDE_RIGHT => [0.0, 0.5],
        SPEAKER_FRONT_LEFT_OF_CENTER => [0.85, 0.35],
        SPEAKER_FRONT_RIGHT_OF_CENTER => [0.35, 0.85],
        SPEAKER_BACK_CENTER
        | SPEAKER_TOP_CENTER
        | SPEAKER_TOP_FRONT_CENTER
        | SPEAKER_TOP_BACK_CENTER => [0.5, 0.5],
        SPEAKER_TOP_FRONT_LEFT | SPEAKER_TOP_BACK_LEFT => [0.5, 0.0],
        SPEAKER_TOP_FRONT_RIGHT | SPEAKER_TOP_BACK_RIGHT => [0.0, 0.5],
        _ => [0.0, 0.0],
    }
}

fn build_downmix_table(
    channels: u16,
    channel_mask: u32,
) -> (DownmixMode, usize, [[f32; 2]; MAX_DOWNMIX_CHANNELS]) {
    let mut weights = [[0.0f32; 2]; MAX_DOWNMIX_CHANNELS];
    let ch = channels as usize;
    if ch == 1 {
        weights[0] = [1.0, 1.0];
        return (DownmixMode::Mono, 1, weights);
    }
    if ch == 2
        && (channel_mask == 0 || channel_mask == (SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT))
    {
        weights[0] = [1.0, 0.0];
        weights[1] = [0.0, 1.0];
        return (DownmixMode::StereoDirect, 2, weights);
    }

    let limit = ch.min(MAX_DOWNMIX_CHANNELS);
    let mut mapped_any = false;

    if channel_mask != 0 {
        // Per Microsoft WAVEFORMATEXTENSIBLE spec, channels appear in order of set bits from LSB to MSB.
        let mut mask = channel_mask;
        let mut idx = 0usize;
        while mask != 0 && idx < limit {
            let bit = 1u32 << mask.trailing_zeros();
            mask &= !bit;
            let w = speaker_bit_weights(bit);
            weights[idx] = w;
            if w[0] > 0.0 || w[1] > 0.0 {
                mapped_any = true;
            }
            idx += 1;
        }
    }

    if !mapped_any {
        // Fallback when `dwChannelMask == 0` or contains no audible speaker bits.
        match ch {
            4 => {
                // Quad: FL, FR, BL, BR
                weights[0] = [1.0, 0.0];
                weights[1] = [0.0, 1.0];
                weights[2] = [0.7, 0.0];
                weights[3] = [0.0, 0.7];
            }
            6 => {
                // 5.1 Windows default order: FL, FR, FC, LFE, BL, BR
                weights[0] = [1.0, 0.0];
                weights[1] = [0.0, 1.0];
                weights[2] = [std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2];
                weights[3] = [0.0, 0.0];
                weights[4] = [0.5, 0.0];
                weights[5] = [0.0, 0.5];
            }
            8 => {
                // 7.1 Windows default order: FL, FR, FC, LFE, BL, BR, SL, SR
                weights[0] = [1.0, 0.0];
                weights[1] = [0.0, 1.0];
                weights[2] = [std::f32::consts::FRAC_1_SQRT_2, std::f32::consts::FRAC_1_SQRT_2];
                weights[3] = [0.0, 0.0];
                weights[4] = [0.4, 0.0];
                weights[5] = [0.0, 0.4];
                weights[6] = [0.4, 0.0];
                weights[7] = [0.0, 0.4];
            }
            _ => {
                weights[0] = [1.0, 0.0];
                weights[1] = [0.0, 1.0];
            }
        }
    }

    // RMS-normalize left and right downmix energy so multichannel mixes stay consistent in loudness
    // without blowing out headroom (further protected by downstream `soft_clip`).
    let mut energy_l = 0.0f32;
    let mut energy_r = 0.0f32;
    for w in &weights[..limit] {
        energy_l += w[0] * w[0];
        energy_r += w[1] * w[1];
    }
    let norm = energy_l.max(energy_r).sqrt();
    if norm > 1.0 {
        let inv = 1.0 / norm;
        for w in &mut weights[..limit] {
            w[0] *= inv;
            w[1] *= inv;
        }
    }

    (DownmixMode::Matrix, limit, weights)
}

impl WaveFormatInfo {
    fn new(
        sample_rate: u32,
        channels: u16,
        encoding: SampleEncoding,
        raw_valid_bits: u16,
        channel_mask: u32,
    ) -> Self {
        let container_bits = match encoding {
            SampleEncoding::I16 => 16,
            SampleEncoding::I24 => 24,
            SampleEncoding::I32 | SampleEncoding::F32 => 32,
        };
        let valid_bits = if raw_valid_bits == 0 || raw_valid_bits > container_bits {
            container_bits
        } else {
            raw_valid_bits
        };
        let (downmix_mode, downmix_count, downmix_weights) =
            build_downmix_table(channels, channel_mask);
        Self {
            sample_rate,
            channels,
            encoding,
            valid_bits,
            channel_mask,
            downmix_mode,
            downmix_count,
            downmix_weights,
        }
    }

    #[inline]
    fn bytes_per_sample(&self) -> usize {
        match self.encoding {
            SampleEncoding::I16 => 2,
            SampleEncoding::I24 => 3,
            SampleEncoding::F32 | SampleEncoding::I32 => 4,
        }
    }

    #[inline]
    fn frame_bytes(&self) -> usize {
        self.channels as usize * self.bytes_per_sample()
    }
}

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

#[inline]
fn read_sample_f32(frame: &[u8], ch: usize, enc: SampleEncoding, valid_bits: u16) -> f32 {
    match enc {
        SampleEncoding::F32 => {
            let off = ch * 4;
            let v = f32::from_le_bytes([frame[off], frame[off + 1], frame[off + 2], frame[off + 3]]);
            if v.is_finite() { v } else { 0.0 }
        }
        SampleEncoding::I16 => {
            let off = ch * 2;
            let mut v = i16::from_le_bytes([frame[off], frame[off + 1]]);
            if valid_bits < 16 {
                let shift = 16 - valid_bits.max(1);
                v = (v >> shift) << shift;
            }
            v as f32 / 32768.0
        }
        SampleEncoding::I24 => {
            let off = ch * 3;
            let raw = (frame[off] as i32)
                | ((frame[off + 1] as i32) << 8)
                | ((frame[off + 2] as i32) << 16);
            // Sign-extend 24-bit integer to 32-bit, masking any invalid LSB padding.
            let mut signed = (raw << 8) >> 8;
            if valid_bits < 24 {
                let shift = 24 - valid_bits.max(1);
                signed = (signed >> shift) << shift;
            }
            signed as f32 / 8_388_608.0
        }
        SampleEncoding::I32 => {
            let off = ch * 4;
            let mut v = i32::from_le_bytes([frame[off], frame[off + 1], frame[off + 2], frame[off + 3]]);
            if valid_bits < 32 {
                // Valid PCM bits in WAVEFORMATEXTENSIBLE are MSB-aligned; mask off unused LSBs.
                let shift = 32 - valid_bits.max(1);
                v = (v >> shift) << shift;
            }
            v as f32 / 2_147_483_648.0
        }
    }
}

/// Decode raw interleaved WASAPI PCM/float bytes into stereo `f32` samples at the device's sample rate.
fn decode_to_stereo_f32(
    bytes: &[u8],
    num_frames: usize,
    fmt: &WaveFormatInfo,
    out: &mut Vec<f32>,
) {
    out.clear();
    out.reserve(num_frames * 2);

    let stride = fmt.frame_bytes();
    let enc = fmt.encoding;
    let valid_bits = fmt.valid_bits;

    match fmt.downmix_mode {
        DownmixMode::Mono => {
            for frame in bytes.chunks_exact(stride).take(num_frames) {
                let s = read_sample_f32(frame, 0, enc, valid_bits);
                out.push(s);
                out.push(s);
            }
        }
        DownmixMode::StereoDirect => {
            for frame in bytes.chunks_exact(stride).take(num_frames) {
                out.push(read_sample_f32(frame, 0, enc, valid_bits));
                out.push(read_sample_f32(frame, 1, enc, valid_bits));
            }
        }
        DownmixMode::Matrix => {
            let count = fmt.downmix_count;
            let weights = &fmt.downmix_weights[..count];
            for frame in bytes.chunks_exact(stride).take(num_frames) {
                let mut l = 0.0f32;
                let mut r = 0.0f32;
                for (c, w) in weights.iter().enumerate() {
                    if w[0] != 0.0 || w[1] != 0.0 {
                        let s = read_sample_f32(frame, c, enc, valid_bits);
                        l += s * w[0];
                        r += s * w[1];
                    }
                }
                out.push(l);
                out.push(r);
            }
        }
    }
}

/// 2nd-order RBJ low-pass biquad section (Direct Form II Transposed) with stereo state.
struct LowPassBiquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    state: [[f32; 2]; 2],
}

impl LowPassBiquad {
    fn new(cutoff_hz: f64, sample_rate: f64, q: f64) -> Self {
        let w0 = 2.0 * std::f64::consts::PI * cutoff_hz / sample_rate;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);

        let a0 = 1.0 + alpha;
        let b0 = (((1.0 - cos_w0) * 0.5) / a0) as f32;
        let b1 = ((1.0 - cos_w0) / a0) as f32;
        let b2 = b0;
        let a1 = ((-2.0 * cos_w0) / a0) as f32;
        let a2 = ((1.0 - alpha) / a0) as f32;

        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            state: [[0.0; 2]; 2],
        }
    }

    #[inline]
    fn reset(&mut self) {
        self.state = [[0.0; 2]; 2];
    }

    #[inline]
    fn process_channel(&mut self, ch: usize, x: f32) -> f32 {
        let [z1, z2] = self.state[ch];
        let y = self.b0 * x + z1;
        let new_z1 = self.b1 * x - self.a1 * y + z2;
        let new_z2 = self.b2 * x - self.a2 * y;
        self.state[ch] = if new_z1.abs() < DENORMAL_FLUSH_THRESHOLD
            && new_z2.abs() < DENORMAL_FLUSH_THRESHOLD
        {
            [0.0, 0.0]
        } else {
            [new_z1, new_z2]
        };
        flush_denormal(y)
    }
}

/// 4th-order Butterworth anti-aliasing low-pass filter (two cascaded biquads)
/// engaged when downsampling > 1.2x (e.g. 96 kHz / 192 kHz -> 48 kHz).
struct AntiAliasLowPass {
    stage1: LowPassBiquad,
    stage2: LowPassBiquad,
}

impl AntiAliasLowPass {
    fn new(src_rate: u32) -> Self {
        // Cutoff at 0.42 * 48 kHz = 20,160 Hz: transparent through 18 kHz, strong attenuation above 24 kHz Nyquist.
        let cutoff = 0.42 * AUDIO_SAMPLE_RATE as f64;
        let fs = src_rate as f64;
        // Exact 4th-order Butterworth section Q factors: 1/(2*cos(pi/8)) and 1/(2*cos(3*pi/8)).
        const Q1: f64 = 0.541_196_100_146_197;
        const Q2: f64 = 1.306_562_964_876_376_6;
        Self {
            stage1: LowPassBiquad::new(cutoff, fs, Q1),
            stage2: LowPassBiquad::new(cutoff, fs, Q2),
        }
    }

    fn reset(&mut self) {
        self.stage1.reset();
        self.stage2.reset();
    }

    fn filter_stereo(&mut self, input: &[f32], output: &mut Vec<f32>) {
        output.clear();
        output.reserve(input.len());
        for frame in input.as_chunks::<2>().0 {
            let l0 = if frame[0].is_finite() { frame[0] } else { 0.0 };
            let r0 = if frame[1].is_finite() { frame[1] } else { 0.0 };
            let l1 = self.stage1.process_channel(0, l0);
            let r1 = self.stage1.process_channel(1, r0);
            output.push(self.stage2.process_channel(0, l1));
            output.push(self.stage2.process_channel(1, r1));
        }
    }
}

#[inline]
fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
    let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let a2 = -0.5 * y0 + 0.5 * y2;
    ((a0 * t + a1) * t + a2) * t + y1
}

/// Click-free stateful 4-tap Catmull-Rom / cubic Hermite resampler from `src_rate` Hz
/// to `AUDIO_SAMPLE_RATE` (48,000 Hz) with optional anti-aliasing LPF (> 1.2x downsampling)
/// and smooth PI fractional rate nudging.
struct CubicResampler {
    src_rate: u32,
    base_step: f64,
    rate_adjust: f64,
    pos: f64,
    hist: [[f32; 2]; 3],
    initialized: bool,
    anti_alias: Option<AntiAliasLowPass>,
    filtered_scratch: Vec<f32>,
}

impl CubicResampler {
    fn new(src_rate: u32) -> Self {
        let base_step = src_rate as f64 / AUDIO_SAMPLE_RATE as f64;
        let anti_alias = if base_step > 1.2 {
            Some(AntiAliasLowPass::new(src_rate))
        } else {
            None
        };
        Self {
            src_rate,
            base_step,
            rate_adjust: 0.0,
            pos: 1.0,
            hist: [[0.0; 2]; 3],
            initialized: false,
            anti_alias,
            filtered_scratch: Vec::new(),
        }
    }

    #[inline]
    fn set_rate_adjust(&mut self, rate_adjust: f64) {
        self.rate_adjust = rate_adjust.clamp(-MAX_RATE_ADJUST, MAX_RATE_ADJUST);
    }

    /// Clear interpolation history and anti-aliasing filter state (e.g. on WASAPI data discontinuity).
    fn reset(&mut self) {
        self.initialized = false;
        self.pos = 1.0;
        self.hist = [[0.0; 2]; 3];
        if let Some(ref mut lpf) = self.anti_alias {
            lpf.reset();
        }
    }

    #[inline]
    fn sample_at(hist: &[[f32; 2]; 3], src: &[f32], idx: usize) -> [f32; 2] {
        if idx < 3 {
            hist[idx]
        } else {
            let p = (idx - 3) * 2;
            [src[p], src[p + 1]]
        }
    }

    /// Resample interleaved stereo `input` into `output`.
    /// Returns the QPC timestamp (100-ns ticks) of the first sample placed into `output`.
    fn process(&mut self, input: &[f32], in_pts: i64, output: &mut Vec<f32>) -> i64 {
        output.clear();
        let n = input.len() / 2;
        if n == 0 {
            return in_pts;
        }

        let src: &[f32] = if let Some(ref mut lpf) = self.anti_alias {
            lpf.filter_stereo(input, &mut self.filtered_scratch);
            &self.filtered_scratch
        } else {
            input
        };

        if !self.initialized {
            let first = [src[0], src[1]];
            self.hist = [first, first, first];
            self.pos = 1.0;
            self.initialized = true;
        }

        let step = self.base_step * (1.0 + self.rate_adjust);
        let first_pos = self.pos;
        let expected_out = ((n as f64 / step) as usize) + 3;
        output.reserve(expected_out * 2);

        // Conceptual buffer `buf[0 .. 3 + n]`:
        //   indices 0..3     = `self.hist[0..3]` (at `in_pts - 3/src_rate .. in_pts - 1/src_rate`)
        //   indices 3..3 + n = `src[0..n]`       (starting at `in_pts`)
        // Invariant: `self.pos >= 1.0`, loop runs while `self.pos < (n + 1) as f64`,
        // guaranteeing `1 <= idx <= n`, so `idx - 1 >= 0` and `idx + 2 <= n + 2 < 3 + n` even when `n == 1`.
        let limit = (n + 1) as f64;
        while self.pos < limit {
            let idx = self.pos.floor() as usize;
            let frac = (self.pos - idx as f64) as f32;
            let y0 = Self::sample_at(&self.hist, src, idx - 1);
            let y1 = Self::sample_at(&self.hist, src, idx);
            let y2 = Self::sample_at(&self.hist, src, idx + 1);
            let y3 = Self::sample_at(&self.hist, src, idx + 2);

            output.push(catmull_rom(y0[0], y1[0], y2[0], y3[0], frac));
            output.push(catmull_rom(y0[1], y1[1], y2[1], y3[1], frac));
            self.pos += step;
        }

        self.pos -= n as f64;

        // Shift the last 3 frames of the conceptual buffer into `self.hist`.
        match n {
            1 => {
                self.hist = [self.hist[1], self.hist[2], [src[0], src[1]]];
            }
            2 => {
                self.hist = [self.hist[2], [src[0], src[1]], [src[2], src[3]]];
            }
            _ => {
                let p0 = (n - 3) * 2;
                let p1 = (n - 2) * 2;
                let p2 = (n - 1) * 2;
                self.hist = [
                    [src[p0], src[p0 + 1]],
                    [src[p1], src[p1 + 1]],
                    [src[p2], src[p2 + 1]],
                ];
            }
        }

        if output.is_empty() {
            return in_pts;
        }

        let offset_ticks =
            ((first_pos - 3.0) * (clock::SECOND as f64 / self.src_rate as f64)).round() as i64;
        in_pts + offset_ticks
    }
}

// ---------------------------------------------------------------------------
// QPC-Synchronized Source Jitter Buffer & PI Clock Drift Controller
// ---------------------------------------------------------------------------

#[inline]
fn samples_to_ticks(samples: i64) -> i64 {
    ((samples as i128 * clock::SECOND as i128) / AUDIO_SAMPLE_RATE as i128) as i64
}

#[inline]
fn ticks_to_samples(ticks: i64) -> i64 {
    ((ticks as i128 * AUDIO_SAMPLE_RATE as i128) / clock::SECOND as i128) as i64
}

/// Critically-damped PI controller that smoothly nudges resampler rate (`±0.25%`)
/// to track hardware audio crystal drift against QPC without audible clicks or jumps.
struct DriftController {
    filtered_err_secs: f64,
    integral: f64,
    rate_adjust: f64,
}

impl DriftController {
    fn new() -> Self {
        Self {
            filtered_err_secs: 0.0,
            integral: 0.0,
            rate_adjust: 0.0,
        }
    }

    /// Clear transient phase error (e.g. after a silence gap or discontinuity) while keeping
    /// the learned crystal frequency offset in `integral`.
    fn reset_error(&mut self) {
        self.filtered_err_secs = 0.0;
        self.rate_adjust = (-self.integral).clamp(-MAX_RATE_ADJUST, MAX_RATE_ADJUST);
    }

    /// Clear both phase error and learned integral (e.g. on origin reset / sleep wake).
    fn reset_all(&mut self) {
        self.filtered_err_secs = 0.0;
        self.integral = 0.0;
        self.rate_adjust = 0.0;
    }

    /// Update controller from `drift_samples = pkt_idx - expected_idx` over packet duration `dt_secs`.
    /// Positive `drift_samples` means the hardware clock is slower than QPC (need negative `rate_adjust`
    /// so the resampler takes smaller steps and produces more output samples per input sample).
    fn update(&mut self, drift_samples: i64, dt_secs: f64) -> f64 {
        let dt = dt_secs.clamp(0.0005, 0.25);
        let err_secs = drift_samples as f64 / AUDIO_SAMPLE_RATE as f64;
        let alpha = 1.0 - (-dt / DRIFT_ERR_TAU_SECS).exp();
        self.filtered_err_secs += alpha * (err_secs - self.filtered_err_secs);

        let raw_output = -(DRIFT_PI_KP * self.filtered_err_secs + self.integral);
        let saturated_high = raw_output >= MAX_RATE_ADJUST && self.filtered_err_secs < 0.0;
        let saturated_low = raw_output <= -MAX_RATE_ADJUST && self.filtered_err_secs > 0.0;

        // Conditional integration (anti-windup): only integrate when not pushing further into saturation.
        if !saturated_high && !saturated_low {
            self.integral = (self.integral + DRIFT_PI_KI * self.filtered_err_secs * dt)
                .clamp(-MAX_RATE_ADJUST, MAX_RATE_ADJUST);
        }

        self.rate_adjust =
            (-(DRIFT_PI_KP * self.filtered_err_secs + self.integral)).clamp(-MAX_RATE_ADJUST, MAX_RATE_ADJUST);
        self.rate_adjust
    }
}

struct SourceBuffer {
    origin_pts: i64,
    start_sample: i64,
    initialized: bool,
    samples: VecDeque<f32>,
    drift_ctrl: DriftController,
}

impl SourceBuffer {
    fn new(origin_pts: i64) -> Self {
        Self {
            origin_pts,
            start_sample: 0,
            initialized: false,
            samples: VecDeque::with_capacity(AUDIO_SAMPLE_RATE as usize / 2),
            drift_ctrl: DriftController::new(),
        }
    }

    fn reset_origin(&mut self, new_origin_pts: i64) {
        self.origin_pts = new_origin_pts;
        self.start_sample = 0;
        self.initialized = false;
        self.samples.clear();
        self.drift_ctrl.reset_all();
    }

    fn hard_resync_push(&mut self, pkt_idx: i64, drift_samples: i64, drift_ticks: i64, stereo: &[f32]) {
        let frames = stereo.len() / 2;
        if drift_samples > 0 {
            if drift_ticks <= MAX_GAP_FILL_TICKS {
                let pad = (drift_samples as usize).min(MAX_SOURCE_BUFFER_FRAMES);
                self.samples.extend(std::iter::repeat_n(0.0f32, pad * 2));
                self.samples.extend(stereo.iter().copied());
                self.drift_ctrl.reset_error();
            } else {
                self.samples.clear();
                self.start_sample = pkt_idx;
                self.samples.extend(stereo.iter().copied());
                self.drift_ctrl.reset_all();
            }
        } else {
            let overlap_frames = (-drift_samples) as usize;
            if drift_ticks > MAX_GAP_FILL_TICKS {
                self.samples.clear();
                self.start_sample = pkt_idx;
                self.samples.extend(stereo.iter().copied());
                self.drift_ctrl.reset_all();
            } else {
                if overlap_frames < frames {
                    self.samples
                        .extend(stereo[overlap_frames * 2..].iter().copied());
                }
                self.drift_ctrl.reset_error();
            }
        }
    }

    /// Push interleaved stereo 48 kHz `f32` samples stamped at QPC `pkt_pts`.
    /// Returns the updated fractional resampler rate adjustment (`±0.25%`).
    #[allow(dead_code)]
    fn push(&mut self, pkt_pts: i64, stereo: &[f32]) -> f64 {
        self.push_with_flags(pkt_pts, stereo, false, false)
    }

    /// Push interleaved stereo 48 kHz `f32` samples with WASAPI discontinuity and timestamp-error flags.
    /// Returns the updated fractional resampler rate adjustment (`±0.25%`).
    fn push_with_flags(
        &mut self,
        pkt_pts: i64,
        stereo: &[f32],
        discontinuity: bool,
        timestamp_error: bool,
    ) -> f64 {
        let frames = stereo.len() / 2;
        if frames == 0 {
            return self.drift_ctrl.rate_adjust;
        }

        let pkt_idx = ticks_to_samples(pkt_pts - self.origin_pts);

        if !self.initialized || self.samples.is_empty() {
            self.start_sample = pkt_idx;
            self.initialized = true;
            self.samples.clear();
            self.samples.extend(stereo.iter().copied());
            self.drift_ctrl.reset_error();
        } else if timestamp_error {
            // Unreliable QPC timestamp: append contiguously without shifting cursor or poisoning PI drift.
            self.samples.extend(stereo.iter().copied());
        } else {
            let buffered_frames = (self.samples.len() / 2) as i64;
            let expected_idx = self.start_sample + buffered_frames;
            let drift_samples = pkt_idx - expected_idx;
            let drift_ticks = samples_to_ticks(drift_samples.abs());

            if discontinuity {
                // Explicit WASAPI discontinuity: do not feed the jump into the PI clock estimator.
                self.drift_ctrl.reset_error();
                if drift_ticks <= DISCONTINUITY_RESYNC_TICKS {
                    self.samples.extend(stereo.iter().copied());
                } else {
                    self.hard_resync_push(pkt_idx, drift_samples, drift_ticks, stereo);
                }
            } else if drift_ticks <= HARD_RESYNC_THRESHOLD_TICKS {
                // Within smooth tracking range: append click-free and nudge resampler rate via PI loop.
                self.samples.extend(stereo.iter().copied());
                let dt_secs = frames as f64 / AUDIO_SAMPLE_RATE as f64;
                self.drift_ctrl.update(drift_samples, dt_secs);
            } else {
                // Large gap / stall / clock jump > 150 ms: fall back to hard resync safety threshold.
                self.hard_resync_push(pkt_idx, drift_samples, drift_ticks, stereo);
            }
        }

        // Enforce hard memory cap so a paused reader can never grow unboundedly.
        let cur_frames = self.samples.len() / 2;
        if cur_frames > MAX_SOURCE_BUFFER_FRAMES {
            let drop_frames = cur_frames - MAX_SOURCE_BUFFER_FRAMES;
            self.samples.drain(..drop_frames * 2);
            self.start_sample += drop_frames as i64;
        }

        self.drift_ctrl.rate_adjust
    }

    /// Extract exactly `AAC_FRAME_SIZE` stereo frames covering `[mix_idx, mix_idx + AAC_FRAME_SIZE)`.
    /// When `muted` is true, advances and drains the source cursor identically while leaving `out` silent.
    fn pop_frame(&mut self, mix_idx: i64, out: &mut [f32; AAC_FRAME_FLOATS], muted: bool) {
        out.fill(0.0);
        if !self.initialized || self.samples.is_empty() {
            return;
        }

        // Drop any stale samples strictly before `mix_idx`.
        if self.start_sample < mix_idx {
            let buffered = (self.samples.len() / 2) as i64;
            let drop_frames = (mix_idx - self.start_sample).min(buffered) as usize;
            self.samples.drain(..drop_frames * 2);
            self.start_sample += drop_frames as i64;
        }

        if self.samples.is_empty() {
            return;
        }

        let offset = (self.start_sample - mix_idx) as usize;
        if offset >= AAC_FRAME_SIZE {
            // Buffered samples lie in the future; emit silence for this frame.
            return;
        }

        let avail = (self.samples.len() / 2).min(AAC_FRAME_SIZE - offset);
        if muted {
            self.samples.drain(..avail * 2);
        } else {
            let dst_start = offset * 2;
            let dst = &mut out[dst_start..dst_start + avail * 2];
            for (d, s) in dst.iter_mut().zip(self.samples.drain(..avail * 2)) {
                *d = s;
            }
        }
        self.start_sample += avail as i64;
    }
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
// DSP Helpers (Soft Clipping, 80 Hz High-Pass, Noise Gate & PCM Conversion)
// ---------------------------------------------------------------------------

/// 80 Hz 2nd-order Butterworth high-pass cutoff for microphone rumble/plosive removal.
const MIC_HIGHPASS_CUTOFF_HZ: f32 = 80.0;

/// Sub-audible denormal flush threshold to prevent x86/x64 subnormal CPU spikes during silence.
const DENORMAL_FLUSH_THRESHOLD: f32 = 1e-20;

/// Noise gate open threshold at or below this dBFS value disables the gate (pure bypass).
const NOISE_GATE_DISABLED_DB: i32 = -60;

/// Hysteresis margin below the open threshold (in dB) to prevent chatter near threshold.
const NOISE_GATE_HYSTERESIS_DB: f32 = 4.0;

/// Peak envelope detector release time constant (seconds) so zero-crossings do not chatter.
const NOISE_GATE_ENV_RELEASE_SECS: f32 = 0.020;

/// Hold duration (seconds) the gate stays open after the envelope drops below `close_thresh`.
const NOISE_GATE_HOLD_SECS: f32 = 0.120;

/// Smooth linear gain attack duration (seconds) from closed (`0.0`) to fully open (`1.0`).
const NOISE_GATE_ATTACK_SECS: f32 = 0.005;

/// Exponential gain release time constant (seconds) for natural fade-out of voice tails
/// (~95% attenuation / -26 dB at 150 ms, ~99.8% / -52 dB at 300 ms).
const NOISE_GATE_RELEASE_TAU_SECS: f32 = 0.050;

#[inline]
fn flush_denormal(x: f32) -> f32 {
    if x.abs() < DENORMAL_FLUSH_THRESHOLD {
        0.0
    } else {
        x
    }
}

/// 80 Hz 2nd-order Butterworth biquad high-pass filter (RBJ Audio EQ Cookbook, Direct Form II Transposed).
/// Pure stack `f32` state with independent Left/Right channels and denormal flushing.
struct HighPass80Hz {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    state: [[f32; 2]; 2],
}

impl HighPass80Hz {
    fn new(sample_rate: f32) -> Self {
        let f0 = MIC_HIGHPASS_CUTOFF_HZ as f64;
        let fs = sample_rate as f64;
        let q = std::f64::consts::FRAC_1_SQRT_2;

        let w0 = 2.0 * std::f64::consts::PI * f0 / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);

        let a0 = 1.0 + alpha;
        let b0 = (((1.0 + cos_w0) * 0.5) / a0) as f32;
        let b1 = -2.0 * b0;
        let b2 = b0;
        let a1 = ((-2.0 * cos_w0) / a0) as f32;
        let a2 = ((1.0 - alpha) / a0) as f32;

        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            state: [[0.0; 2]; 2],
        }
    }

    #[inline]
    fn reset(&mut self) {
        self.state = [[0.0; 2]; 2];
    }

    #[inline]
    fn process_channel(&mut self, ch: usize, x: f32) -> f32 {
        let x = if x.is_finite() { x } else { 0.0 };
        let [z1, z2] = self.state[ch];
        let y = self.b0 * x + z1;
        let new_z1 = self.b1 * x - self.a1 * y + z2;
        let new_z2 = self.b2 * x - self.a2 * y;
        // Flush both state variables jointly once both fall below 1e-20 so we avoid
        // x86/x64 subnormal spikes without exciting a zero-crossing limit cycle.
        self.state[ch] = if new_z1.abs() < DENORMAL_FLUSH_THRESHOLD
            && new_z2.abs() < DENORMAL_FLUSH_THRESHOLD
        {
            [0.0, 0.0]
        } else {
            [new_z1, new_z2]
        };
        flush_denormal(y)
    }

    /// Process interleaved stereo `f32` samples in-place.
    fn process_stereo(&mut self, stereo: &mut [f32]) {
        for frame in stereo.as_chunks_mut::<2>().0 {
            frame[0] = self.process_channel(0, frame[0]);
            frame[1] = self.process_channel(1, frame[1]);
        }
    }
}

/// Smooth stereo noise gate with 4 dB hysteresis, 120 ms hold, ~5 ms attack, and ~150 ms release.
/// Disabled (pure bypass) when `open_threshold_db <= -60`. Zero heap allocations.
struct NoiseGate {
    enabled: bool,
    open_thresh: f32,
    close_thresh: f32,
    env_release_coeff: f32,
    attack_step: f32,
    release_decay: f32,
    hold_samples: u32,
    env: f32,
    is_open: bool,
    hold_remaining: u32,
    gain: f32,
}

impl NoiseGate {
    fn new(open_threshold_db: i32, sample_rate: f32) -> Self {
        let enabled = open_threshold_db > NOISE_GATE_DISABLED_DB;
        let open_db = open_threshold_db as f32;
        let close_db = open_db - NOISE_GATE_HYSTERESIS_DB;
        let open_thresh = 10.0f32.powf(open_db / 20.0);
        let close_thresh = 10.0f32.powf(close_db / 20.0);

        let env_release_coeff = (-1.0 / (NOISE_GATE_ENV_RELEASE_SECS * sample_rate)).exp();
        let attack_step = 1.0 / (NOISE_GATE_ATTACK_SECS * sample_rate).max(1.0);
        let release_decay = (-1.0 / (NOISE_GATE_RELEASE_TAU_SECS * sample_rate)).exp();
        let hold_samples = (NOISE_GATE_HOLD_SECS * sample_rate).round() as u32;

        Self {
            enabled,
            open_thresh,
            close_thresh,
            env_release_coeff,
            attack_step,
            release_decay,
            hold_samples,
            env: 0.0,
            is_open: false,
            hold_remaining: 0,
            gain: if enabled { 0.0 } else { 1.0 },
        }
    }

    #[inline]
    fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[inline]
    fn reset(&mut self) {
        self.env = 0.0;
        self.is_open = false;
        self.hold_remaining = 0;
        self.gain = if self.enabled { 0.0 } else { 1.0 };
    }

    /// Process interleaved stereo `f32` samples in-place.
    fn process_stereo(&mut self, stereo: &mut [f32]) {
        if !self.enabled {
            return;
        }

        for frame in stereo.as_chunks_mut::<2>().0 {
            let l = if frame[0].is_finite() { frame[0] } else { 0.0 };
            let r = if frame[1].is_finite() { frame[1] } else { 0.0 };
            let level = l.abs().max(r.abs());

            // Fast peak envelope follower (instant attack, ~20 ms release).
            if level > self.env {
                self.env = level;
            } else {
                self.env = flush_denormal(level + (self.env - level) * self.env_release_coeff);
            }

            // Hysteresis state machine with 120 ms hold timer.
            if !self.is_open {
                if self.env >= self.open_thresh {
                    self.is_open = true;
                    self.hold_remaining = self.hold_samples;
                }
            } else if self.env >= self.close_thresh {
                self.hold_remaining = self.hold_samples;
            } else if self.hold_remaining > 0 {
                self.hold_remaining -= 1;
            } else {
                self.is_open = false;
            }

            // Smooth gain envelope (~5 ms linear attack, ~150 ms smooth exponential release).
            if self.is_open {
                self.gain = (self.gain + self.attack_step).min(1.0);
            } else {
                self.gain *= self.release_decay;
                if self.gain < 1e-5 {
                    self.gain = 0.0;
                }
            }

            frame[0] = l * self.gain;
            frame[1] = r * self.gain;
        }
    }
}

/// Default sidechain attenuation when microphone voice is active (`-9 dB` ≈ 0.355x).
const AUTO_DUCK_DEFAULT_DB: f32 = -9.0;

/// Default sidechain trigger threshold (`-35 dBFS`).
const AUTO_DUCK_DEFAULT_THRESHOLD_DB: f32 = -35.0;

/// Sidechain peak envelope release time constant (seconds).
const AUTO_DUCK_ENV_RELEASE_SECS: f32 = 0.020;

/// Fast ducking attack duration (~10 ms to reach 95% of target attenuation).
const AUTO_DUCK_ATTACK_SECS: f32 = 0.010;

/// Brief hold duration (~80 ms) to bridge short gaps between syllables without pumping.
const AUTO_DUCK_HOLD_SECS: f32 = 0.080;

/// Smooth ducking release duration (~300 ms to recover 95% back to unity gain).
const AUTO_DUCK_RELEASE_SECS: f32 = 0.300;

/// Sidechain auto-ducker that smoothly attenuates system audio when microphone speech
/// exceeds the trigger threshold. Fast attack (~10 ms), brief hold (~80 ms), smooth
/// exponential release (~300 ms). Zero heap allocations.
pub(crate) struct AutoDucker {
    enabled: bool,
    threshold: f32,
    duck_gain: f32,
    env_release_coeff: f32,
    attack_coeff: f32,
    release_coeff: f32,
    hold_samples: u32,
    env: f32,
    hold_remaining: u32,
    gain: f32,
}

impl AutoDucker {
    /// Create a configured sidechain auto-ducker.
    /// `duck_db` is the target gain reduction in dB (e.g. `-9.0`); values `>= 0.0` or `!enabled` bypass.
    pub(crate) fn new(enabled: bool, duck_db: f32, threshold_db: f32, sample_rate: f32) -> Self {
        let clamped_duck_db = duck_db.clamp(-24.0, 0.0);
        let active = enabled && clamped_duck_db < -0.1;
        let duck_gain = if active {
            10.0f32.powf(clamped_duck_db / 20.0)
        } else {
            1.0
        };
        let threshold = 10.0f32.powf(threshold_db.clamp(-60.0, 0.0) / 20.0);
        let sr = sample_rate.max(1.0);

        let env_release_coeff = (-1.0 / (AUTO_DUCK_ENV_RELEASE_SECS * sr)).exp();
        // 3 time constants => 1 - e^-3 ≈ 95% transition in the target attack/release window.
        let attack_coeff = 1.0 - (-3.0 / (AUTO_DUCK_ATTACK_SECS * sr)).exp();
        let release_coeff = 1.0 - (-3.0 / (AUTO_DUCK_RELEASE_SECS * sr)).exp();
        let hold_samples = (AUTO_DUCK_HOLD_SECS * sr).round() as u32;

        Self {
            enabled: active,
            threshold,
            duck_gain,
            env_release_coeff,
            attack_coeff,
            release_coeff,
            hold_samples,
            env: 0.0,
            hold_remaining: 0,
            gain: 1.0,
        }
    }

    /// Create an auto-ducker with standard defaults (`-9 dB` attenuation, `-35 dBFS` trigger).
    pub(crate) fn with_defaults(enabled: bool, sample_rate: f32) -> Self {
        Self::new(
            enabled,
            AUTO_DUCK_DEFAULT_DB,
            AUTO_DUCK_DEFAULT_THRESHOLD_DB,
            sample_rate,
        )
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn current_gain(&self) -> f32 {
        self.gain
    }

    #[inline]
    pub(crate) fn reset(&mut self) {
        self.env = 0.0;
        self.hold_remaining = 0;
        self.gain = 1.0;
    }

    #[inline]
    fn step_gain(&mut self, mic_l: f32, mic_r: f32) -> f32 {
        let l = if mic_l.is_finite() { mic_l.abs() } else { 0.0 };
        let r = if mic_r.is_finite() { mic_r.abs() } else { 0.0 };
        let level = l.max(r);

        if level > self.env {
            self.env = level;
        } else {
            self.env = flush_denormal(level + (self.env - level) * self.env_release_coeff);
        }

        if self.env >= self.threshold {
            self.hold_remaining = self.hold_samples;
        } else if self.hold_remaining > 0 {
            self.hold_remaining -= 1;
        }

        let target = if self.hold_remaining > 0 {
            self.duck_gain
        } else {
            1.0
        };
        let coeff = if target < self.gain {
            self.attack_coeff
        } else {
            self.release_coeff
        };
        self.gain += (target - self.gain) * coeff;
        if target >= 1.0 && (1.0 - self.gain) < 1e-5 {
            self.gain = 1.0;
        }
        self.gain
    }

    /// Attenuate interleaved stereo `sys_stereo` in-place using `mic_sidechain` as the trigger.
    #[allow(dead_code)]
    pub(crate) fn process_stereo(&mut self, sys_stereo: &mut [f32], mic_sidechain: &[f32]) {
        if !self.enabled {
            return;
        }
        for (sys, mic) in sys_stereo
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(mic_sidechain.as_chunks::<2>().0.iter())
        {
            let g = self.step_gain(mic[0], mic[1]);
            sys[0] *= g;
            sys[1] *= g;
        }
    }

    /// Mix `sys_stereo` and `mic_stereo` into `out_mix` with sidechain ducking on system audio
    /// and smooth `soft_clip`, leaving `sys_stereo` intact for a separate clean `System` track.
    pub(crate) fn mix_ducked(
        &mut self,
        sys_stereo: &[f32],
        mic_stereo: &[f32],
        out_mix: &mut [f32],
    ) {
        if !self.enabled {
            for ((dst, &s), &m) in out_mix
                .iter_mut()
                .zip(sys_stereo.iter())
                .zip(mic_stereo.iter())
            {
                *dst = soft_clip(s + m);
            }
            return;
        }
        for ((dst, sys), mic) in out_mix
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(sys_stereo.as_chunks::<2>().0.iter())
            .zip(mic_stereo.as_chunks::<2>().0.iter())
        {
            let g = self.step_gain(mic[0], mic[1]);
            dst[0] = soft_clip(sys[0] * g + mic[0]);
            dst[1] = soft_clip(sys[1] * g + mic[1]);
        }
    }
}

/// Apply the microphone DSP chain in clean acoustic order:
/// 1. Optional 80 Hz high-pass filter (removes DC/rumble/plosives BEFORE gain & soft-clip!)
/// 2. Linear gain + smooth `soft_clip`
/// 3. Pre-gate VU meter measurement
/// 4. Optional smooth hysteresis noise gate
fn process_mic_dsp(
    mic_frame: &mut [f32; AAC_FRAME_FLOATS],
    mic_gain: f32,
    use_highpass: bool,
    highpass: &mut HighPass80Hz,
    noise_gate: &mut NoiseGate,
    prev_vu: f32,
) -> f32 {
    // 1. Optional 80 Hz 2nd-order Butterworth high-pass filter FIRST so DC offset / rumble
    //    cannot be amplified into the soft clipper and cause intermodulation distortion.
    if use_highpass {
        highpass.process_stereo(mic_frame);
    }

    // 2. Apply microphone linear gain with smooth soft clipping.
    for s in mic_frame.iter_mut() {
        *s = soft_clip(*s * mic_gain);
    }

    // 3. Live microphone VU meter (pre-gate, post-highpass + post-gain) so the
    //    Settings meter always reflects the live mic level vs. gate threshold.
    let smoothed_vu = compute_mic_vu_level(mic_frame, prev_vu);

    // 4. Optional smooth noise gate with hysteresis before Mix and Mic encoding.
    if noise_gate.is_enabled() {
        noise_gate.process_stereo(mic_frame);
    }

    smoothed_vu
}

/// Smooth `tanh` soft clipper with a transparent linear region up to `|x| <= 0.9`.
#[inline]
fn soft_clip(x: f32) -> f32 {
    const KNEE: f32 = 0.9;
    const HEADROOM: f32 = 1.0 - KNEE;
    if !x.is_finite() {
        return 0.0;
    }
    let abs_x = x.abs();
    if abs_x <= KNEE {
        x
    } else {
        x.signum() * (KNEE + HEADROOM * ((abs_x - KNEE) / HEADROOM).tanh())
    }
}

#[inline]
fn f32_to_i16(x: f32) -> i16 {
    if !x.is_finite() {
        return 0;
    }
    (x.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

fn convert_f32_frame_to_i16(src: &[f32; AAC_FRAME_FLOATS], dst: &mut [i16; AAC_FRAME_FLOATS]) {
    for (s, d) in src.iter().zip(dst.iter_mut()) {
        *d = f32_to_i16(*s);
    }
}

/// Compute smoothed perceptual microphone level in `[0.0, 1.0]` (`-54 dB .. 0 dB`).
/// Instant attack with smooth `0.78` release decay per 21.3 ms AAC frame.
fn compute_mic_vu_level(frame: &[f32; AAC_FRAME_FLOATS], prev_smoothed: f32) -> f32 {
    const MIN_DB: f32 = -54.0;
    const RELEASE_DECAY: f32 = 0.78;

    let mut sum_sq = 0.0f32;
    for &s in frame {
        sum_sq += s * s;
    }
    let rms = (sum_sq / (AAC_FRAME_FLOATS as f32)).sqrt();
    let normalized = if rms.is_finite() && rms > 1e-6 {
        let db = 20.0 * rms.log10();
        ((db - MIN_DB) / (-MIN_DB)).clamp(0.0, 1.0)
    } else {
        0.0
    };

    if normalized >= prev_smoothed {
        normalized
    } else {
        let decayed = (prev_smoothed * RELEASE_DECAY).max(normalized);
        if decayed < 0.002 { 0.0 } else { decayed }
    }
}

// ---------------------------------------------------------------------------
// Main Audio Pipeline Entry Point (Mixer + Per-Track AAC Encoders)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackRole {
    Mix,
    System,
    Mic,
}

/// Compute encoder track roles matching `AudioCaptureConfig::track_names()` 1-to-1.
fn track_roles_for_config(cfg: &AudioCaptureConfig) -> Vec<TrackRole> {
    match (cfg.record_system, cfg.record_mic, cfg.separate_tracks) {
        (false, false, _) => Vec::new(),
        (true, false, _) => vec![TrackRole::System],
        (false, true, _) => vec![TrackRole::Mic],
        (true, true, false) => vec![TrackRole::Mix],
        (true, true, true) => vec![TrackRole::Mix, TrackRole::System, TrackRole::Mic],
    }
}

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
    // Wave B (`sys-features`): replace `false` with `cfg.auto_duck` to enable sidechain ducking.
    let mut auto_ducker = AutoDucker::with_defaults(false, AUDIO_SAMPLE_RATE as f32);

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

    const TEST_SR: f32 = AUDIO_SAMPLE_RATE as f32;

    fn gen_stereo_sine(freq_hz: f32, amp: f32, num_frames: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(num_frames * 2);
        for i in 0..num_frames {
            let phase = 2.0 * std::f32::consts::PI * freq_hz * (i as f32) / TEST_SR;
            let s = amp * phase.sin();
            out.push(s);
            out.push(s);
        }
        out
    }

    fn rms(samples: &[f32]) -> f32 {
        let sum_sq: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
        (sum_sq / (samples.len().max(1) as f64)).sqrt() as f32
    }

    fn db_from_ratio(ratio: f32) -> f32 {
        20.0 * ratio.max(1e-12).log10()
    }

    #[test]
    fn highpass_80hz_attenuates_dc_and_20hz_and_passes_1000hz() {
        // 1. DC rejection with independent L/R polarity.
        let mut hp = HighPass80Hz::new(TEST_SR);
        let frames = AUDIO_SAMPLE_RATE as usize; // 1.0 s
        let mut dc = Vec::with_capacity(frames * 2);
        for _ in 0..frames {
            dc.push(0.5);
            dc.push(-0.5);
        }
        hp.process_stereo(&mut dc);
        let tail = &dc[(frames * 3 / 4) * 2..];
        let max_dc_residual = tail.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(
            max_dc_residual < 1e-4,
            "DC residual too high: {max_dc_residual}"
        );

        // 2. 20 Hz sine wave attenuated > 20 dB (theoretical 2nd-order Butterworth: ~24.1 dB).
        hp.reset();
        let mut sine_20 = gen_stereo_sine(20.0, 0.8, frames);
        let in_rms_20 = rms(&sine_20[frames..]);
        hp.process_stereo(&mut sine_20);
        let out_rms_20 = rms(&sine_20[frames..]);
        let atten_20_db = -db_from_ratio(out_rms_20 / in_rms_20);
        assert!(
            atten_20_db > 20.0,
            "20 Hz attenuation expected > 20 dB, got {atten_20_db:.2} dB"
        );

        // 3. 1000 Hz sine wave passes with near-unity gain (within ±0.5 dB).
        hp.reset();
        let half_sec = (AUDIO_SAMPLE_RATE / 2) as usize;
        let mut sine_1k = gen_stereo_sine(1000.0, 0.8, half_sec);
        let in_rms_1k = rms(&sine_1k[half_sec..]);
        hp.process_stereo(&mut sine_1k);
        let out_rms_1k = rms(&sine_1k[half_sec..]);
        let gain_1k_db = db_from_ratio(out_rms_1k / in_rms_1k);
        assert!(
            gain_1k_db.abs() < 0.5,
            "1000 Hz gain expected within ±0.5 dB, got {gain_1k_db:.3} dB"
        );

        // 4. Independent L/R state and denormal flushing during silence.
        hp.reset();
        let mut stereo_mix = Vec::with_capacity(half_sec * 2);
        for i in 0..half_sec {
            let phase = 2.0 * std::f32::consts::PI * 1000.0 * (i as f32) / TEST_SR;
            stereo_mix.push(0.5 * phase.sin());
            stereo_mix.push(0.5);
        }
        hp.process_stereo(&mut stereo_mix);
        let mut left_tail = Vec::new();
        let mut right_tail = Vec::new();
        for pair in stereo_mix[(half_sec / 2) * 2..].as_chunks::<2>().0 {
            left_tail.push(pair[0]);
            right_tail.push(pair[1]);
        }
        assert!(rms(&left_tail) > 0.3, "Left 1 kHz channel should pass");
        assert!(rms(&right_tail) < 1e-3, "Right DC channel should be blocked");

        let mut silence = vec![0.0f32; AUDIO_SAMPLE_RATE as usize * 4];
        hp.process_stereo(&mut silence);
        assert_eq!(hp.state, [[0.0; 2]; 2], "Filter state should flush cleanly to 0");
    }

    #[test]
    fn noise_gate_disabled_bypasses_unmodified() {
        for db in [-60, -70] {
            let mut gate = NoiseGate::new(db, TEST_SR);
            assert!(!gate.is_enabled());

            let orig = gen_stereo_sine(440.0, 0.001, 2048);
            let mut buf = orig.clone();
            gate.process_stereo(&mut buf);
            assert_eq!(buf, orig, "Disabled noise gate ({db} dB) must bypass unmodified");
        }
    }

    #[test]
    fn noise_gate_attenuates_quiet_signal_below_open_threshold() {
        let mut gate = NoiseGate::new(-30, TEST_SR);
        assert!(gate.is_enabled());

        // -40 dBFS (0.01) is well below -30 dBFS open threshold (~0.0316).
        let mut quiet = gen_stereo_sine(440.0, 0.01, (AUDIO_SAMPLE_RATE / 2) as usize);
        gate.process_stereo(&mut quiet);
        assert!(
            rms(&quiet) < 1e-5,
            "Quiet signal below open_thresh must remain silenced"
        );
    }

    #[test]
    fn noise_gate_opens_quickly_on_loud_signal() {
        let mut gate = NoiseGate::new(-30, TEST_SR);

        // Loud -12 dBFS (0.25) 1 kHz sine should ramp smoothly over ~5 ms to ~1.0 gain.
        let frames_2_5ms = (0.0025 * TEST_SR) as usize;
        let mut ramp_in = gen_stereo_sine(1000.0, 0.25, frames_2_5ms);
        gate.process_stereo(&mut ramp_in);
        assert!(
            gate.gain > 0.1 && gate.gain < 0.9,
            "Expected smooth mid-attack gain at 2.5 ms, got {}",
            gate.gain
        );

        let frames_10ms = (0.010 * TEST_SR) as usize;
        let orig = gen_stereo_sine(1000.0, 0.25, frames_10ms);
        let mut loud = orig.clone();
        gate.process_stereo(&mut loud);
        assert!(
            gate.gain >= 0.999,
            "Gate should reach ~1.0 gain after attack, got {}",
            gate.gain
        );
        let tail_start = (frames_10ms / 2) * 2;
        let ratio = rms(&loud[tail_start..]) / rms(&orig[tail_start..]);
        assert!(
            (ratio - 1.0).abs() < 0.01,
            "Open gate should pass loud signal at ~1.0 gain, got ratio {ratio}"
        );
    }

    #[test]
    fn noise_gate_hysteresis_hold_and_smooth_release() {
        // open_db = -30 dBFS (~0.03162), close_db = -34 dBFS (~0.01995).
        let mut gate = NoiseGate::new(-30, TEST_SR);
        let mid_amp = 10.0f32.powf(-32.0 / 20.0); // -32 dBFS: strictly between close and open

        // 1. Starting closed, a -32 dBFS signal (between close and open) must NOT open the gate.
        let mut mid_closed = gen_stereo_sine(1000.0, mid_amp, (0.100 * TEST_SR) as usize);
        gate.process_stereo(&mut mid_closed);
        assert!(!gate.is_open);
        assert_eq!(gate.gain, 0.0);

        // 2. Loud -12 dBFS signal opens the gate cleanly.
        let mut loud = gen_stereo_sine(1000.0, 0.25, (0.020 * TEST_SR) as usize);
        gate.process_stereo(&mut loud);
        assert!(gate.is_open);
        assert!(gate.gain >= 0.999);

        // 3. Dropping to -32 dBFS (between close and open) MUST stay open indefinitely (hysteresis).
        let mut mid_open = gen_stereo_sine(1000.0, mid_amp, (0.300 * TEST_SR) as usize);
        gate.process_stereo(&mut mid_open);
        assert!(
            gate.is_open && gate.gain >= 0.999,
            "Hysteresis should keep gate open between close_thresh and open_thresh (gain={})",
            gate.gain
        );

        // 4. Dropping below close_thresh (-50 dBFS): must stay open during the 120 ms hold period.
        let quiet_amp = 10.0f32.powf(-50.0 / 20.0);
        let mut during_hold = gen_stereo_sine(1000.0, quiet_amp, (0.100 * TEST_SR) as usize);
        gate.process_stereo(&mut during_hold);
        assert!(
            gate.is_open && gate.gain >= 0.999,
            "Gate should stay open during the 120 ms hold window (gain={})",
            gate.gain
        );

        // 5. After hold expires, gate releases smoothly over ~150 ms (not an instant cut).
        let mut mid_release = gen_stereo_sine(1000.0, quiet_amp, (0.080 * TEST_SR) as usize);
        gate.process_stereo(&mut mid_release);
        assert!(
            !gate.is_open && gate.gain > 0.05 && gate.gain < 0.85,
            "Expected smooth mid-release gain after hold expires, got is_open={}, gain={}",
            gate.is_open,
            gate.gain
        );

        // 6. After full release settles, signal is attenuated to ~0.
        let mut after_release = gen_stereo_sine(1000.0, quiet_amp, (0.350 * TEST_SR) as usize);
        gate.process_stereo(&mut after_release);
        assert!(
            gate.gain < 0.005,
            "Gate gain should decay to ~0 after release, got {}",
            gate.gain
        );
        let tail = &after_release[(after_release.len() * 3 / 4)..];
        let max_tail = tail.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(
            max_tail < 1e-4,
            "Quiet signal after release should be attenuated to ~0, got peak {max_tail}"
        );
    }

    #[test]
    fn cubic_resampler_48khz_identity_and_small_packets() {
        let mut rs = CubicResampler::new(AUDIO_SAMPLE_RATE);
        let mut out = Vec::new();
        let src = gen_stereo_sine(1000.0, 0.5, 480);
        let pts = rs.process(&src, 1_000_000, &mut out);
        assert_eq!(out.len(), src.len());
        // 2-sample algorithmic latency at 48 kHz = 417 ticks (41.67 us).
        let expected_pts = 1_000_000 - ((2.0 * clock::SECOND as f64) / AUDIO_SAMPLE_RATE as f64).round() as i64;
        assert_eq!(pts, expected_pts);
        // After the 2-sample startup boundary, samples are bit-exact identity at rate_adjust == 0.
        for i in 2..480 {
            assert!((out[i * 2] - src[(i - 2) * 2]).abs() < 1e-6);
            assert!((out[i * 2 + 1] - src[(i - 2) * 2 + 1]).abs() < 1e-6);
        }

        // Edge case: 1-frame and 2-frame packets must never panic or lose continuity.
        rs.reset();
        for n in [1usize, 2, 1, 3, 2, 1] {
            let chunk = vec![0.25f32; n * 2];
            let _ = rs.process(&chunk, 2_000_000, &mut out);
            assert_eq!(out.len(), n * 2);
            for &s in &out {
                assert!((s - 0.25).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn cubic_resampler_44100_to_48000_and_96khz_antialiasing() {
        // 1. 44.1 kHz -> 48 kHz 1 kHz sine accuracy.
        let src_sr = 44_100u32;
        let mut rs = CubicResampler::new(src_sr);
        let mut out = Vec::new();
        let mut all_out = Vec::new();
        let total_in = src_sr as usize / 2; // 0.5 s
        let mut input = Vec::with_capacity(total_in * 2);
        for i in 0..total_in {
            let s = 0.7 * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / src_sr as f32).sin();
            input.push(s);
            input.push(s);
        }
        for chunk in input.chunks(441 * 2) {
            let _ = rs.process(chunk, 0, &mut out);
            all_out.extend_from_slice(&out);
        }
        let out_frames = all_out.len() / 2;
        let expected_frames = AUDIO_SAMPLE_RATE as usize / 2;
        assert!(
            (out_frames as isize - expected_frames as isize).abs() <= 4,
            "Expected ~{expected_frames} frames, got {out_frames}"
        );
        let tail_rms = rms(&all_out[(out_frames / 2) * 2..]);
        let expected_rms = 0.7 * std::f32::consts::FRAC_1_SQRT_2;
        assert!(
            (tail_rms - expected_rms).abs() < 0.01,
            "44.1->48 kHz RMS mismatch: got {tail_rms}, expected ~{expected_rms}"
        );

        // 2. 96 kHz -> 48 kHz: 40 kHz alias tone must be heavily attenuated while 1 kHz passes.
        let sr96 = 96_000u32;
        let mut rs96 = CubicResampler::new(sr96);
        assert!(rs96.anti_alias.is_some());
        let n96 = sr96 as usize / 2;
        let mut tone_40k = Vec::with_capacity(n96 * 2);
        for i in 0..n96 {
            let s = 0.8 * (2.0 * std::f32::consts::PI * 40_000.0 * i as f32 / sr96 as f32).sin();
            tone_40k.push(s);
            tone_40k.push(s);
        }
        let _ = rs96.process(&tone_40k, 0, &mut out);
        let alias_rms = rms(&out[(out.len() / 2)..]);
        let in_rms = 0.8 * std::f32::consts::FRAC_1_SQRT_2;
        let atten_db = -db_from_ratio(alias_rms / in_rms);
        assert!(
            atten_db > 35.0,
            "96->48 kHz anti-aliasing should attenuate 40 kHz foldover > 35 dB, got {atten_db:.1} dB"
        );

        // 1 kHz passband through 96->48 kHz stays within ±0.5 dB.
        rs96.reset();
        let mut tone_1k = Vec::with_capacity(n96 * 2);
        for i in 0..n96 {
            let s = 0.8 * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / sr96 as f32).sin();
            tone_1k.push(s);
            tone_1k.push(s);
        }
        let _ = rs96.process(&tone_1k, 0, &mut out);
        let pass_rms = rms(&out[(out.len() / 2)..]);
        let gain_db = db_from_ratio(pass_rms / in_rms);
        assert!(
            gain_db.abs() < 0.5,
            "96->48 kHz 1 kHz passband expected within ±0.5 dB, got {gain_db:.2} dB"
        );
    }

    #[test]
    fn pi_drift_controller_tracks_clock_drift_and_handles_flags() {
        for drift_ppm in [1000.0f64, -1000.0f64] {
            // Simulate a 48 kHz device whose crystal is off by ±1000 ppm (±0.1%).
            let origin = 10 * clock::SECOND;
            let mut sb = SourceBuffer::new(origin);
            let mut rs = CubicResampler::new(AUDIO_SAMPLE_RATE);
            let mut resampled = Vec::new();
            let pkt_frames = 480usize; // 10 ms nominal
            let pkt_samples = vec![0.25f32; pkt_frames * 2];
            let mut drain_cursor = 0i64;
            let mut drain_frame = [0.0f32; AAC_FRAME_FLOATS];

            let mut max_drift_ms = 0.0f64;
            let mut final_drift_ms = 0.0f64;

            // Run 50 seconds (5000 packets of 10 ms).
            for k in 0..5000u64 {
                // Hardware produces `pkt_frames` samples per `pkt_frames / (48000 * (1 + drift_ppm * 1e-6))` QPC seconds.
                let actual_hw_rate = AUDIO_SAMPLE_RATE as f64 * (1.0 + drift_ppm * 1e-6);
                let qpc_secs = (k * pkt_frames as u64) as f64 / actual_hw_rate;
                let pkt_pts = origin + (qpc_secs * clock::SECOND as f64).round() as i64;

                let out_pts = rs.process(&pkt_samples, pkt_pts, &mut resampled);
                let rate_adj = sb.push(out_pts, &resampled);
                rs.set_rate_adjust(rate_adj);

                let expected_idx = sb.start_sample + (sb.samples.len() / 2) as i64;
                let pkt_end_idx =
                    ticks_to_samples(out_pts - origin) + (resampled.len() / 2) as i64;
                let cur_drift_ms =
                    ((pkt_end_idx - expected_idx).abs() as f64 / AUDIO_SAMPLE_RATE as f64) * 1000.0;
                max_drift_ms = max_drift_ms.max(cur_drift_ms);
                final_drift_ms = cur_drift_ms;

                // Drain at exact QPC 48 kHz rate behind a 40 ms jitter buffer.
                while (sb.samples.len() / 2) >= AAC_FRAME_SIZE + 1920 {
                    sb.pop_frame(drain_cursor, &mut drain_frame, false);
                    drain_cursor += AAC_FRAME_SIZE as i64;
                }
            }

            assert!(
                max_drift_ms < 50.0,
                "PI drift ({drift_ppm} ppm) should stay well below 150 ms hard resync, peaked at {max_drift_ms:.2} ms"
            );
            assert!(
                final_drift_ms < 2.0,
                "PI drift ({drift_ppm} ppm) should converge to < 2 ms, ended at {final_drift_ms:.2} ms"
            );
        }

        // Verify TIMESTAMP_ERROR does not poison QPC alignment or PI integral,
        // and large gap (> 150 ms) triggers hard silence pad.
        let origin = 5 * clock::SECOND;
        let mut sb = SourceBuffer::new(origin);
        let pkt = vec![0.5f32; 480 * 2];
        let _ = sb.push(origin, &pkt);
        assert_eq!(sb.samples.len(), 480 * 2);

        // Bogus timestamp (+50 s) with `timestamp_error = true` must just append contiguously.
        let rate_before = sb.drift_ctrl.rate_adjust;
        let rate_after = sb.push_with_flags(origin + 50 * clock::SECOND, &pkt, false, true);
        assert_eq!(sb.samples.len(), 960 * 2);
        assert_eq!(rate_before, rate_after);

        // Large 300 ms gap (> 150 ms hard threshold, <= 2 s max fill) pads silence.
        let gap_pts = origin + samples_to_ticks(960) + 300 * clock::MILLISECOND;
        let _ = sb.push(gap_pts, &pkt);
        let expected_total = 960 + ticks_to_samples(300 * clock::MILLISECOND) as usize + 480;
        assert_eq!(sb.samples.len() / 2, expected_total);
    }

    #[test]
    fn wave_format_respects_channel_mask_and_valid_bits() {
        // 1. 24-in-32 PCM WAVEFORMATEXTENSIBLE with non-zero garbage in lower 8 LSBs.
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

        // Left = 0x0000_00FF (only garbage in unused 8 LSBs -> must decode to exact 0.0!).
        // Right = 0x4000_00AA (0.5 in top 24 bits + garbage 0xAA in bottom 8 bits -> exact 0.5!).
        let mut raw = Vec::new();
        raw.extend_from_slice(&0x0000_00FFi32.to_le_bytes());
        raw.extend_from_slice(&0x4000_00AAi32.to_le_bytes());
        let mut out = Vec::new();
        decode_to_stereo_f32(&raw, 1, &fmt, &mut out);
        assert_eq!(out[0], 0.0, "Garbage LSBs outside wValidBitsPerSample must be masked");
        assert!((out[1] - 0.5).abs() < 1e-6);

        // 2. 4.0 Surround (`FL | FR | FC | BC`): center channels must feed L and R equally.
        let fmt_4_0 = WaveFormatInfo::new(
            48_000,
            4,
            SampleEncoding::F32,
            32,
            SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT | SPEAKER_FRONT_CENTER | SPEAKER_BACK_CENTER,
        );
        let mut raw_fc = Vec::new();
        for &v in &[0.0f32, 0.0, 1.0, 0.0] {
            raw_fc.extend_from_slice(&v.to_le_bytes());
        }
        decode_to_stereo_f32(&raw_fc, 1, &fmt_4_0, &mut out);
        assert!(out[0] > 0.3 && (out[0] - out[1]).abs() < 1e-6);

        // 3. 2.1 (`FL | FR | LFE`): LFE should be excluded while FL/FR stay unity gain.
        let fmt_2_1 = WaveFormatInfo::new(
            48_000,
            3,
            SampleEncoding::F32,
            32,
            SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT | SPEAKER_LOW_FREQUENCY,
        );
        let mut raw_2_1 = Vec::new();
        for &v in &[0.6f32, -0.4, 1.0] {
            raw_2_1.extend_from_slice(&v.to_le_bytes());
        }
        decode_to_stereo_f32(&raw_2_1, 1, &fmt_2_1, &mut out);
        assert!((out[0] - 0.6).abs() < 1e-6);
        assert!((out[1] - (-0.4)).abs() < 1e-6);

        // 4. 5.1 Side (`FL | FR | FC | LFE | SL | SR = 0x060F`): SL goes to L only, SR goes to R only.
        let fmt_5_1_side = WaveFormatInfo::new(
            48_000,
            6,
            SampleEncoding::F32,
            32,
            SPEAKER_FRONT_LEFT
                | SPEAKER_FRONT_RIGHT
                | SPEAKER_FRONT_CENTER
                | SPEAKER_LOW_FREQUENCY
                | SPEAKER_SIDE_LEFT
                | SPEAKER_SIDE_RIGHT,
        );
        let mut raw_sl = Vec::new();
        for &v in &[0.0f32, 0.0, 0.0, 0.0, 1.0, 0.0] {
            raw_sl.extend_from_slice(&v.to_le_bytes());
        }
        decode_to_stereo_f32(&raw_sl, 1, &fmt_5_1_side, &mut out);
        assert!(out[0] > 0.25 && out[1].abs() < 1e-6);
    }

    #[test]
    fn mic_dsp_runs_highpass_before_gain_and_soft_clip() {
        let mut hp = HighPass80Hz::new(TEST_SR);
        let mut gate = NoiseGate::new(-60, TEST_SR); // disabled
        let mut vu = 0.0f32;
        let mut frame = [0.0f32; AAC_FRAME_FLOATS];

        // Feed 0.5 s of (0.7 DC offset + 0.2 * 1 kHz sine) at 2.0x gain.
        // With HighPass FIRST: DC is stripped before gain, leaving 0.2 * 2.0 = 0.4 peak (clean linear!).
        // With old Gain+SoftClip FIRST: (0.7 + 0.2)*2.0 = 1.8 would slam into soft_clip and squash the sine!
        let mut last_rms = 0.0f32;
        for blk in 0..24usize {
            for i in 0..AAC_FRAME_SIZE {
                let idx = blk * AAC_FRAME_SIZE + i;
                let s = 0.7 + 0.2 * (2.0 * std::f32::consts::PI * 1000.0 * idx as f32 / TEST_SR).sin();
                frame[i * 2] = s;
                frame[i * 2 + 1] = s;
            }
            vu = process_mic_dsp(&mut frame, 2.0, true, &mut hp, &mut gate, vu);
            last_rms = rms(&frame);
        }

        let expected_rms = 0.4 * std::f32::consts::FRAC_1_SQRT_2; // ~0.2828
        assert!(
            (last_rms - expected_rms).abs() < 0.015,
            "HighPass before gain+soft_clip should preserve unclipped 0.4-peak 1 kHz sine (RMS ~{expected_rms:.4}), got {last_rms:.4}"
        );
    }

    #[test]
    fn auto_ducker_bypass_attack_hold_release_and_mix_ducked() {
        // 1. Disabled ducker is a pure bypass.
        let mut off = AutoDucker::with_defaults(false, TEST_SR);
        assert!(!off.is_enabled());
        let orig = gen_stereo_sine(440.0, 0.6, 2048);
        let loud_mic = gen_stereo_sine(1000.0, 0.5, 2048);
        let mut sys = orig.clone();
        off.process_stereo(&mut sys, &loud_mic);
        assert_eq!(sys, orig);

        // 2. Enabled ducker attacks within ~10 ms to ~-9 dB (~0.355x) when mic exceeds threshold.
        let mut ducker = AutoDucker::with_defaults(true, TEST_SR);
        assert!(ducker.is_enabled());
        assert_eq!(ducker.current_gain(), 1.0);

        let frames_15ms = (0.015 * TEST_SR) as usize;
        let mut sys_attack = vec![0.8f32; frames_15ms * 2];
        let mic_active = gen_stereo_sine(1000.0, 0.3, frames_15ms);
        ducker.process_stereo(&mut sys_attack, &mic_active);
        let target_gain = 10.0f32.powf(AUTO_DUCK_DEFAULT_DB / 20.0);
        assert!(
            (ducker.current_gain() - target_gain).abs() < 0.03,
            "Expected gain near {target_gain:.3} (-9 dB) after 15 ms attack, got {:.3}",
            ducker.current_gain()
        );

        // 3. Stays ducked during the ~80 ms hold window when mic goes silent.
        let frames_50ms = (0.050 * TEST_SR) as usize;
        let mut sys_hold = vec![0.8f32; frames_50ms * 2];
        let mic_silent = vec![0.0f32; frames_50ms * 2];
        ducker.process_stereo(&mut sys_hold, &mic_silent);
        assert!(
            ducker.current_gain() < 0.42,
            "Ducker should hold attenuation during brief speech pauses, got {:.3}",
            ducker.current_gain()
        );

        // 4. Releases smoothly over ~300 ms back toward unity gain.
        let frames_200ms = (0.200 * TEST_SR) as usize;
        let mut sys_mid_rel = vec![0.8f32; frames_200ms * 2];
        let mic_silent_200 = vec![0.0f32; frames_200ms * 2];
        ducker.process_stereo(&mut sys_mid_rel, &mic_silent_200);
        assert!(
            ducker.current_gain() > 0.5 && ducker.current_gain() < 0.95,
            "Expected smooth mid-release gain, got {:.3}",
            ducker.current_gain()
        );

        let frames_600ms = (0.600 * TEST_SR) as usize;
        let mut sys_full_rel = vec![0.8f32; frames_600ms * 2];
        let mic_silent_600 = vec![0.0f32; frames_600ms * 2];
        ducker.process_stereo(&mut sys_full_rel, &mic_silent_600);
        assert!(
            ducker.current_gain() > 0.99,
            "Expected full recovery to ~1.0 after release, got {:.3}",
            ducker.current_gain()
        );

        // 5. `mix_ducked` ducks system audio inside `out_mix` without mutating `sys_stereo`.
        ducker.reset();
        let sys_const = vec![0.6f32; frames_15ms * 2];
        let mic_dc = vec![0.2f32; frames_15ms * 2];
        let mut out_mix = vec![0.0f32; frames_15ms * 2];
        ducker.mix_ducked(&sys_const, &mic_dc, &mut out_mix);
        let tail_val = out_mix[out_mix.len() - 1];
        let expected_tail = soft_clip(0.6 * target_gain + 0.2);
        assert!(
            (tail_val - expected_tail).abs() < 0.03,
            "mix_ducked tail expected ~{expected_tail:.3}, got {tail_val:.3}"
        );
    }

    #[test]
    fn track_roles_matches_track_names_for_all_combinations() {
        for record_system in [false, true] {
            for record_mic in [false, true] {
                for separate_tracks in [false, true] {
                    let cfg = AudioCaptureConfig {
                        record_system,
                        system_device_id: String::new(),
                        record_mic,
                        mic_device_id: String::new(),
                        mic_volume: 100,
                        mic_noise_gate_db: -60,
                        mic_highpass: false,
                        separate_tracks,
                    };
                    let names = cfg.track_names();
                    let roles = track_roles_for_config(&cfg);
                    assert_eq!(names.len(), roles.len());
                    for (name, role) in names.iter().zip(roles.iter()) {
                        match role {
                            TrackRole::Mix => assert_eq!(name, "Mix"),
                            TrackRole::System => assert_eq!(name, "System"),
                            TrackRole::Mic => assert_eq!(name, "Microphone"),
                        }
                    }
                }
            }
        }
    }
}
