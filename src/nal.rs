//! Zero-dependency bitstream parsers and zero-alloc streaming MP4 sample formatters
//! for H.264 (AVC Annex-B), H.265 (HEVC Annex-B), and AV1 (OBU).

use std::io::{self, Write};

use crate::types::VideoCodec;

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;
const OBU_FRAME_HEADER: u8 = 3;
const OBU_FRAME: u8 = 6;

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

/// AV1 sequence header metadata and raw Sequence Header OBU for building an ISO BMFF `av1C` box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Av1Config {
    pub seq_profile: u8,
    pub seq_level_idx_0: u8,
    pub seq_tier_0: bool,
    pub high_bitdepth: bool,
    pub twelve_bit: bool,
    pub monochrome: bool,
    pub chroma_subsampling_x: bool,
    pub chroma_subsampling_y: bool,
    pub chroma_sample_position: u8,
    pub seq_header_obu: Vec<u8>,
}

/// A parsed AV1 Open Bitstream Unit (OBU) borrowing directly from the input slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1Obu<'a> {
    pub obu_type: u8,
    /// Full OBU bytes including header, optional extension byte, optional LEB128 size, and payload.
    pub raw: &'a [u8],
    /// OBU payload bytes (after header, optional extension byte, and optional LEB128 size).
    pub payload: &'a [u8],
}

/// Zero-allocation iterator over AV1 OBUs in a byte stream.
pub struct Av1ObuIter<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for Av1ObuIter<'a> {
    type Item = Av1Obu<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let start = self.pos;
        if start >= self.data.len() {
            return None;
        }
        let header = self.data[start];
        // AV1 spec §5.3.2: obu_forbidden_bit (MSB) must be 0.
        if (header & 0x80) != 0 {
            self.pos = self.data.len();
            return None;
        }
        let obu_type = (header >> 3) & 0x0F;
        let has_extension = (header & 0x04) != 0;
        let has_size_field = (header & 0x02) != 0;

        let mut offset = start + 1;
        if has_extension {
            if offset >= self.data.len() {
                self.pos = self.data.len();
                return None;
            }
            offset += 1;
        }

        let (payload_start, obu_end) = if has_size_field {
            let Some((size, leb_len)) = read_leb128(&self.data[offset..]) else {
                self.pos = self.data.len();
                return None;
            };
            let p_start = offset + leb_len;
            let p_end = p_start.saturating_add(size as usize);
            if p_end > self.data.len() {
                self.pos = self.data.len();
                return None;
            }
            (p_start, p_end)
        } else {
            (offset, self.data.len())
        };

        self.pos = obu_end;
        Some(Av1Obu {
            obu_type,
            raw: &self.data[start..obu_end],
            payload: &self.data[payload_start..obu_end],
        })
    }
}

/// Iterate over AV1 Open Bitstream Units (OBUs) with zero heap allocations,
/// handling both `obu_has_size_field` and `obu_extension_flag`.
pub fn split_av1_obus(data: &[u8]) -> Av1ObuIter<'_> {
    Av1ObuIter { data, pos: 0 }
}

/// Decode an unsigned LEB128 integer per AV1 spec §4.10.5 (up to 8 bytes, value <= u32::MAX).
#[inline]
fn read_leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for i in 0..8 {
        let &byte = data.get(i)?;
        value |= u64::from(byte & 0x7F) << (i * 7);
        if (byte & 0x80) == 0 {
            if value > u64::from(u32::MAX) {
                return None;
            }
            return Some((value, i + 1));
        }
    }
    None
}

/// Zero-allocation iterator over Annex-B NAL units (without start codes).
struct AnnexBIter<'a> {
    data: &'a [u8],
    nal_start: usize,
    done: bool,
}

impl<'a> AnnexBIter<'a> {
    fn new(data: &'a [u8]) -> Self {
        match find_start_code(data, 0) {
            Some((_, after)) => Self {
                data,
                nal_start: after,
                done: false,
            },
            None => Self {
                data,
                nal_start: data.len(),
                done: true,
            },
        }
    }
}

impl<'a> Iterator for AnnexBIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            if self.nal_start >= self.data.len() {
                self.done = true;
                return None;
            }
            match find_start_code(self.data, self.nal_start) {
                Some((sc_pos, after)) => {
                    let start = self.nal_start;
                    self.nal_start = after;
                    if sc_pos > start {
                        return Some(&self.data[start..sc_pos]);
                    }
                }
                None => {
                    let start = self.nal_start;
                    self.done = true;
                    if self.data.len() > start {
                        return Some(&self.data[start..]);
                    }
                    return None;
                }
            }
        }
        None
    }
}

/// Split an Annex-B byte stream into individual NAL units (without start codes).
///
/// Accurately handles 3-byte (`00 00 01`), 4-byte (`00 00 00 01`), and longer zero-padded
/// (`00 00 00 00+ 01`) start codes without leaking leading `0x00` bytes into the previous NAL.
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    AnnexBIter::new(data).collect()
}

/// Find the next Annex-B start code (`00 00 01` with any number of preceding `00` bytes)
/// at or after `from`.
///
/// Returns `(start_code_offset, first_byte_after_start_code)`.
/// Walks back across all contiguous `0x00` bytes immediately preceding `00 00 01` (4-byte
/// start codes and Annex-B §B.1.2 zero-byte runs of >=5 zeros) so leading `0x00` bytes never
/// leak into the previous NAL/SPS/PPS. Uses a 3-byte skip whenever `data[i + 2] > 1`.
#[inline]
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let len = data.len();
    if len.saturating_sub(from) < 3 {
        return None;
    }
    let mut i = from;
    while i + 2 < len {
        let b2 = data[i + 2];
        if b2 > 1 {
            // `data[i + 2]` cannot be part of any start code covering `i..=i+2`.
            i += 3;
        } else if b2 == 1 {
            if data[i] == 0 && data[i + 1] == 0 {
                let mut sc_start = i;
                while sc_start > from && data[sc_start - 1] == 0 {
                    sc_start -= 1;
                }
                return Some((sc_start, i + 3));
            }
            // `data[i + 2] == 1` cannot be a leading `0x00` of a subsequent start code.
            i += 3;
        } else {
            // `data[i + 2] == 0`: advance by 1 if `data[i + 1] == 0`, else 2.
            i += if data[i + 1] == 0 { 1 } else { 2 };
        }
    }
    None
}

/// Returns `true` if the Annex-B NAL unit should be stripped when writing MP4 `mdat` samples
/// (parameter sets carried in `avcC`/`hvcC` and Access Unit Delimiters).
#[inline]
fn should_skip_annex_b_nal(codec: VideoCodec, nal: &[u8]) -> bool {
    if nal.is_empty() {
        return true;
    }
    match codec {
        VideoCodec::H264 => matches!(nal[0] & 0x1F, 7..=9),
        VideoCodec::Hevc => {
            if nal.len() < 2 {
                true
            } else {
                matches!((nal[0] >> 1) & 0x3F, 32..=35)
            }
        }
        VideoCodec::Av1 => false,
    }
}

