//! Hardware video encoder backed by an asynchronous Media Foundation Hardware MFT
//! (NVENC / AMD AMF / Intel Quick Sync) with zero-copy D3D11 NV12/P010 surface input.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_FAIL, LUID};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQuality,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer,
    IMFActivate, IMFAttributes, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator,
    IMFMediaType, IMFSample, IMFTransform, METransformDrainComplete, METransformHaveOutput,
    METransformNeedInput, MFCreateAttributes, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFNominalRange_16_235, MFSTARTUP_LITE, MFShutdown, MFStartup, MFTEnum2,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE,
    MFT_OUTPUT_DATA_BUFFER_INCOMPLETE, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFVideoFormat_AV1,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoFormat_P010,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT709, MF_E_BUFFERTOOSMALL, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT,
    MF_LOW_LATENCY, MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES,
    MF_MT_VIDEO_PROFILE, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
    MF_VERSION, MFSampleExtension_CleanPoint, eAVEncAV1VProfile_Main_420_10,
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_Quality,
    eAVEncCommonRateControlMode_UnconstrainedVBR, eAVEncH264VProfile_High,
    eAVEncH265VProfile_Main_420_8, eAVEncH265VProfile_Main_420_10,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{Error, GUID, IUnknown, Interface, Result};

use crate::config::{QualityPreset, RateControlMode, VideoCodecPref};
use crate::log_info;
use crate::types::VideoCodec;

/// Parameters controlling hardware video encoder initialization.
#[derive(Clone, Debug)]
pub struct EncoderParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: VideoCodecPref,
    pub rate_control: RateControlMode,
    pub bitrate_bps: u32,
    pub quality_preset: QualityPreset,
    pub quality_level: u32,
    pub gop_seconds: u32,
    pub ten_bit: bool,
}

/// RAII guard pairing `MFStartup` with `MFShutdown`.
struct MfGuard;

impl MfGuard {
    fn new() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE)? };
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// RAII guard ensuring `IMFMediaBuffer::Unlock` is always invoked after `Lock`.
struct BufferLock<'a> {
    buffer: &'a IMFMediaBuffer,
    ptr: *mut u8,
    len: usize,
}

impl<'a> BufferLock<'a> {
    fn lock(buffer: &'a IMFMediaBuffer) -> Result<Self> {
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len: u32 = 0;
        unsafe {
            buffer.Lock(&mut ptr, None, Some(&mut cur_len))?;
        }
        Ok(Self {
            buffer,
            ptr,
            len: cur_len as usize,
        })
    }

    fn as_slice(&self) -> &[u8] {
        if self.ptr.is_null() || self.len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }
    }
}

impl Drop for BufferLock<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.buffer.Unlock();
        }
    }
}

/// RAII guard ensuring `IMFActivate::ShutdownObject` is invoked if MFT initialization
/// fails after `ActivateObject` succeeds. Disarmed once ownership moves into `HardwareEncoder`.
struct ActivateGuard(Option<IMFActivate>);

impl ActivateGuard {
    fn new(activate: IMFActivate) -> Self {
        Self(Some(activate))
    }

    fn disarm(mut self) -> Option<IMFActivate> {
        self.0.take()
    }
}

impl Drop for ActivateGuard {
    fn drop(&mut self) {
        if let Some(activate) = self.0.take() {
            unsafe {
                let _ = activate.ShutdownObject();
            }
        }
    }
}

/// Asynchronous Media Foundation Hardware MFT video encoder.
///
/// Field declaration order is significant: COM interfaces drop before `_mf_guard`
/// invokes `MFShutdown`.
pub struct HardwareEncoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec_api: Option<ICodecAPI>,
    _device_manager: IMFDXGIDeviceManager,
    activate: Option<IMFActivate>,
    reusable_output: Option<(IMFSample, IMFMediaBuffer)>,
    input_sample_cache: Vec<(usize, IMFSample)>,
    params: EncoderParams,
    codec: VideoCodec,
    ten_bit: bool,
    name: String,
    extradata: Vec<u8>,
    input_stream_id: u32,
    output_stream_id: u32,
    mft_provides_samples: bool,
    output_sample_size: u32,
    pending_need_input: usize,
    last_submitted_pts: Option<i64>,
    last_output_pts: Option<i64>,
    _mf_guard: MfGuard,
}

