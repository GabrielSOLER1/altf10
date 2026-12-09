//! Cross-platform pure-Rust audio DSP, channel-mask decoding, 4-tap Catmull-Rom
//! cubic resampling with Butterworth anti-aliasing, PI clock drift control,
//! and QPC-synchronized source jitter buffering.

use std::collections::VecDeque;

use crate::clock;
use crate::types::{AAC_FRAME_SAMPLES, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, AudioCaptureConfig};

/// Below this drift threshold, smooth PI fractional rate nudging tracks QPC clock drift
/// click-free without inserting silence or dropping samples. Beyond this safety threshold,
/// hard resync (silence pad / overlap trim / cursor snap) recovers from real stalls or silence gaps.
pub const HARD_RESYNC_THRESHOLD_TICKS: i64 = 150 * clock::MILLISECOND;

/// Immediate alignment threshold when WASAPI explicitly reports `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`.
pub const DISCONTINUITY_RESYNC_TICKS: i64 = 15 * clock::MILLISECOND;

/// Gaps larger than this (e.g. system sleep/wake or long silence) snap the cursor rather than padding.
pub const MAX_GAP_FILL_TICKS: i64 = 2 * clock::SECOND;

/// Maximum PI adaptive resampling rate nudge (±0.25% = ±2500 ppm, below pitch perception threshold).
pub const MAX_RATE_ADJUST: f64 = 0.0025;

/// Low-pass smoothing time constant (seconds) for measured QPC packet drift before the PI loop.
pub const DRIFT_ERR_TAU_SECS: f64 = 0.20;

/// Critically/slightly overdamped PI drift controller gains (`zeta = kp / (2*sqrt(ki)) ≈ 1.10`).
pub const DRIFT_PI_KP: f64 = 0.12;
pub const DRIFT_PI_KI: f64 = 0.003;

/// Hard cap on per-source jitter buffer depth (2 seconds of 48 kHz stereo audio).
pub const MAX_SOURCE_BUFFER_FRAMES: usize = AUDIO_SAMPLE_RATE as usize * 2;

/// Number of stereo sample frames per AAC-LC frame.
pub const AAC_FRAME_SIZE: usize = AAC_FRAME_SAMPLES as usize;

/// Number of interleaved f32/i16 values per AAC-LC frame (1024 * 2).
pub const AAC_FRAME_FLOATS: usize = AAC_FRAME_SIZE * AUDIO_CHANNELS as usize;

/// Exact nominal duration of a 1024-sample frame at 48 kHz in 100-ns ticks (213,333).
pub const AAC_FRAME_DURATION_TICKS: i64 =
    (AAC_FRAME_SAMPLES as i64 * clock::SECOND) / AUDIO_SAMPLE_RATE as i64;

// ---------------------------------------------------------------------------
// Audio Format Decoding (`dwChannelMask` + `wValidBitsPerSample`)
// ---------------------------------------------------------------------------

pub const SPEAKER_FRONT_LEFT: u32 = 0x1;
pub const SPEAKER_FRONT_RIGHT: u32 = 0x2;
pub const SPEAKER_FRONT_CENTER: u32 = 0x4;
pub const SPEAKER_LOW_FREQUENCY: u32 = 0x8;
pub const SPEAKER_BACK_LEFT: u32 = 0x10;
pub const SPEAKER_BACK_RIGHT: u32 = 0x20;
pub const SPEAKER_FRONT_LEFT_OF_CENTER: u32 = 0x40;
pub const SPEAKER_FRONT_RIGHT_OF_CENTER: u32 = 0x80;
pub const SPEAKER_BACK_CENTER: u32 = 0x100;
pub const SPEAKER_SIDE_LEFT: u32 = 0x200;
pub const SPEAKER_SIDE_RIGHT: u32 = 0x400;
pub const SPEAKER_TOP_CENTER: u32 = 0x800;
pub const SPEAKER_TOP_FRONT_LEFT: u32 = 0x1000;
pub const SPEAKER_TOP_FRONT_CENTER: u32 = 0x2000;
pub const SPEAKER_TOP_FRONT_RIGHT: u32 = 0x4000;
pub const SPEAKER_TOP_BACK_LEFT: u32 = 0x8000;
pub const SPEAKER_TOP_BACK_CENTER: u32 = 0x1_0000;
pub const SPEAKER_TOP_BACK_RIGHT: u32 = 0x2_0000;

pub const MAX_DOWNMIX_CHANNELS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleEncoding {
    F32,
    I16,
    I24,
    I32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownmixMode {
    Mono,
    StereoDirect,
    Matrix,
}

#[derive(Clone, Copy, Debug)]
pub struct WaveFormatInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub encoding: SampleEncoding,
    pub valid_bits: u16,
    pub channel_mask: u32,
    pub downmix_mode: DownmixMode,
    pub downmix_count: usize,
    pub downmix_weights: [[f32; 2]; MAX_DOWNMIX_CHANNELS],
}