/// Compute the exact byte length of a video access unit once formatted for MP4 `mdat`,
/// without allocating any temporary buffer.
///
/// - H.264 / HEVC: sum of `4 + nalu.len()` for non-AUD, non-parameter-set NALs.
/// - AV1: sum of `obu.raw.len()` for all non-Temporal-Delimiter OBUs (OBU type != 2).
pub fn sample_mp4_size(codec: VideoCodec, data: &[u8]) -> usize {
    match codec {
        VideoCodec::H264 | VideoCodec::Hevc => {
            let mut total = 0usize;
            for nal in AnnexBIter::new(data) {
                if !should_skip_annex_b_nal(codec, nal) {
                    total += 4 + nal.len();
                }
            }
            total
        }
        VideoCodec::Av1 => {
            let mut total = 0usize;
            for obu in split_av1_obus(data) {
                if obu.obu_type != OBU_TEMPORAL_DELIMITER {
                    total += obu.raw.len();
                }
            }
            total
        }
    }
}

/// Stream a video access unit directly into `writer` in MP4 `mdat` sample format
/// with zero intermediate heap allocations.
///
/// Writes the exact number of bytes returned by [`sample_mp4_size`]:
/// - H.264 / HEVC: 4-byte big-endian length prefix + NAL unit (stripping AUD/VPS/SPS/PPS).
/// - AV1: raw OBUs verbatim with Temporal Delimiter OBUs (type 2) stripped.
pub fn write_sample_mp4<W: Write>(codec: VideoCodec, data: &[u8], writer: &mut W) -> io::Result<()> {
    match codec {
        VideoCodec::H264 | VideoCodec::Hevc => {
            for nal in AnnexBIter::new(data) {
                if !should_skip_annex_b_nal(codec, nal) {
                    writer.write_all(&(nal.len() as u32).to_be_bytes())?;
                    writer.write_all(nal)?;
                }
            }
            Ok(())
        }
        VideoCodec::Av1 => {
            for obu in split_av1_obus(data) {
                if obu.obu_type != OBU_TEMPORAL_DELIMITER {
                    writer.write_all(obu.raw)?;
                }
            }
            Ok(())
        }
    }
}