impl HardwareEncoder {
    /// Open and configure a hardware video encoder MFT bound to `device` on `adapter_luid`.
    pub fn new(
        device: &ID3D11Device,
        adapter_luid: LUID,
        params: &EncoderParams,
    ) -> Result<Self> {
        let codecs_to_try: &[VideoCodec] = match params.codec {
            VideoCodecPref::Auto => &[VideoCodec::Hevc, VideoCodec::H264],
            VideoCodecPref::Av1 => &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
            VideoCodecPref::Hevc => &[VideoCodec::Hevc],
            VideoCodecPref::H264 => &[VideoCodec::H264],
        };

        let mut last_err: Option<Error> = None;

        for &target_codec in codecs_to_try {
            let try_ten_bit =
                params.ten_bit && matches!(target_codec, VideoCodec::Av1 | VideoCodec::Hevc);

            if try_ten_bit {
                match Self::try_open_codec(device, adapter_luid, params, target_codec, true) {
                    Ok(enc) => {
                        log_info!(
                            "Hardware encoder ready: {} ({} 10-bit P010, {}x{} @ {} fps, {:?})",
                            enc.name,
                            enc.codec.as_str(),
                            params.width,
                            params.height,
                            params.fps,
                            params.rate_control
                        );
                        return Ok(enc);
                    }
                    Err(e) => {
                        log_info!(
                            "10-bit P010 unavailable for {}, falling back to 8-bit NV12 ({e})",
                            target_codec.as_str()
                        );
                    }
                }
            }

            match Self::try_open_codec(device, adapter_luid, params, target_codec, false) {
                Ok(enc) => {
                    log_info!(
                        "Hardware encoder ready: {} ({}, {}x{} @ {} fps, {:?})",
                        enc.name,
                        enc.codec.as_str(),
                        params.width,
                        params.height,
                        params.fps,
                        params.rate_control
                    );
                    return Ok(enc);
                }
                Err(e) => {
                    log_info!(
                        "Hardware {} encoder unavailable on adapter: {e}",
                        target_codec.as_str()
                    );
                    last_err = Some(e);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| Error::from_hresult(E_FAIL)))
    }

    fn try_open_codec(
        device: &ID3D11Device,
        adapter_luid: LUID,
        params: &EncoderParams,
        codec: VideoCodec,
        ten_bit: bool,
    ) -> Result<Self> {
        let mf_guard = MfGuard::new()?;
        let subtype = match codec {
            VideoCodec::Av1 => MFVideoFormat_AV1,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
            VideoCodec::H264 => MFVideoFormat_H264,
        };
        let input_subtype = if ten_bit {
            MFVideoFormat_P010
        } else {
            MFVideoFormat_NV12
        };

        let activates = enumerate_hw_mfts(adapter_luid, input_subtype, subtype)?;
        if activates.is_empty() {
            return Err(Error::from_hresult(E_FAIL));
        }

        let mut last_err: Option<Error> = None;
        for activate in activates {
            let friendly_name = read_friendly_name(&activate)
                .unwrap_or_else(|| format!("Hardware {} Encoder", codec.as_str()));
            match Self::init_activate(
                device,
                params,
                codec,
                subtype,
                ten_bit,
                &friendly_name,
                activate,
            ) {
                Ok(mut enc) => {
                    // Replace the per-attempt guard cleanly (keep single refcount).
                    drop(mf_guard);
                    // Ensure encoder still holds its own MfGuard from init_activate.
                    enc.pending_need_input = 0;
                    return Ok(enc);
                }
                Err(e) => {
                    log_info!("Failed to initialize MFT '{friendly_name}': {e}");
                    last_err = Some(e);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| Error::from_hresult(E_FAIL)))
    }

    fn init_activate(
        device: &ID3D11Device,
        params: &EncoderParams,
        codec: VideoCodec,
        subtype: GUID,
        ten_bit: bool,
        friendly_name: &str,
        activate: IMFActivate,
    ) -> Result<Self> {
        let mf_guard = MfGuard::new()?;

        let transform: IMFTransform = unsafe { activate.ActivateObject()? };
        // Ensure `activate.ShutdownObject()` is called on any partial-init failure below.
        let activate_guard = ActivateGuard::new(activate);

        // Unlock async hardware MFT and request low-latency mode.
        if let Ok(mft_attrs) = unsafe { transform.GetAttributes() } {
            let is_async = unsafe { mft_attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
            if is_async {
                unsafe { mft_attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)? };
            } else {
                let _ = unsafe { mft_attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
            }
            let _ = unsafe { mft_attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
        }

        // Bind IMFDXGIDeviceManager so NV12/P010 D3D11 textures stay 100% on GPU.
        let mut reset_token = 0u32;
        let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt)? };
        let device_manager = mgr_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;
        let device_unk: IUnknown = device.cast()?;
        unsafe { device_manager.ResetDevice(&device_unk, reset_token)? };

        let mgr_raw = device_manager.as_raw() as usize;
        unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_raw)? };

        // Query stream IDs (E_NOTIMPL means fixed 0 / 0).
        let mut in_ids = [0u32; 1];
        let mut out_ids = [0u32; 1];
        let (input_stream_id, output_stream_id) =
            match unsafe { transform.GetStreamIDs(&mut in_ids, &mut out_ids) } {
                Ok(()) => (in_ids[0], out_ids[0]),
                Err(_) => (0, 0),
            };

        let codec_api: Option<ICodecAPI> = transform.cast().ok();

        // Configure output media type first (required by Media Foundation video encoders).
        // For 10-bit HEVC, never silently drop the Main10 profile (doing so configures an 8-bit
        // encoder that accepts SetInputType(P010) and then fails lazily on the first ProcessInput).
        // For 10-bit AV1, try explicit Main_420_10 first and allow default profile fallback because
        // NVIDIA's AV1 MFT negotiates 10-bit via P010 input on some driver versions.
        let use_profile = !matches!(codec, VideoCodec::Av1) || ten_bit;
        let out_type = build_output_media_type(params, codec, subtype, use_profile, ten_bit)?;
        if let Err(first_err) = unsafe { transform.SetOutputType(output_stream_id, &out_type, 0) } {
            let allow_profileless_fallback =
                use_profile && !(ten_bit && matches!(codec, VideoCodec::Hevc));
            if allow_profileless_fallback {
                log_info!(
                    "SetOutputType with explicit profile failed on '{friendly_name}' ({first_err}); retrying default profile"
                );
                let fallback_out = build_output_media_type(params, codec, subtype, false, ten_bit)?;
                unsafe { transform.SetOutputType(output_stream_id, &fallback_out, 0)? };
            } else {
                return Err(first_err);
            }
        }

        // For 10-bit P010, verify the MFT actually exposes P010 as an available input type
        // for the negotiated output type before proceeding (catches 8-bit-only sessions upfront).
        if ten_bit && !mft_advertises_input_subtype(&transform, input_stream_id, MFVideoFormat_P010)
        {
            log_info!(
                "MFT '{friendly_name}' does not advertise P010 input for active output type; rejecting 10-bit"
            );
            return Err(Error::from_hresult(E_FAIL));
        }

        // Configure NV12 or P010 progressive input media type.
        let in_type = build_input_media_type(params, ten_bit)?;
        unsafe { transform.SetInputType(input_stream_id, &in_type, 0)? };

        // Apply ICodecAPI rate-control / GOP / low-latency settings after media types are set
        // (NVIDIA NVENC, AMD AMF, and Intel QSV MFTs all accept ICodecAPI here before streaming).
        if let Some(ref api) = codec_api {
            configure_codec_api(api, params, friendly_name);
        }

        // Extract optional sequence header (SPS/PPS, VPS/SPS/PPS, or AV1 seq hdr) from output type.
        let extradata = extract_sequence_header(&transform, output_stream_id);

        let stream_info = unsafe { transform.GetOutputStreamInfo(output_stream_id)? };
        let provides_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)
            | (MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32);
        let mft_provides_samples = (stream_info.dwFlags & provides_mask) != 0;
        let output_sample_size = stream_info.cbSize;

