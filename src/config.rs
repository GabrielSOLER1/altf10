//! Zero-dependency TOML configuration for altf10.
//! Default configuration targets a 2m30 (150s) replay buffer with low RAM/CPU/GPU footprint.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::types::{AudioCaptureConfig, VideoCaptureConfig};

static PORTABLE_MODE: OnceLock<bool> = OnceLock::new();

fn detect_portable_in_dir(dir: &Path) -> bool {
    dir.join("config.toml").is_file()
        || dir.join("portable").exists()
        || dir.join("portable.txt").exists()
}

fn detect_portable_from_exe() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(detect_portable_in_dir))
        .unwrap_or(false)
}

/// Initialize portable mode once at startup.
/// Portable mode is active when `force_portable` is true (`--portable`) OR when a sibling
/// `config.toml`, `portable`, or `portable.txt` exists next to the executable.
pub fn init_portable_mode(force_portable: bool) -> bool {
    *PORTABLE_MODE.get_or_init(|| force_portable || detect_portable_from_exe())
}

/// Return whether portable mode is active (storing `config.toml` and `altf10.log` next to the exe).
pub fn is_portable_mode() -> bool {
    *PORTABLE_MODE.get_or_init(detect_portable_from_exe)
}

/// Win32 modifier bit for Alt (`MOD_ALT`).
pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
/// Win32 virtual-key code for F10 (`VK_F10`).
pub const VK_F10: u32 = 0x79;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodecPref {
    Auto,
    Av1,
    Hevc,
    H264,
}