/// Extract H.264 SPS (NAL type 7) and PPS (NAL type 8) from an Annex-B bitstream.
pub fn extract_h264_config(data: &[u8]) -> Option<H264Config> {
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;

    for nal in AnnexBIter::new(data) {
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

    for nal in AnnexBIter::new(data) {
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

/// Extract AV1 sequence header configuration from an OBU bitstream (or an `av1C` record).
///
/// Locates OBU type 1 (`OBU_SEQUENCE_HEADER`), parses profile, level, tier, and color config
/// (falling back to safe Main 8-bit 4:2:0 defaults if truncated), and stores the full
/// Sequence Header OBU bytes in `seq_header_obu`.
pub fn extract_av1_config(data: &[u8]) -> Option<Av1Config> {
    // Support raw `av1C` extradata records (byte 0 == 0x81: marker=1, version=1).
    // Valid AV1 OBUs always have obu_forbidden_bit == 0 (byte 0 < 0x80), so 0x81 is unambiguous.
    if data.len() >= 4 && data[0] == 0x81 {
        if data.len() > 4 {
            for obu in split_av1_obus(&data[4..]) {
                if obu.obu_type == OBU_SEQUENCE_HEADER {
                    return Some(parse_av1_sequence_header(obu.payload, obu.raw));
                }
            }
        }
        return Some(Av1Config {
            seq_profile: (data[1] >> 5) & 0x07,
            seq_level_idx_0: data[1] & 0x1F,
            seq_tier_0: (data[2] & 0x80) != 0,
            high_bitdepth: (data[2] & 0x40) != 0,
            twelve_bit: (data[2] & 0x20) != 0,
            monochrome: (data[2] & 0x10) != 0,
            chroma_subsampling_x: (data[2] & 0x08) != 0,
            chroma_subsampling_y: (data[2] & 0x04) != 0,
            chroma_sample_position: data[2] & 0x03,
            seq_header_obu: Vec::new(),
        });
    }

    for obu in split_av1_obus(data) {
        if obu.obu_type == OBU_SEQUENCE_HEADER {
            return Some(parse_av1_sequence_header(obu.payload, obu.raw));
        }
    }
    None
}

/// Convert an Annex-B (or AV1 OBU) access unit into an owned MP4 `mdat` sample buffer.
///
/// For H.264/HEVC: emits 4-byte big-endian length-prefixed NAL units, stripping AUDs and
/// parameter sets (since parameter sets live in `avcC`/`hvcC`).
/// For AV1: strips Temporal Delimiter OBUs and copies remaining OBUs verbatim.
pub fn annex_b_to_length_prefixed(codec: VideoCodec, data: &[u8]) -> Vec<u8> {
    let size = sample_mp4_size(codec, data);
    let mut out = Vec::with_capacity(size);
    let _ = write_sample_mp4(codec, data, &mut out);
    out
}

/// Returns `true` if the access unit represents a random-access keyframe.
///
/// - H.264: NAL unit type 5 (IDR slice).
/// - HEVC: NAL unit types 16..=21 (BLA_W_LP, BLA_W_RADL, BLA_N_LP, IDR_W_RADL, IDR_N_LP, CRA_NUT).
/// - AV1: contains OBU type 1 (`OBU_SEQUENCE_HEADER`), or OBU type 3 (`OBU_FRAME_HEADER`) /
///   type 6 (`OBU_FRAME`) with `show_existing_frame == 0 && frame_type == 0` (`KEY_FRAME`).
pub fn is_video_keyframe(codec: VideoCodec, data: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => AnnexBIter::new(data)
            .any(|nal| !nal.is_empty() && (nal[0] & 0x1F) == 5),
        VideoCodec::Hevc => AnnexBIter::new(data)
            .any(|nal| nal.len() >= 2 && matches!((nal[0] >> 1) & 0x3F, 16..=21)),
        VideoCodec::Av1 => split_av1_obus(data).any(|obu| {
            obu.obu_type == OBU_SEQUENCE_HEADER
                || (matches!(obu.obu_type, OBU_FRAME_HEADER | OBU_FRAME)
                    && !obu.payload.is_empty()
                    && (obu.payload[0] & 0xE0) == 0)
        }),
    }
}

/// Parse AV1 `sequence_header_obu()` (AV1 spec §5.5.1 + `color_config()` §5.5.2).
fn parse_av1_sequence_header(payload: &[u8], raw_obu: &[u8]) -> Av1Config {
    let mut cfg = Av1Config {
        seq_profile: 0,
        seq_level_idx_0: 8,
        seq_tier_0: false,
        high_bitdepth: false,
        twelve_bit: false,
        monochrome: false,
        chroma_subsampling_x: true,
        chroma_subsampling_y: true,
        chroma_sample_position: 0,
        seq_header_obu: raw_obu.to_vec(),
    };

    let mut br = BitReader::new(payload);

    let Some(seq_profile) = br.read_bits(3) else {
        return cfg;
    };
    cfg.seq_profile = seq_profile as u8;
    let Some(_still_picture) = br.read_bits(1) else {
        return cfg;
    };
    let Some(reduced_still_picture_header) = br.read_bits(1) else {
        return cfg;
    };

    if reduced_still_picture_header != 0 {
        let Some(level_idx_0) = br.read_bits(5) else {
            return cfg;
        };
        cfg.seq_level_idx_0 = level_idx_0 as u8;
        cfg.seq_tier_0 = false;
    } else {
        let Some(timing_info_present_flag) = br.read_bits(1) else {
            return cfg;
        };
        let mut decoder_model_info_present_flag = 0u64;
        let mut buffer_delay_length_minus_1 = 0usize;

        if timing_info_present_flag != 0 {
            // num_units_in_display_tick (32) + time_scale (32)
            if !br.skip_bits(64) {
                return cfg;
            }
            let Some(equal_picture_interval) = br.read_bits(1) else {
                return cfg;
            };
            if equal_picture_interval != 0 && br.read_uvlc().is_none() {
                return cfg;
            }
            let Some(dmip) = br.read_bits(1) else {
                return cfg;
            };
            decoder_model_info_present_flag = dmip;
            if decoder_model_info_present_flag != 0 {
                let Some(bdl) = br.read_bits(5) else {
                    return cfg;
                };
                buffer_delay_length_minus_1 = bdl as usize;
                // num_units_in_decoding_tick (32) + buffer_removal_time_length_minus_1 (5)
                // + frame_presentation_time_length_minus_1 (5)
                if !br.skip_bits(42) {
                    return cfg;
                }
            }
        }

        let Some(initial_display_delay_present_flag) = br.read_bits(1) else {
            return cfg;
        };
        let Some(operating_points_cnt_minus_1) = br.read_bits(5) else {
            return cfg;
        };

        for i in 0..=operating_points_cnt_minus_1 {
            // operating_point_idc[i] (12)
            if !br.skip_bits(12) {
                return cfg;
            }
            let Some(level_idx) = br.read_bits(5) else {
                return cfg;
            };
            let tier = if level_idx > 7 {
                let Some(t) = br.read_bits(1) else {
                    return cfg;
                };
                t != 0
            } else {
                false
            };
            if i == 0 {
                cfg.seq_level_idx_0 = level_idx as u8;
                cfg.seq_tier_0 = tier;
            }
            if decoder_model_info_present_flag != 0 {
                let Some(dm_present) = br.read_bits(1) else {
                    return cfg;
                };
                if dm_present != 0 {
                    let n = buffer_delay_length_minus_1 + 1;
                    // decoder_buffer_delay (n) + encoder_buffer_delay (n) + low_delay_mode_flag (1)
                    if !br.skip_bits(2 * n + 1) {
                        return cfg;
                    }
                }
            }
            if initial_display_delay_present_flag != 0 {
                let Some(idd_present) = br.read_bits(1) else {
                    return cfg;
                };
                if idd_present != 0 && !br.skip_bits(4) {
                    return cfg;
                }
            }
        }
    }

    // Frame dimensions
    let Some(frame_width_bits_minus_1) = br.read_bits(4) else {
        return cfg;
    };
    let Some(frame_height_bits_minus_1) = br.read_bits(4) else {
        return cfg;
    };
    let dim_bits =
        (frame_width_bits_minus_1 as usize + 1) + (frame_height_bits_minus_1 as usize + 1);
    if !br.skip_bits(dim_bits) {
        return cfg;
    }

    if reduced_still_picture_header == 0 {
        let Some(frame_id_numbers_present_flag) = br.read_bits(1) else {
            return cfg;
        };
        if frame_id_numbers_present_flag != 0 && !br.skip_bits(7) {
            // delta_frame_id_length_minus_2 (4) + additional_frame_id_length_minus_1 (3)
            return cfg;
        }
    }

    // use_128x128_superblock (1) + enable_filter_intra (1) + enable_intra_edge_filter (1)
    if !br.skip_bits(3) {
        return cfg;
    }

    if reduced_still_picture_header == 0 {
        // enable_interintra_compound + enable_masked_compound + enable_warped_motion + enable_dual_filter
        if !br.skip_bits(4) {
            return cfg;
        }
        let Some(enable_order_hint) = br.read_bits(1) else {
            return cfg;
        };
        if enable_order_hint != 0 && !br.skip_bits(2) {
            // enable_jnt_comp (1) + enable_ref_frame_mvs (1)
            return cfg;
        }
        let Some(seq_choose_screen_content_tools) = br.read_bits(1) else {
            return cfg;
        };
        let seq_force_screen_content_tools = if seq_choose_screen_content_tools != 0 {
            2
        } else {
            let Some(v) = br.read_bits(1) else {
                return cfg;
            };
            v
        };
        if seq_force_screen_content_tools > 0 {
            let Some(seq_choose_integer_mv) = br.read_bits(1) else {
                return cfg;
            };
            if seq_choose_integer_mv == 0 && !br.skip_bits(1) {
                return cfg;
            }
        }
        if enable_order_hint != 0 && !br.skip_bits(3) {
            // order_hint_bits_minus_1 (3)
            return cfg;
        }
    }

    // enable_superres (1) + enable_cdef (1) + enable_restoration (1)
    if !br.skip_bits(3) {
        return cfg;
    }

    // color_config() (AV1 spec §5.5.2)
    let Some(high_bitdepth) = br.read_bits(1) else {
        return cfg;
    };
    cfg.high_bitdepth = high_bitdepth != 0;
    let bit_depth = if cfg.seq_profile == 2 && cfg.high_bitdepth {
        let Some(twelve_bit) = br.read_bits(1) else {
            return cfg;
        };
        cfg.twelve_bit = twelve_bit != 0;
        if cfg.twelve_bit { 12 } else { 10 }
    } else {
        cfg.twelve_bit = false;
        if cfg.high_bitdepth { 10 } else { 8 }
    };

    if cfg.seq_profile == 1 {
        cfg.monochrome = false;
    } else {
        let Some(mono) = br.read_bits(1) else {
            return cfg;
        };
        cfg.monochrome = mono != 0;
    }

    let Some(color_description_present_flag) = br.read_bits(1) else {
        return cfg;
    };
    let (color_primaries, transfer_characteristics, matrix_coefficients) =
        if color_description_present_flag != 0 {
            let Some(cp) = br.read_bits(8) else {
                return cfg;
            };
            let Some(tc) = br.read_bits(8) else {
                return cfg;
            };
            let Some(mc) = br.read_bits(8) else {
                return cfg;
            };
            (cp as u8, tc as u8, mc as u8)
        } else {
            (2, 2, 2)
        };

    if cfg.monochrome {
        let _ = br.read_bits(1); // color_range
        cfg.chroma_subsampling_x = true;
        cfg.chroma_subsampling_y = true;
        cfg.chroma_sample_position = 0;
        return cfg;
    }

    if color_primaries == 1 && transfer_characteristics == 13 && matrix_coefficients == 0 {
        cfg.chroma_subsampling_x = false;
        cfg.chroma_subsampling_y = false;
        cfg.chroma_sample_position = 0;
        return cfg;
    }

    // color_range (1)
    if br.read_bits(1).is_none() {
        return cfg;
    }

    match cfg.seq_profile {
        0 => {
            cfg.chroma_subsampling_x = true;
            cfg.chroma_subsampling_y = true;
        }
        1 => {
            cfg.chroma_subsampling_x = false;
            cfg.chroma_subsampling_y = false;
        }
        _ => {
            if bit_depth == 12 {
                let Some(sx) = br.read_bits(1) else {
                    return cfg;
                };
                cfg.chroma_subsampling_x = sx != 0;
                if cfg.chroma_subsampling_x {
                    let Some(sy) = br.read_bits(1) else {
                        return cfg;
                    };
                    cfg.chroma_subsampling_y = sy != 0;
                } else {
                    cfg.chroma_subsampling_y = false;
                }
            } else {
                cfg.chroma_subsampling_x = true;
                cfg.chroma_subsampling_y = false;
            }
        }
    }

    if cfg.chroma_subsampling_x && cfg.chroma_subsampling_y {
        if let Some(csp) = br.read_bits(2) {
            cfg.chroma_sample_position = csp as u8;
        }
    } else {
        cfg.chroma_sample_position = 0;
    }

    cfg
}

/// Strip RBSP emulation-prevention bytes (`00 00 03` -> `00 00`) per ITU-T H.264/H.265 §7.3.1.
pub(crate) fn unescape_rbsp(data: &[u8]) -> Vec<u8> {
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
    let Some(_) = br.read_bits(4) else {
        return out;
    };
    let Some(max_sub_layers_minus1) = br.read_bits(3) else {
        return out;
    };
    let Some(_) = br.read_bits(1) else {
        return out;
    };

    // profile_tier_level(1, sps_max_sub_layers_minus1)
    let Some(profile_space) = br.read_bits(2) else {
        return out;
    };
    let Some(tier_flag) = br.read_bits(1) else {
        return out;
    };
    let Some(profile_idc) = br.read_bits(5) else {
        return out;
    };
    let Some(compat_flags) = br.read_bits(32) else {
        return out;
    };
    let Some(constraint_flags) = br.read_bits(48) else {
        return out;
    };
    let Some(level_idc) = br.read_bits(8) else {
        return out;
    };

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
        let Some(p) = br.read_bits(1) else {
            return out;
        };
        let Some(l) = br.read_bits(1) else {
            return out;
        };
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
        if sub_layer_profile_present[i] && !br.skip_bits(88) {
            return out;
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
    let Some(chroma_format_idc) = br.read_ue() else {
        return out;
    };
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
    let Some(conformance_window_flag) = br.read_bits(1) else {
        return out;
    };
    if conformance_window_flag != 0 {
        for _ in 0..4 {
            if br.read_ue().is_none() {
                return out;
            }
        }
    }

    // bit_depth_luma_minus8, bit_depth_chroma_minus8
    let Some(luma_bd) = br.read_ue() else {
        return out;
    };
    let Some(chroma_bd) = br.read_ue() else {
        return out;
    };
    out.bit_depth_luma_minus8 = (luma_bd as u8).min(7);
    out.bit_depth_chroma_minus8 = (chroma_bd as u8).min(7);

    out
}

/// MSB-first bitstream reader for RBSP and AV1 OBU parsing.
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    pub(crate) fn remaining_bits(&self) -> usize {
        self.data
            .len()
            .saturating_mul(8)
            .saturating_sub(self.bit_pos)
    }

    pub(crate) fn skip_bits(&mut self, n: usize) -> bool {
        if n > self.remaining_bits() {
            return false;
        }
        self.bit_pos += n;
        true
    }

    pub(crate) fn read_bits(&mut self, n: usize) -> Option<u64> {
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
    pub(crate) fn read_ue(&mut self) -> Option<u64> {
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

    /// Read an AV1 variable-length unsigned integer `uvlc()` (AV1 spec §4.10.3).
    pub(crate) fn read_uvlc(&mut self) -> Option<u64> {
        let mut leading_zeros = 0usize;
        loop {
            let done = self.read_bits(1)?;
            if done != 0 {
                break;
            }
            leading_zeros += 1;
            if leading_zeros >= 32 {
                return Some((1u64 << 32) - 1);
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let value = self.read_bits(leading_zeros)?;
        Some(value + (1u64 << leading_zeros) - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to pack bits MSB-first for constructing synthetic HEVC SPS and AV1 Sequence Header bitstreams.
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
                // trailing stop one bit + alignment zeros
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

    fn write_leb128(mut val: usize, out: &mut Vec<u8>) {
        loop {
            let mut byte = (val & 0x7F) as u8;
            val >>= 7;
            if val != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if val == 0 {
                break;
            }
        }
    }

    fn make_obu(obu_type: u8, ext_byte: Option<u8>, payload: &[u8], with_size: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut header = (obu_type & 0x0F) << 3;
        if ext_byte.is_some() {
            header |= 0x04;
        }
        if with_size {
            header |= 0x02;
        }
        out.push(header);
        if let Some(ext) = ext_byte {
            out.push(ext);
        }
        if with_size {
            write_leb128(payload.len(), &mut out);
        }
        out.extend_from_slice(payload);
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
    fn extract_h264_sps_pps_and_streaming_equivalence() {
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

        // Streaming size/writer must match annex_b_to_length_prefixed identically.
        let lp = annex_b_to_length_prefixed(VideoCodec::H264, &au);
        assert_eq!(lp, vec![0x00, 0x00, 0x00, 0x04, 0x65, 0xB8, 0x04, 0x10]);
        assert_eq!(sample_mp4_size(VideoCodec::H264, &au), lp.len());
        let mut streamed = Vec::new();
        write_sample_mp4(VideoCodec::H264, &au, &mut streamed).unwrap();
        assert_eq!(streamed, lp);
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

        // Streaming size/write matches length-prefixed output (omits AUD/VPS/SPS/PPS).
        let lp = annex_b_to_length_prefixed(VideoCodec::Hevc, &au);
        let mut expected = (idr_nal.len() as u32).to_be_bytes().to_vec();
        expected.extend_from_slice(&idr_nal);
        assert_eq!(lp, expected);
        assert_eq!(sample_mp4_size(VideoCodec::Hevc, &au), expected.len());
        let mut streamed = Vec::new();
        write_sample_mp4(VideoCodec::Hevc, &au, &mut streamed).unwrap();
        assert_eq!(streamed, expected);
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

    #[test]
    fn av1_obu_parsing_sequence_header_keyframe_and_streaming() {
        // Construct a full AV1 Sequence Header OBU payload (Main profile 0, Level 5.0 = idx 12,
        // High tier = 1, 10-bit 4:2:0, chroma_sample_position = 2 (COLOCATED)).
        let mut bw = BitWriter::new();
        bw.write_bits(0, 3); // seq_profile = 0 (Main)
        bw.write_bits(0, 1); // still_picture = 0
        bw.write_bits(0, 1); // reduced_still_picture_header = 0
        bw.write_bits(0, 1); // timing_info_present_flag = 0
        bw.write_bits(0, 1); // initial_display_delay_present_flag = 0
        bw.write_bits(0, 5); // operating_points_cnt_minus_1 = 0
        bw.write_bits(0, 12); // operating_point_idc[0]
        bw.write_bits(12, 5); // seq_level_idx[0] = 12 (Level 5.0, > 7 -> tier bit follows)
        bw.write_bits(1, 1); // seq_tier[0] = 1 (High tier)
        // Frame dimensions: 1920x1080 -> 11 bits width, 11 bits height
        bw.write_bits(10, 4); // frame_width_bits_minus_1
        bw.write_bits(10, 4); // frame_height_bits_minus_1
        bw.write_bits(1919, 11); // max_frame_width_minus_1
        bw.write_bits(1079, 11); // max_frame_height_minus_1
        bw.write_bits(0, 1); // frame_id_numbers_present_flag
        bw.write_bits(1, 1); // use_128x128_superblock
        bw.write_bits(1, 1); // enable_filter_intra
        bw.write_bits(1, 1); // enable_intra_edge_filter
        bw.write_bits(1, 1); // enable_interintra_compound
        bw.write_bits(1, 1); // enable_masked_compound
        bw.write_bits(1, 1); // enable_warped_motion
        bw.write_bits(1, 1); // enable_dual_filter
        bw.write_bits(1, 1); // enable_order_hint
        bw.write_bits(1, 1); // enable_jnt_comp
        bw.write_bits(1, 1); // enable_ref_frame_mvs
        bw.write_bits(1, 1); // seq_choose_screen_content_tools = 1 (-> force = 2 > 0)
        bw.write_bits(1, 1); // seq_choose_integer_mv = 1
        bw.write_bits(6, 3); // order_hint_bits_minus_1 = 6
        bw.write_bits(0, 1); // enable_superres
        bw.write_bits(1, 1); // enable_cdef
        bw.write_bits(1, 1); // enable_restoration
        // color_config()
        bw.write_bits(1, 1); // high_bitdepth = 1 (10-bit)
        bw.write_bits(0, 1); // monochrome = 0
        bw.write_bits(1, 1); // color_description_present_flag = 1
        bw.write_bits(1, 8); // BT.709 primaries
        bw.write_bits(1, 8); // BT.709 transfer
        bw.write_bits(1, 8); // BT.709 matrix
        bw.write_bits(0, 1); // color_range = studio
        bw.write_bits(2, 2); // chroma_sample_position = 2 (CSP_COLOCATED)
        bw.write_bits(0, 1); // separate_uv_delta_q
        let seq_payload = bw.finish();

        let td_obu = make_obu(OBU_TEMPORAL_DELIMITER, None, &[], true);
        let seq_obu = make_obu(OBU_SEQUENCE_HEADER, None, &seq_payload, true);
        // Keyframe OBU (type 6 = OBU_FRAME, with extension byte, show_existing_frame=0, frame_type=0)
        let kf_payload = vec![0x00, 0xAA, 0xBB, 0xCC];
        let kf_obu = make_obu(OBU_FRAME, Some(0x00), &kf_payload, true);

        let mut key_au = Vec::new();
        key_au.extend_from_slice(&td_obu);
        key_au.extend_from_slice(&seq_obu);
        key_au.extend_from_slice(&kf_obu);

        let obus: Vec<_> = split_av1_obus(&key_au).collect();
        assert_eq!(obus.len(), 3);
        assert_eq!(obus[0].obu_type, OBU_TEMPORAL_DELIMITER);
        assert_eq!(obus[1].obu_type, OBU_SEQUENCE_HEADER);
        assert_eq!(obus[2].obu_type, OBU_FRAME);
        assert_eq!(obus[2].payload, kf_payload.as_slice());

        let cfg = extract_av1_config(&key_au).expect("should extract AV1 config");
        assert_eq!(cfg.seq_profile, 0);
        assert_eq!(cfg.seq_level_idx_0, 12);
        assert!(cfg.seq_tier_0);
        assert!(cfg.high_bitdepth);
        assert!(!cfg.twelve_bit);
        assert!(!cfg.monochrome);
        assert!(cfg.chroma_subsampling_x);
        assert!(cfg.chroma_subsampling_y);
        assert_eq!(cfg.chroma_sample_position, 2);
        assert_eq!(cfg.seq_header_obu, seq_obu);

        assert!(is_video_keyframe(VideoCodec::Av1, &key_au));

        // Frame header without sequence header: KEY_FRAME vs INTER_FRAME vs show_existing_frame=1.
        let kf_only = make_obu(OBU_FRAME_HEADER, None, &[0x1F, 0x01], false);
        let inter_frame = make_obu(OBU_FRAME, None, &[0x20, 0x01, 0x02], true); // frame_type = 1
        let show_existing = make_obu(OBU_FRAME_HEADER, None, &[0x80, 0x01], true); // show_existing = 1
        assert!(is_video_keyframe(VideoCodec::Av1, &kf_only));
        assert!(!is_video_keyframe(VideoCodec::Av1, &inter_frame));
        assert!(!is_video_keyframe(VideoCodec::Av1, &show_existing));

        // Streaming AV1 MP4 sample strips TD OBU and preserves seq_obu + kf_obu verbatim.
        let mut expected_mdat = Vec::new();
        expected_mdat.extend_from_slice(&seq_obu);
        expected_mdat.extend_from_slice(&kf_obu);
        assert_eq!(sample_mp4_size(VideoCodec::Av1, &key_au), expected_mdat.len());
        let mut streamed = Vec::new();
        write_sample_mp4(VideoCodec::Av1, &key_au, &mut streamed).unwrap();
        assert_eq!(streamed, expected_mdat);
        assert_eq!(annex_b_to_length_prefixed(VideoCodec::Av1, &key_au), expected_mdat);
    }

    #[test]
    fn av1_short_sequence_header_uses_safe_defaults_and_handles_leb128() {
        // Multi-byte LEB128 (> 127 bytes payload) on an OBU_FRAME.
        let big_payload = vec![0x20; 300]; // inter frame
        let big_obu = make_obu(OBU_FRAME, None, &big_payload, true);
        let obus: Vec<_> = split_av1_obus(&big_obu).collect();
        assert_eq!(obus.len(), 1);
        assert_eq!(obus[0].payload.len(), 300);
        assert!(!is_video_keyframe(VideoCodec::Av1, &big_obu));

        // Truncated Sequence Header OBU falls back to safe Main 8-bit 4:2:0 defaults.
        let short_seq = make_obu(OBU_SEQUENCE_HEADER, None, &[0x00], true);
        let cfg = extract_av1_config(&short_seq).expect("short seq header should still parse");
        assert_eq!(cfg.seq_profile, 0);
        assert!(!cfg.high_bitdepth);
        assert!(!cfg.twelve_bit);
        assert!(!cfg.monochrome);
        assert!(cfg.chroma_subsampling_x);
        assert!(cfg.chroma_subsampling_y);
        assert_eq!(cfg.chroma_sample_position, 0);
        assert_eq!(cfg.seq_header_obu, short_seq);
    }

    #[test]
    fn split_annex_b_handles_long_zero_runs_without_leaking() {
        // 5, 6, 8, and 12 zero bytes preceding 0x01 (Annex-B leading/trailing_zero_8bits).
        let mut stream = Vec::new();
        stream.extend_from_slice(&[0x00; 7]);
        stream.push(0x01);
        stream.extend_from_slice(&[0x67, 0x64, 0x00, 0x28]); // SPS
        stream.extend_from_slice(&[0x00; 5]);
        stream.push(0x01);
        stream.extend_from_slice(&[0x68, 0xEE, 0x3C, 0x80]); // PPS
        stream.extend_from_slice(&[0x00; 6]);
        stream.push(0x01);
        stream.extend_from_slice(&[0x00; 8]); // consecutive start code with empty NAL
        stream.push(0x01);
        stream.extend_from_slice(&[0x65, 0x88, 0x00, 0x00, 0x03, 0x84]); // IDR with EPB
        stream.extend_from_slice(&[0x00; 12]);
        stream.push(0x01);
        stream.extend_from_slice(&[0x41, 0x9A]); // non-IDR

        let nals = split_annex_b(&stream);
        assert_eq!(nals.len(), 4);
        assert_eq!(nals[0], &[0x67, 0x64, 0x00, 0x28]);
        assert_eq!(nals[1], &[0x68, 0xEE, 0x3C, 0x80]);
        assert_eq!(nals[2], &[0x65, 0x88, 0x00, 0x00, 0x03, 0x84]);
        assert_eq!(nals[3], &[0x41, 0x9A]);

        let cfg = extract_h264_config(&stream).expect("extract_h264_config must succeed");
        assert_eq!(cfg.sps, vec![0x67, 0x64, 0x00, 0x28]);
        assert_eq!(cfg.pps, vec![0x68, 0xEE, 0x3C, 0x80]);
    }

    #[test]
    fn find_start_code_matches_reference_across_alignments_and_edge_cases() {
        fn reference_find(data: &[u8], from: usize) -> Option<(usize, usize)> {
            let len = data.len();
            if len.saturating_sub(from) < 3 {
                return None;
            }
            for i in from..=len - 3 {
                if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                    let mut sc_start = i;
                    while sc_start > from && data[sc_start - 1] == 0 {
                        sc_start -= 1;
                    }
                    return Some((sc_start, i + 3));
                }
            }
            None
        }

        // Edge slices: empty, short, all-zeros, start code at exact end.
        let fixed_cases: &[&[u8]] = &[
            &[],
            &[0],
            &[0, 0],
            &[0, 0, 1],
            &[0, 0, 0, 1],
            &[0, 0, 0, 0, 0, 1],
            &[0, 0, 0, 0, 0, 0],
            &[1, 0, 0, 1],
            &[2, 0, 0, 1],
            &[0, 1, 0, 0, 1],
            &[0, 0, 2, 0, 0, 1],
            &[0, 0, 3, 0, 0, 0, 1],
            &[0xAA, 0x00, 0x00, 0x02, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01],
            &[0x67, 0x00, 0x00, 0x03, 0x00, 0x00, 0x01, 0x68, 0x00, 0x00, 0x01],
        ];
        for &case in fixed_cases {
            for from in 0..=case.len() {
                assert_eq!(
                    find_start_code(case, from),
                    reference_find(case, from),
                    "mismatch on case {case:?} from={from}"
                );
            }
        }

        // All alignments mod 3 for 2..=7 leading zeros followed by 0x01.
        for prefix_len in 0..=9 {
            for zero_count in 2..=7 {
                let mut buf = vec![0x55u8; prefix_len];
                buf.extend(std::iter::repeat_n(0x00u8, zero_count));
                buf.push(0x01);
                buf.extend_from_slice(&[0x65, 0x88, 0x00, 0x02, 0x00, 0x01]);
                for from in 0..=buf.len() {
                    assert_eq!(
                        find_start_code(&buf, from),
                        reference_find(&buf, from),
                        "mismatch prefix={prefix_len} zeros={zero_count} from={from}"
                    );
                }
            }
        }
    }

    #[test]
    fn split_annex_b_leading_junk_long_zero_runs_and_truncated_one_byte_nals() {
        // Leading non-zero junk before >=5 zero-byte start code, empty NALs, 1-byte NALs, and trailing start code.
        let stream = [
            0xDE, 0xAD, 0xBE, 0xEF, // leading junk before first start code
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, // 6-zero start code
            0x65, // 1-byte H.264 IDR
            0x00, 0x00, 0x00, 0x00, 0x00, 0x01, // 5-zero start code
            0x00, 0x00, 0x00, 0x01, // empty NAL between start codes
            0x09, // 1-byte H.264 AUD
            0x00, 0x00, 0x01, // trailing start code with no payload
        ];
        let nals = split_annex_b(&stream);
        assert_eq!(nals, vec![&[0x65][..], &[0x09][..]]);
        assert!(is_video_keyframe(VideoCodec::H264, &stream));
        assert_eq!(sample_mp4_size(VideoCodec::H264, &stream), 5);
        assert_eq!(
            annex_b_to_length_prefixed(VideoCodec::H264, &stream),
            vec![0, 0, 0, 1, 0x65]
        );

        // HEVC 1-byte truncated NALs (len < 2) must be safely ignored everywhere without panic.
        let hevc_trunc = [
            0xAA, 0xBB, // leading junk
            0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 32 << 1, // 1-byte truncated VPS
            0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 19 << 1, // 1-byte truncated IDR
            0x00, 0x00, 0x01, 1 << 1, 0x01, 0x55, // valid 3-byte TRAIL_R
        ];
        assert!(extract_hevc_config(&hevc_trunc).is_none());
        assert!(!is_video_keyframe(VideoCodec::Hevc, &hevc_trunc));
        assert_eq!(sample_mp4_size(VideoCodec::Hevc, &hevc_trunc), 4 + 3);
        let mut out = Vec::new();
        write_sample_mp4(VideoCodec::Hevc, &hevc_trunc, &mut out).unwrap();
        assert_eq!(out, vec![0, 0, 0, 3, 1 << 1, 0x01, 0x55]);
    }

    #[test]
    fn extract_av1_config_raw_av1c_and_sequence_header_variants() {
        // 1. Raw `av1C` record WITHOUT trailing configOBUs (marker=1, version=1 -> 0x81).
        //    seq_profile=2 (Professional), level_idx=13 -> (2 << 5) | 13 = 0x4D
        //    seq_tier_0=1, high_bitdepth=1, twelve_bit=1, mono=0, sub_x=0, sub_y=0, csp=2 -> 0xE2
        let raw_av1c_no_obus = [0x81u8, 0x4D, 0xE2, 0x00];
        let cfg1 = extract_av1_config(&raw_av1c_no_obus).expect("raw av1C without configOBUs");
        assert_eq!(cfg1.seq_profile, 2);
        assert_eq!(cfg1.seq_level_idx_0, 13);
        assert!(cfg1.seq_tier_0);
        assert!(cfg1.high_bitdepth);
        assert!(cfg1.twelve_bit);
        assert!(!cfg1.monochrome);
        assert!(!cfg1.chroma_subsampling_x);
        assert!(!cfg1.chroma_subsampling_y);
        assert_eq!(cfg1.chroma_sample_position, 2);
        assert!(cfg1.seq_header_obu.is_empty());

        // 2. Sequence Header OBU with `reduced_still_picture_header = 1` wrapped inside a raw `av1C` record.
        let mut bw_reduced = BitWriter::new();
        bw_reduced.write_bits(1, 3); // seq_profile = 1 (High, 4:4:4)
        bw_reduced.write_bits(1, 1); // still_picture = 1
        bw_reduced.write_bits(1, 1); // reduced_still_picture_header = 1
        bw_reduced.write_bits(9, 5); // seq_level_idx[0] = 9 (no tier bit in reduced mode!)
        bw_reduced.write_bits(10, 4); // frame_width_bits_minus_1
        bw_reduced.write_bits(10, 4); // frame_height_bits_minus_1
        bw_reduced.write_bits(1279, 11); // width = 1280
        bw_reduced.write_bits(719, 11); // height = 720
        bw_reduced.write_bits(0, 1); // use_128x128_superblock
        bw_reduced.write_bits(0, 1); // enable_filter_intra
        bw_reduced.write_bits(0, 1); // enable_intra_edge_filter
        bw_reduced.write_bits(0, 1); // enable_superres
        bw_reduced.write_bits(1, 1); // enable_cdef
        bw_reduced.write_bits(0, 1); // enable_restoration
        // color_config() for seq_profile = 1 (monochrome skipped -> false, subsampling_x/y = false)
        bw_reduced.write_bits(0, 1); // high_bitdepth = 0 (8-bit)
        bw_reduced.write_bits(0, 1); // color_description_present_flag = 0
        bw_reduced.write_bits(1, 1); // color_range = full
        bw_reduced.write_bits(0, 1); // separate_uv_delta_q
        let reduced_obu = make_obu(OBU_SEQUENCE_HEADER, None, &bw_reduced.finish(), true);

        let mut raw_av1c_with_obus = vec![0x81u8, 0x00, 0x00, 0x00];
        raw_av1c_with_obus.extend_from_slice(&reduced_obu);
        let cfg2 = extract_av1_config(&raw_av1c_with_obus).expect("raw av1C with trailing configOBUs");
        assert_eq!(cfg2.seq_profile, 1);
        assert_eq!(cfg2.seq_level_idx_0, 9);
        assert!(!cfg2.seq_tier_0);
        assert!(!cfg2.high_bitdepth);
        assert!(!cfg2.monochrome);
        assert!(!cfg2.chroma_subsampling_x);
        assert!(!cfg2.chroma_subsampling_y);
        assert_eq!(cfg2.seq_header_obu, reduced_obu);

        // 3. Sequence Header OBU with `timing_info_present_flag = 1`, `equal_picture_interval = 1`,
        //    `decoder_model_info_present_flag = 1`, `initial_display_delay_present_flag = 1`,
        //    2 operating points, and Profile 2 (12-bit 4:2:2).
        let mut bw_full = BitWriter::new();
        bw_full.write_bits(2, 3); // seq_profile = 2 (Professional)
        bw_full.write_bits(0, 1); // still_picture = 0
        bw_full.write_bits(0, 1); // reduced_still_picture_header = 0
        bw_full.write_bits(1, 1); // timing_info_present_flag = 1
        bw_full.write_bits(1001, 32); // num_units_in_display_tick
        bw_full.write_bits(60000, 32); // time_scale
        bw_full.write_bits(1, 1); // equal_picture_interval = 1
        // num_ticks_per_picture_minus_1 as uvlc(1): 0, 1, 0 -> 0 + (1<<1) - 1 = 1
        bw_full.write_bits(0b010, 3);
        bw_full.write_bits(1, 1); // decoder_model_info_present_flag = 1
        bw_full.write_bits(3, 5); // buffer_delay_length_minus_1 = 3 (n = 4 bits)
        bw_full.write_bits(1, 32); // num_units_in_decoding_tick
        bw_full.write_bits(2, 5); // buffer_removal_time_length_minus_1
        bw_full.write_bits(2, 5); // frame_presentation_time_length_minus_1
        bw_full.write_bits(1, 1); // initial_display_delay_present_flag = 1
        bw_full.write_bits(1, 5); // operating_points_cnt_minus_1 = 1 (2 operating points)
        // Operating point 0
        bw_full.write_bits(0x0FF, 12); // operating_point_idc[0]
        bw_full.write_bits(10, 5); // seq_level_idx[0] = 10 (>7 -> tier follows)
        bw_full.write_bits(1, 1); // seq_tier[0] = 1
        bw_full.write_bits(1, 1); // decoder_model_present_for_this_op[0] = 1
        bw_full.write_bits(5, 4); // decoder_buffer_delay (4)
        bw_full.write_bits(6, 4); // encoder_buffer_delay (4)
        bw_full.write_bits(0, 1); // low_delay_mode_flag (1)
        bw_full.write_bits(1, 1); // initial_display_delay_present_for_this_op[0] = 1
        bw_full.write_bits(2, 4); // initial_display_delay_minus_1[0]
        // Operating point 1
        bw_full.write_bits(0x001, 12); // operating_point_idc[1]
        bw_full.write_bits(4, 5); // seq_level_idx[1] = 4 (<=7 -> no tier)
        bw_full.write_bits(0, 1); // decoder_model_present_for_this_op[1] = 0
        bw_full.write_bits(0, 1); // initial_display_delay_present_for_this_op[1] = 0
        // Dimensions
        bw_full.write_bits(10, 4); // frame_width_bits_minus_1
        bw_full.write_bits(10, 4); // frame_height_bits_minus_1
        bw_full.write_bits(1919, 11);
        bw_full.write_bits(1079, 11);
        bw_full.write_bits(0, 1); // frame_id_numbers_present_flag
        bw_full.write_bits(1, 1); // sb128
        bw_full.write_bits(1, 1); // filter_intra
        bw_full.write_bits(1, 1); // intra_edge
        bw_full.write_bits(1, 1); // interintra
        bw_full.write_bits(1, 1); // masked
        bw_full.write_bits(1, 1); // warped
        bw_full.write_bits(1, 1); // dual
        bw_full.write_bits(0, 1); // enable_order_hint = 0
        bw_full.write_bits(0, 1); // seq_choose_screen_content_tools = 0
        bw_full.write_bits(0, 1); // seq_force_screen_content_tools = 0 (no integer_mv)
        bw_full.write_bits(0, 1); // enable_superres
        bw_full.write_bits(1, 1); // enable_cdef
        bw_full.write_bits(1, 1); // enable_restoration
        // color_config() for profile 2, 12-bit, 4:2:2
        bw_full.write_bits(1, 1); // high_bitdepth = 1
        bw_full.write_bits(1, 1); // twelve_bit = 1
        bw_full.write_bits(0, 1); // monochrome = 0
        bw_full.write_bits(0, 1); // color_description_present_flag = 0
        bw_full.write_bits(0, 1); // color_range = 0
        bw_full.write_bits(1, 1); // chroma_subsampling_x = 1
        bw_full.write_bits(0, 1); // chroma_subsampling_y = 0 (4:2:2)
        bw_full.write_bits(0, 1); // separate_uv_delta_q
        let full_obu = make_obu(OBU_SEQUENCE_HEADER, None, &bw_full.finish(), true);

        let cfg3 = extract_av1_config(&full_obu).expect("timing_info seq header should parse");
        assert_eq!(cfg3.seq_profile, 2);
        assert_eq!(cfg3.seq_level_idx_0, 10);
        assert!(cfg3.seq_tier_0);
        assert!(cfg3.high_bitdepth);
        assert!(cfg3.twelve_bit);
        assert!(!cfg3.monochrome);
        assert!(cfg3.chroma_subsampling_x);
        assert!(!cfg3.chroma_subsampling_y);
        assert_eq!(cfg3.chroma_sample_position, 0);
    }

    #[test]
    fn parse_hevc_sps_multi_sub_layers_and_chroma_444() {
        let mut bw = BitWriter::new();
        bw.write_bits(0, 4); // sps_video_parameter_set_id
        bw.write_bits(2, 3); // sps_max_sub_layers_minus1 = 2 (max_sub_layers = 2)
        bw.write_bits(1, 1); // sps_temporal_id_nesting_flag
        // profile_tier_level(1, 2)
        bw.write_bits(1, 2); // general_profile_space = 1
        bw.write_bits(1, 1); // general_tier_flag = High
        bw.write_bits(4, 5); // general_profile_idc = 4 (Range Extensions)
        bw.write_bits(0x0800_0000, 32); // profile_compatibility_flags
        bw.write_bits(0x9000_0000_0000, 48); // constraint_indicator_flags
        bw.write_bits(153, 8); // general_level_idc = Level 5.1
        // sub_layer 0: profile=true, level=true; sub_layer 1: profile=false, level=true
        bw.write_bits(1, 1);
        bw.write_bits(1, 1);
        bw.write_bits(0, 1);
        bw.write_bits(1, 1);
        // reserved_zero_2bits for sub_layers 2..8 (6 * 2 bits)
        for _ in 2..8 {
            bw.write_bits(0, 2);
        }
        // sub_layer 0 profile (88 bits) + level (8 bits)
        bw.write_bits(0, 64);
        bw.write_bits(0, 24);
        bw.write_bits(120, 8);
        // sub_layer 1 level (8 bits)
        bw.write_bits(120, 8);
        // SPS body
        bw.write_ue(0); // sps_seq_parameter_set_id
        bw.write_ue(3); // chroma_format_idc = 3 (4:4:4)
        bw.write_bits(1, 1); // separate_colour_plane_flag = 1
        bw.write_ue(1920); // pic_width_in_luma_samples
        bw.write_ue(1080); // pic_height_in_luma_samples
        bw.write_bits(0, 1); // conformance_window_flag = 0
        bw.write_ue(4); // bit_depth_luma_minus8 = 4 (12-bit)
        bw.write_ue(4); // bit_depth_chroma_minus8 = 4 (12-bit)

        let escaped = escape_rbsp(&bw.finish());
        let mut sps_nal = vec![33 << 1, 0x01];
        sps_nal.extend_from_slice(&escaped);

        let vps_nal = vec![32 << 1, 0x01, 0x0C, 0x01, 0xFF, 0xFF];
        let pps_nal = vec![34 << 1, 0x01, 0xC1, 0x72, 0xB4];
        let mut au = Vec::new();
        for nal in [&vps_nal, &sps_nal, &pps_nal] {
            au.extend_from_slice(&[0, 0, 0, 1]);
            au.extend_from_slice(nal);
        }

        let cfg = extract_hevc_config(&au).expect("multi-sublayer 4:4:4 HEVC SPS should parse");
        assert_eq!(cfg.profile_space, 1);
        assert!(cfg.tier_flag);
        assert_eq!(cfg.profile_idc, 4);
        assert_eq!(cfg.profile_compatibility_flags, 0x0800_0000);
        assert_eq!(cfg.constraint_indicator_flags, 0x9000_0000_0000);
        assert_eq!(cfg.level_idc, 153);
        assert_eq!(cfg.chroma_format_idc, 3);
        assert_eq!(cfg.bit_depth_luma_minus8, 4);
        assert_eq!(cfg.bit_depth_chroma_minus8, 4);
    }
}