        let events: IMFMediaEventGenerator = transform.cast()?;

        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        Ok(Self {
            transform,
            events,
            codec_api,
            _device_manager: device_manager,
            activate: activate_guard.disarm(),
            reusable_output: None,
            input_sample_cache: Vec::with_capacity(8),
            params: params.clone(),
            codec,
            ten_bit,
            name: friendly_name.to_string(),
            extradata,
            input_stream_id,
            output_stream_id,
            mft_provides_samples,
            output_sample_size,
            pending_need_input: 0,
            last_submitted_pts: None,
            last_output_pts: None,
            _mf_guard: mf_guard,
        })
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn is_ten_bit(&self) -> bool {
        self.ten_bit
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn extradata(&self) -> &[u8] {
        &self.extradata
    }

    /// Request an immediate IDR/IRAP/AV1 keyframe on the next encoded frame.
    pub fn force_keyframe(&mut self) {
        if let Some(ref api) = self.codec_api {
            set_codec_u32(
                api,
                &CODECAPI_AVEncVideoForceKeyFrame,
                1,
                "AVEncVideoForceKeyFrame",
            );
        }
    }

    /// Release cached input `IMFSample` wrappers (e.g. when the converter's D3D11 texture pool is recreated).
    pub fn clear_input_sample_cache(&mut self) {
        self.input_sample_cache.clear();
    }

    /// Non-blockingly drain any immediately ready MFT events (`METransformHaveOutput` and
    /// `METransformNeedInput`), delivering ready compressed packets to `on_packet`.
    pub fn drain_ready_into(
        &mut self,
        mut on_packet: impl FnMut(i64, bool, &[u8]),
    ) -> Result<()> {
        while self.pump_one_event_nowait(&mut on_packet)? {}
        Ok(())
    }

    /// Submit one GPU-resident NV12/P010 `ID3D11Texture2D` and non-blockingly drain any
    /// immediately ready compressed packets directly to `on_packet(pts_100ns, is_keyframe, payload)`
    /// with zero per-frame heap allocations.
    ///
    /// Returns `Ok(true)` if the frame was actually submitted to `ProcessInput`, or `Ok(false)` if
    /// `stop` was signaled or `METransformNeedInput` did not arrive within the bounded timeout.
    pub fn encode_into(
        &mut self,
        nv12_tex: &ID3D11Texture2D,
        pts_100ns: i64,
        duration_100ns: i64,
        stop: &AtomicBool,
        mut on_packet: impl FnMut(i64, bool, &[u8]),
    ) -> Result<bool> {
        // Non-blockingly drain any already-ready outputs and input tokens first so async MFTs
        // with pipeline depth >= 1 keep flowing without stalling high-fps capture.
        while self.pump_one_event_nowait(&mut on_packet)? {}

        // Wait (with bounded timeout, immediately interruptible via `stop`) for at least one
        // METransformNeedInput token, draining any METransformHaveOutput events along the way.
        if self.pending_need_input == 0 {
            let deadline = Instant::now() + Duration::from_millis(200);
            let mut spins = 0u32;
            while self.pending_need_input == 0 {
                if stop.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                if !self.pump_one_event_nowait(&mut on_packet)? {
                    if Instant::now() >= deadline {
                        break;
                    }
                    if spins < 4 {
                        thread::yield_now();
                    } else {
                        thread::sleep(Duration::from_millis(1));
                    }
                    spins = spins.saturating_add(1);
                }
            }
        }

        if self.pending_need_input == 0 || stop.load(Ordering::Relaxed) {
            // MFT did not request input within timeout (or stop requested); any already-drained
            // outputs were emitted, and the caller is told this frame was NOT submitted.
            return Ok(false);
        }

        // Reuse the cached (IMFSample, IMFMediaBuffer) wrapper for this pool texture (zero COM
        // allocations per frame in steady state).
        let tex_ptr = nv12_tex.as_raw() as usize;
        let cache_idx = if let Some(idx) = self
            .input_sample_cache
            .iter()
            .position(|(ptr, _)| *ptr == tex_ptr)
        {
            idx
        } else {
            let buffer = unsafe {
                MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_tex, 0, false)?
            };
            if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>()
                && let Ok(len) = unsafe { buf2d.GetContiguousLength() }
            {
                let _ = unsafe { buffer.SetCurrentLength(len) };
            }
            let sample = unsafe { MFCreateSample()? };
            unsafe {
                sample.AddBuffer(&buffer)?;
            }
            if self.input_sample_cache.len() >= 8 {
                self.input_sample_cache.clear();
            }
            self.input_sample_cache.push((tex_ptr, sample));
            self.input_sample_cache.len() - 1
        };

        let sample = &self.input_sample_cache[cache_idx].1;
        unsafe {
            sample.SetSampleTime(pts_100ns)?;
            sample.SetSampleDuration(duration_100ns)?;
        }

        self.pending_need_input -= 1;
        if let Err(e) = unsafe { self.transform.ProcessInput(self.input_stream_id, sample, 0) } {
            log_info!(
                "MFT ProcessInput failed on '{}' ({} {}): {e}",
                self.name,
                self.codec.as_str(),
                if self.ten_bit { "10-bit P010" } else { "8-bit NV12" }
            );
            return Err(e);
        }

        self.last_submitted_pts = Some(
            self.last_submitted_pts
                .map_or(pts_100ns, |prev| prev.max(pts_100ns)),
        );

        // Drain any immediately available outputs non-blockingly without sleeping so async MFTs
        // with pipeline depth >= 1 never stall 120/240 fps capture.
        while self.pump_one_event_nowait(&mut on_packet)? {}

        Ok(true)
    }

