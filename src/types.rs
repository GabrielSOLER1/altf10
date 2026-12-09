//! Shared data contracts across capture, encoder, audio, ring buffer, muxer, and UI modules.

use std::sync::Arc;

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
    Av1,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "HEVC",
            VideoCodec::Av1 => "AV1",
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
    /// True when encoded in 10-bit (P010 / Main10 / AV1 10-bit).
    pub ten_bit: bool,
    /// Optional codec parameter sets extracted from the stream or encoder.
    /// For H.264: Annex-B SPS + PPS. For HEVC: Annex-B VPS + SPS + PPS.
    /// For AV1: Sequence Header OBU (or av1C bytes).
    pub extradata: Vec<u8>,
}

/// A single compressed video or audio frame (used by unit tests and convenience wrappers).
#[derive(Clone, Debug)]
pub struct EncodedPacket {
    /// Presentation timestamp in 100-ns ticks (QPC timebase).
    pub pts: i64,
    /// True for IDR/IRAP/AV1 keyframes and all AAC frames.
    pub is_keyframe: bool,
    /// Compressed frame payload (Annex-B NALs for H.264/HEVC, OBUs for AV1, raw AAC for audio).
    pub data: Vec<u8>,
}

/// Compact zero-copy reference into a shared `Arc<Vec<u8>>` ring chunk.
#[derive(Clone, Copy, Debug)]
pub struct PacketRef {
    pub pts: i64,
    pub is_keyframe: bool,
    pub chunk_index: u32,
    pub offset: u32,
    pub len: u32,
}

/// Zero-copy snapshot of the replay buffer: holds shared `Arc<Vec<u8>>` chunk handles
/// directly from `RingBuffer` so pressing `Alt+F10` incurs zero payload copies and zero RAM spike.
#[derive(Clone, Debug)]
pub struct ClipSnapshot {
    pub format: VideoFormat,
    pub chunks: Vec<Arc<Vec<u8>>>,
    pub video: Vec<PacketRef>,
    /// One vector of AAC packet refs per audio track. Track 0 is always the full mix.
    pub audio: Vec<Vec<PacketRef>>,
    pub audio_names: Vec<String>,
}

impl ClipSnapshot {
    #[inline]
    pub fn slice(&self, pkt: &PacketRef) -> &[u8] {
        let chunk = &self.chunks[pkt.chunk_index as usize];
        let start = pkt.offset as usize;
        &chunk[start..start + pkt.len as usize]
    }

    /// Build a `ClipSnapshot` from owned `Clip` vectors (convenience helper for tests).
    pub fn from_clip(clip: Clip) -> Self {
        let mut buf = Vec::new();
        let mut video = Vec::with_capacity(clip.video.len());
        for p in clip.video {
            let offset = buf.len() as u32;
            let len = p.data.len() as u32;
            buf.extend_from_slice(&p.data);
            video.push(PacketRef {
                pts: p.pts,
                is_keyframe: p.is_keyframe,
                chunk_index: 0,
                offset,
                len,
            });
        }
        let mut audio = Vec::with_capacity(clip.audio.len());
        for track in clip.audio {
            let mut refs = Vec::with_capacity(track.len());
            for p in track {
                let offset = buf.len() as u32;
                let len = p.data.len() as u32;
                buf.extend_from_slice(&p.data);
                refs.push(PacketRef {
                    pts: p.pts,
                    is_keyframe: p.is_keyframe,
                    chunk_index: 0,
                    offset,
                    len,
                });
            }
            audio.push(refs);
        }
        Self {
            format: clip.format,
            chunks: vec![Arc::new(buf)],
            video,
            audio,
            audio_names: clip.audio_names,
        }
    }
}

/// Owned clip representation (handy for unit tests and inspection).
#[derive(Clone, Debug)]
pub struct Clip {
    pub format: VideoFormat,
    pub video: Vec<EncodedPacket>,
    pub audio: Vec<Vec<EncodedPacket>>,
    pub audio_names: Vec<String>,
}

