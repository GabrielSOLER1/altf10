//! Windows event-driven WASAPI audio capture (system loopback + microphone),
//! QPC-synchronized mixer, and Media Foundation AAC-LC encoder.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE,
    EDataFlow, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eConsole,
    eRender,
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
    AudioDeviceInfo, EncodedPacket,
};

/// Mixer runs slightly behind wall-clock QPC so late WASAPI packets arrive in time.
const MIX_DELAY_TICKS: i64 = 80 * clock::MILLISECOND;

/// Small jitter below this threshold is absorbed smoothly without adjusting the source cursor.
const RESYNC_THRESHOLD_TICKS: i64 = 15 * clock::MILLISECOND;

/// Gaps larger than this (e.g. system sleep/wake or long silence) snap the cursor rather than padding.
const MAX_GAP_FILL_TICKS: i64 = 2 * clock::SECOND;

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

        let Ok(id_pwstr) = (unsafe { dev.GetId() }) else {
            continue;
        };
        let _id_guard = CoTaskMemGuard(id_pwstr.0);
        let id = unsafe { id_pwstr.to_string() }.unwrap_or_default();
        if id.is_empty() {
            continue;
        }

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
// Audio Format Decoding & Stateful Linear Resampling
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum SampleEncoding {
    F32,
    I16,
    I24,
    I32,
}

#[derive(Clone, Copy, Debug)]
struct WaveFormatInfo {
    sample_rate: u32,
    channels: u16,
    encoding: SampleEncoding,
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

    let encoding = if tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
        SampleEncoding::F32
    } else if tag == WAVE_FORMAT_PCM {
        match bits {
            16 => SampleEncoding::I16,
            24 => SampleEncoding::I24,
            32 => SampleEncoding::I32,
            _ => return None,
        }
    } else if tag == WAVE_FORMAT_EXTENSIBLE && base.cbSize >= 22 {
        let ext = unsafe { ptr::read_unaligned(raw as *const WAVEFORMATEXTENSIBLE) };
        let sub = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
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
        }
    } else {
        return None;
    };

    Some(WaveFormatInfo {
        sample_rate,
        channels,
        encoding,
    })
}