    /// Flush remaining buffered frames from the hardware encoder on reset,
    /// delivering each borrowed payload directly to `on_packet` with zero per-frame allocations.
    /// Exits immediately if `stop` is signaled.
    pub fn drain_into(&mut self, stop: &AtomicBool, mut on_packet: impl FnMut(i64, bool, &[u8])) {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }

        let deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
            match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    let ev_type = unsafe { ev.GetType() }.unwrap_or(0) as i32;
                    if ev_type == METransformHaveOutput.0 {
                        let _ = self.pull_output(&mut on_packet);
                    } else if ev_type == METransformDrainComplete.0 {
                        break;
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
    }

    /// Poll a single event without blocking. Returns `Ok(true)` if an event was processed.
    fn pump_one_event_nowait<F: FnMut(i64, bool, &[u8])>(
        &mut self,
        on_packet: &mut F,
    ) -> Result<bool> {
        match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(ev) => {
                let ev_type = unsafe { ev.GetType() }? as i32;
                if ev_type == METransformNeedInput.0 {
                    self.pending_need_input += 1;
                } else if ev_type == METransformHaveOutput.0 {
                    self.pull_output(on_packet)?;
                }
                Ok(true)
            }
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn acquire_reusable_output_sample(&mut self) -> Result<IMFSample> {
        let required_size = self.output_sample_size.max(256 * 1024);
        let need_alloc = match self.reusable_output.as_ref() {
            Some((_, buf)) => unsafe { buf.GetMaxLength() }.unwrap_or(0) < required_size,
            None => true,
        };
        if need_alloc {
            let sample = unsafe { MFCreateSample()? };
            let mem_buf = unsafe { MFCreateMemoryBuffer(required_size)? };
            unsafe { sample.AddBuffer(&mem_buf)? };
            self.reusable_output = Some((sample, mem_buf));
        }

        let (sample, buf) = self
            .reusable_output
            .as_ref()
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;
        unsafe {
            // Clear stale per-sample attributes (e.g. CleanPoint from a prior keyframe) and length.
            let _ = sample.DeleteAllItems();
            let _ = sample.SetSampleFlags(0);
            let _ = buf.SetCurrentLength(0);
        }
        Ok(sample.clone())
    }

    fn grow_output_sample_size(&mut self) -> bool {
        const MAX_OUTPUT_BUFFER_BYTES: u32 = 32 * 1024 * 1024;
        let current = self.output_sample_size.max(256 * 1024);
        let reported = unsafe { self.transform.GetOutputStreamInfo(self.output_stream_id) }
            .map(|info| info.cbSize)
            .unwrap_or(0);
        let next = current
            .saturating_mul(2)
            .max(reported)
            .min(MAX_OUTPUT_BUFFER_BYTES);
        if next <= self.output_sample_size && self.output_sample_size >= MAX_OUTPUT_BUFFER_BYTES {
            return false;
        }
        log_info!(
            "Growing MFT output buffer on '{}' from {} to {} bytes",
            self.name,
            current,
            next
        );
        self.output_sample_size = next;
        self.reusable_output = None;
        true
    }

    fn pull_output<F: FnMut(i64, bool, &[u8])>(&mut self, on_packet: &mut F) -> Result<()> {
        let mut emitted_any = false;

        // Bounded retry loop so stream-change renegotiation, buffer-too-small reallocation,
        // and MFT_OUTPUT_DATA_BUFFER_INCOMPLETE continuation all complete on the same
        // METransformHaveOutput event without dropping output or looping forever.
        for _ in 0..8 {
            let provided_sample = if self.mft_provides_samples {
                None
            } else {
                Some(self.acquire_reusable_output_sample()?)
            };

            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output_stream_id,
                pSample: ManuallyDrop::new(provided_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;

            let res = unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
            };

            // Always reclaim ManuallyDrop fields so COM references never leak.
            let out_flags = out_buf.dwStatus;
            let sample_opt = ManuallyDrop::into_inner(out_buf.pSample);
            let _events_opt = ManuallyDrop::into_inner(out_buf.pEvents);

            match res {
                Ok(()) => {
                    if (out_flags & (MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE.0 as u32)) != 0 {
                        self.handle_stream_change()?;
                    }

                    let incomplete =
                        (out_flags & (MFT_OUTPUT_DATA_BUFFER_INCOMPLETE.0 as u32)) != 0;
                    let buffer_filled = if incomplete && !self.mft_provides_samples {
                        self.reusable_output
                            .as_ref()
                            .map(|(_, buf)| {
                                let cur = unsafe { buf.GetCurrentLength() }.unwrap_or(0);
                                let max = unsafe { buf.GetMaxLength() }.unwrap_or(0);
                                max > 0 && cur >= max
                            })
                            .unwrap_or(false)
                    } else {
                        false
                    };

                    if let Some(sample) = sample_opt {
                        self.extract_packet(&sample, on_packet)?;
                        emitted_any = true;
                    }

                    if incomplete {
                        if buffer_filled {
                            let _ = self.grow_output_sample_size();
                        }
                        continue;
                    }
                    return Ok(());
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.handle_stream_change()?;
                    continue;
                }
                Err(e) if e.code() == MF_E_BUFFERTOOSMALL => {
                    if !self.mft_provides_samples && self.grow_output_sample_size() {
                        continue;
                    }
                    log_info!(
                        "MFT ProcessOutput buffer too small on '{}' ({} {}): {e}",
                        self.name,
                        self.codec.as_str(),
                        if self.ten_bit { "10-bit P010" } else { "8-bit NV12" }
                    );
                    return Err(e);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) => {
                    log_info!(
                        "MFT ProcessOutput failed on '{}' ({} {}): {e}",
                        self.name,
                        self.codec.as_str(),
                        if self.ten_bit { "10-bit P010" } else { "8-bit NV12" }
                    );
                    return Err(e);
                }
            }
        }

        if emitted_any {
            Ok(())
        } else {
            log_info!(
                "MFT ProcessOutput exceeded retry limit on '{}' ({} {})",
                self.name,
                self.codec.as_str(),
                if self.ten_bit { "10-bit P010" } else { "8-bit NV12" }
            );
            Err(Error::from_hresult(E_FAIL))
        }
    }

    fn handle_stream_change(&mut self) -> Result<()> {
        let want_subtype = match self.codec {
            VideoCodec::Av1 => MFVideoFormat_AV1,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
            VideoCodec::H264 => MFVideoFormat_H264,
        };
        let want_profile = match (self.codec, self.ten_bit) {
            (VideoCodec::Hevc, true) => Some(eAVEncH265VProfile_Main_420_10.0 as u32),
            (VideoCodec::Av1, true) => Some(eAVEncAV1VProfile_Main_420_10.0 as u32),
            (VideoCodec::Hevc, false) => Some(eAVEncH265VProfile_Main_420_8.0 as u32),
            (VideoCodec::H264, _) => Some(eAVEncH264VProfile_High.0 as u32),
            (VideoCodec::Av1, false) => None,
        };

        // Re-confirm the output type matching our codec subtype, profile, bitrate, and fps.
        let mut first_any: Option<IMFMediaType> = None;
        let mut best_subtype: Option<IMFMediaType> = None;
        let mut best_exact: Option<IMFMediaType> = None;

        for idx in 0..32u32 {
            let Ok(cand) = (unsafe {
                self.transform
                    .GetOutputAvailableType(self.output_stream_id, idx)
            }) else {
                break;
            };
            if first_any.is_none() {
                first_any = Some(cand.clone());
            }
            if unsafe { cand.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(want_subtype) {
                if best_subtype.is_none() {
                    best_subtype = Some(cand.clone());
                }
                if let Some(prof) = want_profile {
                    let p1 = unsafe { cand.GetUINT32(&MF_MT_MPEG2_PROFILE) }.ok();
                    let p2 = unsafe { cand.GetUINT32(&MF_MT_VIDEO_PROFILE) }.ok();
                    if p1 == Some(prof) || p2 == Some(prof) {
                        best_exact = Some(cand);
                        break;
                    }
                } else {
                    best_exact = Some(cand);
                    break;
                }
            }
        }

        let selected = best_exact.or(best_subtype).or(first_any);
        let set_res = if let Some(new_type) = selected {
            if unsafe { new_type.GetUINT32(&MF_MT_AVG_BITRATE) }.unwrap_or(0) == 0 {
                let _ = unsafe {
                    new_type.SetUINT32(&MF_MT_AVG_BITRATE, self.params.bitrate_bps.max(500_000))
                };
            }
            if unsafe { new_type.GetUINT64(&MF_MT_FRAME_RATE) }.unwrap_or(0) == 0 {
                let _ = unsafe {
                    new_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(self.params.fps.max(1), 1))
                };
            }
            unsafe {
                self.transform
                    .SetOutputType(self.output_stream_id, &new_type, 0)
            }
        } else {
            Err(Error::from_hresult(E_FAIL))
        };

        if let Err(first_err) = set_res {
            let use_profile = !matches!(self.codec, VideoCodec::Av1) || self.ten_bit;
            let rebuilt = build_output_media_type(
                &self.params,
                self.codec,
                want_subtype,
                use_profile,
                self.ten_bit,
            )?;
            if let Err(second_err) = unsafe {
                self.transform
                    .SetOutputType(self.output_stream_id, &rebuilt, 0)
            } {
                log_info!(
                    "MFT stream-change SetOutputType failed on '{}': negotiated={first_err}, rebuilt={second_err}",
                    self.name
                );
                return Err(second_err);
            }
        }

        if let Ok(info) = unsafe { self.transform.GetOutputStreamInfo(self.output_stream_id) } {
            let provides_mask = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)
                | (MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32);
            self.mft_provides_samples = (info.dwFlags & provides_mask) != 0;
            self.output_sample_size = info.cbSize;
            self.reusable_output = None;
        }
        let seq = extract_sequence_header(&self.transform, self.output_stream_id);
        if !seq.is_empty() {
            self.extradata = seq;
        }
        Ok(())
    }