/// Video capture & encode pipeline settings derived from `Config`.
#[derive(Clone, Debug)]
pub struct VideoCaptureConfig {
    /// When true, automatically track whichever monitor is currently Windows Primary
    /// (ideal for virtual display tools like Rubylight / Moonlight).
    pub follow_primary: bool,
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
    /// Prefer 10-bit P010 input & Main10/AV1-10bit encoding (graceful fallback to 8-bit NV12).
    pub ten_bit: bool,
    /// Keep stretched fullscreen resolutions (e.g. 4:3 stretched on 16:9 panel) stretched at native aspect ratio.
    pub keep_stretched: bool,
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
    /// Microphone noise gate open threshold in dBFS (`<= -60` = disabled, `-50..=-20` = active).
    pub mic_noise_gate_db: i32,
    /// Enable 80 Hz biquad high-pass filter on the microphone input.
    pub mic_highpass: bool,
    /// Automatically duck system audio while speaking into the microphone.
    pub auto_ducking: bool,
    /// When true and both system and mic are enabled, track 0 = full mix, track 1 = system, track 2 = mic.
    pub separate_tracks: bool,
}

impl AudioCaptureConfig {
    /// Names of the MP4 audio tracks that will be emitted for this configuration.
    ///
    /// When only one source (system OR microphone) is enabled, emits a single track
    /// regardless of `separate_tracks` so we never duplicate identical audio.
    pub fn track_names(&self) -> Vec<String> {
        match (self.record_system, self.record_mic, self.separate_tracks) {
            (false, false, _) => Vec::new(),
            (true, false, _) => vec!["System".to_string()],
            (false, true, _) => vec!["Microphone".to_string()],
            (true, true, false) => vec!["Mix".to_string()],
            (true, true, true) => vec![
                "Mix".to_string(),
                "System".to_string(),
                "Microphone".to_string(),
            ],
        }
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

/// Live runtime status shared between the capture pipeline and the tray/settings UI.
#[derive(Clone, Debug)]
pub struct PipelineStatus {
    pub active: bool,
    pub paused: bool,
    pub backend: String,
    pub encoder_name: String,
    pub codec: Option<VideoCodec>,
    pub ten_bit: bool,
    /// Actual encoded frames per second over the last 1-second window (`0` when idle/VFR-skipped).
    pub actual_fps: u32,
    pub message: String,
}

impl Default for PipelineStatus {
    fn default() -> Self {
        Self {
            active: false,
            paused: false,
            backend: String::new(),
            encoder_name: String::new(),
            codec: None,
            ten_bit: false,
            actual_fps: 0,
            message: "Starting...".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio_cfg(record_system: bool, record_mic: bool, separate_tracks: bool) -> AudioCaptureConfig {
        AudioCaptureConfig {
            record_system,
            system_device_id: String::new(),
            record_mic,
            mic_device_id: String::new(),
            mic_volume: 100,
            mic_noise_gate_db: -60,
            mic_highpass: false,
            auto_ducking: false,
            separate_tracks,
        }
    }

    #[test]
    fn track_names_avoids_duplicate_track_for_single_source() {
        assert!(audio_cfg(false, false, false).track_names().is_empty());
        assert!(audio_cfg(false, false, true).track_names().is_empty());

        assert_eq!(audio_cfg(true, false, false).track_names(), vec!["System"]);
        assert_eq!(audio_cfg(true, false, true).track_names(), vec!["System"]);

        assert_eq!(
            audio_cfg(false, true, false).track_names(),
            vec!["Microphone"]
        );
        assert_eq!(
            audio_cfg(false, true, true).track_names(),
            vec!["Microphone"]
        );

        assert_eq!(audio_cfg(true, true, false).track_names(), vec!["Mix"]);
        assert_eq!(
            audio_cfg(true, true, true).track_names(),
            vec!["Mix", "System", "Microphone"]
        );
    }
}
