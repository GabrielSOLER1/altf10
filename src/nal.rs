//! Zero-dependency Annex-B NAL unit parser for H.264 (AVC) and H.265 (HEVC).

use crate::types::VideoCodec;

/// H.264 parameter sets extracted from an Annex-B bitstream (raw NAL bytes without start codes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct H264Config {
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

/// HEVC parameter sets and parsed SPS metadata for building an ISO/IEC 14496-15 `hvcC` box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HevcConfig {
    pub vps: Vec<u8>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub profile_space: u8,
    pub tier_flag: bool,
    pub profile_idc: u8,
    pub profile_compatibility_flags: u32,
    pub constraint_indicator_flags: u64,
    pub level_idc: u8,
    pub chroma_format_idc: u8,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
}

/// Split an Annex-B byte stream into individual NAL units (without start codes).
///
/// Accurately handles both 3-byte (`00 00 01`) and 4-byte (`00 00 00 01`) start codes
/// without leaking the leading `0x00` of a 4-byte start code into the previous NAL.
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let len = data.len();
    let mut i = 0;

    // Locate the first start code.
    let mut nal_start = match find_start_code(data, i) {
        Some((_, after)) => after,
        None => return nals,
    };
    i = nal_start;

    while i < len {
        match find_start_code(data, i) {
            Some((sc_pos, after)) => {
                if sc_pos > nal_start {
                    nals.push(&data[nal_start..sc_pos]);
                }
                nal_start = after;
                i = after;
            }
            None => {
                if len > nal_start {
                    nals.push(&data[nal_start..len]);
                }
                break;
            }
        }
    }

    nals
}

/// Find the next 4-byte (`00 00 00 01`) or 3-byte (`00 00 01`) start code at or after `from`.
///
/// Returns `(start_code_offset, first_byte_after_start_code)`.
/// Checks 4-byte start codes before 3-byte start codes at each position so that
/// `[0, 0, 0, 1]` is never misread as a trailing `0x00` byte followed by `[0, 0, 1]`.
#[inline]
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let len = data.len();
    if from + 3 > len {
        return None;
    }
    let mut i = from;
    while i + 2 < len {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 3 < len && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, i + 4));
            }
            if data[i + 2] == 1 {
                return Some((i, i + 3));
            }
        }
        i += 1;
    }
    None
}

/// Extract H.264 SPS (NAL type 7) and PPS (NAL type 8) from an Annex-B bitstream.
pub fn extract_h264_config(data: &[u8]) -> Option<H264Config> {
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;

    for nal in split_annex_b(data) {
        if nal.is_empty() {
            continue;
        }
        match nal[0] & 0x1F {
            7 if sps.is_none() => sps = Some(nal.to_vec()),
            8 if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
        }
        if sps.is_some() && pps.is_some() {
            break;
        }
    }

    Some(H264Config {
        sps: sps?,
        pps: pps?,
    })
}

/// Extract HEVC VPS (32), SPS (33), and PPS (34) from an Annex-B bitstream and parse SPS metadata.
pub fn extract_hevc_config(data: &[u8]) -> Option<HevcConfig> {
    let mut vps: Option<Vec<u8>> = None;
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;

    for nal in split_annex_b(data) {
        if nal.len() < 2 {
            continue;
        }
        match (nal[0] >> 1) & 0x3F {
            32 if vps.is_none() => vps = Some(nal.to_vec()),
            33 if sps.is_none() => sps = Some(nal.to_vec()),
            34 if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
        }
        if vps.is_some() && sps.is_some() && pps.is_some() {
            break;
        }
    }

    let vps = vps?;
    let sps = sps?;
    let pps = pps?;
    Some(build_hevc_config(vps, sps, pps))
}

/// Construct an `HevcConfig` from raw VPS, SPS, and PPS NAL units (without start codes).
pub(crate) fn build_hevc_config(vps: Vec<u8>, sps: Vec<u8>, pps: Vec<u8>) -> HevcConfig {
    let parsed = parse_hevc_sps(&sps);
    HevcConfig {
        vps,
        sps,
        pps,
        profile_space: parsed.profile_space,
        tier_flag: parsed.tier_flag,
        profile_idc: parsed.profile_idc,
        profile_compatibility_flags: parsed.profile_compatibility_flags,
        constraint_indicator_flags: parsed.constraint_indicator_flags,
        level_idc: parsed.level_idc,
        chroma_format_idc: parsed.chroma_format_idc,
        bit_depth_luma_minus8: parsed.bit_depth_luma_minus8,
        bit_depth_chroma_minus8: parsed.bit_depth_chroma_minus8,
    }
}