    fn extract_packet<F: FnMut(i64, bool, &[u8])>(
        &mut self,
        sample: &IMFSample,
        on_packet: &mut F,
    ) -> Result<()> {
        let pts = match unsafe { sample.GetSampleTime() } {
            Ok(t) => t,
            Err(e) => {
                if let Some(fallback) = self.last_submitted_pts.or(self.last_output_pts) {
                    let mono = self
                        .last_output_pts
                        .map_or(fallback, |prev| fallback.max(prev));
                    log_info!(
                        "MFT sample.GetSampleTime() failed on '{}' ({e}); using monotonic PTS {mono}",
                        self.name
                    );
                    mono
                } else {
                    return Err(e);
                }
            }
        };
        self.last_output_pts = Some(self.last_output_pts.map_or(pts, |prev| prev.max(pts)));

        let clean_point =
            unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;

        let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
        let lock = BufferLock::lock(&buffer)?;
        let slice = lock.as_slice();
        if slice.is_empty() {
            return Ok(());
        }

        let is_keyframe = clean_point || crate::nal::is_video_keyframe(self.codec, slice);
        on_packet(pts, is_keyframe, slice);
        Ok(())
    }
}

impl Drop for HardwareEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
        self.input_sample_cache.clear();
        if let Some(ref activate) = self.activate {
            unsafe {
                let _ = activate.ShutdownObject();
            }
        }
    }
}