impl VideoCodecPref {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Av1 => "av1",
            Self::Hevc => "hevc",
            Self::H264 => "h264",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "av1" | "av01" => Self::Av1,
            "hevc" | "h265" | "h.265" => Self::Hevc,
            "h264" | "h.264" | "avc" => Self::H264,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateControlMode {
    Vbr,
    Quality,
    Cbr,
}

impl RateControlMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vbr => "vbr",
            Self::Quality => "quality",
            Self::Cbr => "cbr",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "quality" | "cqp" => Self::Quality,
            "cbr" => Self::Cbr,
            _ => Self::Vbr,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualityPreset {
    Performance,
    Balanced,
    Quality,
}

impl QualityPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Performance => "performance",
            Self::Balanced => "balanced",
            Self::Quality => "quality",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "performance" | "fast" => Self::Performance,
            "quality" | "high" => Self::Quality,
            _ => Self::Balanced,
        }
    }

    /// Maps to Media Foundation `CODECAPI_AVEncCommonQualityVsSpeed` (0 = fastest, 100 = best quality).
    pub fn quality_vs_speed(self) -> u32 {
        match self {
            Self::Performance => 25,
            Self::Balanced => 60,
            Self::Quality => 90,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureBackendPref {
    Auto,
    Wgc,
    Dxgi,
}

impl CaptureBackendPref {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Wgc => "wgc",
            Self::Dxgi => "dxgi",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "wgc" => Self::Wgc,
            "dxgi" => Self::Dxgi,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemePref {
    System,
    Light,
    Dark,
}

impl ThemePref {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguagePref {
    Fr,
    En,
}

impl LanguagePref {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fr => "fr",
            Self::En => "en",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "en" | "english" => Self::En,
            _ => Self::Fr,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Replay buffer duration in seconds (default: 150s = 2m30).
    pub replay_seconds: u32,
    pub hotkey_mods: u32,
    pub hotkey_vk: u32,
    /// Optional global hotkey to toggle microphone mute (`vk == 0` = disabled).
    pub hotkey_mic_mute_mods: u32,
    pub hotkey_mic_mute_vk: u32,
    /// Optional global hotkey to pause/resume the replay buffer (`vk == 0` = disabled).
    pub hotkey_pause_mods: u32,
    pub hotkey_pause_vk: u32,
    /// Optional global hotkey to save a short clip (`vk == 0` = disabled).
    pub hotkey_short_clip_mods: u32,
    pub hotkey_short_clip_vk: u32,
    /// Duration in seconds for the short-clip hotkey (5..=120, default 30).
    pub short_clip_seconds: u32,
    /// When true, always capture the current Windows primary monitor automatically.
    pub follow_primary: bool,
    pub monitor: u32,
    /// Target height (0 = native, or 720, 1080, 1440, 2160).
    pub resolution: u32,
    pub fps: u32,
    pub codec: VideoCodecPref,
    pub rate_control: RateControlMode,
    /// Target video bitrate in Mbps (1..=100).
    pub bitrate_mbps: u32,
    pub quality_preset: QualityPreset,
    /// Quality level (1..=100) used when `rate_control == Quality`.
    pub quality_level: u32,
    /// Keyframe interval in seconds (1..=5, default 2).
    pub gop_seconds: u32,
    /// Optional 10-bit P010 encoding for AV1 / HEVC Main10 (default false for max compatibility).
    pub ten_bit: bool,
    /// Keep stretched 4:3/custom fullscreen resolutions stretched to native panel aspect ratio.
    pub keep_stretched: bool,
    pub capture_cursor: bool,
    pub idle_frame_skip: bool,
    pub capture_backend: CaptureBackendPref,
    /// Auto-pause replay buffer on desktop (after 15s grace period) and resume in fullscreen games.
    pub games_only: bool,
    /// Exe stems forced to count as games in Games Only mode (case-insensitive, optional `.exe`).
    pub games_include: Vec<String>,
    /// Exe stems forced to be ignored in Games Only mode (case-insensitive, optional `.exe`).
    pub games_exclude: Vec<String>,
    pub record_system_audio: bool,
    pub system_audio_device: String,
    pub record_mic: bool,
    pub mic_device: String,
    pub mic_volume: u32,
    pub mic_muted: bool,
    /// Microphone noise gate open threshold in dBFS (`<= -60` = Off, `-50..=-20` = active).
    pub mic_noise_gate_db: i32,
    /// Enable 80 Hz biquad high-pass filter on the microphone input.
    pub mic_highpass: bool,
    /// Automatically duck system audio in the mix when speaking into the microphone.
    pub mic_auto_ducking: bool,
    pub separate_audio_tracks: bool,
    pub output_dir: String,
    pub sort_by_game_folder: bool,
    /// Automatically copy saved clip file to Windows clipboard (`CF_HDROP`, default false).
    pub copy_to_clipboard: bool,
    pub play_sound: bool,
    pub show_notification: bool,
    pub theme: ThemePref,
    pub language: LanguagePref,
    pub autostart: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            replay_seconds: 150, // 2m30
            hotkey_mods: MOD_ALT,
            hotkey_vk: VK_F10,
            hotkey_mic_mute_mods: 0,
            hotkey_mic_mute_vk: 0,
            hotkey_pause_mods: 0,
            hotkey_pause_vk: 0,
            hotkey_short_clip_mods: 0,
            hotkey_short_clip_vk: 0,
            short_clip_seconds: 30,
            follow_primary: true,
            monitor: 0,
            resolution: 1080,
            fps: 60,
            codec: VideoCodecPref::Auto, // HEVC with automatic H.264 fallback
            rate_control: RateControlMode::Vbr,
            bitrate_mbps: 12, // High quality in HEVC (~225 MB ceiling over 150s)
            quality_preset: QualityPreset::Balanced,
            quality_level: 75,
            gop_seconds: 2,
            ten_bit: false,
            keep_stretched: true,
            capture_cursor: true,
            idle_frame_skip: true,
            capture_backend: CaptureBackendPref::Auto,
            games_only: false,
            games_include: Vec::new(),
            games_exclude: Vec::new(),
            record_system_audio: true,
            system_audio_device: String::new(),
            record_mic: true,
            mic_device: String::new(),
            mic_volume: 100,
            mic_muted: false,
            mic_noise_gate_db: -60,
            mic_highpass: true,
            mic_auto_ducking: false,
            separate_audio_tracks: true,
            output_dir: String::new(),
            sort_by_game_folder: true,
            copy_to_clipboard: false,
            play_sound: true,
            show_notification: true,
            theme: ThemePref::System,
            language: LanguagePref::Fr,
            autostart: false,
        }
    }
}

impl Config {
    /// Directory where `config.toml` and `altf10.log` live (`exe_dir` in portable mode,
    /// otherwise `%APPDATA%\altf10` on Windows).
    pub fn dir() -> PathBuf {
        if is_portable_mode()
            && let Ok(exe) = std::env::current_exe()
            && let Some(exe_dir) = exe.parent()
            && !exe_dir.as_os_str().is_empty()
        {
            return exe_dir.to_path_buf();
        }
        if let Ok(appdata) = std::env::var("APPDATA")
            && !appdata.is_empty()
        {
            return PathBuf::from(appdata).join("altf10");
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home).join(".config").join("altf10");
        }
        PathBuf::from("altf10_data")
    }

    pub fn path() -> PathBuf {
        Self::dir().join("config.toml")
    }

    pub fn load_or_default() -> (Self, bool) {
        Self::load_or_default_from(&Self::path())
    }

    pub fn load_or_default_from(path: &Path) -> (Self, bool) {
        match std::fs::read_to_string(path) {
            Ok(text) => (Self::from_toml(&text), false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Self::default(), true),
            Err(e) => {
                crate::log_info!(
                    "Failed to read {} ({e}); using defaults without overwriting existing config",
                    path.display()
                );
                (Self::default(), false)
            }
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&Self::path())
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        use std::io::Write;

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let mut tmp_os = path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        let tmp_path = PathBuf::from(tmp_os);

        let write_result = (|| -> std::io::Result<()> {
            let mut file = std::fs::File::create(&tmp_path)?;
            file.write_all(self.to_toml().as_bytes())?;
            file.sync_data()?;
            drop(file);
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }

        // Retry atomic rename briefly to ride out transient Windows Defender / search indexer locks.
        const RENAME_RETRIES: usize = 5;
        let mut last_err = None;
        for attempt in 0..RENAME_RETRIES {
            match std::fs::rename(&tmp_path, path) {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                    if attempt + 1 < RENAME_RETRIES {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                }
            }
        }
        if let Some(err) = last_err {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }

        Ok(())
    }

    pub fn video_config(&self) -> VideoCaptureConfig {
        VideoCaptureConfig {
            follow_primary: self.follow_primary,
            monitor: self.monitor as usize,
            height: self.resolution,
            fps: self.fps.clamp(15, 360),
            codec: self.codec,
            rate_control: self.rate_control,
            bitrate_bps: self.bitrate_mbps.clamp(1, 100) * 1_000_000,
            quality_preset: self.quality_preset,
            quality_level: self.quality_level.clamp(1, 100),
            gop_seconds: self.gop_seconds.clamp(1, 5),
            ten_bit: self.ten_bit,
            keep_stretched: self.keep_stretched,
            capture_cursor: self.capture_cursor,
            idle_frame_skip: self.idle_frame_skip,
            backend: self.capture_backend,
        }
    }

    pub fn audio_config(&self) -> AudioCaptureConfig {
        AudioCaptureConfig {
            record_system: self.record_system_audio,
            system_device_id: self.system_audio_device.clone(),
            record_mic: self.record_mic,
            mic_device_id: self.mic_device.clone(),
            mic_volume: self.mic_volume.clamp(0, 200),
            mic_noise_gate_db: self.mic_noise_gate_db.clamp(-60, -20),
            mic_highpass: self.mic_highpass,
            auto_ducking: self.mic_auto_ducking,
            separate_tracks: self.separate_audio_tracks,
        }
    }

    /// Estimated peak RAM for the replay buffer in MiB (worst-case active gameplay).
    /// Under VBR + idle frame skip, actual desktop/menu usage is typically much lower.
    pub fn estimate_ram_mb(&self) -> u32 {
        let secs = self.replay_seconds.clamp(10, 1200) as u64 + self.gop_seconds.clamp(1, 5) as u64;
        let bitrate_mbps = self.bitrate_mbps.clamp(1, 100) as u64;
        let video_bytes = (bitrate_mbps * 1_000_000 / 8) * secs;
        let audio_tracks = self.audio_config().track_names().len() as u64;
        let audio_bytes = audio_tracks * (crate::types::AUDIO_BITRATE as u64 / 8) * secs;
        let total_mb = (video_bytes + audio_bytes) / (1024 * 1024);
        total_mb.max(1) as u32
    }

    /// Hard safety ceiling in bytes for the ring buffer slab (~1.5x peak estimate + 16 MiB slack).
    pub fn ring_max_bytes(&self) -> usize {
        let est = self.estimate_ram_mb() as usize;
        ((est * 3 / 2) + 16) * 1024 * 1024
    }

    pub fn to_toml(&self) -> String {
        let mut out = String::with_capacity(1024);
        out.push_str("# altf10 configuration\n");
        out.push_str(&format!("replay_seconds = {}\n", self.replay_seconds));
        out.push_str(&format!("hotkey_mods = {}\n", self.hotkey_mods));
        out.push_str(&format!("hotkey_vk = {}\n", self.hotkey_vk));
        out.push_str(&format!(
            "hotkey_mic_mute_mods = {}\n",
            self.hotkey_mic_mute_mods
        ));
        out.push_str(&format!(
            "hotkey_mic_mute_vk = {}\n",
            self.hotkey_mic_mute_vk
        ));
        out.push_str(&format!("hotkey_pause_mods = {}\n", self.hotkey_pause_mods));
        out.push_str(&format!("hotkey_pause_vk = {}\n", self.hotkey_pause_vk));
        out.push_str(&format!(
            "hotkey_short_clip_mods = {}\n",
            self.hotkey_short_clip_mods
        ));
        out.push_str(&format!(
            "hotkey_short_clip_vk = {}\n",
            self.hotkey_short_clip_vk
        ));
        out.push_str(&format!(
            "short_clip_seconds = {}\n",
            self.short_clip_seconds
        ));
        out.push_str(&format!("follow_primary = {}\n", self.follow_primary));
        out.push_str(&format!("monitor = {}\n", self.monitor));
        out.push_str(&format!("resolution = {}\n", self.resolution));
        out.push_str(&format!("fps = {}\n", self.fps));
        out.push_str(&format!("codec = \"{}\"\n", self.codec.as_str()));
        out.push_str(&format!("rate_control = \"{}\"\n", self.rate_control.as_str()));
        out.push_str(&format!("bitrate_mbps = {}\n", self.bitrate_mbps));
        out.push_str(&format!("quality_preset = \"{}\"\n", self.quality_preset.as_str()));
        out.push_str(&format!("quality_level = {}\n", self.quality_level));
        out.push_str(&format!("gop_seconds = {}\n", self.gop_seconds));
        out.push_str(&format!("ten_bit = {}\n", self.ten_bit));
        out.push_str(&format!("keep_stretched = {}\n", self.keep_stretched));
        out.push_str(&format!("capture_cursor = {}\n", self.capture_cursor));
        out.push_str(&format!("idle_frame_skip = {}\n", self.idle_frame_skip));
        out.push_str(&format!("capture_backend = \"{}\"\n", self.capture_backend.as_str()));
        out.push_str(&format!("games_only = {}\n", self.games_only));
        out.push_str(&format!(
            "games_include = {}\n",
            format_toml_string_array(&self.games_include)
        ));
        out.push_str(&format!(
            "games_exclude = {}\n",
            format_toml_string_array(&self.games_exclude)
        ));
        out.push_str(&format!("record_system_audio = {}\n", self.record_system_audio));
        out.push_str(&format!("system_audio_device = \"{}\"\n", escape_toml(&self.system_audio_device)));
        out.push_str(&format!("record_mic = {}\n", self.record_mic));
        out.push_str(&format!("mic_device = \"{}\"\n", escape_toml(&self.mic_device)));
        out.push_str(&format!("mic_volume = {}\n", self.mic_volume));
        out.push_str(&format!("mic_muted = {}\n", self.mic_muted));
        out.push_str(&format!("mic_noise_gate_db = {}\n", self.mic_noise_gate_db));
        out.push_str(&format!("mic_highpass = {}\n", self.mic_highpass));
        out.push_str(&format!("mic_auto_ducking = {}\n", self.mic_auto_ducking));
        out.push_str(&format!("separate_audio_tracks = {}\n", self.separate_audio_tracks));
        out.push_str(&format!("output_dir = \"{}\"\n", escape_toml(&self.output_dir)));
        out.push_str(&format!("sort_by_game_folder = {}\n", self.sort_by_game_folder));
        out.push_str(&format!("copy_to_clipboard = {}\n", self.copy_to_clipboard));
        out.push_str(&format!("play_sound = {}\n", self.play_sound));
        out.push_str(&format!("show_notification = {}\n", self.show_notification));
        out.push_str(&format!("theme = \"{}\"\n", self.theme.as_str()));
        out.push_str(&format!("language = \"{}\"\n", self.language.as_str()));
        out.push_str(&format!("autostart = {}\n", self.autostart));
        out
    }

    pub fn from_toml(text: &str) -> Self {
        let mut cfg = Self::default();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let key = k.trim();
            let val = strip_inline_comment(v.trim());

            match key {
                "replay_seconds" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.replay_seconds = n.clamp(10, 1200);
                    }
                }
                "hotkey_mods" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.hotkey_mods = n & (MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN);
                    }
                }
                "hotkey_vk" => {
                    if let Ok(n) = val.parse::<u32>()
                        && (1..=0xFE).contains(&n)
                    {
                        cfg.hotkey_vk = n;
                    }
                }
                "hotkey_mic_mute_mods" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.hotkey_mic_mute_mods = n & (MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN);
                    }
                }
                "hotkey_mic_mute_vk" => {
                    if let Ok(n) = val.parse::<u32>()
                        && n <= 0xFE
                    {
                        cfg.hotkey_mic_mute_vk = n;
                    }
                }
                "hotkey_pause_mods" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.hotkey_pause_mods = n & (MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN);
                    }
                }
                "hotkey_pause_vk" => {
                    if let Ok(n) = val.parse::<u32>()
                        && n <= 0xFE
                    {
                        cfg.hotkey_pause_vk = n;
                    }
                }
                "hotkey_short_clip_mods" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.hotkey_short_clip_mods =
                            n & (MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN);
                    }
                }
                "hotkey_short_clip_vk" => {
                    if let Ok(n) = val.parse::<u32>()
                        && n <= 0xFE
                    {
                        cfg.hotkey_short_clip_vk = n;
                    }
                }
                "short_clip_seconds" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.short_clip_seconds = n.clamp(5, 120);
                    }
                }
                "follow_primary" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.follow_primary = b;
                    }
                }
                "monitor" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.monitor = n.min(31);
                    }
                }
                "resolution" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.resolution = if n == 0 { 0 } else { n.clamp(360, 4320) };
                    }
                }
                "fps" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.fps = n.clamp(15, 360);
                    }
                }
                "codec" => cfg.codec = VideoCodecPref::parse(&unquote_toml(val)),
                "rate_control" => cfg.rate_control = RateControlMode::parse(&unquote_toml(val)),
                "bitrate_mbps" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.bitrate_mbps = n.clamp(1, 100);
                    }
                }
                "quality_preset" => cfg.quality_preset = QualityPreset::parse(&unquote_toml(val)),
                "quality_level" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.quality_level = n.clamp(1, 100);
                    }
                }
                "gop_seconds" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.gop_seconds = n.clamp(1, 5);
                    }
                }
                "ten_bit" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.ten_bit = b;
                    }
                }
                "keep_stretched" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.keep_stretched = b;
                    }
                }
                "capture_cursor" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.capture_cursor = b;
                    }
                }
                "idle_frame_skip" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.idle_frame_skip = b;
                    }
                }
                "capture_backend" => cfg.capture_backend = CaptureBackendPref::parse(&unquote_toml(val)),
                "games_only" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.games_only = b;
                    }
                }
                "games_include" => cfg.games_include = parse_toml_string_list(val),
                "games_exclude" => cfg.games_exclude = parse_toml_string_list(val),
                "record_system_audio" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.record_system_audio = b;
                    }
                }
                "system_audio_device" => cfg.system_audio_device = unquote_toml(val),
                "record_mic" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.record_mic = b;
                    }
                }
                "mic_device" => cfg.mic_device = unquote_toml(val),
                "mic_volume" => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.mic_volume = n.clamp(0, 200);
                    }
                }
                "mic_muted" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.mic_muted = b;
                    }
                }
                "mic_noise_gate_db" => {
                    if let Ok(n) = val.parse::<i32>() {
                        cfg.mic_noise_gate_db = n.clamp(-60, -20);
                    }
                }
                "mic_highpass" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.mic_highpass = b;
                    }
                }
                "mic_auto_ducking" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.mic_auto_ducking = b;
                    }
                }
                "separate_audio_tracks" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.separate_audio_tracks = b;
                    }
                }
                "output_dir" => cfg.output_dir = unquote_toml(val),
                "sort_by_game_folder" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.sort_by_game_folder = b;
                    }
                }
                "copy_to_clipboard" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.copy_to_clipboard = b;
                    }
                }
                "play_sound" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.play_sound = b;
                    }
                }
                "show_notification" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.show_notification = b;
                    }
                }
                "theme" => cfg.theme = ThemePref::parse(&unquote_toml(val)),
                "language" => cfg.language = LanguagePref::parse(&unquote_toml(val)),
                "autostart" => {
                    if let Ok(b) = val.parse::<bool>() {
                        cfg.autostart = b;
                    }
                }
                _ => {}
            }
        }
        cfg
    }
}