impl WaveFormatInfo {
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

#[inline]
fn read_sample_f32(frame: &[u8], ch: usize, enc: SampleEncoding) -> f32 {
    match enc {
        SampleEncoding::F32 => {
            let off = ch * 4;
            let v = f32::from_le_bytes([frame[off], frame[off + 1], frame[off + 2], frame[off + 3]]);
            if v.is_finite() { v } else { 0.0 }
        }
        SampleEncoding::I16 => {
            let off = ch * 2;
            let v = i16::from_le_bytes([frame[off], frame[off + 1]]);
            v as f32 / 32768.0
        }
        SampleEncoding::I24 => {
            let off = ch * 3;
            let raw = (frame[off] as i32)
                | ((frame[off + 1] as i32) << 8)
                | ((frame[off + 2] as i32) << 16);
            // Sign-extend 24-bit integer to 32-bit.
            let signed = (raw << 8) >> 8;
            signed as f32 / 8_388_608.0
        }
        SampleEncoding::I32 => {
            let off = ch * 4;
            let v = i32::from_le_bytes([frame[off], frame[off + 1], frame[off + 2], frame[off + 3]]);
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

    let ch = fmt.channels as usize;
    let stride = fmt.frame_bytes();
    let enc = fmt.encoding;

    for i in 0..num_frames {
        let base = i * stride;
        let frame = &bytes[base..base + stride];
        let (l, r) = match ch {
            1 => {
                let s = read_sample_f32(frame, 0, enc);
                (s, s)
            }
            2 => (
                read_sample_f32(frame, 0, enc),
                read_sample_f32(frame, 1, enc),
            ),
            4 => {
                let fl = read_sample_f32(frame, 0, enc);
                let fr = read_sample_f32(frame, 1, enc);
                let bl = read_sample_f32(frame, 2, enc);
                let br = read_sample_f32(frame, 3, enc);
                ((fl + 0.7 * bl) * 0.7, (fr + 0.7 * br) * 0.7)
            }
            6 => {
                // 5.1 Windows channel order: FL, FR, FC, LFE, BL, BR
                let fl = read_sample_f32(frame, 0, enc);
                let fr = read_sample_f32(frame, 1, enc);
                let fc = read_sample_f32(frame, 2, enc);
                let bl = read_sample_f32(frame, 4, enc);
                let br = read_sample_f32(frame, 5, enc);
                (
                    (fl + 0.707 * fc + 0.5 * bl) * 0.7,
                    (fr + 0.707 * fc + 0.5 * br) * 0.7,
                )
            }
            8 => {
                // 7.1 Windows channel order: FL, FR, FC, LFE, BL, BR, SL, SR
                let fl = read_sample_f32(frame, 0, enc);
                let fr = read_sample_f32(frame, 1, enc);
                let fc = read_sample_f32(frame, 2, enc);
                let bl = read_sample_f32(frame, 4, enc);
                let br = read_sample_f32(frame, 5, enc);
                let sl = read_sample_f32(frame, 6, enc);
                let sr = read_sample_f32(frame, 7, enc);
                (
                    (fl + 0.707 * fc + 0.4 * bl + 0.4 * sl) * 0.7,
                    (fr + 0.707 * fc + 0.4 * br + 0.4 * sr) * 0.7,
                )
            }
            _ => (
                read_sample_f32(frame, 0, enc),
                read_sample_f32(frame, 1, enc),
            ),
        };
        out.push(l);
        out.push(r);
    }
}

/// Click-free stateful linear resampler from `src_rate` Hz to `AUDIO_SAMPLE_RATE` (48,000 Hz).
struct LinearResampler {
    src_rate: u32,
    step: f64,
    pos: f64,
    prev: [f32; 2],
    initialized: bool,
}

impl LinearResampler {
    fn new(src_rate: u32) -> Self {
        Self {
            src_rate,
            step: src_rate as f64 / AUDIO_SAMPLE_RATE as f64,
            pos: 1.0,
            prev: [0.0, 0.0],
            initialized: false,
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

        if !self.initialized {
            self.prev = [input[0], input[1]];
            self.pos = 1.0;
            self.initialized = true;
        }

        let first_pos = self.pos;
        let expected_out = ((n as f64 / self.step) as usize) + 2;
        output.reserve(expected_out * 2);

        // Conceptual buffer: index 0 is `self.prev` (at in_pts - 1/src_rate),
        // indices 1..=n are `input[0..n]` (starting at in_pts).
        let n_f64 = n as f64;
        while self.pos < n_f64 {
            let idx = self.pos.floor() as usize;
            let frac = (self.pos - idx as f64) as f32;
            let (l0, r0) = if idx == 0 {
                (self.prev[0], self.prev[1])
            } else {
                let p = (idx - 1) * 2;
                (input[p], input[p + 1])
            };
            let q = idx * 2;
            let l1 = input[q];
            let r1 = input[q + 1];

            output.push(l0 + (l1 - l0) * frac);
            output.push(r0 + (r1 - r0) * frac);
            self.pos += self.step;
        }

        self.pos -= n_f64;
        self.prev = [input[(n - 1) * 2], input[(n - 1) * 2 + 1]];

        let offset_ticks =
            ((first_pos - 1.0) * (clock::SECOND as f64 / self.src_rate as f64)).round() as i64;
        in_pts + offset_ticks
    }
}

// ---------------------------------------------------------------------------
// QPC-Synchronized Source Jitter Buffer
// ---------------------------------------------------------------------------

#[inline]
fn samples_to_ticks(samples: i64) -> i64 {
    ((samples as i128 * clock::SECOND as i128) / AUDIO_SAMPLE_RATE as i128) as i64
}

#[inline]
fn ticks_to_samples(ticks: i64) -> i64 {
    ((ticks as i128 * AUDIO_SAMPLE_RATE as i128) / clock::SECOND as i128) as i64
}

struct SourceBuffer {
    origin_pts: i64,
    start_sample: i64,
    initialized: bool,
    samples: VecDeque<f32>,
}

impl SourceBuffer {
    fn new(origin_pts: i64) -> Self {
        Self {
            origin_pts,
            start_sample: 0,
            initialized: false,
            samples: VecDeque::with_capacity(AUDIO_SAMPLE_RATE as usize / 2),
        }
    }

    fn reset_origin(&mut self, new_origin_pts: i64) {
        self.origin_pts = new_origin_pts;
        self.start_sample = 0;
        self.initialized = false;
        self.samples.clear();
    }

    /// Push interleaved stereo 48 kHz `f32` samples stamped at QPC `pkt_pts`.
    fn push(&mut self, pkt_pts: i64, stereo: &[f32]) {
        let frames = stereo.len() / 2;
        if frames == 0 {
            return;
        }

        let pkt_idx = ticks_to_samples(pkt_pts - self.origin_pts);

        if !self.initialized || self.samples.is_empty() {
            self.start_sample = pkt_idx;
            self.initialized = true;
            self.samples.clear();
            self.samples.extend(stereo.iter().copied());
        } else {
            let buffered_frames = (self.samples.len() / 2) as i64;
            let expected_idx = self.start_sample + buffered_frames;
            let drift_samples = pkt_idx - expected_idx;
            let drift_ticks = samples_to_ticks(drift_samples.abs());

            if drift_ticks <= RESYNC_THRESHOLD_TICKS {
                // Within jitter tolerance: append seamlessly to avoid clicks/drops.
                self.samples.extend(stereo.iter().copied());
            } else if drift_samples > 0 {
                // Packet is ahead of our cursor (gap during silence or device reopen).
                if drift_ticks <= MAX_GAP_FILL_TICKS {
                    let pad = (drift_samples as usize).min(MAX_SOURCE_BUFFER_FRAMES);
                    self.samples.extend(std::iter::repeat_n(0.0f32, pad * 2));
                    self.samples.extend(stereo.iter().copied());
                } else {
                    self.samples.clear();
                    self.start_sample = pkt_idx;
                    self.samples.extend(stereo.iter().copied());
                }
            } else {
                // Packet overlaps already-buffered audio (clock step backwards).
                let overlap_frames = (-drift_samples) as usize;
                if drift_ticks > MAX_GAP_FILL_TICKS {
                    self.samples.clear();
                    self.start_sample = pkt_idx;
                    self.samples.extend(stereo.iter().copied());
                } else if overlap_frames < frames {
                    self.samples
                        .extend(stereo[overlap_frames * 2..].iter().copied());
                }
                // If the entire packet is already covered, silently discard it.
            }
        }

        // Enforce hard memory cap so a paused reader can never grow unboundedly.
        let cur_frames = self.samples.len() / 2;
        if cur_frames > MAX_SOURCE_BUFFER_FRAMES {
            let drop_frames = cur_frames - MAX_SOURCE_BUFFER_FRAMES;
            self.samples.drain(..drop_frames * 2);
            self.start_sample += drop_frames as i64;
        }
    }

    /// Extract exactly `AAC_FRAME_SIZE` stereo frames covering `[mix_idx, mix_idx + AAC_FRAME_SIZE)`.
    fn pop_frame(&mut self, mix_idx: i64, out: &mut [f32; AAC_FRAME_FLOATS]) {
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
        let dst_start = offset * 2;
        for i in 0..(avail * 2) {
            if let Some(s) = self.samples.pop_front() {
                out[dst_start + i] = s;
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
            Ok(dev) => return Ok(dev),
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

    let event_ok = if init_event_res.is_ok() {
        match EventHandle::new() {
            Ok(ev) => match unsafe { client.SetEventHandle(ev.raw()) } {
                Ok(()) => {
                    event_handle = Some(ev);
                    true
                }
                Err(_) => false,
            },
            Err(_) => false,
        }
    } else {
        false
    };

    if !event_ok {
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
    })
}

fn interruptible_sleep(stop: &AtomicBool, total_ms: u64) {
    let mut remaining = total_ms;
    while remaining > 0 && !stop.load(Ordering::Relaxed) {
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
) {
    let label = if is_loopback { "system" } else { "mic" };
    let Ok(_com) = ComGuard::new() else {
        log_info!("audio({label}): CoInitializeEx failed");
        return;
    };

    let mut decoded_scratch: Vec<f32> = Vec::with_capacity(4096);
    let mut resampled_scratch: Vec<f32> = Vec::with_capacity(4096);

    while !stop.load(Ordering::Relaxed) {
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
                interruptible_sleep(&stop, 500);
                continue;
            }
        };

        let mut resampler = if session.format.sample_rate != AUDIO_SAMPLE_RATE {
            Some(LinearResampler::new(session.format.sample_rate))
        } else {
            None
        };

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
                let pkt_pts = if qpc_pos != 0 {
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
                    let (final_pts, final_slice): (i64, &[f32]) =
                        if let Some(ref mut rs) = resampler {
                            let p = rs.process(&decoded_scratch, pkt_pts, &mut resampled_scratch);
                            (p, &resampled_scratch)
                        } else {
                            (pkt_pts, &decoded_scratch)
                        };

                    if !final_slice.is_empty() {
                        if let Ok(mut guard) = source_buf.lock() {
                            guard.push(final_pts, final_slice);
                        }
                    }
                }
            }

            if invalidated {
                break;
            }
        }

        drop(session);
        if invalidated && !stop.load(Ordering::Relaxed) {
            interruptible_sleep(&stop, 250);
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

    fn encode(&mut self, pcm_i16: &[i16; AAC_FRAME_FLOATS], pts: i64, out: &mut Vec<EncodedPacket>) {
        let byte_len = std::mem::size_of_val(pcm_i16) as u32;

        // Fill reusable input buffer with interleaved little-endian i16 PCM.
        unsafe {
            let mut dst_ptr: *mut u8 = ptr::null_mut();
            if self.in_buffer.Lock(&mut dst_ptr, None, None).is_err() {
                return;
            }
            let src_bytes =
                std::slice::from_raw_parts(pcm_i16.as_ptr() as *const u8, byte_len as usize);
            ptr::copy_nonoverlapping(src_bytes.as_ptr(), dst_ptr, byte_len as usize);
            let _ = self.in_buffer.Unlock();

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
        loop {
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
                        if let Some(data) = extract_sample_bytes(&sample) {
                            if !data.is_empty() {
                                out.push(EncodedPacket {
                                    pts: out_pts,
                                    is_keyframe: true,
                                    data,
                                });
                            }
                        }
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    break;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if let Ok((provides, buf_size)) = query_output_stream_info(&self.mft) {
                        self.mft_provides_samples = provides;
                        if !provides {
                            if let (Ok(buf), Ok(sample)) =
                                (unsafe { MFCreateMemoryBuffer(buf_size) }, unsafe {
                                    MFCreateSample()
                                })
                            {
                                if unsafe { sample.AddBuffer(&buf) }.is_ok() {
                                    self.out_buffer = Some(buf);
                                    self.out_sample = Some(sample);
                                }
                            }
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
            if let Some(activate) = slot.take() {
                if found.is_none() {
                    if let Ok(mft) = unsafe { activate.ActivateObject::<IMFTransform>() } {
                        found = Some(mft);
                    }
                }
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

fn extract_sample_bytes(sample: &IMFSample) -> Option<Vec<u8>> {
    let buf = unsafe { sample.ConvertToContiguousBuffer().ok()? };
    let mut ptr_data: *mut u8 = ptr::null_mut();
    let mut cur_len: u32 = 0;
    unsafe { buf.Lock(&mut ptr_data, None, Some(&mut cur_len)).ok()? };

    let out = if !ptr_data.is_null() && cur_len > 0 {
        unsafe { std::slice::from_raw_parts(ptr_data, cur_len as usize) }.to_vec()
    } else {
        Vec::new()
    };

    let _ = unsafe { buf.Unlock() };
    Some(out)
}

// ---------------------------------------------------------------------------
// DSP Helpers (Soft Clipping & PCM Conversion)
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Main Audio Pipeline Entry Point (Mixer + Per-Track AAC Encoders)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum TrackRole {
    Mix,
    System,
    Mic,
}

/// Run the WASAPI capture threads, QPC-synchronized mixer, and AAC-LC encoders until `stop` is set.
pub fn run(cfg: AudioCaptureConfig, ring: Arc<Mutex<RingBuffer>>, stop: Arc<AtomicBool>) {
    if !cfg.record_system && !cfg.record_mic {
        return;
    }

    // Declaration order guarantees encoders drop before MFShutdown and CoUninitialize.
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
    let mut track_roles = vec![TrackRole::Mix];
    if cfg.separate_tracks {
        if cfg.record_system {
            track_roles.push(TrackRole::System);
        }
        if cfg.record_mic {
            track_roles.push(TrackRole::Mic);
        }
    }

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
        let buf = Arc::clone(buf);
        let thread_stop = Arc::clone(&local_stop);
        if let Ok(handle) = thread::Builder::new()
            .name("altf10-wasapi-sys".to_string())
            .spawn(move || capture_thread_main(true, dev_id, buf, thread_stop))
        {
            thread_guard.handles.push(handle);
        }
    }

    if let Some(ref buf) = mic_buf {
        let dev_id = cfg.mic_device_id.clone();
        let buf = Arc::clone(buf);
        let thread_stop = Arc::clone(&local_stop);
        if let Ok(handle) = thread::Builder::new()
            .name("altf10-wasapi-mic".to_string())
            .spawn(move || capture_thread_main(false, dev_id, buf, thread_stop))
        {
            thread_guard.handles.push(handle);
        }
    }

    let mic_gain = cfg.mic_volume as f32 / 100.0;
    let mut sys_frame = [0.0f32; AAC_FRAME_FLOATS];
    let mut mic_frame = [0.0f32; AAC_FRAME_FLOATS];
    let mut mix_frame = [0.0f32; AAC_FRAME_FLOATS];
    let mut pcm_frame = [0i16; AAC_FRAME_FLOATS];
    let mut encoded_batch: Vec<(usize, EncodedPacket)> = Vec::with_capacity(track_roles.len() * 2);
    let mut track_packets: Vec<EncodedPacket> = Vec::with_capacity(2);

    while !stop.load(Ordering::Relaxed) {
        let now = clock::now();
        let target_pts = now - MIX_DELAY_TICKS;

        let next_frame_end =
            origin_pts + samples_to_ticks(mix_sample_cursor + AAC_FRAME_SAMPLES as i64);

        // If wall-clock jumped far ahead (e.g. PC woke from sleep), resync timeline cleanly.
        if target_pts - next_frame_end > MAX_GAP_FILL_TICKS {
            origin_pts = target_pts;
            mix_sample_cursor = 0;
            if let Some(ref buf) = sys_buf {
                if let Ok(mut guard) = buf.lock() {
                    guard.reset_origin(origin_pts);
                }
            }
            if let Some(ref buf) = mic_buf {
                if let Ok(mut guard) = buf.lock() {
                    guard.reset_origin(origin_pts);
                }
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

            if let Some(ref buf) = sys_buf {
                if let Ok(mut guard) = buf.lock() {
                    guard.pop_frame(mix_sample_cursor, &mut sys_frame);
                } else {
                    sys_frame.fill(0.0);
                }
            } else {
                sys_frame.fill(0.0);
            }

            if let Some(ref buf) = mic_buf {
                if let Ok(mut guard) = buf.lock() {
                    guard.pop_frame(mix_sample_cursor, &mut mic_frame);
                } else {
                    mic_frame.fill(0.0);
                }
                if (mic_gain - 1.0).abs() > f32::EPSILON {
                    for s in mic_frame.iter_mut() {
                        *s = soft_clip(*s * mic_gain);
                    }
                }
            } else {
                mic_frame.fill(0.0);
            }

            // Build Track 0 (full mix with smooth tanh soft clipping above 0.9).
            match (cfg.record_system, cfg.record_mic) {
                (true, true) => {
                    for i in 0..AAC_FRAME_FLOATS {
                        mix_frame[i] = soft_clip(sys_frame[i] + mic_frame[i]);
                    }
                }
                (true, false) => {
                    for i in 0..AAC_FRAME_FLOATS {
                        mix_frame[i] = soft_clip(sys_frame[i]);
                    }
                }
                (false, true) => {
                    for i in 0..AAC_FRAME_FLOATS {
                        mix_frame[i] = soft_clip(mic_frame[i]);
                    }
                }
                (false, false) => break,
            }

            encoded_batch.clear();
            for (track_idx, role) in track_roles.iter().copied().enumerate() {
                let src = match role {
                    TrackRole::Mix => &mix_frame,
                    TrackRole::System => &sys_frame,
                    TrackRole::Mic => &mic_frame,
                };
                convert_f32_frame_to_i16(src, &mut pcm_frame);

                track_packets.clear();
                encoders[track_idx].encode(&pcm_frame, frame_start_pts, &mut track_packets);
                for pkt in track_packets.drain(..) {
                    encoded_batch.push((track_idx, pkt));
                }
            }

            if !encoded_batch.is_empty() {
                if let Ok(mut guard) = ring.lock() {
                    for (track_idx, pkt) in encoded_batch.drain(..) {
                        guard.push_audio(track_idx, pkt);
                    }
                } else {
                    encoded_batch.clear();
                }
            }

            mix_sample_cursor += AAC_FRAME_SAMPLES as i64;
            produced_frames += 1;
        }

        // Sleep until the next AAC frame is due (capped to 15 ms for responsive shutdown).
        let next_due =
            origin_pts + samples_to_ticks(mix_sample_cursor + AAC_FRAME_SAMPLES as i64);
        let remaining_ticks = next_due - (clock::now() - MIX_DELAY_TICKS);
        let sleep_ms = if remaining_ticks <= 0 {
            1
        } else {
            ((remaining_ticks + clock::MILLISECOND - 1) / clock::MILLISECOND).clamp(1, 15) as u64
        };
        thread::sleep(Duration::from_millis(sleep_ms));
    }

    // Explicitly stop and join capture threads before dropping encoders, MF, and COM.
    drop(thread_guard);
}