fn enumerate_hw_mfts(
    adapter_luid: LUID,
    input_subtype: GUID,
    output_subtype: GUID,
) -> Result<Vec<IMFActivate>> {
    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs_opt, 1)? };
    let attrs = attrs_opt.ok_or_else(|| Error::from_hresult(E_FAIL))?;

    let luid_u64 = ((adapter_luid.HighPart as u32 as u64) << 32) | (adapter_luid.LowPart as u64);
    unsafe { attrs.SetUINT64(&MFT_ENUM_ADAPTER_LUID, luid_u64)? };

    let input_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: input_subtype,
    };
    let output_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: output_subtype,
    };

    let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;

    let res = unsafe {
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input_info),
            Some(&output_info),
            &attrs,
            &mut raw_ptr,
            &mut count,
        )
    };

    let mut result = Vec::new();
    if !raw_ptr.is_null() {
        unsafe {
            let slice = std::slice::from_raw_parts_mut(raw_ptr, count as usize);
            result.reserve(slice.len());
            for slot in slice.iter_mut() {
                if let Some(act) = slot.take() {
                    result.push(act);
                }
            }
            CoTaskMemFree(Some(raw_ptr as *const c_void));
        }
    }

    res?;
    Ok(result)
}

fn read_friendly_name(activate: &IMFActivate) -> Option<String> {
    let len = unsafe { activate.GetStringLength(&MFT_FRIENDLY_NAME_Attribute) }.ok()? as usize;
    if len == 0 {
        return None;
    }
    let mut buf = vec![0u16; len + 1];
    let mut written = 0u32;
    unsafe {
        activate
            .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut written))
            .ok()?;
    }
    let actual = (written as usize).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..actual]);
    let trimmed = s.trim_end_matches('\0').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn apply_bt709_vui_attributes(mt: &IMFMediaType) {
    unsafe {
        let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
    }
}