/// Convert an Annex-B access unit into 4-byte big-endian length-prefixed NAL units for MP4 `mdat`.
///
/// Strips Access Unit Delimiters (H.264 type 9, HEVC type 35) and parameter sets
/// (H.264 types 7/8, HEVC types 32/33/34) since parameter sets are carried in `avcC`/`hvcC`.
pub fn annex_b_to_length_prefixed(codec: VideoCodec, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len().saturating_add(16));

    for nal in split_annex_b(data) {
        if nal.is_empty() {
            continue;
        }
        let skip = match codec {
            VideoCodec::H264 => matches!(nal[0] & 0x1F, 7 | 8 | 9),
            VideoCodec::Hevc => {
                if nal.len() < 2 {
                    true
                } else {
                    matches!((nal[0] >> 1) & 0x3F, 32 | 33 | 34 | 35)
                }
            }
        };
        if skip {
            continue;
        }

        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }

    out
}

/// Returns `true` if the Annex-B access unit contains an IDR/IRAP random-access video slice.
///
/// - H.264: NAL unit type 5 (IDR slice).
/// - HEVC: NAL unit types 16..=21 (BLA_W_LP, BLA_W_RADL, BLA_N_LP, IDR_W_RADL, IDR_N_LP, CRA_NUT).
pub fn is_video_keyframe(codec: VideoCodec, data: &[u8]) -> bool {
    for nal in split_annex_b(data) {
        match codec {
            VideoCodec::H264 => {
                if !nal.is_empty() && (nal[0] & 0x1F) == 5 {
                    return true;
                }
            }
            VideoCodec::Hevc => {
                if nal.len() >= 2 && matches!((nal[0] >> 1) & 0x3F, 16..=21) {
                    return true;
                }
            }
        }
    }
    false
}

/// Strip RBSP emulation-prevention bytes (`00 00 03` -> `00 00`) per ITU-T H.264/H.265 §7.3.1.
fn unescape_rbsp(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zero_count = 0u32;

    for &b in data {
        if zero_count >= 2 && b == 0x03 {
            zero_count = 0;
            continue;
        }
        out.push(b);
        if b == 0x00 {
            zero_count += 1;
        } else {
            zero_count = 0;
        }
    }

    out
}

struct ParsedHevcSps {
    profile_space: u8,
    tier_flag: bool,
    profile_idc: u8,
    profile_compatibility_flags: u32,
    constraint_indicator_flags: u64,
    level_idc: u8,
    chroma_format_idc: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
}

impl Default for ParsedHevcSps {
    fn default() -> Self {
        // Sensible Main 8-bit 4:2:0 Level 4.0 defaults if SPS is truncated.
        Self {
            profile_space: 0,
            tier_flag: false,
            profile_idc: 1,
            profile_compatibility_flags: 0x6000_0000,
            constraint_indicator_flags: 0,
            level_idc: 120,
            chroma_format_idc: 1,
            bit_depth_luma_minus8: 0,
            bit_depth_chroma_minus8: 0,
        }
    }
}

