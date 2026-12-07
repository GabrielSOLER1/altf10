//! Shared data contracts across capture, encoder, audio, ring buffer, muxer, and UI modules.

/// Standard audio format used across the mixer, AAC encoder, and MP4 muxer.
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
pub const AUDIO_BITRATE: u32 = 192_000;
pub const AAC_FRAME_SAMPLES: u32 = 1024;

/// Concrete video codec actively produced by the hardware encoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Hevc,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "HEVC",
        }
    }
}

/// Active video stream parameters stored alongside the replay buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFormat {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Optional codec parameter sets extracted from the stream or encoder (Annex-B bytes).
    /// For H.264: SPS + PPS. For HEVC: VPS + SPS + PPS.
    pub extradata: Vec<u8>,
}

/// A single compressed video or audio frame ready to enter the ring buffer or MP4 muxer.
#[derive(Clone, Debug)]
pub struct EncodedPacket {
    /// Presentation timestamp in 100-ns ticks (QPC timebase).
    pub pts: i64,
    /// True for IDR/IRAP video keyframes and all AAC frames.
    pub is_keyframe: bool,
    /// Compressed frame payload (Annex-B NAL units for video, raw AAC frame for audio).
    pub data: Vec<u8>,
}

/// Immutable snapshot of the replay buffer ready to be written to an MP4 file.
#[derive(Clone, Debug)]
pub struct Clip {
    pub format: VideoFormat,
    pub video: Vec<EncodedPacket>,
    /// One vector of AAC packets per audio track. Track 0 is always the full mix.
    pub audio: Vec<Vec<EncodedPacket>>,
    pub audio_names: Vec<String>,
}

/// Video capture & encode pipeline settings derived from `Config`.
#[derive(Clone, Debug)]
pub struct VideoCaptureConfig {
    pub monitor: usize,
    /// Target output height in pixels, or 0 for native monitor height.
    pub height: u32,
    pub fps: u32,
    pub codec: crate::config::VideoCodecPref,
    pub rate_control: crate::config::RateControlMode,
    /// Target average bitrate in bits per second.
    pub bitrate_bps: u32,
    pub quality_preset: crate::config::QualityPreset,
    /// Quality level 1..=100 (used in `RateControlMode::Quality`).
    pub quality_level: u32,
    /// Keyframe interval in seconds (default 2).
    pub gop_seconds: u32,
    pub capture_cursor: bool,
    /// Skip re-encoding identical frames when desktop is idle (VFR).
    pub idle_frame_skip: bool,
    pub backend: crate::config::CaptureBackendPref,
}

/// Audio capture & mixing pipeline settings derived from `Config`.
#[derive(Clone, Debug)]
pub struct AudioCaptureConfig {
    pub record_system: bool,
    pub system_device_id: String,
    pub record_mic: bool,
    pub mic_device_id: String,
    /// Microphone linear gain percentage (0..=200, 100 = 1.0x).
    pub mic_volume: u32,
    /// When true, track 0 = full mix, track 1 = system audio, track 2 = mic (as enabled).
    pub separate_tracks: bool,
}

impl AudioCaptureConfig {
    /// Names of the MP4 audio tracks that will be emitted for this configuration.
    pub fn track_names(&self) -> Vec<String> {
        if !self.record_system && !self.record_mic {
            return Vec::new();
        }
        let mut names = vec!["Mix".to_string()];
        if self.separate_tracks {
            if self.record_system {
                names.push("System".to_string());
            }
            if self.record_mic {
                names.push("Microphone".to_string());
            }
        }
        names
    }
}

/// Monitor metadata for the settings UI.
#[derive(Clone, Debug)]
pub struct MonitorInfo {
    pub index: usize,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Audio device metadata (output or input) for the settings UI.
#[derive(Clone, Debug)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
}

/// Live runtime status shared between the capture pipeline and the tray UI.
#[derive(Clone, Debug)]
pub struct PipelineStatus {
    pub active: bool,
    pub backend: String,
    pub encoder_name: String,
    pub codec: Option<VideoCodec>,
    pub message: String,
}

impl Default for PipelineStatus {
    fn default() -> Self {
        Self {
            active: false,
            backend: String::new(),
            encoder_name: String::new(),
            codec: None,
            message: "Starting...".to_string(),
        }
    }
}