fn build_output_media_type(
    params: &EncoderParams,
    codec: VideoCodec,
    subtype: GUID,
    with_profile: bool,
    ten_bit: bool,
) -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType()? };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, params.bitrate_bps.max(500_000))?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(params.width, params.height))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(params.fps.max(1), 1))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
        if with_profile {
            let profile = match codec {
                VideoCodec::Hevc => Some(if ten_bit {
                    eAVEncH265VProfile_Main_420_10.0 as u32
                } else {
                    eAVEncH265VProfile_Main_420_8.0 as u32
                }),
                VideoCodec::H264 => Some(eAVEncH264VProfile_High.0 as u32),
                VideoCodec::Av1 => ten_bit.then_some(eAVEncAV1VProfile_Main_420_10.0 as u32),
            };
            if let Some(profile) = profile {
                mt.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
                if ten_bit {
                    let _ = mt.SetUINT32(&MF_MT_VIDEO_PROFILE, profile);
                }
            }
        }
    }
    apply_bt709_vui_attributes(&mt);
    Ok(mt)
}

fn mft_advertises_input_subtype(
    transform: &IMFTransform,
    input_stream_id: u32,
    wanted: GUID,
) -> bool {
    let mut saw_any = false;
    for idx in 0..32u32 {
        match unsafe { transform.GetInputAvailableType(input_stream_id, idx) } {
            Ok(mt) => {
                saw_any = true;
                if unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(wanted) {
                    return true;
                }
            }
            Err(_) => break,
        }
    }
    // If the MFT returned E_NOTIMPL / no enumerated input types, let SetInputType decide.
    !saw_any
}