/// Parse ITU-T H.265 `seq_parameter_set_rbsp()` (Section 7.3.2.2.1) up through bit depths.
fn parse_hevc_sps(sps_nal: &[u8]) -> ParsedHevcSps {
    let mut out = ParsedHevcSps::default();
    if sps_nal.len() <= 2 {
        return out;
    }

    let rbsp = unescape_rbsp(&sps_nal[2..]);
    let mut br = BitReader::new(&rbsp);

    // sps_video_parameter_set_id (4), sps_max_sub_layers_minus1 (3), sps_temporal_id_nesting_flag (1)
    let Some(_) = br.read_bits(4) else { return out };
    let Some(max_sub_layers_minus1) = br.read_bits(3) else { return out };
    let Some(_) = br.read_bits(1) else { return out };

    // profile_tier_level(1, sps_max_sub_layers_minus1)
    let Some(profile_space) = br.read_bits(2) else { return out };
    let Some(tier_flag) = br.read_bits(1) else { return out };
    let Some(profile_idc) = br.read_bits(5) else { return out };
    let Some(compat_flags) = br.read_bits(32) else { return out };
    let Some(constraint_flags) = br.read_bits(48) else { return out };
    let Some(level_idc) = br.read_bits(8) else { return out };

    out.profile_space = profile_space as u8;
    out.tier_flag = tier_flag != 0;
    out.profile_idc = profile_idc as u8;
    out.profile_compatibility_flags = compat_flags as u32;
    out.constraint_indicator_flags = constraint_flags;
    out.level_idc = level_idc as u8;

    let max_sub_layers = max_sub_layers_minus1 as usize;
    let mut sub_layer_profile_present = [false; 8];
    let mut sub_layer_level_present = [false; 8];

    for i in 0..max_sub_layers {
        let Some(p) = br.read_bits(1) else { return out };
        let Some(l) = br.read_bits(1) else { return out };
        sub_layer_profile_present[i] = p != 0;
        sub_layer_level_present[i] = l != 0;
    }

    if max_sub_layers > 0 {
        for _ in max_sub_layers..8 {
            if br.read_bits(2).is_none() {
                return out;
            }
        }
    }

    for i in 0..max_sub_layers {
        if sub_layer_profile_present[i] {
            // 2 + 1 + 5 + 32 + 48 = 88 bits
            if !br.skip_bits(88) {
                return out;
            }
        }
        if sub_layer_level_present[i] && !br.skip_bits(8) {
            return out;
        }
    }

    // sps_seq_parameter_set_id
    if br.read_ue().is_none() {
        return out;
    }
    // chroma_format_idc
    let Some(chroma_format_idc) = br.read_ue() else { return out };
    out.chroma_format_idc = (chroma_format_idc as u8).min(3);

    if chroma_format_idc == 3 && br.read_bits(1).is_none() {
        // separate_colour_plane_flag
        return out;
    }

    // pic_width_in_luma_samples, pic_height_in_luma_samples
    if br.read_ue().is_none() || br.read_ue().is_none() {
        return out;
    }

    // conformance_window_flag
    let Some(conformance_window_flag) = br.read_bits(1) else { return out };
    if conformance_window_flag != 0 {
        for _ in 0..4 {
            if br.read_ue().is_none() {
                return out;
            }
        }
    }

    // bit_depth_luma_minus8, bit_depth_chroma_minus8
    let Some(luma_bd) = br.read_ue() else { return out };
    let Some(chroma_bd) = br.read_ue() else { return out };
    out.bit_depth_luma_minus8 = (luma_bd as u8).min(7);
    out.bit_depth_chroma_minus8 = (chroma_bd as u8).min(7);

    out
}