fn escape_toml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn unquote_toml(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        out
    } else if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        // TOML literal string: no escape processing.
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn format_toml_string_array(items: &[String]) -> String {
    let mut out = String::from("[");
    let mut first = true;
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !first {
            out.push_str(", ");
        }
        out.push('"');
        out.push_str(&escape_toml(trimmed));
        out.push('"');
        first = false;
    }
    out.push(']');
    out
}

/// Parse a string list from either a TOML array (`["foo", "bar"]`) or a comma-separated
/// string (`"foo, bar"` / `foo, bar`). Empty items are omitted.
fn parse_toml_string_list(val: &str) -> Vec<String> {
    let s = val.trim();
    if s.is_empty() {
        return Vec::new();
    }

    if s.starts_with('[') && s.ends_with(']') {
        let inner = &s[1..s.len() - 1];
        let mut out = Vec::new();
        let mut start = 0usize;
        let mut in_double = false;
        let mut in_single = false;
        let mut escaped = false;

        for (idx, ch) in inner.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' && in_double {
                escaped = true;
                continue;
            }
            if ch == '"' && !in_single {
                in_double = !in_double;
            } else if ch == '\'' && !in_double {
                in_single = !in_single;
            } else if ch == ',' && !in_double && !in_single {
                let item = unquote_toml(inner[start..idx].trim());
                let trimmed = item.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
                start = idx + 1;
            }
        }

        let tail = unquote_toml(inner[start..].trim());
        let trimmed_tail = tail.trim();
        if !trimmed_tail.is_empty() {
            out.push(trimmed_tail.to_string());
        }
        return out;
    }

    unquote_toml(s)
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn strip_inline_comment(s: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_double {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '#' && !in_double && !in_single {
            return s[..idx].trim();
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_toml_preserves_all_fields() {
        let cfg = Config {
            replay_seconds: 150,
            hotkey_mods: MOD_CONTROL | MOD_ALT,
            hotkey_vk: 0x78,
            hotkey_mic_mute_mods: MOD_ALT | MOD_SHIFT,
            hotkey_mic_mute_vk: 0x4D, // 'M'
            hotkey_pause_mods: MOD_CONTROL | MOD_SHIFT,
            hotkey_pause_vk: 0x50, // 'P'
            hotkey_short_clip_mods: MOD_ALT,
            hotkey_short_clip_vk: 0x78, // F9
            short_clip_seconds: 45,
            follow_primary: false,
            monitor: 1,
            resolution: 1080,
            fps: 120,
            codec: VideoCodecPref::Av1,
            rate_control: RateControlMode::Quality,
            bitrate_mbps: 16,
            quality_preset: QualityPreset::Quality,
            quality_level: 82,
            gop_seconds: 3,
            ten_bit: true,
            keep_stretched: false,
            capture_cursor: false,
            idle_frame_skip: true,
            capture_backend: CaptureBackendPref::Wgc,
            games_only: true,
            games_include: vec![
                "mygame.exe".to_string(),
                "custom, app".to_string(),
                r#"quoted "game""#.to_string(),
            ],
            games_exclude: vec!["obs64".to_string(), r"path\app.exe".to_string()],
            record_system_audio: true,
            system_audio_device: r"Speakers (USB\Audio)".to_string(),
            record_mic: true,
            mic_device: "Shure \"MV7\"".to_string(),
            mic_volume: 135,
            mic_muted: true,
            mic_noise_gate_db: -42,
            mic_highpass: false,
            mic_auto_ducking: true,
            separate_audio_tracks: true,
            output_dir: r"D:\Clips\altf10".to_string(),
            sort_by_game_folder: false,
            copy_to_clipboard: true,
            play_sound: false,
            show_notification: true,
            theme: ThemePref::Dark,
            language: LanguagePref::En,
            autostart: true,
        };

        let toml = cfg.to_toml();
        let parsed = Config::from_toml(&toml);
        assert_eq!(cfg, parsed);
    }

    #[test]
    fn default_estimates_reasonable_ram_for_2m30() {
        let cfg = Config::default();
        assert_eq!(cfg.replay_seconds, 150);
        // 12 Mbps * 152s / 8 = ~217 MiB + ~3.5 MiB audio ≈ 220 MiB
        let est = cfg.estimate_ram_mb();
        assert!((210..=235).contains(&est), "unexpected estimate: {est} MiB");
    }

    #[test]
    fn save_to_is_atomic_leaves_no_tmp_and_overwrites() {
        let unique = format!(
            "altf10_cfg_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        let cfg_path = dir.join("config.toml");
        let tmp_path = dir.join("config.toml.tmp");

        let first = Config {
            replay_seconds: 90,
            fps: 120,
            codec: VideoCodecPref::Hevc,
            ..Config::default()
        };
        first.save_to(&cfg_path).unwrap();
        assert!(cfg_path.exists());
        assert!(!tmp_path.exists());
        let read_first = std::fs::read_to_string(&cfg_path).unwrap();
        assert_eq!(Config::from_toml(&read_first), first);

        let second = Config {
            replay_seconds: 240,
            fps: 60,
            codec: VideoCodecPref::Av1,
            ten_bit: true,
            output_dir: r"C:\Clips".to_string(),
            ..Config::default()
        };
        second.save_to(&cfg_path).unwrap();
        assert!(cfg_path.exists());
        assert!(!tmp_path.exists());
        let read_second = std::fs::read_to_string(&cfg_path).unwrap();
        assert_eq!(Config::from_toml(&read_second), second);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn literal_strings_and_clamping_in_from_toml() {
        let toml = r#"
output_dir = 'D:\Clips\My #1 Folder' # trailing comment
system_audio_device = 'Speakers\Literal'
hotkey_mods = 65535
hotkey_vk = 0
monitor = 999
resolution = 10
"#;
        let cfg = Config::from_toml(toml);
        assert_eq!(cfg.output_dir, r"D:\Clips\My #1 Folder");
        assert_eq!(cfg.system_audio_device, r"Speakers\Literal");
        assert_eq!(cfg.hotkey_mods, MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN);
        assert_eq!(cfg.hotkey_vk, VK_F10);
        assert_eq!(cfg.monitor, 31);
        assert_eq!(cfg.resolution, 360);

        let native = Config::from_toml("resolution = 0\n");
        assert_eq!(native.resolution, 0);

        let huge = Config::from_toml("resolution = 99999\nhotkey_vk = 999\n");
        assert_eq!(huge.resolution, 4320);
        assert_eq!(huge.hotkey_vk, VK_F10);
    }

    #[test]
    fn estimate_ram_mb_clamps_extreme_bitrate() {
        let max_cfg = Config {
            bitrate_mbps: u32::MAX,
            ..Config::default()
        };
        let clamped_max = Config {
            bitrate_mbps: 100,
            ..Config::default()
        };
        assert_eq!(max_cfg.estimate_ram_mb(), clamped_max.estimate_ram_mb());

        let min_cfg = Config {
            bitrate_mbps: 0,
            ..Config::default()
        };
        let clamped_min = Config {
            bitrate_mbps: 1,
            ..Config::default()
        };
        assert_eq!(min_cfg.estimate_ram_mb(), clamped_min.estimate_ram_mb());
    }

    #[test]
    fn load_or_default_distinguishes_not_found_from_io_error() {
        let unique = format!(
            "altf10_load_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();

        // Missing file => returns (default, true) so initial file can be created.
        let missing = dir.join("missing.toml");
        let (cfg, should_create) = Config::load_or_default_from(&missing);
        assert_eq!(cfg, Config::default());
        assert!(should_create);

        // Passing a directory path causes a non-NotFound I/O error => must return (default, false).
        let (cfg_err, should_create_err) = Config::load_or_default_from(&dir);
        assert_eq!(cfg_err, Config::default());
        assert!(!should_create_err);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_fields_defaults_clamping_and_audio_config() {
        let def = Config::default();
        assert!(!def.mic_auto_ducking);
        assert!(!def.audio_config().auto_ducking);
        assert_eq!(def.hotkey_mic_mute_mods, 0);
        assert_eq!(def.hotkey_mic_mute_vk, 0);
        assert_eq!(def.hotkey_pause_mods, 0);
        assert_eq!(def.hotkey_pause_vk, 0);
        assert_eq!(def.hotkey_short_clip_mods, 0);
        assert_eq!(def.hotkey_short_clip_vk, 0);
        assert_eq!(def.short_clip_seconds, 30);
        assert!(def.games_include.is_empty());
        assert!(def.games_exclude.is_empty());

        let toml = r#"
mic_auto_ducking = true
hotkey_mic_mute_mods = 65535
hotkey_mic_mute_vk = 0xFF
hotkey_pause_mods = 3
hotkey_pause_vk = 0
hotkey_short_clip_mods = 5
hotkey_short_clip_vk = 120
short_clip_seconds = 1
"#;
        let cfg = Config::from_toml(toml);
        assert!(cfg.mic_auto_ducking);
        assert!(cfg.audio_config().auto_ducking);
        assert_eq!(
            cfg.hotkey_mic_mute_mods,
            MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN
        );
        // Invalid VK (non-decimal or > 0xFE) leaves default 0 (disabled).
        assert_eq!(cfg.hotkey_mic_mute_vk, 0);
        assert_eq!(cfg.hotkey_pause_mods, MOD_ALT | MOD_CONTROL);
        assert_eq!(cfg.hotkey_pause_vk, 0);
        assert_eq!(cfg.hotkey_short_clip_mods, MOD_ALT | MOD_SHIFT);
        assert_eq!(cfg.hotkey_short_clip_vk, 120);
        assert_eq!(cfg.short_clip_seconds, 5);

        let clamped_high = Config::from_toml("short_clip_seconds = 999\nhotkey_pause_vk = 255\n");
        assert_eq!(clamped_high.short_clip_seconds, 120);
        assert_eq!(clamped_high.hotkey_pause_vk, 0);
    }

    #[test]
    fn games_include_and_exclude_parse_arrays_and_csv() {
        let toml = r#"
games_include = ["game1.exe", 'Literal\Game', "foo, bar", ] # inline comment
games_exclude = "vlc, mpv.exe, , kodi"
"#;
        let cfg = Config::from_toml(toml);
        assert_eq!(
            cfg.games_include,
            vec!["game1.exe", r"Literal\Game", "foo, bar"]
        );
        assert_eq!(cfg.games_exclude, vec!["vlc", "mpv.exe", "kodi"]);

        let empty = Config::from_toml("games_include = []\ngames_exclude = \"\"\n");
        assert!(empty.games_include.is_empty());
        assert!(empty.games_exclude.is_empty());
    }

    #[test]
    fn portable_mode_detection_in_dir() {
        let unique = format!(
            "altf10_portable_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!detect_portable_in_dir(&dir));

        let marker = dir.join("portable.txt");
        std::fs::write(&marker, b"").unwrap();
        assert!(detect_portable_in_dir(&dir));
        let _ = std::fs::remove_file(&marker);
        assert!(!detect_portable_in_dir(&dir));

        let marker2 = dir.join("portable");
        std::fs::write(&marker2, b"").unwrap();
        assert!(detect_portable_in_dir(&dir));
        let _ = std::fs::remove_file(&marker2);

        let cfg_file = dir.join("config.toml");
        std::fs::write(&cfg_file, b"").unwrap();
        assert!(detect_portable_in_dir(&dir));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