fn build_input_media_type(params: &EncoderParams, ten_bit: bool) -> Result<IMFMediaType> {
    let mt = unsafe { MFCreateMediaType()? };
    let subtype = if ten_bit {
        MFVideoFormat_P010
    } else {
        MFVideoFormat_NV12
    };
    let stride = if ten_bit {
        params.width.saturating_mul(2)
    } else {
        params.width
    };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(params.width, params.height))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(params.fps.max(1), 1))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
        mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, stride)?;
        mt.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
    }
    apply_bt709_vui_attributes(&mt);
    Ok(mt)
}

fn configure_codec_api(api: &ICodecAPI, params: &EncoderParams, encoder_name: &str) {
    match params.rate_control {
        RateControlMode::Vbr => {
            set_codec_u32(
                api,
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32,
                "RateControlMode(VBR)",
            );
            set_codec_u32(
                api,
                &CODECAPI_AVEncCommonMeanBitRate,
                params.bitrate_bps,
                "MeanBitRate",
            );
            let max_bitrate = params.bitrate_bps.saturating_mul(3) / 2;
            set_codec_u32(
                api,
                &CODECAPI_AVEncCommonMaxBitRate,
                max_bitrate,
                "MaxBitRate",
            );
        }
        RateControlMode::Quality => {
            set_codec_u32(
                api,
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_Quality.0 as u32,
                "RateControlMode(Quality)",
            );
            set_codec_u32(
                api,
                &CODECAPI_AVEncCommonQuality,
                params.quality_level.clamp(1, 100),
                "Quality",
            );
        }
        RateControlMode::Cbr => {
            set_codec_u32(
                api,
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_CBR.0 as u32,
                "RateControlMode(CBR)",
            );
            set_codec_u32(
                api,
                &CODECAPI_AVEncCommonMeanBitRate,
                params.bitrate_bps,
                "MeanBitRate",
            );
        }
    }

    set_codec_u32(
        api,
        &CODECAPI_AVEncCommonQualityVsSpeed,
        params.quality_preset.quality_vs_speed(),
        "QualityVsSpeed",
    );

    let gop_frames = params.fps.max(1).saturating_mul(params.gop_seconds.max(1));
    set_codec_u32(api, &CODECAPI_AVEncMPVGOPSize, gop_frames, "GOPSize");
    set_codec_u32(
        api,
        &CODECAPI_AVEncMPVDefaultBPictureCount,
        0,
        "DefaultBPictureCount",
    );
    set_codec_bool(api, &CODECAPI_AVLowLatencyMode, true, "LowLatencyMode");

    log_info!(
        "Configured ICodecAPI for '{encoder_name}' (gop={gop_frames}, qvs={})",
        params.quality_preset.quality_vs_speed()
    );
}

fn set_codec_u32(api: &ICodecAPI, guid: &GUID, value: u32, label: &str) {
    let var = VARIANT::from(value);
    if let Err(e) = unsafe { api.SetValue(guid, &var) } {
        log_info!("ICodecAPI::{label} ({value}) ignored by driver: {e}");
    }
}

fn set_codec_bool(api: &ICodecAPI, guid: &GUID, value: bool, label: &str) {
    let var = VARIANT::from(value);
    if let Err(e) = unsafe { api.SetValue(guid, &var) } {
        log_info!("ICodecAPI::{label} ({value}) ignored by driver: {e}");
    }
}

fn extract_sequence_header(transform: &IMFTransform, output_stream_id: u32) -> Vec<u8> {
    let Ok(out_type) = (unsafe { transform.GetOutputCurrentType(output_stream_id) }) else {
        return Vec::new();
    };
    let Ok(size) = (unsafe { out_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }) else {
        return Vec::new();
    };
    if size == 0 {
        return Vec::new();
    }
    let mut blob = vec![0u8; size as usize];
    let mut actual = 0u32;
    if unsafe {
        out_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, Some(&mut actual))
    }
    .is_ok()
    {
        blob.truncate((actual as usize).min(blob.len()));
        blob
    } else {
        Vec::new()
    }
}

#[inline]
fn pack_u32_pair(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}