/// MSB-first bitstream reader for RBSP parsing.
struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn remaining_bits(&self) -> usize {
        self.data.len().saturating_mul(8).saturating_sub(self.bit_pos)
    }

    fn skip_bits(&mut self, n: usize) -> bool {
        if n > self.remaining_bits() {
            return false;
        }
        self.bit_pos += n;
        true
    }

    fn read_bits(&mut self, n: usize) -> Option<u64> {
        if n == 0 {
            return Some(0);
        }
        if n > 64 || n > self.remaining_bits() {
            return None;
        }
        let mut val = 0u64;
        for _ in 0..n {
            let byte = self.data[self.bit_pos >> 3];
            let shift = 7 - (self.bit_pos & 7);
            val = (val << 1) | u64::from((byte >> shift) & 1);
            self.bit_pos += 1;
        }
        Some(val)
    }

    /// Read an unsigned Exp-Golomb coded integer `ue(v)`.
    fn read_ue(&mut self) -> Option<u64> {
        let mut leading_zeros = 0usize;
        loop {
            let bit = self.read_bits(1)?;
            if bit == 1 {
                break;
            }
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        Some(((1u64 << leading_zeros) - 1) + suffix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to pack bits MSB-first for constructing synthetic HEVC SPS bitstreams.
    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        used: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                used: 0,
            }
        }

        fn write_bits(&mut self, val: u64, n: usize) {
            for i in (0..n).rev() {
                let bit = ((val >> i) & 1) as u8;
                self.cur = (self.cur << 1) | bit;
                self.used += 1;
                if self.used == 8 {
                    self.bytes.push(self.cur);
                    self.cur = 0;
                    self.used = 0;
                }
            }
        }

        fn write_ue(&mut self, val: u64) {
            let code = val + 1;
            let bits = (64 - code.leading_zeros()) as usize;
            let leading_zeros = bits - 1;
            self.write_bits(0, leading_zeros);
            self.write_bits(code, bits);
        }

        fn finish(mut self) -> Vec<u8> {
            if self.used > 0 {
                // rbsp_stop_one_bit + alignment zeros
                self.write_bits(1, 1);
                if self.used > 0 {
                    self.cur <<= 8 - self.used;
                    self.bytes.push(self.cur);
                }
            } else {
                self.bytes.push(0x80);
            }
            self.bytes
        }
    }

    fn escape_rbsp(rbsp: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(rbsp.len() + 4);
        let mut zeros = 0u32;
        for &b in rbsp {
            if zeros >= 2 && b <= 0x03 {
                out.push(0x03);
                zeros = 0;
            }
            out.push(b);
            if b == 0x00 {
                zeros += 1;
            } else {
                zeros = 0;
            }
        }
        out
    }

    #[test]
    fn split_annex_b_handles_3_and_4_byte_start_codes() {
        let stream = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, // 4-byte SC + SPS
            0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0x80, // 3-byte SC + PPS
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, // 4-byte SC + IDR
            0x00, 0x00, 0x01, 0x41, 0x9A, // 3-byte SC + non-IDR
        ];

        let nals = split_annex_b(&stream);
        assert_eq!(nals.len(), 4);
        // Ensure the leading 0x00 of the 4-byte start code before 0x65 is NOT leaked into PPS.
        assert_eq!(nals[0], &[0x67, 0x64, 0x00, 0x28]);
        assert_eq!(nals[1], &[0x68, 0xEE, 0x3C, 0x80]);
        assert_eq!(nals[2], &[0x65, 0x88, 0x84]);
        assert_eq!(nals[3], &[0x41, 0x9A]);
    }

    #[test]
    fn extract_h264_sps_pps_and_keyframe_detection() {
        let au = [
            0x00, 0x00, 0x00, 0x01, 0x09, 0x10, // AUD (type 9)
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2A, 0xAC, // SPS (type 7)
            0x00, 0x00, 0x01, 0x68, 0xEB, 0xE3, 0xCB, // PPS (type 8)
            0x00, 0x00, 0x00, 0x01, 0x65, 0xB8, 0x04, 0x10, // IDR (type 5)
        ];

        let cfg = extract_h264_config(&au).expect("should extract H.264 config");
        assert_eq!(cfg.sps, vec![0x67, 0x64, 0x00, 0x2A, 0xAC]);
        assert_eq!(cfg.pps, vec![0x68, 0xEB, 0xE3, 0xCB]);
        assert!(is_video_keyframe(VideoCodec::H264, &au));

        let delta = [0x00, 0x00, 0x01, 0x41, 0x9A, 0x22];
        assert!(!is_video_keyframe(VideoCodec::H264, &delta));
        assert!(extract_h264_config(&delta).is_none());

        // Length-prefixed conversion strips AUD, SPS, PPS and keeps only IDR.
        let lp = annex_b_to_length_prefixed(VideoCodec::H264, &au);
        assert_eq!(lp, vec![0x00, 0x00, 0x00, 0x04, 0x65, 0xB8, 0x04, 0x10]);
    }

    #[test]
    fn extract_hevc_config_unescapes_rbsp_and_parses_sps() {
        // Build a valid HEVC SPS RBSP for Main 10 (profile_idc = 2), High tier, Level 5.0 (150),
        // 4:2:0 (chroma_format_idc = 1), 10-bit luma & chroma (minus8 = 2), 1920x1080 with crop.
        let mut bw = BitWriter::new();
        bw.write_bits(0, 4); // sps_video_parameter_set_id
        bw.write_bits(0, 3); // sps_max_sub_layers_minus1
        bw.write_bits(1, 1); // sps_temporal_id_nesting_flag
        // profile_tier_level
        bw.write_bits(0, 2); // general_profile_space
        bw.write_bits(1, 1); // general_tier_flag = High
        bw.write_bits(2, 5); // general_profile_idc = Main 10
        bw.write_bits(0x2000_0000, 32); // profile_compatibility_flags (contains 0x00 0x00!)
        bw.write_bits(0xB000_0000_0000, 48); // constraint_indicator_flags (many 0x00 bytes!)
        bw.write_bits(150, 8); // general_level_idc = Level 5.0
        // SPS body
        bw.write_ue(0); // sps_seq_parameter_set_id
        bw.write_ue(1); // chroma_format_idc = 4:2:0
        bw.write_ue(1920); // pic_width_in_luma_samples
        bw.write_ue(1088); // pic_height_in_luma_samples
        bw.write_bits(1, 1); // conformance_window_flag
        bw.write_ue(0); // left
        bw.write_ue(0); // right
        bw.write_ue(0); // top
        bw.write_ue(4); // bottom
        bw.write_ue(2); // bit_depth_luma_minus8 (10-bit)
        bw.write_ue(2); // bit_depth_chroma_minus8 (10-bit)
        let rbsp = bw.finish();

        // Escape RBSP with emulation-prevention 0x03 bytes (ensures unescaping is exercised!).
        let escaped = escape_rbsp(&rbsp);
        assert!(
            escaped.windows(3).any(|w| w == [0x00, 0x00, 0x03]),
            "test SPS should contain emulation-prevention bytes"
        );

        let mut sps_nal = vec![33 << 1, 0x01]; // HEVC NAL type 33 (SPS)
        sps_nal.extend_from_slice(&escaped);

        let vps_nal = vec![32 << 1, 0x01, 0x0C, 0x01, 0xFF, 0xFF]; // type 32 (VPS)
        let pps_nal = vec![34 << 1, 0x01, 0xC1, 0x72, 0xB4, 0x62, 0x40]; // type 34 (PPS)
        let aud_nal = vec![35 << 1, 0x01, 0x50]; // type 35 (AUD)
        let idr_nal = vec![19 << 1, 0x01, 0xAF, 0x08, 0x11]; // type 19 (IDR_W_RADL)

        let mut au = Vec::new();
        for nal in [&aud_nal, &vps_nal, &sps_nal, &pps_nal, &idr_nal] {
            au.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            au.extend_from_slice(nal);
        }

        let cfg = extract_hevc_config(&au).expect("should extract HEVC config");
        assert_eq!(cfg.vps, vps_nal);
        assert_eq!(cfg.sps, sps_nal);
        assert_eq!(cfg.pps, pps_nal);
        assert_eq!(cfg.profile_space, 0);
        assert!(cfg.tier_flag);
        assert_eq!(cfg.profile_idc, 2);
        assert_eq!(cfg.profile_compatibility_flags, 0x2000_0000);
        assert_eq!(cfg.constraint_indicator_flags, 0xB000_0000_0000);
        assert_eq!(cfg.level_idc, 150);
        assert_eq!(cfg.chroma_format_idc, 1);
        assert_eq!(cfg.bit_depth_luma_minus8, 2);
        assert_eq!(cfg.bit_depth_chroma_minus8, 2);

        assert!(is_video_keyframe(VideoCodec::Hevc, &au));

        // CRA (type 21) is also an IRAP keyframe; TRAIL_R (type 1) is not.
        let cra = [0x00, 0x00, 0x01, 21 << 1, 0x01, 0xAA];
        let trail = [0x00, 0x00, 0x01, 1 << 1, 0x01, 0xBB];
        assert!(is_video_keyframe(VideoCodec::Hevc, &cra));
        assert!(!is_video_keyframe(VideoCodec::Hevc, &trail));

        // Length-prefixed output omits AUD/VPS/SPS/PPS and keeps only IDR.
        let lp = annex_b_to_length_prefixed(VideoCodec::Hevc, &au);
        let mut expected = (idr_nal.len() as u32).to_be_bytes().to_vec();
        expected.extend_from_slice(&idr_nal);
        assert_eq!(lp, expected);
    }

    #[test]
    fn hevc_short_sps_falls_back_to_main_8bit_defaults() {
        let mut au = Vec::new();
        au.extend_from_slice(&[0x00, 0x00, 0x01, 32 << 1, 0x01, 0x01]);
        au.extend_from_slice(&[0x00, 0x00, 0x01, 33 << 1, 0x01, 0x01]); // truncated SPS
        au.extend_from_slice(&[0x00, 0x00, 0x01, 34 << 1, 0x01, 0x01]);

        let cfg = extract_hevc_config(&au).expect("should still return config with defaults");
        assert_eq!(cfg.profile_idc, 1);
        assert_eq!(cfg.chroma_format_idc, 1);
        assert_eq!(cfg.bit_depth_luma_minus8, 0);
        assert_eq!(cfg.bit_depth_chroma_minus8, 0);
    }
}