pub fn speaker_bit_weights(bit: u32) -> [f32; 2] {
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

pub fn build_downmix_table(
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
                if limit >= 1 {
                    weights[0] = [1.0, 0.0];
                }
                if limit >= 2 {
                    weights[1] = [0.0, 1.0];
                }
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
    pub fn new(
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
    pub fn bytes_per_sample(&self) -> usize {
        match self.encoding {
            SampleEncoding::I16 => 2,
            SampleEncoding::I24 => 3,
            SampleEncoding::F32 | SampleEncoding::I32 => 4,
        }
    }

    #[inline]
    pub fn frame_bytes(&self) -> usize {
        self.channels as usize * self.bytes_per_sample()
    }
}

#[inline]
pub fn read_sample_f32(frame: &[u8], ch: usize, enc: SampleEncoding, valid_bits: u16) -> f32 {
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

/// Decode raw interleaved PCM/float bytes into stereo `f32` samples at the device's sample rate.
pub fn decode_to_stereo_f32(
    bytes: &[u8],
    num_frames: usize,
    fmt: &WaveFormatInfo,
    out: &mut Vec<f32>,
) {
    out.clear();
    let stride = fmt.frame_bytes();
    if stride == 0 || num_frames == 0 {
        return;
    }
    out.reserve(num_frames * 2);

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

// ---------------------------------------------------------------------------
// 4-Tap Catmull-Rom Cubic Resampler with Anti-Aliasing Pre-Filter
// ---------------------------------------------------------------------------

/// 2nd-order RBJ low-pass biquad section (Direct Form II Transposed) with stereo state.
pub struct LowPassBiquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    state: [[f32; 2]; 2],
}

impl LowPassBiquad {
    pub fn new(cutoff_hz: f64, sample_rate: f64, q: f64) -> Self {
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
    pub fn reset(&mut self) {
        self.state = [[0.0; 2]; 2];
    }

    #[inline]
    pub fn process_channel(&mut self, ch: usize, x: f32) -> f32 {
        let x = if x.is_finite() { x } else { 0.0 };
        let [z1, z2] = self.state[ch];
        let y = self.b0 * x + z1;
        let new_z1 = self.b1 * x - self.a1 * y + z2;
        let new_z2 = self.b2 * x - self.a2 * y;
        self.state[ch] = if !new_z1.is_finite()
            || !new_z2.is_finite()
            || (new_z1.abs() < DENORMAL_FLUSH_THRESHOLD
                && new_z2.abs() < DENORMAL_FLUSH_THRESHOLD)
        {
            [0.0, 0.0]
        } else {
            [new_z1, new_z2]
        };
        if y.is_finite() {
            flush_denormal(y)
        } else {
            0.0
        }
    }
}

/// 4th-order Butterworth anti-aliasing low-pass filter (two cascaded biquads)
/// engaged when downsampling > 1.2x (e.g. 96 kHz / 192 kHz -> 48 kHz).
pub struct AntiAliasLowPass {
    stage1: LowPassBiquad,
    stage2: LowPassBiquad,
}

impl AntiAliasLowPass {
    pub fn new(src_rate: u32) -> Self {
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

    pub fn reset(&mut self) {
        self.stage1.reset();
        self.stage2.reset();
    }

    pub fn filter_stereo(&mut self, input: &[f32], output: &mut Vec<f32>) {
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
pub fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
    let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let a2 = -0.5 * y0 + 0.5 * y2;
    ((a0 * t + a1) * t + a2) * t + y1
}

/// Click-free stateful 4-tap Catmull-Rom / cubic Hermite resampler from `src_rate` Hz
/// to `AUDIO_SAMPLE_RATE` (48,000 Hz) with optional anti-aliasing LPF (> 1.2x downsampling)
/// and smooth PI fractional rate nudging.
pub struct CubicResampler {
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
    pub fn new(src_rate: u32) -> Self {
        let src_rate = src_rate.max(1);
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
    pub fn has_anti_alias(&self) -> bool {
        self.anti_alias.is_some()
    }

    #[inline]
    pub fn set_rate_adjust(&mut self, rate_adjust: f64) {
        self.rate_adjust = if rate_adjust.is_finite() {
            rate_adjust.clamp(-MAX_RATE_ADJUST, MAX_RATE_ADJUST)
        } else {
            0.0
        };
    }

    /// Clear interpolation history and anti-aliasing filter state (e.g. on WASAPI data discontinuity).
    pub fn reset(&mut self) {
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
    pub fn process(&mut self, input: &[f32], in_pts: i64, output: &mut Vec<f32>) -> i64 {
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
pub fn samples_to_ticks(samples: i64) -> i64 {
    ((samples as i128 * clock::SECOND as i128) / AUDIO_SAMPLE_RATE as i128) as i64
}

#[inline]
pub fn ticks_to_samples(ticks: i64) -> i64 {
    ((ticks as i128 * AUDIO_SAMPLE_RATE as i128) / clock::SECOND as i128) as i64
}

/// Critically-damped PI controller that smoothly nudges resampler rate (`±0.25%`)
/// to track hardware audio crystal drift against QPC without audible clicks or jumps.
pub struct DriftController {
    filtered_err_secs: f64,
    integral: f64,
    rate_adjust: f64,
}

impl Default for DriftController {
    fn default() -> Self {
        Self::new()
    }
}

impl DriftController {
    pub fn new() -> Self {
        Self {
            filtered_err_secs: 0.0,
            integral: 0.0,
            rate_adjust: 0.0,
        }
    }

    #[inline]
    pub fn rate_adjust(&self) -> f64 {
        self.rate_adjust
    }

    /// Clear transient phase error (e.g. after a silence gap or discontinuity) while keeping
    /// the learned crystal frequency offset in `integral`.
    pub fn reset_error(&mut self) {
        self.filtered_err_secs = 0.0;
        self.rate_adjust = (-self.integral).clamp(-MAX_RATE_ADJUST, MAX_RATE_ADJUST);
    }

    /// Clear both phase error and learned integral (e.g. on origin reset / sleep wake).
    pub fn reset_all(&mut self) {
        self.filtered_err_secs = 0.0;
        self.integral = 0.0;
        self.rate_adjust = 0.0;
    }

    /// Update controller from `drift_samples = pkt_idx - expected_idx` over packet duration `dt_secs`.
    /// Positive `drift_samples` means the hardware clock is slower than QPC (need negative `rate_adjust`
    /// so the resampler takes smaller steps and produces more output samples per input sample).
    pub fn update(&mut self, drift_samples: i64, dt_secs: f64) -> f64 {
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

pub struct SourceBuffer {
    origin_pts: i64,
    start_sample: i64,
    initialized: bool,
    samples: VecDeque<f32>,
    drift_ctrl: DriftController,
}

impl SourceBuffer {
    pub fn new(origin_pts: i64) -> Self {
        Self {
            origin_pts,
            start_sample: 0,
            initialized: false,
            samples: VecDeque::with_capacity(AUDIO_SAMPLE_RATE as usize / 2),
            drift_ctrl: DriftController::new(),
        }
    }

    #[inline]
    pub fn buffered_frames(&self) -> usize {
        self.samples.len() / 2
    }

    #[inline]
    pub fn start_sample(&self) -> i64 {
        self.start_sample
    }

    #[inline]
    pub fn rate_adjust(&self) -> f64 {
        self.drift_ctrl.rate_adjust()
    }

    pub fn reset_origin(&mut self, new_origin_pts: i64) {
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
    pub fn push(&mut self, pkt_pts: i64, stereo: &[f32]) -> f64 {
        self.push_with_flags(pkt_pts, stereo, false, false)
    }

    /// Push interleaved stereo 48 kHz `f32` samples with WASAPI discontinuity and timestamp-error flags.
    /// Returns the updated fractional resampler rate adjustment (`±0.25%`).
    pub fn push_with_flags(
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
    pub fn pop_frame(&mut self, mix_idx: i64, out: &mut [f32; AAC_FRAME_FLOATS], muted: bool) {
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
// DSP Helpers (Soft Clipping, 80 Hz High-Pass, Noise Gate, Auto-Ducker & PCM)
// ---------------------------------------------------------------------------

/// 80 Hz 2nd-order Butterworth high-pass cutoff for microphone rumble/plosive removal.
pub const MIC_HIGHPASS_CUTOFF_HZ: f32 = 80.0;

/// Sub-audible denormal flush threshold to prevent x86/x64 subnormal CPU spikes during silence.
pub const DENORMAL_FLUSH_THRESHOLD: f32 = 1e-20;

/// Noise gate open threshold at or below this dBFS value disables the gate (pure bypass).
pub const NOISE_GATE_DISABLED_DB: i32 = -60;

/// Hysteresis margin below the open threshold (in dB) to prevent chatter near threshold.
pub const NOISE_GATE_HYSTERESIS_DB: f32 = 4.0;

/// Peak envelope detector release time constant (seconds) so zero-crossings do not chatter.
pub const NOISE_GATE_ENV_RELEASE_SECS: f32 = 0.020;

/// Hold duration (seconds) the gate stays open after the envelope drops below `close_thresh`.
pub const NOISE_GATE_HOLD_SECS: f32 = 0.120;

/// Smooth linear gain attack duration (seconds) from closed (`0.0`) to fully open (`1.0`).
pub const NOISE_GATE_ATTACK_SECS: f32 = 0.005;

/// Exponential gain release time constant (seconds) for natural fade-out of voice tails
/// (~95% attenuation / -26 dB at 150 ms, ~99.8% / -52 dB at 300 ms).
pub const NOISE_GATE_RELEASE_TAU_SECS: f32 = 0.050;

#[inline]
pub fn flush_denormal(x: f32) -> f32 {
    if x.abs() < DENORMAL_FLUSH_THRESHOLD {
        0.0
    } else {
        x
    }
}

/// 80 Hz 2nd-order Butterworth biquad high-pass filter (RBJ Audio EQ Cookbook, Direct Form II Transposed).
/// Pure stack `f32` state with independent Left/Right channels and denormal flushing.
pub struct HighPass80Hz {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    state: [[f32; 2]; 2],
}

impl HighPass80Hz {
    pub fn new(sample_rate: f32) -> Self {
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
    pub fn reset(&mut self) {
        self.state = [[0.0; 2]; 2];
    }

    #[inline]
    pub fn process_channel(&mut self, ch: usize, x: f32) -> f32 {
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
    pub fn process_stereo(&mut self, stereo: &mut [f32]) {
        for frame in stereo.as_chunks_mut::<2>().0 {
            frame[0] = self.process_channel(0, frame[0]);
            frame[1] = self.process_channel(1, frame[1]);
        }
    }
}

/// Smooth stereo noise gate with 4 dB hysteresis, 120 ms hold, ~5 ms attack, and ~150 ms release.
/// Disabled (pure bypass) when `open_threshold_db <= -60`. Zero heap allocations.
pub struct NoiseGate {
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
    pub fn new(open_threshold_db: i32, sample_rate: f32) -> Self {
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
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        self.is_open
    }

    #[inline]
    pub fn current_gain(&self) -> f32 {
        self.gain
    }

    #[inline]
    pub fn reset(&mut self) {
        self.env = 0.0;
        self.is_open = false;
        self.hold_remaining = 0;
        self.gain = if self.enabled { 0.0 } else { 1.0 };
    }

    /// Process interleaved stereo `f32` samples in-place.
    pub fn process_stereo(&mut self, stereo: &mut [f32]) {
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
pub const AUTO_DUCK_DEFAULT_DB: f32 = -9.0;

/// Default sidechain trigger threshold (`-35 dBFS`).
pub const AUTO_DUCK_DEFAULT_THRESHOLD_DB: f32 = -35.0;

/// Sidechain peak envelope release time constant (seconds).
pub const AUTO_DUCK_ENV_RELEASE_SECS: f32 = 0.020;

/// Fast ducking attack duration (~10 ms to reach 95% of target attenuation).
pub const AUTO_DUCK_ATTACK_SECS: f32 = 0.010;

/// Brief hold duration (~80 ms) to bridge short gaps between syllables without pumping.
pub const AUTO_DUCK_HOLD_SECS: f32 = 0.080;

/// Smooth ducking release duration (~300 ms to recover 95% back to unity gain).
pub const AUTO_DUCK_RELEASE_SECS: f32 = 0.300;

/// Sidechain auto-ducker that smoothly attenuates system audio when microphone speech
/// exceeds the trigger threshold. Fast attack (~10 ms), brief hold (~80 ms), smooth
/// exponential release (~300 ms). Zero heap allocations.
pub struct AutoDucker {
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
    pub fn new(enabled: bool, duck_db: f32, threshold_db: f32, sample_rate: f32) -> Self {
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
    pub fn with_defaults(enabled: bool, sample_rate: f32) -> Self {
        Self::new(
            enabled,
            AUTO_DUCK_DEFAULT_DB,
            AUTO_DUCK_DEFAULT_THRESHOLD_DB,
            sample_rate,
        )
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[inline]
    pub fn current_gain(&self) -> f32 {
        self.gain
    }

    #[inline]
    pub fn reset(&mut self) {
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
    pub fn process_stereo(&mut self, sys_stereo: &mut [f32], mic_sidechain: &[f32]) {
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
    pub fn mix_ducked(&mut self, sys_stereo: &[f32], mic_stereo: &[f32], out_mix: &mut [f32]) {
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
pub fn process_mic_dsp(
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
pub fn soft_clip(x: f32) -> f32 {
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
pub fn f32_to_i16(x: f32) -> i16 {
    if !x.is_finite() {
        return 0;
    }
    (x.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

pub fn convert_f32_frame_to_i16(src: &[f32; AAC_FRAME_FLOATS], dst: &mut [i16; AAC_FRAME_FLOATS]) {
    for (s, d) in src.iter().zip(dst.iter_mut()) {
        *d = f32_to_i16(*s);
    }
}

/// Compute smoothed perceptual microphone level in `[0.0, 1.0]` (`-54 dB .. 0 dB`).
/// Instant attack with smooth `0.78` release decay per 21.3 ms AAC frame.
pub fn compute_mic_vu_level(frame: &[f32; AAC_FRAME_FLOATS], prev_smoothed: f32) -> f32 {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackRole {
    Mix,
    System,
    Mic,
}

/// Compute encoder track roles matching `AudioCaptureConfig::track_names()` 1-to-1.
pub fn track_roles_for_config(cfg: &AudioCaptureConfig) -> Vec<TrackRole> {
    match (cfg.record_system, cfg.record_mic, cfg.separate_tracks) {
        (false, false, _) => Vec::new(),
        (true, false, _) => vec![TrackRole::System],
        (false, true, _) => vec![TrackRole::Mic],
        (true, true, false) => vec![TrackRole::Mix],
        (true, true, true) => vec![TrackRole::Mix, TrackRole::System, TrackRole::Mic],
    }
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
    fn highpass_80hz_attenuates_dc_20hz_and_cutoff_passes_1000hz() {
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

        // 3. 80 Hz cutoff frequency: 2nd-order Butterworth is -3.01 dB at f0.
        hp.reset();
        let mut sine_80 = gen_stereo_sine(80.0, 0.8, frames);
        let in_rms_80 = rms(&sine_80[frames..]);
        hp.process_stereo(&mut sine_80);
        let out_rms_80 = rms(&sine_80[frames..]);
        let gain_80_db = db_from_ratio(out_rms_80 / in_rms_80);
        assert!(
            (gain_80_db - (-3.01)).abs() < 0.6,
            "80 Hz cutoff expected near -3.01 dB, got {gain_80_db:.3} dB"
        );

        // 4. 1000 Hz sine wave passes with near-unity gain (within ±0.5 dB).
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

        // 5. Independent L/R state, NaN sanitization, and denormal flushing during silence.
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

        let mut bad = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.25];
        hp.process_stereo(&mut bad);
        assert!(bad.iter().all(|s| s.is_finite()));

        hp.reset();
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
        assert!(!gate.is_open());
        assert_eq!(gate.current_gain(), 0.0);

        // 2. Loud -12 dBFS signal opens the gate cleanly.
        let mut loud = gen_stereo_sine(1000.0, 0.25, (0.020 * TEST_SR) as usize);
        gate.process_stereo(&mut loud);
        assert!(gate.is_open());
        assert!(gate.current_gain() >= 0.999);

        // 3. Dropping to -32 dBFS (between close and open) MUST stay open indefinitely (hysteresis).
        let mut mid_open = gen_stereo_sine(1000.0, mid_amp, (0.300 * TEST_SR) as usize);
        gate.process_stereo(&mut mid_open);
        assert!(
            gate.is_open() && gate.current_gain() >= 0.999,
            "Hysteresis should keep gate open between close_thresh and open_thresh (gain={})",
            gate.current_gain()
        );

        // 4. Dropping below close_thresh (-50 dBFS): must stay open during the 120 ms hold period.
        let quiet_amp = 10.0f32.powf(-50.0 / 20.0);
        let mut during_hold = gen_stereo_sine(1000.0, quiet_amp, (0.100 * TEST_SR) as usize);
        gate.process_stereo(&mut during_hold);
        assert!(
            gate.is_open() && gate.current_gain() >= 0.999,
            "Gate should stay open during the 120 ms hold window (gain={})",
            gate.current_gain()
        );

        // 5. After hold expires, gate releases smoothly over ~150 ms (not an instant cut).
        let mut mid_release = gen_stereo_sine(1000.0, quiet_amp, (0.080 * TEST_SR) as usize);
        gate.process_stereo(&mut mid_release);
        assert!(
            !gate.is_open() && gate.current_gain() > 0.05 && gate.current_gain() < 0.85,
            "Expected smooth mid-release gain after hold expires, got is_open={}, gain={}",
            gate.is_open(),
            gate.current_gain()
        );

        // 6. After full release settles, signal is attenuated to ~0.
        let mut after_release = gen_stereo_sine(1000.0, quiet_amp, (0.350 * TEST_SR) as usize);
        gate.process_stereo(&mut after_release);
        assert!(
            gate.current_gain() < 0.005,
            "Gate gain should decay to ~0 after release, got {}",
            gate.current_gain()
        );
        let tail = &after_release[(after_release.len() * 3 / 4)..];
        let max_tail = tail.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(
            max_tail < 1e-4,
            "Quiet signal after release should be attenuated to ~0, got peak {max_tail}"
        );

        // 7. Reset returns gate to clean closed state.
        let mut loud_again = gen_stereo_sine(1000.0, 0.25, (0.020 * TEST_SR) as usize);
        gate.process_stereo(&mut loud_again);
        assert!(gate.is_open());
        gate.reset();
        assert!(!gate.is_open());
        assert_eq!(gate.current_gain(), 0.0);
    }

    #[test]
    fn cubic_resampler_48khz_identity_and_small_packets() {
        let mut rs = CubicResampler::new(AUDIO_SAMPLE_RATE);
        let mut out = Vec::new();
        let src = gen_stereo_sine(1000.0, 0.5, 480);
        let pts = rs.process(&src, 1_000_000, &mut out);
        assert_eq!(out.len(), src.len());
        // 2-sample algorithmic latency at 48 kHz = 417 ticks (41.67 us).
        let expected_pts =
            1_000_000 - ((2.0 * clock::SECOND as f64) / AUDIO_SAMPLE_RATE as f64).round() as i64;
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

        // Empty input returns in_pts and empty output.
        let empty_pts = rs.process(&[], 123_456, &mut out);
        assert_eq!(empty_pts, 123_456);
        assert!(out.is_empty());

        // Single-frame streaming of a 44.1 kHz -> 48 kHz sine matches chunked output.
        let src_sr = 44_100u32;
        let mut rs_single = CubicResampler::new(src_sr);
        let mut rs_block = CubicResampler::new(src_sr);
        let n_in = 1024usize;
        let mut sine = Vec::with_capacity(n_in * 2);
        for i in 0..n_in {
            let s = 0.6 * (2.0 * std::f32::consts::PI * 500.0 * i as f32 / src_sr as f32).sin();
            sine.push(s);
            sine.push(-s);
        }
        let mut out_single = Vec::new();
        for pair in sine.as_chunks::<2>().0 {
            let _ = rs_single.process(pair, 0, &mut out);
            out_single.extend_from_slice(&out);
        }
        let mut out_block = Vec::new();
        let _ = rs_block.process(&sine, 0, &mut out_block);
        assert_eq!(out_single.len(), out_block.len());
        for (a, b) in out_single.iter().zip(out_block.iter()) {
            assert!((a - b).abs() < 1e-5, "1-frame packet mismatch: {a} vs {b}");
        }
    }

    #[test]
    fn cubic_resampler_44100_to_48000_and_96khz_antialiasing() {
        // 1. 44.1 kHz -> 48 kHz 1 kHz sine accuracy.
        let src_sr = 44_100u32;
        let mut rs = CubicResampler::new(src_sr);
        assert!(!rs.has_anti_alias());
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
        assert!(rs96.has_anti_alias());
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
    fn cubic_resampler_fractional_rate_nudge_continuity_across_packets() {
        let mut rs = CubicResampler::new(AUDIO_SAMPLE_RATE);
        let pkt_frames = 480usize;
        let num_pkts = 100usize;
        let freq = 440.0f32;
        let amp = 0.7f32;
        let mut out = Vec::new();
        let mut all_out = Vec::new();

        for p in 0..num_pkts {
            // Smoothly sweep fractional rate nudge across packet boundaries within ±0.25%.
            let nudge = if p < 50 { 0.002 } else { -0.002 };
            rs.set_rate_adjust(nudge);

            let mut chunk = Vec::with_capacity(pkt_frames * 2);
            for i in 0..pkt_frames {
                let sample_idx = p * pkt_frames + i;
                let s = amp
                    * (2.0 * std::f32::consts::PI * freq * sample_idx as f32 / TEST_SR).sin();
                chunk.push(s);
                chunk.push(s);
            }
            let _ = rs.process(&chunk, (p as i64) * 10 * clock::MILLISECOND, &mut out);
            all_out.extend_from_slice(&out);
        }

        // Verify no click/discontinuity across any packet boundary (max delta <= analytical bound).
        // Max slope of 440 Hz sine at 48 kHz with amp=0.7 is 0.7 * 2*pi*440/48000 ≈ 0.0403 per sample.
        let max_expected_step = 0.05f32;
        let out_frames = all_out.len() / 2;
        let mut max_step = 0.0f32;
        for f in 4..out_frames {
            let dl = (all_out[f * 2] - all_out[(f - 1) * 2]).abs();
            let dr = (all_out[f * 2 + 1] - all_out[(f - 1) * 2 + 1]).abs();
            max_step = max_step.max(dl).max(dr);
        }
        assert!(
            max_step < max_expected_step,
            "Fractional rate nudge boundary step too large (click): {max_step:.5}"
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

            // Run 80 seconds (8000 packets of 10 ms) so the slow overdamped PI loop (tau ~28s) settles.
            for k in 0..8000u64 {
                // Hardware produces `pkt_frames` samples per `pkt_frames / (48000 * (1 + drift_ppm * 1e-6))` QPC seconds.
                let actual_hw_rate = AUDIO_SAMPLE_RATE as f64 * (1.0 + drift_ppm * 1e-6);
                let qpc_secs = (k * pkt_frames as u64) as f64 / actual_hw_rate;
                let pkt_pts = origin + (qpc_secs * clock::SECOND as f64).round() as i64;

                let out_pts = rs.process(&pkt_samples, pkt_pts, &mut resampled);
                let rate_adj = sb.push(out_pts, &resampled);
                rs.set_rate_adjust(rate_adj);

                let expected_idx = sb.start_sample() + sb.buffered_frames() as i64;
                let pkt_end_idx =
                    ticks_to_samples(out_pts - origin) + (resampled.len() / 2) as i64;
                let cur_drift_ms =
                    ((pkt_end_idx - expected_idx).abs() as f64 / AUDIO_SAMPLE_RATE as f64) * 1000.0;
                max_drift_ms = max_drift_ms.max(cur_drift_ms);
                final_drift_ms = cur_drift_ms;

                // Drain at exact QPC 48 kHz rate behind a 40 ms jitter buffer.
                while sb.buffered_frames() >= AAC_FRAME_SIZE + 1920 {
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
        assert_eq!(sb.buffered_frames(), 480);

        // Bogus timestamp (+50 s) with `timestamp_error = true` must just append contiguously.
        let rate_before = sb.rate_adjust();
        let rate_after = sb.push_with_flags(origin + 50 * clock::SECOND, &pkt, false, true);
        assert_eq!(sb.buffered_frames(), 960);
        assert_eq!(rate_before, rate_after);

        // Large 300 ms gap (> 150 ms hard threshold, <= 2 s max fill) pads silence.
        let gap_frames = ticks_to_samples(300 * clock::MILLISECOND) as usize;
        let gap_pts = origin + samples_to_ticks(960) + 300 * clock::MILLISECOND;
        let _ = sb.push(gap_pts, &pkt);
        assert_eq!(sb.buffered_frames(), 960 + gap_frames + 480);
        for idx in 960..(960 + gap_frames) {
            assert_eq!(sb.samples[idx * 2], 0.0);
            assert_eq!(sb.samples[idx * 2 + 1], 0.0);
        }
        assert_eq!(sb.samples[(960 + gap_frames) * 2], 0.5);
    }

    #[test]
    fn source_buffer_snap_overlap_trim_cap_and_muted_cursor_lock() {
        let origin = 1_000_000;

        // 1. > 2s forward gap snaps cursor and drops stale buffer instead of zero-filling.
        let mut sb = SourceBuffer::new(origin);
        let pkt1 = vec![0.25f32; 480 * 2];
        let pkt2 = vec![0.75f32; 480 * 2];
        sb.push(origin, &pkt1);
        let jump_pts = origin + 3 * clock::SECOND;
        sb.push(jump_pts, &pkt2);
        assert_eq!(sb.start_sample(), ticks_to_samples(3 * clock::SECOND));
        assert_eq!(sb.buffered_frames(), 480);
        assert_eq!(sb.samples[0], 0.75);

        // 2. Backward overlap > 150 ms (<= 2s) trims overlapping prefix of incoming packet.
        sb.reset_origin(origin);
        let base_pkt = vec![0.3f32; 24_000 * 2]; // 500 ms
        sb.push(origin, &base_pkt);
        let overlap_pts = origin + samples_to_ticks(24_000 - 9_600); // 200 ms overlap
        let mut incoming = vec![0.0f32; 12_000 * 2]; // 250 ms: first 200 ms overlap, last 50 ms new
        for f in 9_600..12_000 {
            incoming[f * 2] = 0.9;
            incoming[f * 2 + 1] = -0.9;
        }
        sb.push(overlap_pts, &incoming);
        assert_eq!(sb.buffered_frames(), 24_000 + 2_400);
        assert_eq!(sb.samples[24_000 * 2], 0.9);
        assert_eq!(sb.samples[24_000 * 2 + 1], -0.9);

        // 3. Discontinuity > DISCONTINUITY_RESYNC_TICKS (50 ms) triggers hard resync pad.
        sb.reset_origin(origin);
        sb.push(origin, &pkt1);
        let disc_pts = origin + samples_to_ticks(480) + 50 * clock::MILLISECOND;
        sb.push_with_flags(disc_pts, &pkt2, true, false);
        assert_eq!(
            sb.buffered_frames(),
            480 + ticks_to_samples(50 * clock::MILLISECOND) as usize + 480
        );

        // 4. MAX_SOURCE_BUFFER_FRAMES hard memory cap drops oldest frames and advances start_sample.
        sb.reset_origin(origin);
        let half_sec = 24_000usize;
        for s in 0..6usize {
            let chunk = vec![(s + 1) as f32 * 0.1; half_sec * 2];
            let pts = origin + samples_to_ticks((s * half_sec) as i64);
            sb.push(pts, &chunk);
        }
        assert_eq!(sb.buffered_frames(), MAX_SOURCE_BUFFER_FRAMES);
        // 3.0s pushed, 2.0s retained => oldest 1.0s (48,000 frames) dropped.
        assert_eq!(sb.start_sample(), 48_000);
        assert!((sb.samples[0] - 0.3).abs() < 1e-6);

        // 5. Muted cursor lock: draining with muted=true produces zeros while keeping cursor synced.
        let mut sb_unmuted = SourceBuffer::new(origin);
        let mut sb_muted = SourceBuffer::new(origin);
        let three_frames = vec![0.4f32; AAC_FRAME_SIZE * 3 * 2];
        sb_unmuted.push(origin, &three_frames);
        sb_muted.push(origin, &three_frames);

        let mut out_a = [0.0f32; AAC_FRAME_FLOATS];
        let mut out_b = [0.0f32; AAC_FRAME_FLOATS];
        sb_unmuted.pop_frame(0, &mut out_a, false);
        sb_muted.pop_frame(0, &mut out_b, true);
        assert!(out_a.iter().all(|&v| (v - 0.4).abs() < 1e-6));
        assert!(out_b.iter().all(|&v| v == 0.0));
        assert_eq!(sb_unmuted.start_sample(), sb_muted.start_sample());
        assert_eq!(sb_unmuted.buffered_frames(), sb_muted.buffered_frames());

        // Unmuting on next frame matches unmuted stream sample-for-sample.
        sb_unmuted.pop_frame(AAC_FRAME_SIZE as i64, &mut out_a, false);
        sb_muted.pop_frame(AAC_FRAME_SIZE as i64, &mut out_b, false);
        assert_eq!(out_a, out_b);
    }

    #[test]
    fn decode_to_stereo_f32_handles_layouts_bit_depths_and_nan() {
        let mut out = Vec::new();

        // 1. Mono I16 duplicates to L and R.
        let fmt_mono = WaveFormatInfo::new(48_000, 1, SampleEncoding::I16, 16, 0);
        assert_eq!(fmt_mono.downmix_mode, DownmixMode::Mono);
        let mono_bytes = 16384i16.to_le_bytes();
        decode_to_stereo_f32(&mono_bytes, 1, &fmt_mono, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 1e-4);
        assert_eq!(out[0], out[1]);

        // 2. Stereo direct F32 with NaN / +Inf / -Inf sanitization.
        let fmt_stereo_f32 = WaveFormatInfo::new(48_000, 2, SampleEncoding::F32, 32, 0);
        assert_eq!(fmt_stereo_f32.downmix_mode, DownmixMode::StereoDirect);
        let mut f32_bytes = Vec::new();
        for &v in &[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.25f32] {
            f32_bytes.extend_from_slice(&v.to_le_bytes());
        }
        decode_to_stereo_f32(&f32_bytes, 2, &fmt_stereo_f32, &mut out);
        assert_eq!(out, vec![0.0, 0.0, 0.0, -0.25]);

        // 3. Packed 24-bit I24 sign-extension (+0.5, -0.5, -1.0, and wValidBitsPerSample=16 masking).
        let fmt_i24 = WaveFormatInfo::new(48_000, 2, SampleEncoding::I24, 24, 0);
        let mut i24_bytes = Vec::new();
        // +0x400000 (+0.5) little-endian: [0x00, 0x00, 0x40]
        i24_bytes.extend_from_slice(&[0x00, 0x00, 0x40]);
        // -0x400000 (0xC00000 = -0.5) little-endian: [0x00, 0x00, 0xC0]
        i24_bytes.extend_from_slice(&[0x00, 0x00, 0xC0]);
        decode_to_stereo_f32(&i24_bytes, 1, &fmt_i24, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] - (-0.5)).abs() < 1e-6);

        let fmt_16_in_24 = WaveFormatInfo::new(48_000, 2, SampleEncoding::I24, 16, 0);
        // Bottom 8 bits garbage (0xFF) in L -> masked to 0.0; R = -1 (0xFF_FFFF) -> top 16 bits = -1 -> ~-1/32768
        let i24_masked = [0xFFu8, 0x00, 0x00, 0x00, 0x00, 0x80];
        decode_to_stereo_f32(&i24_masked, 1, &fmt_16_in_24, &mut out);
        assert_eq!(out[0], 0.0);
        assert!((out[1] - (-1.0)).abs() < 1e-6);

        // 4. 24-in-32 I32 with garbage lower 8 LSBs.
        let fmt_24_in_32 = WaveFormatInfo::new(
            48_000,
            2,
            SampleEncoding::I32,
            24,
            SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
        );
        assert_eq!(fmt_24_in_32.valid_bits, 24);
        let mut raw_32 = Vec::new();
        raw_32.extend_from_slice(&0x0000_00FFi32.to_le_bytes());
        raw_32.extend_from_slice(&0x4000_00AAi32.to_le_bytes());
        decode_to_stereo_f32(&raw_32, 1, &fmt_24_in_32, &mut out);
        assert_eq!(out[0], 0.0, "Garbage LSBs outside wValidBitsPerSample must be masked");
        assert!((out[1] - 0.5).abs() < 1e-6);

        // 5. Invalid raw_valid_bits (0 or > container_bits) clamps to container bits.
        assert_eq!(WaveFormatInfo::new(48_000, 2, SampleEncoding::I16, 0, 0).valid_bits, 16);
        assert_eq!(WaveFormatInfo::new(48_000, 2, SampleEncoding::I24, 99, 0).valid_bits, 24);

        // 6. 5.1 Side (`FL | FR | FC | LFE | SL | SR`): SL -> L only, SR -> R only, LFE excluded.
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

        // 7. 7.1 with dwChannelMask=0 fallback: FL, FR, FC, LFE, BL, BR, SL, SR.
        let fmt_7_1 = WaveFormatInfo::new(48_000, 8, SampleEncoding::F32, 32, 0);
        assert_eq!(fmt_7_1.downmix_mode, DownmixMode::Matrix);
        let mut raw_7_1 = Vec::new();
        // Put signal on FC (idx 2) and LFE (idx 3) separately.
        for &v in &[0.0f32, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0] {
            raw_7_1.extend_from_slice(&v.to_le_bytes());
        }
        decode_to_stereo_f32(&raw_7_1, 1, &fmt_7_1, &mut out);
        assert!(out[0] > 0.3 && (out[0] - out[1]).abs() < 1e-6);

        // LFE-only frame produces silence.
        raw_7_1.clear();
        for &v in &[0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0] {
            raw_7_1.extend_from_slice(&v.to_le_bytes());
        }
        decode_to_stereo_f32(&raw_7_1, 1, &fmt_7_1, &mut out);
        assert_eq!(out, vec![0.0, 0.0]);
    }

    #[test]
    fn soft_clip_f32_to_i16_and_vu_meter() {
        // 1. soft_clip linear knee, saturation bounds, symmetry, and NaN/Inf handling.
        assert_eq!(soft_clip(0.0), 0.0);
        assert_eq!(soft_clip(0.9), 0.9);
        assert_eq!(soft_clip(-0.9), -0.9);
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(f32::NAN), 0.0);
        assert_eq!(soft_clip(f32::INFINITY), 0.0);
        assert_eq!(soft_clip(f32::NEG_INFINITY), 0.0);
        let c_mid = soft_clip(0.95);
        let c_hi = soft_clip(1.2);
        assert!(c_mid > 0.9 && c_mid < c_hi && c_hi < 1.0);
        assert!(soft_clip(10.0) <= 1.0 && soft_clip(10.0) > 0.999);
        assert!((soft_clip(-1.2) + c_hi).abs() < 1e-7);

        // 2. f32_to_i16 clamping, rounding, and NaN/Inf handling.
        assert_eq!(f32_to_i16(0.0), 0);
        assert_eq!(f32_to_i16(1.0), 32767);
        assert_eq!(f32_to_i16(-1.0), -32767);
        assert_eq!(f32_to_i16(5.0), 32767);
        assert_eq!(f32_to_i16(-5.0), -32767);
        assert_eq!(f32_to_i16(f32::NAN), 0);
        assert_eq!(f32_to_i16(f32::INFINITY), 0);

        // 3. compute_mic_vu_level: silence, loud instant attack, and 0.78 release decay.
        let silent = [0.0f32; AAC_FRAME_FLOATS];
        assert_eq!(compute_mic_vu_level(&silent, 0.0), 0.0);

        let loud = [0.5f32; AAC_FRAME_FLOATS]; // -6.02 dBFS => (-6.02 + 54) / 54 ≈ 0.8885
        let vu_loud = compute_mic_vu_level(&loud, 0.0);
        assert!((vu_loud - 0.8885).abs() < 0.01);

        let vu_decayed = compute_mic_vu_level(&silent, vu_loud);
        assert!((vu_decayed - vu_loud * 0.78).abs() < 1e-5);

        let mut vu = vu_decayed;
        for _ in 0..64 {
            vu = compute_mic_vu_level(&silent, vu);
        }
        assert_eq!(vu, 0.0);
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
        // 1. Disabled ducker is a pure bypass (both process_stereo and mix_ducked).
        let mut off = AutoDucker::with_defaults(false, TEST_SR);
        assert!(!off.is_enabled());
        let orig = gen_stereo_sine(440.0, 0.6, 2048);
        let loud_mic = gen_stereo_sine(1000.0, 0.5, 2048);
        let mut sys = orig.clone();
        off.process_stereo(&mut sys, &loud_mic);
        assert_eq!(sys, orig);

        let mut off_mix = vec![0.0f32; orig.len()];
        off.mix_ducked(&orig, &loud_mic, &mut off_mix);
        for ((&m, &s), &mc) in off_mix.iter().zip(orig.iter()).zip(loud_mic.iter()) {
            assert!((m - soft_clip(s + mc)).abs() < 1e-6);
        }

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
                        auto_ducking: false,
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

    #[test]
    fn stress_multi_hour_dsp_chain_bounded_and_finite() {
        // Edge-case guards: zero sample rate, NaN rate adjust, NaN into LowPassBiquad.
        let mut zero_rs = CubicResampler::new(0);
        zero_rs.set_rate_adjust(f64::NAN);
        let mut out_tmp = Vec::new();
        let _ = zero_rs.process(&[0.25, -0.25, 0.5, -0.5], 0, &mut out_tmp);
        assert!(out_tmp.iter().all(|v| v.is_finite()));

        let mut lpf = LowPassBiquad::new(20_000.0, 96_000.0, 0.707);
        let y_nan = lpf.process_channel(0, f32::NAN);
        assert!(y_nan.is_finite());
        let y_rec = lpf.process_channel(0, 0.5);
        assert!(y_rec.is_finite());

        // Long-run continuous DSP chain: 96 kHz -> 48 kHz + PI drift + SourceBuffer + HPF + Gate + AutoDucker.
        let mut resampler = CubicResampler::new(96_000);
        let mut buf = SourceBuffer::new(0);
        let mut hpf = HighPass80Hz::new(AUDIO_SAMPLE_RATE as f32);
        let mut gate = NoiseGate::new(-45, AUDIO_SAMPLE_RATE as f32);
        let mut ducker = AutoDucker::with_defaults(true, AUDIO_SAMPLE_RATE as f32);

        let mut resampled = Vec::with_capacity(2048);
        let mut src_pkt = vec![0.0f32; 1920 * 2]; // 20 ms at 96 kHz stereo
        let mut sys_frame = [0.0f32; AAC_FRAME_FLOATS];
        let mut mix_frame = [0.0f32; AAC_FRAME_FLOATS];
        let mut qpc = 0i64;
        let mut mix_cursor = 0i64;

        // 5,000 packets = 100 seconds of simulated audio with +300 ppm clock skew,
        // periodic discontinuities, timestamp errors, and NaN spikes.
        for pkt_idx in 0..5_000u64 {
            for i in 0..1920 {
                let t = (pkt_idx * 1920 + i as u64) as f32 / 96_000.0;
                let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.4;
                src_pkt[i * 2] = s;
                src_pkt[i * 2 + 1] = -s;
            }
            if pkt_idx % 500 == 123 {
                src_pkt[0] = f32::NAN;
                src_pkt[1] = f32::INFINITY;
            }

            let disc = pkt_idx % 700 == 50;
            let ts_err = pkt_idx % 900 == 75;
            if disc {
                resampler.reset();
            }
            resampler.set_rate_adjust(buf.rate_adjust());
            let out_pts = resampler.process(&src_pkt, qpc, &mut resampled);
            let _ = buf.push_with_flags(out_pts, &resampled, disc, ts_err);

            // SourceBuffer must NEVER exceed MAX_SOURCE_BUFFER_FRAMES.
            assert!(buf.samples.len() / 2 <= MAX_SOURCE_BUFFER_FRAMES);

            // Drain available 1024-sample AAC frames through HPF + Gate + AutoDucker.
            while buf.samples.len() / 2 >= AAC_FRAME_SAMPLES as usize {
                buf.pop_frame(mix_cursor, &mut sys_frame, false);
                let mut mic_frame = sys_frame;
                hpf.process_stereo(&mut mic_frame);
                gate.process_stereo(&mut mic_frame);
                ducker.mix_ducked(&sys_frame, &mic_frame, &mut mix_frame);
                assert!(mix_frame.iter().all(|v| v.is_finite()));
                mix_cursor += i64::from(AAC_FRAME_SAMPLES);
            }

            // Simulate +300 ppm clock skew (~6 ticks per 20 ms packet)
            qpc += 200_006;
        }
    }
}
