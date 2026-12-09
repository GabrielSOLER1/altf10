//! Zero-dependency, zero-copy streaming ISO BMFF (MP4) muxer with faststart,
//! true VFR `stts`, H.264 (`avc1`/`avcC`), HEVC (`hvc1`/`hvcC`), AV1 (`av01`/`av1C`),
//! 64-bit `co64` chunk offsets, and multi-track AAC-LC audio with `alternate_group` support.

use std::fs::{self, File};
use std::io::{self, BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::clock::SECOND;
use crate::nal::{self, Av1Config, H264Config, HevcConfig};
use crate::types::{
    AAC_FRAME_SAMPLES, AUDIO_BITRATE, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, ClipSnapshot, PacketRef,
    VideoCodec,
};

const VIDEO_TIMESCALE: u32 = 90_000;
const MOVIE_TIMESCALE: u32 = VIDEO_TIMESCALE;
/// Standard AAC-LC encoder priming delay (1 frame = 1024 samples at 48 kHz = 21.33 ms).
const AAC_PRIMING_SAMPLES: u64 = 1024;
const MAX_VFR_FRAME_TICKS: i64 = 5 * VIDEO_TIMESCALE as i64;
const AUDIO_CHUNK_SAMPLES: usize = 47; // ~1.00 s of 48 kHz AAC-LC frames (47 * 1024 / 48000)
const FILE_BUFFER_CAPACITY: usize = 256 * 1024;
const UNITY_MATRIX: [u32; 9] = [
    0x0001_0000,
    0,
    0,
    0,
    0x0001_0000,
    0,
    0,
    0,
    0x4000_0000,
];
/// ISO-639-2/T language code `"und"` packed into 3x 5-bit values.
const LANG_UND: u16 = 0x55C4;

enum VideoCodecConfig {
    H264(H264Config),
    Hevc(HevcConfig),
    Av1(Av1Config),
}

/// Lightweight zero-copy metadata for a video sample streamed straight from `ClipSnapshot`.
struct PreparedVideoSample {
    pts: i64,
    is_keyframe: bool,
    pkt: PacketRef,
    mp4_len: u32,
}

struct PreparedAudioTrack {
    /// True for Track 0 (Mix) when non-empty, or the first non-empty audio track otherwise
    /// so clips are never written with all audio tracks disabled.
    enabled: bool,
    name: String,
    packets: Vec<PacketRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ElstEntry {
    segment_duration: u64,
    media_time: i64,
}

/// Identifies a contiguous chunk of samples written into `mdat` in interleaved order.
struct ChunkWrite {
    /// `None` = video track, `Some(i)` = index into `audio_tracks`.
    track: Option<usize>,
    start_sample: usize,
    end_sample: usize,
}

/// Atomically write a zero-copy `ClipSnapshot` to an MP4 file on disk.
///
/// Writes into a sibling `<filename>.tmp` file using a 256 KiB buffered writer, flushes and
/// calls `sync_data()`, closes the file handle (required on Windows before rename), and
/// renames it into place. Removes the temporary file on any error so partial MP4s are never left behind.
pub fn write_clip_mp4(clip: &ClipSnapshot, path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);

    let write_result = (|| -> io::Result<()> {
        let file = File::create(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(FILE_BUFFER_CAPACITY, file);
        mux_clip_to_writer(clip, &mut writer)?;
        writer.flush()?;
        let file = writer.into_inner().map_err(|e| e.into_error())?;
        file.sync_data()?;
        // Explicitly drop `file` so the OS handle is closed before `fs::rename` (required on Windows).
        drop(file);
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

/// Stream-mux a zero-copy `ClipSnapshot` into any `Write` sink in faststart order
/// (`ftyp` -> `moov` -> `mdat`) without allocating per-frame payload copies.
pub fn mux_clip_to_writer<W: Write>(clip: &ClipSnapshot, mut writer: W) -> io::Result<()> {
    if clip.video.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "clip contains no video packets",
        ));
    }

    let codec_cfg = extract_codec_config(clip)?;

    // Measure exact MP4 sample sizes without allocating per-frame buffers.
    let mut video_samples = Vec::with_capacity(clip.video.len());
    for &pkt in &clip.video {
        let mp4_len = nal::sample_mp4_size(clip.format.codec, clip.slice(&pkt));
        if mp4_len == 0 {
            continue;
        }
        let mp4_len = u32::try_from(mp4_len).map_err(|_| {
            io::Error::new(ErrorKind::InvalidData, "video sample size exceeds 4 GiB")
        })?;
        video_samples.push(PreparedVideoSample {
            pts: pkt.pts,
            is_keyframe: pkt.is_keyframe,
            pkt,
            mp4_len,
        });
    }

    if video_samples.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "clip contains no video samples after bitstream framing",
        ));
    }

    // Collect non-empty audio tracks. Track 0 (Mix) is marked enabled when present;
    // if Track 0 has 0 packets while track 1+ has packets, mark the first non-empty
    // audio track enabled (tkhd flags = 3) so clips aren't muted in players.
    let mut audio_tracks = Vec::new();
    for (orig_idx, track) in clip.audio.iter().enumerate() {
        let packets: Vec<PacketRef> = track.iter().copied().filter(|p| p.len > 0).collect();
        if packets.is_empty() {
            continue;
        }
        let name = clip
            .audio_names
            .get(orig_idx)
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                if orig_idx == 0 {
                    "Mix".to_string()
                } else {
                    format!("Track {}", orig_idx + 1)
                }
            });
        let enabled = audio_tracks.is_empty();
        audio_tracks.push(PreparedAudioTrack {
            enabled,
            name,
            packets,
        });
    }

    // Compute true VFR video durations in 90,000 Hz ticks and RLE-compress `stts`.
    let (video_stts, video_duration) = compute_video_stts(&video_samples, clip.format.fps);

    // 1-based sync sample indices (`stss`).
    let video_sync_samples: Vec<u32> = video_samples
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.is_keyframe.then_some((i + 1) as u32))
        .collect();

    // Build interleaved ~1-second chunk plan across video and all audio tracks.
    let video_chunk_size = clip.format.fps.max(1) as usize;
    let video_num_chunks = video_samples.len().div_ceil(video_chunk_size);
    let audio_num_chunks: Vec<usize> = audio_tracks
        .iter()
        .map(|t| t.packets.len().div_ceil(AUDIO_CHUNK_SAMPLES))
        .collect();
    let max_chunks = audio_num_chunks
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .max(video_num_chunks);

    let mut chunk_plan =
        Vec::with_capacity(video_num_chunks + audio_num_chunks.iter().sum::<usize>());
    let mut video_rel_offsets = Vec::with_capacity(video_num_chunks);
    let mut audio_rel_offsets: Vec<Vec<u64>> = audio_num_chunks
        .iter()
        .map(|&n| Vec::with_capacity(n))
        .collect();

    let mut mdat_payload_size: u64 = 0;

    for chunk_idx in 0..max_chunks {
        if chunk_idx < video_num_chunks {
            let start = chunk_idx * video_chunk_size;
            let end = (start + video_chunk_size).min(video_samples.len());
            video_rel_offsets.push(mdat_payload_size);
            for s in &video_samples[start..end] {
                mdat_payload_size += u64::from(s.mp4_len);
            }
            chunk_plan.push(ChunkWrite {
                track: None,
                start_sample: start,
                end_sample: end,
            });
        }

        for (a_idx, track) in audio_tracks.iter().enumerate() {
            if chunk_idx < audio_num_chunks[a_idx] {
                let start = chunk_idx * AUDIO_CHUNK_SAMPLES;
                let end = (start + AUDIO_CHUNK_SAMPLES).min(track.packets.len());
                audio_rel_offsets[a_idx].push(mdat_payload_size);
                for pkt in &track.packets[start..end] {
                    mdat_payload_size += u64::from(pkt.len);
                }
                chunk_plan.push(ChunkWrite {
                    track: Some(a_idx),
                    start_sample: start,
                    end_sample: end,
                });
            }
        }
    }

    // Compute per-audio-track `edts`/`elst` edit lists and movie-timescale track durations,
    // plus overall movie duration (max of video and all audio tracks).
    let video_t0 = video_samples[0].pts;
    let mut movie_duration = video_duration;
    let mut audio_edits: Vec<(Vec<ElstEntry>, u64)> = Vec::with_capacity(audio_tracks.len());
    for track in &audio_tracks {
        let total_audio_samples = track.packets.len() as u64 * u64::from(AAC_FRAME_SAMPLES);
        let audio_t0 = track.packets[0].pts;
        let (elst_entries, tkhd_dur) =
            compute_audio_edit_list(video_t0, audio_t0, total_audio_samples);
        if tkhd_dur > movie_duration {
            movie_duration = tkhd_dur;
        }
        audio_edits.push((elst_entries, tkhd_dur));
    }

    // 1. Build `ftyp`.
    let ftyp = build_ftyp(clip.format.codec)?;

    // 2. Build `moov` with placeholder `co64` offsets, recording exact byte positions to patch.
    let mut moov = Vec::with_capacity(4096 + video_samples.len() * 4);
    let mut co64_patches: Vec<(usize, u64)> = Vec::with_capacity(chunk_plan.len());

    let moov_start = begin_box(&mut moov, b"moov");
    let next_track_id = (2 + audio_tracks.len()) as u32;
    write_mvhd(&mut moov, movie_duration, next_track_id)?;

    // Video track (track_id = 1)
    write_video_trak(
        &mut moov,
        &codec_cfg,
        clip.format.width,
        clip.format.height,
        video_duration,
        &video_stts,
        &video_sync_samples,
        &video_samples,
        video_chunk_size,
        &video_rel_offsets,
        &mut co64_patches,
    )?;

    // Audio tracks (track_id = 2..)
    for (i, track) in audio_tracks.iter().enumerate() {
        let track_id = (2 + i) as u32;
        let (ref elst_entries, tkhd_dur) = audio_edits[i];
        write_audio_trak(
            &mut moov,
            track_id,
            track,
            tkhd_dur,
            elst_entries,
            &audio_rel_offsets[i],
            &mut co64_patches,
        )?;
    }

    end_box(&mut moov, moov_start)?;

    // 3. Patch all `co64` entries to exact file offsets pointing inside `mdat` payload.
    let mdat_use_64bit_header = mdat_payload_size + 8 > u64::from(u32::MAX);
    let mdat_header_size: u64 = if mdat_use_64bit_header { 16 } else { 8 };
    let mdat_data_start = ftyp.len() as u64 + moov.len() as u64 + mdat_header_size;

    for (patch_pos, rel_offset) in co64_patches {
        let abs_offset = mdat_data_start + rel_offset;
        moov[patch_pos..patch_pos + 8].copy_from_slice(&abs_offset.to_be_bytes());
    }

    // 4. Stream `ftyp` -> `moov` -> `mdat` header -> interleaved chunk payloads directly to `writer`.
    writer.write_all(&ftyp)?;
    writer.write_all(&moov)?;

    if mdat_use_64bit_header {
        writer.write_all(&1u32.to_be_bytes())?;
        writer.write_all(b"mdat")?;
        writer.write_all(&(mdat_payload_size + 16).to_be_bytes())?;
    } else {
        writer.write_all(&((mdat_payload_size + 8) as u32).to_be_bytes())?;
        writer.write_all(b"mdat")?;
    }

    for cw in &chunk_plan {
        match cw.track {
            None => {
                for s in &video_samples[cw.start_sample..cw.end_sample] {
                    nal::write_sample_mp4(clip.format.codec, clip.slice(&s.pkt), &mut writer)?;
                }
            }
            Some(a_idx) => {
                for pkt in &audio_tracks[a_idx].packets[cw.start_sample..cw.end_sample] {
                    writer.write_all(clip.slice(pkt))?;
                }
            }
        }
    }

    Ok(())
}

/// Extract H.264 SPS/PPS, HEVC VPS/SPS/PPS, or AV1 Sequence Header OBU from
/// `clip.format.extradata`, falling back to scanning keyframes (and if needed, all packets).
fn extract_codec_config(clip: &ClipSnapshot) -> io::Result<VideoCodecConfig> {
    match clip.format.codec {
        VideoCodec::H264 => {
            if let Some(cfg) = nal::extract_h264_config(&clip.format.extradata) {
                return Ok(VideoCodecConfig::H264(cfg));
            }
            let mut sps: Option<Vec<u8>> = None;
            let mut pps: Option<Vec<u8>> = None;

            let sources = std::iter::once(clip.format.extradata.as_slice())
                .chain(
                    clip.video
                        .iter()
                        .filter(|p| p.is_keyframe)
                        .map(|p| clip.slice(p)),
                )
                .chain(
                    clip.video
                        .iter()
                        .filter(|p| !p.is_keyframe)
                        .map(|p| clip.slice(p)),
                );

            for buf in sources {
                for nalu in nal::split_annex_b(buf) {
                    if nalu.is_empty() {
                        continue;
                    }
                    match nalu[0] & 0x1F {
                        7 if sps.is_none() => sps = Some(nalu.to_vec()),
                        8 if pps.is_none() => pps = Some(nalu.to_vec()),
                        _ => {}
                    }
                    if let (Some(s), Some(p)) = (&sps, &pps) {
                        return Ok(VideoCodecConfig::H264(H264Config {
                            sps: s.clone(),
                            pps: p.clone(),
                        }));
                    }
                }
            }

            Err(io::Error::new(
                ErrorKind::InvalidData,
                "missing H.264 SPS/PPS parameter sets in extradata and keyframes",
            ))
        }
        VideoCodec::Hevc => {
            if let Some(cfg) = nal::extract_hevc_config(&clip.format.extradata) {
                return Ok(VideoCodecConfig::Hevc(apply_hevc_ten_bit_fallback(
                    cfg,
                    clip.format.ten_bit,
                )));
            }
            let mut vps: Option<Vec<u8>> = None;
            let mut sps: Option<Vec<u8>> = None;
            let mut pps: Option<Vec<u8>> = None;

            let sources = std::iter::once(clip.format.extradata.as_slice())
                .chain(
                    clip.video
                        .iter()
                        .filter(|p| p.is_keyframe)
                        .map(|p| clip.slice(p)),
                )
                .chain(
                    clip.video
                        .iter()
                        .filter(|p| !p.is_keyframe)
                        .map(|p| clip.slice(p)),
                );

            'scan: for buf in sources {
                for nalu in nal::split_annex_b(buf) {
                    if nalu.len() < 2 {
                        continue;
                    }
                    match (nalu[0] >> 1) & 0x3F {
                        32 if vps.is_none() => vps = Some(nalu.to_vec()),
                        33 if sps.is_none() => sps = Some(nalu.to_vec()),
                        34 if pps.is_none() => pps = Some(nalu.to_vec()),
                        _ => {}
                    }
                    if vps.is_some() && sps.is_some() && pps.is_some() {
                        break 'scan;
                    }
                }
            }

            if let (Some(v), Some(s), Some(p)) = (vps, sps, pps) {
                let cfg = nal::build_hevc_config(v, s, p);
                return Ok(VideoCodecConfig::Hevc(apply_hevc_ten_bit_fallback(
                    cfg,
                    clip.format.ten_bit,
                )));
            }

            Err(io::Error::new(
                ErrorKind::InvalidData,
                "missing HEVC VPS/SPS/PPS parameter sets in extradata and keyframes",
            ))
        }
        VideoCodec::Av1 => {
            let mut fallback: Option<Av1Config> = None;
            if let Some(cfg) = nal::extract_av1_config(&clip.format.extradata) {
                if !cfg.seq_header_obu.is_empty() {
                    return Ok(VideoCodecConfig::Av1(apply_av1_ten_bit_fallback(
                        cfg,
                        clip.format.ten_bit,
                    )));
                }
                fallback = Some(cfg);
            }

            let sources = clip
                .video
                .iter()
                .filter(|p| p.is_keyframe)
                .map(|p| clip.slice(p))
                .chain(
                    clip.video
                        .iter()
                        .filter(|p| !p.is_keyframe)
                        .map(|p| clip.slice(p)),
                );

            for buf in sources {
                if let Some(cfg) = nal::extract_av1_config(buf) {
                    return Ok(VideoCodecConfig::Av1(apply_av1_ten_bit_fallback(
                        cfg,
                        clip.format.ten_bit,
                    )));
                }
            }

            if let Some(cfg) = fallback {
                return Ok(VideoCodecConfig::Av1(apply_av1_ten_bit_fallback(
                    cfg,
                    clip.format.ten_bit,
                )));
            }

            Err(io::Error::new(
                ErrorKind::InvalidData,
                "missing AV1 Sequence Header OBU in extradata and keyframes",
            ))
        }
    }
}

/// If the stream is marked 10-bit and HEVC SPS bit-depth parsing fell back to 8-bit defaults
/// because the SPS was truncated, populate 10-bit (`minus8 = 2`) fallback values.
/// Parsed values from complete SPS NALs are preserved verbatim.
fn apply_hevc_ten_bit_fallback(mut cfg: HevcConfig, ten_bit: bool) -> HevcConfig {
    if ten_bit
        && cfg.bit_depth_luma_minus8 == 0
        && cfg.bit_depth_chroma_minus8 == 0
        && !hevc_sps_has_bit_depth(&cfg.sps)
    {
        cfg.bit_depth_luma_minus8 = 2;
        cfg.bit_depth_chroma_minus8 = 2;
    }
    cfg
}

/// If the stream is marked 10-bit and AV1 Sequence Header OBU color-config parsing fell back to
/// 8-bit defaults because the OBU was truncated, set `high_bitdepth = true`.
/// Parsed values from complete Sequence Header OBUs (or raw `av1C` records) are preserved verbatim.
fn apply_av1_ten_bit_fallback(mut cfg: Av1Config, ten_bit: bool) -> Av1Config {
    if ten_bit
        && !cfg.high_bitdepth
        && !cfg.seq_header_obu.is_empty()
        && !av1_seq_header_has_color_bitdepth(&cfg.seq_header_obu)
    {
        cfg.high_bitdepth = true;
    }
    cfg
}

/// Returns `true` if `sps_nal` contains complete syntax up through `bit_depth_chroma_minus8`.
fn hevc_sps_has_bit_depth(sps_nal: &[u8]) -> bool {
    if sps_nal.len() <= 2 {
        return false;
    }
    let rbsp = nal::unescape_rbsp(&sps_nal[2..]);
    let mut br = nal::BitReader::new(&rbsp);
    if !br.skip_bits(4) {
        return false;
    }
    let Some(max_sub_layers_minus1) = br.read_bits(3) else {
        return false;
    };
    // temporal_id_nesting_flag (1) + general profile_tier_level (2+1+5+32+48+8 = 96 bits)
    if !br.skip_bits(97) {
        return false;
    }

    let max_sub_layers = max_sub_layers_minus1 as usize;
    let mut sub_profile = [false; 8];
    let mut sub_level = [false; 8];
    for i in 0..max_sub_layers {
        let (Some(p), Some(l)) = (br.read_bits(1), br.read_bits(1)) else {
            return false;
        };
        sub_profile[i] = p != 0;
        sub_level[i] = l != 0;
    }
    if max_sub_layers > 0 && !br.skip_bits((8 - max_sub_layers) * 2) {
        return false;
    }
    for i in 0..max_sub_layers {
        if sub_profile[i] && !br.skip_bits(88) {
            return false;
        }
        if sub_level[i] && !br.skip_bits(8) {
            return false;
        }
    }

    if br.read_ue().is_none() {
        return false;
    }
    let Some(chroma_format_idc) = br.read_ue() else {
        return false;
    };
    if chroma_format_idc == 3 && !br.skip_bits(1) {
        return false;
    }
    if br.read_ue().is_none() || br.read_ue().is_none() {
        return false;
    }
    let Some(conformance_window_flag) = br.read_bits(1) else {
        return false;
    };
    if conformance_window_flag != 0 {
        for _ in 0..4 {
            if br.read_ue().is_none() {
                return false;
            }
        }
    }
    br.read_ue().is_some() && br.read_ue().is_some()
}

/// Returns `true` if `raw_obu` contains a Sequence Header OBU complete up through
/// `color_config()`'s `high_bitdepth` bit.
fn av1_seq_header_has_color_bitdepth(raw_obu: &[u8]) -> bool {
    let Some(obu) = nal::split_av1_obus(raw_obu).next() else {
        return false;
    };
    let mut br = nal::BitReader::new(obu.payload);
    // seq_profile (3) + still_picture (1)
    if !br.skip_bits(4) {
        return false;
    }
    let Some(reduced_still_picture_header) = br.read_bits(1) else {
        return false;
    };

    if reduced_still_picture_header != 0 {
        if !br.skip_bits(5) {
            return false;
        }
    } else {
        let Some(timing_info_present_flag) = br.read_bits(1) else {
            return false;
        };
        let mut decoder_model_info_present_flag = 0u64;
        let mut buffer_delay_length_minus_1 = 0usize;

        if timing_info_present_flag != 0 {
            if !br.skip_bits(64) {
                return false;
            }
            let Some(equal_picture_interval) = br.read_bits(1) else {
                return false;
            };
            if equal_picture_interval != 0 && br.read_uvlc().is_none() {
                return false;
            }
            let Some(dmip) = br.read_bits(1) else {
                return false;
            };
            decoder_model_info_present_flag = dmip;
            if decoder_model_info_present_flag != 0 {
                let Some(bdl) = br.read_bits(5) else {
                    return false;
                };
                buffer_delay_length_minus_1 = bdl as usize;
                if !br.skip_bits(42) {
                    return false;
                }
            }
        }

        let Some(initial_display_delay_present_flag) = br.read_bits(1) else {
            return false;
        };
        let Some(operating_points_cnt_minus_1) = br.read_bits(5) else {
            return false;
        };
        for _ in 0..=operating_points_cnt_minus_1 {
            if !br.skip_bits(12) {
                return false;
            }
            let Some(level_idx) = br.read_bits(5) else {
                return false;
            };
            if level_idx > 7 && !br.skip_bits(1) {
                return false;
            }
            if decoder_model_info_present_flag != 0 {
                let Some(dm_present) = br.read_bits(1) else {
                    return false;
                };
                if dm_present != 0 {
                    let n = buffer_delay_length_minus_1 + 1;
                    if !br.skip_bits(2 * n + 1) {
                        return false;
                    }
                }
            }
            if initial_display_delay_present_flag != 0 {
                let Some(idd_present) = br.read_bits(1) else {
                    return false;
                };
                if idd_present != 0 && !br.skip_bits(4) {
                    return false;
                }
            }
        }
    }

    let (Some(fw), Some(fh)) = (br.read_bits(4), br.read_bits(4)) else {
        return false;
    };
    if !br.skip_bits((fw as usize + 1) + (fh as usize + 1)) {
        return false;
    }

    if reduced_still_picture_header == 0 {
        let Some(frame_id_present) = br.read_bits(1) else {
            return false;
        };
        if frame_id_present != 0 && !br.skip_bits(7) {
            return false;
        }
    }

    if !br.skip_bits(3) {
        return false;
    }

    if reduced_still_picture_header == 0 {
        if !br.skip_bits(4) {
            return false;
        }
        let Some(enable_order_hint) = br.read_bits(1) else {
            return false;
        };
        if enable_order_hint != 0 && !br.skip_bits(2) {
            return false;
        }
        let Some(seq_choose_sc) = br.read_bits(1) else {
            return false;
        };
        let seq_force_sc = if seq_choose_sc != 0 {
            2
        } else {
            let Some(v) = br.read_bits(1) else {
                return false;
            };
            v
        };
        if seq_force_sc > 0 {
            let Some(seq_choose_int_mv) = br.read_bits(1) else {
                return false;
            };
            if seq_choose_int_mv == 0 && !br.skip_bits(1) {
                return false;
            }
        }
        if enable_order_hint != 0 && !br.skip_bits(3) {
            return false;
        }
    }

    // enable_superres (1) + enable_cdef (1) + enable_restoration (1) + color_config::high_bitdepth (1)
    br.skip_bits(4)
}

/// Compute exact VFR sample durations in 90,000 Hz ticks with RLE compression for `stts`.
///
/// Uses cumulative timestamp conversion from `pts[0]` to avoid long-term rounding drift
/// across thousands of frames, clamping each sample delta to `[1, 5 * 90_000]`.
fn compute_video_stts(samples: &[PreparedVideoSample], fps: u32) -> (Vec<(u32, u32)>, u64) {
    let nominal_dur = (VIDEO_TIMESCALE / fps.max(1)).max(1);
    let mut entries: Vec<(u32, u32)> = Vec::new();
    let mut total_dur: u64 = 0;

    let base_pts = samples[0].pts;
    let mut prev_end_90k: i64 = 0;

    for i in 0..samples.len() {
        let dur = if i + 1 < samples.len() {
            let rel_ticks = samples[i + 1].pts.saturating_sub(base_pts);
            let target_next_90k = ticks_to_90k(rel_ticks);
            let raw_delta = target_next_90k.saturating_sub(prev_end_90k);
            let clamped = raw_delta.clamp(1, MAX_VFR_FRAME_TICKS);
            prev_end_90k = prev_end_90k.saturating_add(clamped);
            clamped as u32
        } else {
            nominal_dur
        };

        total_dur += u64::from(dur);
        if let Some(last) = entries.last_mut()
            && last.1 == dur
        {
            last.0 += 1;
            continue;
        }
        entries.push((1, dur));
    }

    (entries, total_dur)
}

#[inline]
fn ticks_to_90k(ticks_100ns: i64) -> i64 {
    let num = i128::from(ticks_100ns) * i128::from(MOVIE_TIMESCALE);
    let half = i128::from(SECOND) / 2;
    let rounded = if num >= 0 {
        (num + half) / i128::from(SECOND)
    } else {
        (num - half) / i128::from(SECOND)
    };
    rounded as i64
}

#[inline]
fn audio_samples_to_movie_ticks(samples: u64) -> u64 {
    ((u128::from(samples) * u128::from(MOVIE_TIMESCALE) + u128::from(AUDIO_SAMPLE_RATE) / 2)
        / u128::from(AUDIO_SAMPLE_RATE)) as u64
}

/// Compute ISO BMFF `elst` entries and resulting `tkhd` duration (in `MOVIE_TIMESCALE`)
/// to keep an AAC-LC audio track sample-accurately aligned with `video_t0`.
fn compute_audio_edit_list(
    video_t0: i64,
    audio_t0: i64,
    total_audio_samples: u64,
) -> (Vec<ElstEntry>, u64) {
    let max_media_time = total_audio_samples.saturating_sub(1);
    if audio_t0 > video_t0 {
        let delta_100ns = audio_t0.saturating_sub(video_t0);
        let empty_movie_ticks = ticks_to_90k(delta_100ns).max(0) as u64;
        let media_time = AAC_PRIMING_SAMPLES.min(max_media_time);
        let playable_samples = total_audio_samples.saturating_sub(media_time);
        let audio_movie_dur = audio_samples_to_movie_ticks(playable_samples).max(1);
        if empty_movie_ticks > 0 {
            let entries = vec![
                ElstEntry {
                    segment_duration: empty_movie_ticks,
                    media_time: -1,
                },
                ElstEntry {
                    segment_duration: audio_movie_dur,
                    media_time: media_time as i64,
                },
            ];
            return (entries, empty_movie_ticks.saturating_add(audio_movie_dur));
        }
        return (
            vec![ElstEntry {
                segment_duration: audio_movie_dur,
                media_time: media_time as i64,
            }],
            audio_movie_dur,
        );
    }

    let lead_100ns = video_t0.saturating_sub(audio_t0);
    let lead_samples = ((i128::from(lead_100ns) * i128::from(AUDIO_SAMPLE_RATE)
        + i128::from(SECOND) / 2)
        / i128::from(SECOND)) as u64;
    let media_time = lead_samples
        .saturating_add(AAC_PRIMING_SAMPLES)
        .min(max_media_time);
    let remaining_samples = total_audio_samples.saturating_sub(media_time);
    let remaining_movie_dur = audio_samples_to_movie_ticks(remaining_samples).max(1);
    (
        vec![ElstEntry {
            segment_duration: remaining_movie_dur,
            media_time: media_time as i64,
        }],
        remaining_movie_dur,
    )
}

fn write_edts(buf: &mut Vec<u8>, entries: &[ElstEntry]) -> io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let edts_start = begin_box(buf, b"edts");
    let elst_start = begin_box(buf, b"elst");
    buf.extend_from_slice(&[1, 0, 0, 0]); // version 1 (64-bit durations/times), flags 0
    buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for entry in entries {
        buf.extend_from_slice(&entry.segment_duration.to_be_bytes());
        buf.extend_from_slice(&entry.media_time.to_be_bytes());
        buf.extend_from_slice(&1i16.to_be_bytes()); // media_rate_integer = 1
        buf.extend_from_slice(&0i16.to_be_bytes()); // media_rate_fraction = 0
    }
    end_box(buf, elst_start)?;
    end_box(buf, edts_start)
}

fn build_ftyp(codec: VideoCodec) -> io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(32);
    let start = begin_box(&mut buf, b"ftyp");
    buf.extend_from_slice(b"isom");
    buf.extend_from_slice(&512u32.to_be_bytes());
    buf.extend_from_slice(b"isom");
    buf.extend_from_slice(b"iso2");
    match codec {
        VideoCodec::H264 => buf.extend_from_slice(b"avc1"),
        VideoCodec::Hevc => buf.extend_from_slice(b"hvc1"),
        VideoCodec::Av1 => buf.extend_from_slice(b"av01"),
    }
    buf.extend_from_slice(b"mp41");
    end_box(&mut buf, start)?;
    Ok(buf)
}

fn write_mvhd(buf: &mut Vec<u8>, duration: u64, next_track_id: u32) -> io::Result<()> {
    let start = begin_box(buf, b"mvhd");
    if duration <= u64::from(u32::MAX) {
        buf.extend_from_slice(&[0, 0, 0, 0]); // version 0, flags 0
        buf.extend_from_slice(&0u32.to_be_bytes()); // creation_time
        buf.extend_from_slice(&0u32.to_be_bytes()); // modification_time
        buf.extend_from_slice(&VIDEO_TIMESCALE.to_be_bytes());
        buf.extend_from_slice(&(duration as u32).to_be_bytes());
    } else {
        buf.extend_from_slice(&[1, 0, 0, 0]); // version 1, flags 0
        buf.extend_from_slice(&0u64.to_be_bytes()); // creation_time
        buf.extend_from_slice(&0u64.to_be_bytes()); // modification_time
        buf.extend_from_slice(&VIDEO_TIMESCALE.to_be_bytes());
        buf.extend_from_slice(&duration.to_be_bytes());
    }
    buf.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate = 1.0
    buf.extend_from_slice(&0x0100u16.to_be_bytes()); // volume = 1.0
    buf.extend_from_slice(&[0u8; 10]); // reserved
    for &m in &UNITY_MATRIX {
        buf.extend_from_slice(&m.to_be_bytes());
    }
    buf.extend_from_slice(&[0u8; 24]); // pre_defined
    buf.extend_from_slice(&next_track_id.to_be_bytes());
    end_box(buf, start)
}

#[allow(clippy::too_many_arguments)]
fn write_tkhd(
    buf: &mut Vec<u8>,
    track_id: u32,
    flags: u32,
    duration: u64,
    alternate_group: u16,
    volume: u16,
    width: u32,
    height: u32,
) -> io::Result<()> {
    let start = begin_box(buf, b"tkhd");
    let flag_bytes = flags.to_be_bytes();
    if duration <= u64::from(u32::MAX) {
        buf.push(0); // version 0
        buf.extend_from_slice(&flag_bytes[1..4]);
        buf.extend_from_slice(&0u32.to_be_bytes()); // creation_time
        buf.extend_from_slice(&0u32.to_be_bytes()); // modification_time
        buf.extend_from_slice(&track_id.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes()); // reserved
        buf.extend_from_slice(&(duration as u32).to_be_bytes());
    } else {
        buf.push(1); // version 1
        buf.extend_from_slice(&flag_bytes[1..4]);
        buf.extend_from_slice(&0u64.to_be_bytes()); // creation_time
        buf.extend_from_slice(&0u64.to_be_bytes()); // modification_time
        buf.extend_from_slice(&track_id.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes()); // reserved
        buf.extend_from_slice(&duration.to_be_bytes());
    }
    buf.extend_from_slice(&[0u8; 8]); // reserved
    buf.extend_from_slice(&0u16.to_be_bytes()); // layer
    buf.extend_from_slice(&alternate_group.to_be_bytes());
    buf.extend_from_slice(&volume.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for &m in &UNITY_MATRIX {
        buf.extend_from_slice(&m.to_be_bytes());
    }
    buf.extend_from_slice(&(width << 16).to_be_bytes());
    buf.extend_from_slice(&(height << 16).to_be_bytes());
    end_box(buf, start)
}

fn write_mdhd(buf: &mut Vec<u8>, timescale: u32, duration: u64) -> io::Result<()> {
    let start = begin_box(buf, b"mdhd");
    if duration <= u64::from(u32::MAX) {
        buf.extend_from_slice(&[0, 0, 0, 0]);
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&timescale.to_be_bytes());
        buf.extend_from_slice(&(duration as u32).to_be_bytes());
    } else {
        buf.extend_from_slice(&[1, 0, 0, 0]);
        buf.extend_from_slice(&0u64.to_be_bytes());
        buf.extend_from_slice(&0u64.to_be_bytes());
        buf.extend_from_slice(&timescale.to_be_bytes());
        buf.extend_from_slice(&duration.to_be_bytes());
    }
    buf.extend_from_slice(&LANG_UND.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    end_box(buf, start)
}

fn write_hdlr(buf: &mut Vec<u8>, handler_type: &[u8; 4], name: &str) -> io::Result<()> {
    let start = begin_box(buf, b"hdlr");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    buf.extend_from_slice(handler_type);
    buf.extend_from_slice(&[0u8; 12]); // reserved
    buf.extend_from_slice(name.as_bytes());
    buf.push(0); // null-terminated UTF-8 string
    end_box(buf, start)
}

fn write_dinf(buf: &mut Vec<u8>) -> io::Result<()> {
    let dinf_start = begin_box(buf, b"dinf");
    let dref_start = begin_box(buf, b"dref");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1
    let url_start = begin_box(buf, b"url ");
    buf.extend_from_slice(&[0, 0, 0, 1]); // flags = 1 (self-contained in same file)
    end_box(buf, url_start)?;
    end_box(buf, dref_start)?;
    end_box(buf, dinf_start)
}

#[allow(clippy::too_many_arguments)]
fn write_video_trak(
    buf: &mut Vec<u8>,
    codec_cfg: &VideoCodecConfig,
    width: u32,
    height: u32,
    video_duration: u64,
    stts: &[(u32, u32)],
    sync_samples: &[u32],
    samples: &[PreparedVideoSample],
    chunk_size: usize,
    rel_offsets: &[u64],
    co64_patches: &mut Vec<(usize, u64)>,
) -> io::Result<()> {
    let trak_start = begin_box(buf, b"trak");
    write_tkhd(buf, 1, 3, video_duration, 0, 0, width, height)?;

    let mdia_start = begin_box(buf, b"mdia");
    write_mdhd(buf, VIDEO_TIMESCALE, video_duration)?;
    write_hdlr(buf, b"vide", "VideoHandler")?;

    let minf_start = begin_box(buf, b"minf");

    // vmhd (flags = 1 per ISO/IEC 14496-12 §12.1.2)
    let vmhd_start = begin_box(buf, b"vmhd");
    buf.extend_from_slice(&[0, 0, 0, 1]);
    buf.extend_from_slice(&[0u8; 8]); // graphicsmode (2) + opcolor (6)
    end_box(buf, vmhd_start)?;

    write_dinf(buf)?;

    let stbl_start = begin_box(buf, b"stbl");

    // stsd
    let stsd_start = begin_box(buf, b"stsd");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&1u32.to_be_bytes());
    let sample_tag = match codec_cfg {
        VideoCodecConfig::H264(_) => b"avc1",
        VideoCodecConfig::Hevc(_) => b"hvc1",
        VideoCodecConfig::Av1(_) => b"av01",
    };
    let entry_start = begin_box(buf, sample_tag);
    buf.extend_from_slice(&[0u8; 6]); // reserved
    buf.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    buf.extend_from_slice(&[0u8; 16]); // pre_defined + reserved + pre_defined
    buf.extend_from_slice(&(width as u16).to_be_bytes());
    buf.extend_from_slice(&(height as u16).to_be_bytes());
    buf.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
    buf.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
    buf.extend_from_slice(&0u32.to_be_bytes()); // reserved
    buf.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    let mut compressor = [0u8; 32];
    compressor[0] = 6;
    compressor[1..7].copy_from_slice(b"altf10");
    buf.extend_from_slice(&compressor);
    buf.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
    buf.extend_from_slice(&0xFFFFu16.to_be_bytes()); // pre_defined = -1

    match codec_cfg {
        VideoCodecConfig::H264(cfg) => write_avcc(buf, cfg)?,
        VideoCodecConfig::Hevc(cfg) => write_hvcc(buf, cfg)?,
        VideoCodecConfig::Av1(cfg) => write_av1c(buf, cfg)?,
    }
    write_colr_bt709(buf)?;
    end_box(buf, entry_start)?;
    end_box(buf, stsd_start)?;

    write_stts(buf, stts)?;

    if !sync_samples.is_empty() {
        write_stss(buf, sync_samples)?;
    }

    write_stsc(buf, samples.len(), chunk_size)?;
    write_stsz_video(buf, samples)?;
    write_co64(buf, rel_offsets, co64_patches)?;

    end_box(buf, stbl_start)?;
    end_box(buf, minf_start)?;
    end_box(buf, mdia_start)?;
    end_box(buf, trak_start)
}

/// Returns true if `profile_idc` carries extended chroma/bit-depth fields per
/// ITU-T H.264 §7.3.2.1.1 and ISO/IEC 14496-15 §5.3.3.1.2.
#[inline]
fn is_h264_extended_profile(profile_idc: u8) -> bool {
    matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    )
}

/// Parse `(chroma_format_idc, bit_depth_luma_minus8, bit_depth_chroma_minus8)` from an H.264 SPS
/// NAL unit (raw NAL bytes without Annex-B start code). Falls back to 4:2:0 8-bit `(1, 0, 0)` if
/// the SPS is truncated before those syntax elements.
fn parse_h264_sps_ext_fields(sps_nal: &[u8]) -> (u8, u8, u8) {
    if sps_nal.len() <= 4 {
        return (1, 0, 0);
    }
    let rbsp = nal::unescape_rbsp(&sps_nal[1..]);
    let mut br = nal::BitReader::new(&rbsp);
    // profile_idc (8) + constraint_set_flags/reserved (8) + level_idc (8)
    if !br.skip_bits(24) {
        return (1, 0, 0);
    }
    // seq_parameter_set_id
    if br.read_ue().is_none() {
        return (1, 0, 0);
    }
    let Some(chroma_format_idc) = br.read_ue() else {
        return (1, 0, 0);
    };
    if chroma_format_idc == 3 && !br.skip_bits(1) {
        // separate_colour_plane_flag
        return (3, 0, 0);
    }
    let bit_depth_luma_minus8 = br.read_ue().unwrap_or(0).min(7) as u8;
    let bit_depth_chroma_minus8 = br.read_ue().unwrap_or(0).min(7) as u8;
    (
        chroma_format_idc.min(3) as u8,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
    )
}

fn write_avcc(buf: &mut Vec<u8>, cfg: &H264Config) -> io::Result<()> {
    let start = begin_box(buf, b"avcC");
    let profile_idc = cfg.sps.get(1).copied().unwrap_or(100);
    buf.push(1); // configurationVersion
    buf.push(profile_idc); // AVCProfileIndication
    buf.push(cfg.sps.get(2).copied().unwrap_or(0)); // profile_compatibility
    buf.push(cfg.sps.get(3).copied().unwrap_or(41)); // AVCLevelIndication
    buf.push(0xFF); // 6 reserved '1' bits + lengthSizeMinusOne = 3 (4-byte length)
    buf.push(0xE1); // 3 reserved '1' bits + numOfSequenceParameterSets = 1
    buf.extend_from_slice(&(cfg.sps.len() as u16).to_be_bytes());
    buf.extend_from_slice(&cfg.sps);
    buf.push(1); // numOfPictureParameterSets = 1
    buf.extend_from_slice(&(cfg.pps.len() as u16).to_be_bytes());
    buf.extend_from_slice(&cfg.pps);
    // ISO/IEC 14496-15 §5.3.3.1.2 extended bytes for High / extended H.264 profiles.
    if is_h264_extended_profile(profile_idc) {
        let (chroma_format, bit_depth_luma_minus8, bit_depth_chroma_minus8) =
            parse_h264_sps_ext_fields(&cfg.sps);
        buf.push(0xFC | (chroma_format & 0x03)); // 6 reserved '1' bits + chroma_format
        buf.push(0xF8 | (bit_depth_luma_minus8 & 0x07)); // 5 reserved '1' bits + bit_depth_luma_minus8
        buf.push(0xF8 | (bit_depth_chroma_minus8 & 0x07)); // 5 reserved '1' bits + bit_depth_chroma_minus8
        buf.push(0x00); // numOfSequenceParameterSetExt = 0
    }
    end_box(buf, start)
}

/// Write an ISO/IEC 14496-15 §8.3.3.1.2 `hvcC` box (23-byte header + 3 NAL arrays: VPS/SPS/PPS).
fn write_hvcc(buf: &mut Vec<u8>, cfg: &HevcConfig) -> io::Result<()> {
    let start = begin_box(buf, b"hvcC");
    // Byte 0: configurationVersion = 1
    buf.push(1);
    // Byte 1: general_profile_space (2) | general_tier_flag (1) | general_profile_idc (5)
    let profile_byte = ((cfg.profile_space & 0x03) << 6)
        | (u8::from(cfg.tier_flag) << 5)
        | (cfg.profile_idc & 0x1F);
    buf.push(profile_byte);
    // Bytes 2..6: general_profile_compatibility_flags (32 bits)
    buf.extend_from_slice(&cfg.profile_compatibility_flags.to_be_bytes());
    // Bytes 6..12: general_constraint_indicator_flags (48 bits)
    let constraint_bytes = cfg.constraint_indicator_flags.to_be_bytes();
    buf.extend_from_slice(&constraint_bytes[2..8]);
    // Byte 12: general_level_idc
    buf.push(cfg.level_idc);
    // Bytes 13..15: reserved '1111' (4) | min_spatial_segmentation_idc (12) = 0
    buf.extend_from_slice(&0xF000u16.to_be_bytes());
    // Byte 15: reserved '111111' (6) | parallelismType (2) = 0
    buf.push(0xFC);
    // Byte 16: reserved '111111' (6) | chromaFormat (2)
    buf.push(0xFC | (cfg.chroma_format_idc & 0x03));
    // Byte 17: reserved '11111' (5) | bitDepthLumaMinus8 (3)
    buf.push(0xF8 | (cfg.bit_depth_luma_minus8 & 0x07));
    // Byte 18: reserved '11111' (5) | bitDepthChromaMinus8 (3)
    buf.push(0xF8 | (cfg.bit_depth_chroma_minus8 & 0x07));
    // Bytes 19..21: avgFrameRate = 0 (unspecified / VFR)
    buf.extend_from_slice(&0u16.to_be_bytes());
    // Byte 21: constantFrameRate(2)=0 | numTemporalLayers(3)=1 | temporalIdNested(1)=1 | lengthSizeMinusOne(2)=3
    buf.push(0x0F);
    // Byte 22: numOfArrays = 3 (VPS, SPS, PPS)
    buf.push(3);

    // Array 0: VPS (type 32), array_completeness = 1
    write_hvcc_nal_array(buf, 32, &cfg.vps);
    // Array 1: SPS (type 33), array_completeness = 1
    write_hvcc_nal_array(buf, 33, &cfg.sps);
    // Array 2: PPS (type 34), array_completeness = 1
    write_hvcc_nal_array(buf, 34, &cfg.pps);

    end_box(buf, start)
}

fn write_hvcc_nal_array(buf: &mut Vec<u8>, nal_type: u8, nalu: &[u8]) {
    buf.push(0x80 | (nal_type & 0x3F)); // array_completeness = 1, reserved = 0
    buf.extend_from_slice(&1u16.to_be_bytes()); // numNalus = 1
    buf.extend_from_slice(&(nalu.len() as u16).to_be_bytes());
    buf.extend_from_slice(nalu);
}

/// Write an AV1 ISO BMFF §2.3.3 `av1C` box (4-byte configuration header + Sequence Header OBU).
fn write_av1c(buf: &mut Vec<u8>, cfg: &Av1Config) -> io::Result<()> {
    let start = begin_box(buf, b"av1C");
    // Byte 0: marker (1) = 1 | version (7) = 1
    buf.push(0x81);
    // Byte 1: seq_profile (3) | seq_level_idx_0 (5)
    buf.push(((cfg.seq_profile & 0x07) << 5) | (cfg.seq_level_idx_0 & 0x1F));
    // Byte 2: seq_tier_0(1) | high_bitdepth(1) | twelve_bit(1) | monochrome(1)
    //         | chroma_subsampling_x(1) | chroma_subsampling_y(1) | chroma_sample_position(2)
    let flags_byte = (u8::from(cfg.seq_tier_0) << 7)
        | (u8::from(cfg.high_bitdepth) << 6)
        | (u8::from(cfg.twelve_bit) << 5)
        | (u8::from(cfg.monochrome) << 4)
        | (u8::from(cfg.chroma_subsampling_x) << 3)
        | (u8::from(cfg.chroma_subsampling_y) << 2)
        | (cfg.chroma_sample_position & 0x03);
    buf.push(flags_byte);
    // Byte 3: reserved(3)=0 | initial_presentation_delay_present(1)=0 | reserved(4)=0
    buf.push(0x00);
    // configOBUs: Sequence Header OBU
    buf.extend_from_slice(&cfg.seq_header_obu);
    end_box(buf, start)
}

/// Write an ISO/IEC 14496-12 §12.1.5 `colr` (`nclx`) box signalling BT.709 limited (TV) range
/// (19 bytes total), matching `ID3D11VideoProcessor`'s BT.709 studio-range output.
fn write_colr_bt709(buf: &mut Vec<u8>) -> io::Result<()> {
    let start = begin_box(buf, b"colr");
    buf.extend_from_slice(b"nclx"); // colour_type
    buf.extend_from_slice(&1u16.to_be_bytes()); // colour_primaries = BT.709
    buf.extend_from_slice(&1u16.to_be_bytes()); // transfer_characteristics = BT.709
    buf.extend_from_slice(&1u16.to_be_bytes()); // matrix_coefficients = BT.709
    buf.push(0x00); // full_range_flag = 0 (limited / TV range 16..235)
    end_box(buf, start)
}

fn write_audio_trak(
    buf: &mut Vec<u8>,
    track_id: u32,
    track: &PreparedAudioTrack,
    tkhd_duration: u64,
    elst_entries: &[ElstEntry],
    rel_offsets: &[u64],
    co64_patches: &mut Vec<(usize, u64)>,
) -> io::Result<()> {
    let trak_start = begin_box(buf, b"trak");

    // First non-empty audio track (Track 0 Mix when present, otherwise first non-empty track):
    // enabled + in_movie (3). Remaining tracks: in_movie only (2).
    // All audio tracks share alternate_group = 1 so players play only the enabled track while NLEs import all.
    let flags = if track.enabled { 3 } else { 2 };
    write_tkhd(buf, track_id, flags, tkhd_duration, 1, 0x0100, 0, 0)?;
    write_edts(buf, elst_entries)?;

    let mdia_start = begin_box(buf, b"mdia");
    let media_duration = track.packets.len() as u64 * u64::from(AAC_FRAME_SAMPLES);
    write_mdhd(buf, AUDIO_SAMPLE_RATE, media_duration)?;
    write_hdlr(buf, b"soun", &track.name)?;

    let minf_start = begin_box(buf, b"minf");

    // smhd
    let smhd_start = begin_box(buf, b"smhd");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    buf.extend_from_slice(&[0u8; 4]); // balance (2) + reserved (2)
    end_box(buf, smhd_start)?;

    write_dinf(buf)?;

    let stbl_start = begin_box(buf, b"stbl");

    // stsd -> mp4a -> esds
    let stsd_start = begin_box(buf, b"stsd");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&1u32.to_be_bytes());

    let mp4a_start = begin_box(buf, b"mp4a");
    buf.extend_from_slice(&[0u8; 6]); // reserved
    buf.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    buf.extend_from_slice(&[0u8; 8]); // reserved
    buf.extend_from_slice(&AUDIO_CHANNELS.to_be_bytes());
    buf.extend_from_slice(&16u16.to_be_bytes()); // samplesize = 16 bits
    buf.extend_from_slice(&[0u8; 4]); // pre_defined + reserved
    buf.extend_from_slice(&(AUDIO_SAMPLE_RATE << 16).to_be_bytes());
    write_esds(buf, track_id as u16)?;
    end_box(buf, mp4a_start)?;

    end_box(buf, stsd_start)?;

    write_stts(buf, &[(track.packets.len() as u32, AAC_FRAME_SAMPLES)])?;
    write_stsc(buf, track.packets.len(), AUDIO_CHUNK_SAMPLES)?;
    write_stsz_audio(buf, &track.packets)?;
    write_co64(buf, rel_offsets, co64_patches)?;

    end_box(buf, stbl_start)?;
    end_box(buf, minf_start)?;
    end_box(buf, mdia_start)?;

    // Track display name in `udta` -> `name` for video editors.
    let udta_start = begin_box(buf, b"udta");
    let name_start = begin_box(buf, b"name");
    buf.extend_from_slice(track.name.as_bytes());
    end_box(buf, name_start)?;
    end_box(buf, udta_start)?;

    end_box(buf, trak_start)
}

/// Write `esds` box for 48 kHz stereo AAC-LC (`AudioSpecificConfig = [0x11, 0x90]`).
fn write_esds(buf: &mut Vec<u8>, es_id: u16) -> io::Result<()> {
    let start = begin_box(buf, b"esds");
    buf.extend_from_slice(&[0, 0, 0, 0]); // version + flags

    // ES_Descriptor (tag 0x03, payload len = 25)
    buf.push(0x03);
    buf.push(25);
    buf.extend_from_slice(&es_id.to_be_bytes());
    buf.push(0x00); // flags

    // DecoderConfigDescriptor (tag 0x04, payload len = 17)
    buf.push(0x04);
    buf.push(17);
    buf.push(0x40); // objectTypeIndication: MPEG-4 Audio (ISO/IEC 14496-3)
    buf.push(0x15); // streamType: Audio (5 << 2) | 1
    buf.extend_from_slice(&[0x00, 0x18, 0x00]); // bufferSizeDB = 6144
    buf.extend_from_slice(&AUDIO_BITRATE.to_be_bytes()); // maxBitrate
    buf.extend_from_slice(&AUDIO_BITRATE.to_be_bytes()); // avgBitrate

    // DecoderSpecificInfo (tag 0x05, payload len = 2): AAC-LC, 48 kHz, stereo
    buf.push(0x05);
    buf.push(2);
    buf.extend_from_slice(&[0x11, 0x90]);

    // SLConfigDescriptor (tag 0x06, payload len = 1): predefined MP4 = 2
    buf.push(0x06);
    buf.push(1);
    buf.push(0x02);

    end_box(buf, start)
}

fn write_stts(buf: &mut Vec<u8>, entries: &[(u32, u32)]) -> io::Result<()> {
    let start = begin_box(buf, b"stts");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(count, delta) in entries {
        buf.extend_from_slice(&count.to_be_bytes());
        buf.extend_from_slice(&delta.to_be_bytes());
    }
    end_box(buf, start)
}

fn write_stss(buf: &mut Vec<u8>, sync_samples: &[u32]) -> io::Result<()> {
    let start = begin_box(buf, b"stss");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&(sync_samples.len() as u32).to_be_bytes());
    for &idx in sync_samples {
        buf.extend_from_slice(&idx.to_be_bytes());
    }
    end_box(buf, start)
}

fn write_stsc(buf: &mut Vec<u8>, total_samples: usize, chunk_size: usize) -> io::Result<()> {
    let start = begin_box(buf, b"stsc");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    if total_samples == 0 {
        buf.extend_from_slice(&0u32.to_be_bytes());
    } else if total_samples <= chunk_size {
        buf.extend_from_slice(&1u32.to_be_bytes());
        buf.extend_from_slice(&1u32.to_be_bytes()); // first_chunk
        buf.extend_from_slice(&(total_samples as u32).to_be_bytes());
        buf.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    } else {
        let full_chunks = total_samples / chunk_size;
        let rem = total_samples % chunk_size;
        if rem == 0 {
            buf.extend_from_slice(&1u32.to_be_bytes());
            buf.extend_from_slice(&1u32.to_be_bytes());
            buf.extend_from_slice(&(chunk_size as u32).to_be_bytes());
            buf.extend_from_slice(&1u32.to_be_bytes());
        } else {
            buf.extend_from_slice(&2u32.to_be_bytes());
            // Full chunks
            buf.extend_from_slice(&1u32.to_be_bytes());
            buf.extend_from_slice(&(chunk_size as u32).to_be_bytes());
            buf.extend_from_slice(&1u32.to_be_bytes());
            // Final partial chunk
            buf.extend_from_slice(&((full_chunks + 1) as u32).to_be_bytes());
            buf.extend_from_slice(&(rem as u32).to_be_bytes());
            buf.extend_from_slice(&1u32.to_be_bytes());
        }
    }
    end_box(buf, start)
}

fn write_stsz_video(buf: &mut Vec<u8>, samples: &[PreparedVideoSample]) -> io::Result<()> {
    let start = begin_box(buf, b"stsz");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&0u32.to_be_bytes()); // sample_size = 0 (variable)
    buf.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        buf.extend_from_slice(&s.mp4_len.to_be_bytes());
    }
    end_box(buf, start)
}

fn write_stsz_audio(buf: &mut Vec<u8>, packets: &[PacketRef]) -> io::Result<()> {
    let start = begin_box(buf, b"stsz");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&(packets.len() as u32).to_be_bytes());
    for pkt in packets {
        buf.extend_from_slice(&pkt.len.to_be_bytes());
    }
    end_box(buf, start)
}

fn write_co64(
    buf: &mut Vec<u8>,
    rel_offsets: &[u64],
    co64_patches: &mut Vec<(usize, u64)>,
) -> io::Result<()> {
    let start = begin_box(buf, b"co64");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&(rel_offsets.len() as u32).to_be_bytes());
    for &rel_off in rel_offsets {
        let patch_pos = buf.len();
        buf.extend_from_slice(&0u64.to_be_bytes()); // patched once moov size is finalized
        co64_patches.push((patch_pos, rel_off));
    }
    end_box(buf, start)
}

#[inline]
fn begin_box(buf: &mut Vec<u8>, tag: &[u8; 4]) -> usize {
    let start = buf.len();
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(tag);
    start
}

#[inline]
fn end_box(buf: &mut [u8], start: usize) -> io::Result<()> {
    let size = buf
        .len()
        .checked_sub(start)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "MP4 box size out of u32 range"))?;
    buf[start..start + 4].copy_from_slice(&size.to_be_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::RingBuffer;
    use crate::types::{Clip, EncodedPacket, VideoFormat};

    #[derive(Debug)]
    struct Mp4Box<'a> {
        tag: [u8; 4],
        file_offset: usize,
        header_len: usize,
        payload: &'a [u8],
    }

    fn parse_boxes(data: &[u8], base_offset: usize) -> Vec<Mp4Box<'_>> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < data.len() {
            assert!(pos + 8 <= data.len(), "truncated box header at {pos}");
            let size32 = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            let tag: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
            let (total_size, header_len) = if size32 == 1 {
                assert!(pos + 16 <= data.len());
                let size64 =
                    u64::from_be_bytes(data[pos + 8..pos + 16].try_into().unwrap()) as usize;
                (size64, 16)
            } else {
                (size32, 8)
            };
            assert!(
                total_size >= header_len && pos + total_size <= data.len(),
                "invalid box {:?} size {} at {}",
                std::str::from_utf8(&tag),
                total_size,
                pos
            );
            out.push(Mp4Box {
                tag,
                file_offset: base_offset + pos,
                header_len,
                payload: &data[pos + header_len..pos + total_size],
            });
            pos += total_size;
        }
        assert_eq!(
            pos,
            data.len(),
            "box sizes must sum exactly to container length"
        );
        out
    }

    fn find_box<'a>(boxes: &'a [Mp4Box<'a>], tag: &[u8; 4]) -> &'a Mp4Box<'a> {
        boxes
            .iter()
            .find(|b| &b.tag == tag)
            .unwrap_or_else(|| panic!("missing box {:?}", std::str::from_utf8(tag)))
    }

    fn assert_bt709_colr(sample_entry_children: &[Mp4Box<'_>]) {
        assert!(
            sample_entry_children.len() >= 2,
            "sample entry must contain codec config box and colr box"
        );
        assert_eq!(
            &sample_entry_children[1].tag, b"colr",
            "colr box must immediately follow codec config box"
        );
        let colr = find_box(sample_entry_children, b"colr");
        assert_eq!(colr.header_len + colr.payload.len(), 19);
        assert_eq!(
            colr.payload,
            &[
                b'n', b'c', b'l', b'x', // colour_type = nclx
                0x00, 0x01, // colour_primaries = 1 (BT.709)
                0x00, 0x01, // transfer_characteristics = 1 (BT.709)
                0x00, 0x01, // matrix_coefficients = 1 (BT.709)
                0x00, // full_range_flag = 0 (limited / TV range)
            ]
        );
    }

    #[test]
    fn mux_h264_vfr_extracts_sps_pps_from_keyframe_and_writes_faststart() {
        let sps = vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9];
        let pps = vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
        let idr = vec![0x65, 0x88, 0x84, 0x21, 0xA0];
        let pframe = vec![0x41, 0x9A, 0x24, 0x6C];

        // Frame 0 carries SPS + PPS + IDR (extradata intentionally left empty to test auto-scan).
        let mut f0 = Vec::new();
        for nal in [&sps, &pps, &idr] {
            f0.extend_from_slice(&[0, 0, 0, 1]);
            f0.extend_from_slice(nal);
        }
        let mut f1 = vec![0, 0, 0, 1];
        f1.extend_from_slice(&pframe);
        let mut f2 = vec![0, 0, 1];
        f2.extend_from_slice(&idr);

        // VFR timestamps: 0ms -> 16.667ms (60fps) -> 2016.667ms (2.0s idle hold!)
        let clip = ClipSnapshot::from_clip(Clip {
            format: VideoFormat {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps: 60,
                ten_bit: false,
                extradata: Vec::new(),
            },
            video: vec![
                EncodedPacket {
                    pts: 0,
                    is_keyframe: true,
                    data: f0,
                },
                EncodedPacket {
                    pts: SECOND / 60,
                    is_keyframe: false,
                    data: f1,
                },
                EncodedPacket {
                    pts: SECOND / 60 + 2 * SECOND,
                    is_keyframe: true,
                    data: f2,
                },
            ],
            audio: Vec::new(),
            audio_names: Vec::new(),
        });

        let mut mp4 = Vec::new();
        mux_clip_to_writer(&clip, &mut mp4).expect("H.264 mux should succeed");

        let top = parse_boxes(&mp4, 0);
        assert_eq!(top.len(), 3);
        assert_eq!(&top[0].tag, b"ftyp");
        assert_eq!(&top[1].tag, b"moov");
        assert_eq!(&top[2].tag, b"mdat");

        // Verify ftyp compatible brands include avc1.
        assert_eq!(&top[0].payload[0..4], b"isom");
        assert!(top[0].payload.windows(4).any(|w| w == b"avc1"));

        let moov_children = parse_boxes(top[1].payload, top[1].file_offset + top[1].header_len);
        let trak = find_box(&moov_children, b"trak");
        let trak_children = parse_boxes(trak.payload, trak.file_offset + trak.header_len);
        let mdia = find_box(&trak_children, b"mdia");
        let mdia_children = parse_boxes(mdia.payload, mdia.file_offset + mdia.header_len);
        let minf = find_box(&mdia_children, b"minf");
        let minf_children = parse_boxes(minf.payload, minf.file_offset + minf.header_len);
        let stbl = find_box(&minf_children, b"stbl");
        let stbl_children = parse_boxes(stbl.payload, stbl.file_offset + stbl.header_len);

        // Verify avc1 -> avcC contains exact SPS and PPS.
        let stsd = find_box(&stbl_children, b"stsd");
        let stsd_entries = parse_boxes(&stsd.payload[8..], stsd.file_offset + stsd.header_len + 8);
        let avc1 = find_box(&stsd_entries, b"avc1");
        let avc1_children =
            parse_boxes(&avc1.payload[78..], avc1.file_offset + avc1.header_len + 78);
        let avcc = find_box(&avc1_children, b"avcC");
        assert_eq!(avcc.payload[0], 1); // version
        assert_eq!(avcc.payload[1], sps[1]); // profile
        assert_eq!(avcc.payload[4], 0xFF); // 4-byte length prefix
        let sps_len = u16::from_be_bytes(avcc.payload[6..8].try_into().unwrap()) as usize;
        assert_eq!(&avcc.payload[8..8 + sps_len], sps.as_slice());
        assert_bt709_colr(&avc1_children);

        // Verify true VFR stts: 1500 ticks (1/60s), 180000 ticks (2.0s idle), 1500 ticks (nominal last).
        let stts = find_box(&stbl_children, b"stts");
        let entry_count = u32::from_be_bytes(stts.payload[4..8].try_into().unwrap());
        assert_eq!(entry_count, 3);
        let d0 = u32::from_be_bytes(stts.payload[12..16].try_into().unwrap());
        let d1 = u32::from_be_bytes(stts.payload[20..24].try_into().unwrap());
        let d2 = u32::from_be_bytes(stts.payload[28..32].try_into().unwrap());
        assert_eq!(d0, 1500);
        assert_eq!(d1, 180_000);
        assert_eq!(d2, 1500);

        // Verify stss has 1-based sync sample indices [1, 3].
        let stss = find_box(&stbl_children, b"stss");
        assert_eq!(u32::from_be_bytes(stss.payload[4..8].try_into().unwrap()), 2);
        assert_eq!(u32::from_be_bytes(stss.payload[8..12].try_into().unwrap()), 1);
        assert_eq!(u32::from_be_bytes(stss.payload[12..16].try_into().unwrap()), 3);

        // Verify co64 chunk offset points directly to length-prefixed IDR inside mdat.
        let co64 = find_box(&stbl_children, b"co64");
        let chunk_off = u64::from_be_bytes(co64.payload[8..16].try_into().unwrap()) as usize;
        let mdat_data_start = top[2].file_offset + top[2].header_len;
        let mdat_end = mdat_data_start + top[2].payload.len();
        assert!(chunk_off >= mdat_data_start && chunk_off < mdat_end);

        let mut expected_f0 = (idr.len() as u32).to_be_bytes().to_vec();
        expected_f0.extend_from_slice(&idr);
        assert_eq!(
            &mp4[chunk_off..chunk_off + expected_f0.len()],
            expected_f0.as_slice()
        );
    }

    #[test]
    fn mux_hevc_vfr_multitrack_audio_boxes_and_offsets() {
        let vps = vec![32 << 1, 0x01, 0x0C, 0x01, 0xFF, 0xFF];
        // Valid minimal HEVC SPS header with Main profile (1), Main tier (0), Level 4.1 (123).
        let sps = vec![
            33 << 1,
            0x01, // NAL header (type 33)
            0x01, // vps_id=0, max_sub_layers=0, nesting=1
            0x01, // profile_space=0, tier=0, profile_idc=1
            0x60,
            0x00,
            0x00,
            0x03,
            0x00, // compat flags 0x60000000 (with 0x03 emulation prevention)
            0xB0,
            0x00,
            0x00,
            0x03,
            0x00,
            0x00,
            0x03,
            0x00, // constraint flags 0xB00000000000
            123,  // level_idc = 123 (Level 4.1)
            0xA0, // short tail
        ];
        let pps = vec![34 << 1, 0x01, 0xC1, 0x72, 0xB4];
        let idr = vec![19 << 1, 0x01, 0xDE, 0xAD, 0xBE, 0xEF];
        let trail = vec![1 << 1, 0x01, 0xCA, 0xFE];

        let mut extradata = Vec::new();
        for nal in [&vps, &sps, &pps] {
            extradata.extend_from_slice(&[0, 0, 0, 1]);
            extradata.extend_from_slice(nal);
        }

        let mut v0 = vec![0, 0, 0, 1];
        v0.extend_from_slice(&idr);
        let mut v1 = vec![0, 0, 0, 1];
        v1.extend_from_slice(&trail);

        let aac_mix = vec![0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C];
        let aac_sys = vec![0x21, 0x10, 0x04, 0x11, 0x22, 0x33];
        let aac_mic = vec![0x21, 0x10, 0x04, 0x44, 0x55, 0x66];

        let clip = ClipSnapshot::from_clip(Clip {
            format: VideoFormat {
                codec: VideoCodec::Hevc,
                width: 2560,
                height: 1440,
                fps: 60,
                ten_bit: false,
                extradata,
            },
            video: vec![
                EncodedPacket {
                    pts: 0,
                    is_keyframe: true,
                    data: v0,
                },
                EncodedPacket {
                    pts: SECOND / 30, // 33.33ms VFR step
                    is_keyframe: false,
                    data: v1,
                },
            ],
            audio: vec![
                vec![
                    EncodedPacket {
                        pts: 0,
                        is_keyframe: true,
                        data: aac_mix.clone(),
                    },
                    EncodedPacket {
                        pts: 213_333,
                        is_keyframe: true,
                        data: aac_mix.clone(),
                    },
                ],
                vec![EncodedPacket {
                    pts: 0,
                    is_keyframe: true,
                    data: aac_sys.clone(),
                }],
                vec![EncodedPacket {
                    pts: 0,
                    is_keyframe: true,
                    data: aac_mic.clone(),
                }],
            ],
            audio_names: vec!["Mix".into(), "System".into(), "Microphone".into()],
        });

        let mut mp4 = Vec::new();
        mux_clip_to_writer(&clip, &mut mp4).expect("HEVC multi-track mux should succeed");

        let top = parse_boxes(&mp4, 0);
        assert_eq!(&top[0].tag, b"ftyp");
        assert_eq!(&top[1].tag, b"moov");
        assert_eq!(&top[2].tag, b"mdat");
        assert!(top[0].payload.windows(4).any(|w| w == b"hvc1"));

        let mdat_start = top[2].file_offset + top[2].header_len;
        let mdat_end = mdat_start + top[2].payload.len();

        let moov_children = parse_boxes(top[1].payload, top[1].file_offset + top[1].header_len);
        let traks: Vec<&Mp4Box<'_>> = moov_children
            .iter()
            .filter(|b| &b.tag == b"trak")
            .collect();
        // 1 video track + 3 audio tracks
        assert_eq!(traks.len(), 4);

        // Check HEVC video track `hvc1` -> `hvcC`.
        let v_children = parse_boxes(traks[0].payload, traks[0].file_offset + traks[0].header_len);
        let v_mdia = find_box(&v_children, b"mdia");
        let v_mdia_c = parse_boxes(v_mdia.payload, v_mdia.file_offset + v_mdia.header_len);
        let v_minf = find_box(&v_mdia_c, b"minf");
        let v_minf_c = parse_boxes(v_minf.payload, v_minf.file_offset + v_minf.header_len);
        let v_stbl = find_box(&v_minf_c, b"stbl");
        let v_stbl_c = parse_boxes(v_stbl.payload, v_stbl.file_offset + v_stbl.header_len);
        let v_stsd = find_box(&v_stbl_c, b"stsd");
        let v_entries = parse_boxes(
            &v_stsd.payload[8..],
            v_stsd.file_offset + v_stsd.header_len + 8,
        );
        let hvc1 = find_box(&v_entries, b"hvc1");
        let hvc1_c = parse_boxes(
            &hvc1.payload[78..],
            hvc1.file_offset + hvc1.header_len + 78,
        );
        let hvcc = find_box(&hvc1_c, b"hvcC");
        assert_eq!(hvcc.payload[0], 1); // configurationVersion
        assert_eq!(hvcc.payload[1] & 0x1F, 1); // Main profile
        assert_eq!(hvcc.payload[12], 123); // Level 4.1
        assert_eq!(hvcc.payload[21] & 0x03, 3); // 4-byte NALU length prefix
        assert_eq!(hvcc.payload[22], 3); // 3 NAL arrays (VPS, SPS, PPS)
        assert_eq!(hvcc.payload[23] & 0x3F, 32); // VPS array first
        assert_bt709_colr(&hvc1_c);

        // Check all 3 audio tracks.
        let expected_audio = [
            ("Mix", 3u32, &aac_mix),
            ("System", 2u32, &aac_sys),
            ("Microphone", 2u32, &aac_mic),
        ];
        for (i, (name, exp_flags, exp_bytes)) in expected_audio.iter().enumerate() {
            let t = traks[1 + i];
            let tc = parse_boxes(t.payload, t.file_offset + t.header_len);

            // Check tkhd flags and alternate_group == 1.
            let tkhd = find_box(&tc, b"tkhd");
            let flags = u32::from_be_bytes([0, tkhd.payload[1], tkhd.payload[2], tkhd.payload[3]]);
            assert_eq!(flags, *exp_flags, "unexpected tkhd flags for {name}");
            let alt_group = u16::from_be_bytes(tkhd.payload[34..36].try_into().unwrap());
            assert_eq!(alt_group, 1, "expected alternate_group = 1 for {name}");

            // Check udta -> name matches track name.
            let udta = find_box(&tc, b"udta");
            let udta_c = parse_boxes(udta.payload, udta.file_offset + udta.header_len);
            let name_box = find_box(&udta_c, b"name");
            assert_eq!(name_box.payload, name.as_bytes());

            // Check mp4a -> esds contains [0x11, 0x90], stts delta == 1024, co64 points to AAC payload.
            let mdia = find_box(&tc, b"mdia");
            let mdia_c = parse_boxes(mdia.payload, mdia.file_offset + mdia.header_len);
            let minf = find_box(&mdia_c, b"minf");
            let minf_c = parse_boxes(minf.payload, minf.file_offset + minf.header_len);
            let stbl = find_box(&minf_c, b"stbl");
            let stbl_c = parse_boxes(stbl.payload, stbl.file_offset + stbl.header_len);

            let stsd = find_box(&stbl_c, b"stsd");
            let entries = parse_boxes(&stsd.payload[8..], stsd.file_offset + stsd.header_len + 8);
            let mp4a = find_box(&entries, b"mp4a");
            let mp4a_c =
                parse_boxes(&mp4a.payload[28..], mp4a.file_offset + mp4a.header_len + 28);
            let esds = find_box(&mp4a_c, b"esds");
            assert!(
                esds.payload.windows(2).any(|w| w == [0x11, 0x90]),
                "esds must carry 48kHz stereo AAC-LC AudioSpecificConfig"
            );

            let stts = find_box(&stbl_c, b"stts");
            let delta = u32::from_be_bytes(stts.payload[12..16].try_into().unwrap());
            assert_eq!(delta, AAC_FRAME_SAMPLES);

            let co64 = find_box(&stbl_c, b"co64");
            let off = u64::from_be_bytes(co64.payload[8..16].try_into().unwrap()) as usize;
            assert!(off >= mdat_start && off + exp_bytes.len() <= mdat_end);
            assert_eq!(&mp4[off..off + exp_bytes.len()], exp_bytes.as_slice());
        }
    }

    #[test]
    fn mux_av1_vfr_multitrack_end_to_end_from_zero_copy_ring_snapshot() {
        // Build an AV1 Sequence Header OBU (Main profile 0, Level 4.0 = idx 8, Main tier 0,
        // 8-bit 4:2:0, reduced_still_picture_header = 0).
        // Payload bits (MSB-first):
        //   seq_profile(3)=0, still_picture(1)=0, reduced_still_picture_header(1)=0,
        //   timing_info_present(1)=0, initial_display_delay_present(1)=0,
        //   operating_points_cnt_minus_1(5)=0, operating_point_idc[0](12)=0,
        //   seq_level_idx[0](5)=8 (01000), seq_tier[0](1)=0 -> 30 bits so far
        //   frame_width_bits_minus_1(4)=10 (1010), frame_height_bits_minus_1(4)=10 (1010),
        //   max_w-1(11)=1919, max_h-1(11)=1079, frame_id_present(1)=0,
        //   sb128(1)=1, filter_intra(1)=1, intra_edge(1)=1,
        //   interintra(1)=1, masked(1)=1, warped(1)=1, dual(1)=1,
        //   order_hint(1)=0, choose_sc(1)=1, choose_int_mv(1)=1,
        //   superres(1)=0, cdef(1)=1, restoration(1)=1,
        //   color_config: high_bitdepth(1)=0, monochrome(1)=0, color_desc(1)=0,
        //   color_range(1)=0, chroma_sample_pos(2)=1 (CSP_VERTICAL), sep_uv_delta_q(1)=0
        let seq_payload: Vec<u8> = {
            let mut bits: Vec<u8> = Vec::new();
            let mut push = |val: u64, n: usize| {
                for i in (0..n).rev() {
                    bits.push(((val >> i) & 1) as u8);
                }
            };
            push(0, 3); // seq_profile = 0 (Main)
            push(0, 1); // still_picture = 0
            push(0, 1); // reduced_still_picture_header = 0
            push(0, 1); // timing_info_present = 0
            push(0, 1); // initial_display_delay_present = 0
            push(0, 5); // operating_points_cnt_minus_1 = 0
            push(0, 12); // operating_point_idc[0]
            push(8, 5); // seq_level_idx[0] = 8 (Level 4.0)
            push(0, 1); // seq_tier[0] = 0 (Main tier)
            push(10, 4); // frame_width_bits_minus_1
            push(10, 4); // frame_height_bits_minus_1
            push(1919, 11);
            push(1079, 11);
            push(0, 1); // frame_id_numbers_present_flag
            push(1, 1); // use_128x128_superblock
            push(1, 1); // enable_filter_intra
            push(1, 1); // enable_intra_edge_filter
            push(1, 1); // enable_interintra_compound
            push(1, 1); // enable_masked_compound
            push(1, 1); // enable_warped_motion
            push(1, 1); // enable_dual_filter
            push(0, 1); // enable_order_hint = 0
            push(1, 1); // seq_choose_screen_content_tools = 1
            push(1, 1); // seq_choose_integer_mv = 1
            push(0, 1); // enable_superres
            push(1, 1); // enable_cdef
            push(1, 1); // enable_restoration
            push(0, 1); // high_bitdepth = 0 (8-bit)
            push(0, 1); // monochrome = 0
            push(0, 1); // color_description_present = 0
            push(0, 1); // color_range = 0
            push(1, 2); // chroma_sample_position = 1 (VERTICAL)
            push(0, 1); // separate_uv_delta_q = 0
            push(1, 1); // trailing bit
            while !bits.len().is_multiple_of(8) {
                bits.push(0);
            }
            bits.as_chunks::<8>()
                .0
                .iter()
                .map(|c| c.iter().fold(0u8, |acc, &b| (acc << 1) | b))
                .collect()
        };

        // OBU_TEMPORAL_DELIMITER (type 2, has_size=1, size=0)
        let td_obu = [0x12u8, 0x00];
        // OBU_SEQUENCE_HEADER (type 1, has_size=1)
        let mut seq_obu = vec![0x0Au8, seq_payload.len() as u8];
        seq_obu.extend_from_slice(&seq_payload);
        // OBU_FRAME keyframe (type 6, has_size=1, show_existing_frame=0, frame_type=0)
        let kf_obu = [0x32u8, 0x04, 0x00, 0xDE, 0xAD, 0xBE];
        // OBU_FRAME inter frame (type 6, has_size=1, show_existing_frame=0, frame_type=1)
        let inter_obu = [0x32u8, 0x03, 0x20, 0xCA, 0xFE];

        let mut frame0 = Vec::new();
        frame0.extend_from_slice(&td_obu);
        frame0.extend_from_slice(&seq_obu);
        frame0.extend_from_slice(&kf_obu);

        let mut frame1 = Vec::new();
        frame1.extend_from_slice(&td_obu);
        frame1.extend_from_slice(&inter_obu);

        let mut frame2 = Vec::new();
        frame2.extend_from_slice(&td_obu);
        frame2.extend_from_slice(&kf_obu);

        let aac_mix = [0x21u8, 0x10, 0x04, 0xAA, 0xBB, 0xCC];
        let aac_mic = [0x21u8, 0x10, 0x04, 0x11, 0x22, 0x33];

        // Feed through RingBuffer -> zero-copy ClipSnapshot -> mux_clip_to_writer.
        let mut ring = RingBuffer::new(30, 64 * 1024 * 1024);
        ring.reconfigure(30, 64 * 1024 * 1024, vec!["Mix".into(), "Microphone".into()]);
        // Leave extradata empty to verify auto-extraction of AV1 Sequence Header OBU from keyframe!
        ring.set_format(VideoFormat {
            codec: VideoCodec::Av1,
            width: 1920,
            height: 1080,
            fps: 60,
            ten_bit: false,
            extradata: Vec::new(),
        });
        ring.push_video_slice(0, true, &frame0);
        ring.push_video_slice(SECOND / 60, false, &frame1);
        ring.push_video_slice(SECOND / 60 + SECOND, true, &frame2); // 1.0s VFR idle hold
        ring.push_audio_slice(0, 0, true, &aac_mix);
        ring.push_audio_slice(1, 0, true, &aac_mic);

        let snap = ring.snapshot(30).expect("AV1 snapshot");
        let mut mp4 = Vec::new();
        mux_clip_to_writer(&snap, &mut mp4).expect("AV1 multi-track mux should succeed");

        let top = parse_boxes(&mp4, 0);
        assert_eq!(top.len(), 3);
        assert_eq!(&top[0].tag, b"ftyp");
        assert_eq!(&top[1].tag, b"moov");
        assert_eq!(&top[2].tag, b"mdat");

        // Verify ftyp compatible brands include av01.
        assert_eq!(&top[0].payload[0..4], b"isom");
        assert!(top[0].payload.windows(4).any(|w| w == b"av01"));

        let mdat_start = top[2].file_offset + top[2].header_len;
        let mdat_end = mdat_start + top[2].payload.len();

        let moov_children = parse_boxes(top[1].payload, top[1].file_offset + top[1].header_len);
        let traks: Vec<&Mp4Box<'_>> = moov_children
            .iter()
            .filter(|b| &b.tag == b"trak")
            .collect();
        assert_eq!(traks.len(), 3); // 1 AV1 video + 2 audio tracks

        // Inspect AV1 video track: av01 -> av1C, stts, stss, co64, mdat.
        let v_children = parse_boxes(traks[0].payload, traks[0].file_offset + traks[0].header_len);
        let v_mdia = find_box(&v_children, b"mdia");
        let v_mdia_c = parse_boxes(v_mdia.payload, v_mdia.file_offset + v_mdia.header_len);
        let v_minf = find_box(&v_mdia_c, b"minf");
        let v_minf_c = parse_boxes(v_minf.payload, v_minf.file_offset + v_minf.header_len);
        let v_stbl = find_box(&v_minf_c, b"stbl");
        let v_stbl_c = parse_boxes(v_stbl.payload, v_stbl.file_offset + v_stbl.header_len);

        let stsd = find_box(&v_stbl_c, b"stsd");
        let entries = parse_boxes(&stsd.payload[8..], stsd.file_offset + stsd.header_len + 8);
        let av01 = find_box(&entries, b"av01");
        let av01_c = parse_boxes(&av01.payload[78..], av01.file_offset + av01.header_len + 78);
        let av1c = find_box(&av01_c, b"av1C");

        assert_eq!(av1c.payload[0], 0x81); // marker=1, version=1
        assert_eq!(av1c.payload[1], 8); // seq_profile=0, seq_level_idx_0=8
        // tier=0, high_bd=0, twelve=0, mono=0, sub_x=1, sub_y=1, csp=1 -> 0b0000_1101 = 0x0D
        assert_eq!(av1c.payload[2], 0x0D);
        assert_eq!(av1c.payload[3], 0x00); // initial_presentation_delay_present=0
        assert_eq!(&av1c.payload[4..], seq_obu.as_slice());
        assert_bt709_colr(&av01_c);

        // Verify true VFR stts: 1500 ticks (1/60s), 90000 ticks (1.0s idle), 1500 ticks (nominal last).
        let stts = find_box(&v_stbl_c, b"stts");
        assert_eq!(u32::from_be_bytes(stts.payload[4..8].try_into().unwrap()), 3);
        assert_eq!(u32::from_be_bytes(stts.payload[12..16].try_into().unwrap()), 1500);
        assert_eq!(u32::from_be_bytes(stts.payload[20..24].try_into().unwrap()), 90_000);
        assert_eq!(u32::from_be_bytes(stts.payload[28..32].try_into().unwrap()), 1500);

        // Verify stss has sync samples [1, 3].
        let stss = find_box(&v_stbl_c, b"stss");
        assert_eq!(u32::from_be_bytes(stss.payload[4..8].try_into().unwrap()), 2);
        assert_eq!(u32::from_be_bytes(stss.payload[8..12].try_into().unwrap()), 1);
        assert_eq!(u32::from_be_bytes(stss.payload[12..16].try_into().unwrap()), 3);

        // Verify co64 points to stripped AV1 OBUs (no TD OBU!) inside mdat.
        let co64 = find_box(&v_stbl_c, b"co64");
        let off = u64::from_be_bytes(co64.payload[8..16].try_into().unwrap()) as usize;
        let mut expected_video_mdat = Vec::new();
        expected_video_mdat.extend_from_slice(&seq_obu);
        expected_video_mdat.extend_from_slice(&kf_obu);
        expected_video_mdat.extend_from_slice(&inter_obu);
        expected_video_mdat.extend_from_slice(&kf_obu);
        assert!(off >= mdat_start && off + expected_video_mdat.len() <= mdat_end);
        assert_eq!(
            &mp4[off..off + expected_video_mdat.len()],
            expected_video_mdat.as_slice()
        );

        // Verify both audio tracks' co64 offsets point to their exact AAC payloads.
        for (idx, exp_audio) in [&aac_mix, &aac_mic].iter().enumerate() {
            let tc = parse_boxes(
                traks[1 + idx].payload,
                traks[1 + idx].file_offset + traks[1 + idx].header_len,
            );
            let mdia = find_box(&tc, b"mdia");
            let mdia_c = parse_boxes(mdia.payload, mdia.file_offset + mdia.header_len);
            let minf = find_box(&mdia_c, b"minf");
            let minf_c = parse_boxes(minf.payload, minf.file_offset + minf.header_len);
            let stbl = find_box(&minf_c, b"stbl");
            let stbl_c = parse_boxes(stbl.payload, stbl.file_offset + stbl.header_len);
            let a_co64 = find_box(&stbl_c, b"co64");
            let a_off = u64::from_be_bytes(a_co64.payload[8..16].try_into().unwrap()) as usize;
            assert!(a_off >= mdat_start && a_off + exp_audio.len() <= mdat_end);
            assert_eq!(&mp4[a_off..a_off + exp_audio.len()], exp_audio.as_slice());
        }
    }

    #[test]
    fn ten_bit_fallback_applies_to_truncated_hevc_and_av1_headers() {
        // 1. HEVC with truncated SPS + ten_bit = true -> hvcC falls back to 10-bit (minus8 = 2).
        let vps = vec![32 << 1, 0x01, 0x0C, 0x01, 0xFF, 0xFF];
        let truncated_sps = vec![
            33 << 1,
            0x01,
            0x01,
            0x02, // Main 10 profile_idc = 2
            0x20,
            0x00,
            0x00,
            0x03,
            0x00,
            0xB0,
            0x00,
            0x00,
            0x03,
            0x00,
            0x00,
            0x03,
            0x00,
            123, // level_idc = 123, truncated before bit_depth_*
        ];
        let pps = vec![34 << 1, 0x01, 0xC1, 0x72, 0xB4];
        let idr = vec![19 << 1, 0x01, 0xDE, 0xAD, 0xBE, 0xEF];

        let mut hevc_extra = Vec::new();
        for nal in [&vps, &truncated_sps, &pps] {
            hevc_extra.extend_from_slice(&[0, 0, 0, 1]);
            hevc_extra.extend_from_slice(nal);
        }
        let mut hevc_v0 = vec![0, 0, 0, 1];
        hevc_v0.extend_from_slice(&idr);

        let hevc_clip = ClipSnapshot::from_clip(Clip {
            format: VideoFormat {
                codec: VideoCodec::Hevc,
                width: 1920,
                height: 1080,
                fps: 60,
                ten_bit: true,
                extradata: hevc_extra,
            },
            video: vec![EncodedPacket {
                pts: 0,
                is_keyframe: true,
                data: hevc_v0,
            }],
            audio: Vec::new(),
            audio_names: Vec::new(),
        });

        let mut mp4 = Vec::new();
        mux_clip_to_writer(&hevc_clip, &mut mp4).expect("10-bit HEVC mux should succeed");
        let top = parse_boxes(&mp4, 0);
        let moov_c = parse_boxes(top[1].payload, top[1].file_offset + top[1].header_len);
        let trak = find_box(&moov_c, b"trak");
        let trak_c = parse_boxes(trak.payload, trak.file_offset + trak.header_len);
        let mdia = find_box(&trak_c, b"mdia");
        let mdia_c = parse_boxes(mdia.payload, mdia.file_offset + mdia.header_len);
        let minf = find_box(&mdia_c, b"minf");
        let minf_c = parse_boxes(minf.payload, minf.file_offset + minf.header_len);
        let stbl = find_box(&minf_c, b"stbl");
        let stbl_c = parse_boxes(stbl.payload, stbl.file_offset + stbl.header_len);
        let stsd = find_box(&stbl_c, b"stsd");
        let entries = parse_boxes(&stsd.payload[8..], stsd.file_offset + stsd.header_len + 8);
        let hvc1 = find_box(&entries, b"hvc1");
        let hvc1_c = parse_boxes(&hvc1.payload[78..], hvc1.file_offset + hvc1.header_len + 78);
        let hvcc = find_box(&hvc1_c, b"hvcC");
        assert_eq!(hvcc.payload[17] & 0x07, 2); // bit_depth_luma_minus8 = 2 (10-bit)
        assert_eq!(hvcc.payload[18] & 0x07, 2); // bit_depth_chroma_minus8 = 2 (10-bit)
        assert_bt709_colr(&hvc1_c);

        // 2. AV1 with truncated Sequence Header OBU + ten_bit = true -> av1C sets high_bitdepth = true.
        let truncated_seq_obu = [0x0Au8, 0x02, 0x00, 0x00]; // truncated before color_config()
        let kf_obu = [0x32u8, 0x04, 0x00, 0xDE, 0xAD, 0xBE];
        let mut av1_frame = Vec::new();
        av1_frame.extend_from_slice(&truncated_seq_obu);
        av1_frame.extend_from_slice(&kf_obu);

        let av1_clip = ClipSnapshot::from_clip(Clip {
            format: VideoFormat {
                codec: VideoCodec::Av1,
                width: 1920,
                height: 1080,
                fps: 60,
                ten_bit: true,
                extradata: Vec::new(),
            },
            video: vec![EncodedPacket {
                pts: 0,
                is_keyframe: true,
                data: av1_frame,
            }],
            audio: Vec::new(),
            audio_names: Vec::new(),
        });

        let mut av1_mp4 = Vec::new();
        mux_clip_to_writer(&av1_clip, &mut av1_mp4).expect("10-bit AV1 mux should succeed");
        let top = parse_boxes(&av1_mp4, 0);
        let moov_c = parse_boxes(top[1].payload, top[1].file_offset + top[1].header_len);
        let trak = find_box(&moov_c, b"trak");
        let trak_c = parse_boxes(trak.payload, trak.file_offset + trak.header_len);
        let mdia = find_box(&trak_c, b"mdia");
        let mdia_c = parse_boxes(mdia.payload, mdia.file_offset + mdia.header_len);
        let minf = find_box(&mdia_c, b"minf");
        let minf_c = parse_boxes(minf.payload, minf.file_offset + minf.header_len);
        let stbl = find_box(&minf_c, b"stbl");
        let stbl_c = parse_boxes(stbl.payload, stbl.file_offset + stbl.header_len);
        let stsd = find_box(&stbl_c, b"stsd");
        let entries = parse_boxes(&stsd.payload[8..], stsd.file_offset + stsd.header_len + 8);
        let av01 = find_box(&entries, b"av01");
        let av01_c = parse_boxes(&av01.payload[78..], av01.file_offset + av01.header_len + 78);
        let av1c = find_box(&av01_c, b"av1C");
        assert_ne!(av1c.payload[2] & 0x40, 0, "av1C high_bitdepth must be set");
        assert_bt709_colr(&av01_c);
    }

    #[test]
    fn write_clip_mp4_atomic_writes_valid_mp4_and_leaves_no_tmp() {
        let sps = vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9];
        let pps = vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
        let idr = vec![0x65, 0x88, 0x84, 0x21, 0xA0];
        let mut f0 = Vec::new();
        for nal in [&sps, &pps, &idr] {
            f0.extend_from_slice(&[0, 0, 0, 1]);
            f0.extend_from_slice(nal);
        }

        let clip = ClipSnapshot::from_clip(Clip {
            format: VideoFormat {
                codec: VideoCodec::H264,
                width: 1280,
                height: 720,
                fps: 60,
                ten_bit: false,
                extradata: Vec::new(),
            },
            video: vec![EncodedPacket {
                pts: 0,
                is_keyframe: true,
                data: f0,
            }],
            audio: Vec::new(),
            audio_names: Vec::new(),
        });

        let unique = format!(
            "altf10_mux_atomic_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        let mp4_path = dir.join("clip_test.mp4");
        let tmp_path = dir.join("clip_test.mp4.tmp");

        write_clip_mp4(&clip, &mp4_path).expect("atomic write_clip_mp4 should succeed");

        assert!(mp4_path.exists(), "target MP4 must exist");
        assert!(!tmp_path.exists(), ".tmp file must not remain after rename");
        let dir_entries: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(dir_entries, vec![mp4_path.clone()]);

        let bytes = fs::read(&mp4_path).expect("read written MP4");
        let top = parse_boxes(&bytes, 0);
        assert_eq!(top.len(), 3);
        assert_eq!(&top[0].tag, b"ftyp");
        assert_eq!(&top[1].tag, b"moov");
        assert_eq!(&top[2].tag, b"mdat");

        // Error case: empty clip must fail and clean up its .tmp file without creating target.
        let empty_clip = ClipSnapshot::from_clip(Clip {
            format: VideoFormat {
                codec: VideoCodec::H264,
                width: 1280,
                height: 720,
                fps: 60,
                ten_bit: false,
                extradata: Vec::new(),
            },
            video: Vec::new(),
            audio: Vec::new(),
            audio_names: Vec::new(),
        });
        let fail_path = dir.join("failed_clip.mp4");
        let fail_tmp = dir.join("failed_clip.mp4.tmp");
        assert!(write_clip_mp4(&empty_clip, &fail_path).is_err());
        assert!(!fail_path.exists());
        assert!(!fail_tmp.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    fn parse_elst_v1(elst_payload: &[u8]) -> Vec<(u64, i64, i16, i16)> {
        assert!(elst_payload.len() >= 8);
        assert_eq!(elst_payload[0], 1, "expected version 1 elst");
        assert_eq!(&elst_payload[1..4], &[0, 0, 0]);
        let count = u32::from_be_bytes(elst_payload[4..8].try_into().unwrap()) as usize;
        assert_eq!(elst_payload.len(), 8 + count * 20);
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let off = 8 + i * 20;
            let seg_dur = u64::from_be_bytes(elst_payload[off..off + 8].try_into().unwrap());
            let media_time =
                i64::from_be_bytes(elst_payload[off + 8..off + 16].try_into().unwrap());
            let rate_int =
                i16::from_be_bytes(elst_payload[off + 16..off + 18].try_into().unwrap());
            let rate_frac =
                i16::from_be_bytes(elst_payload[off + 18..off + 20].try_into().unwrap());
            entries.push((seg_dur, media_time, rate_int, rate_frac));
        }
        entries
    }

    fn parse_tkhd_duration(tkhd_payload: &[u8]) -> u64 {
        if tkhd_payload[0] == 1 {
            u64::from_be_bytes(tkhd_payload[28..36].try_into().unwrap())
        } else {
            u64::from(u32::from_be_bytes(tkhd_payload[20..24].try_into().unwrap()))
        }
    }

    fn build_audio_sync_test_clip(
        video_t0: i64,
        audio_t0: i64,
        audio_packet_count: usize,
    ) -> ClipSnapshot {
        let sps = vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9];
        let pps = vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
        let idr = vec![0x65, 0x88, 0x84, 0x21, 0xA0];
        let mut f0 = Vec::new();
        for nal in [&sps, &pps, &idr] {
            f0.extend_from_slice(&[0, 0, 0, 1]);
            f0.extend_from_slice(nal);
        }
        let aac = vec![0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C];
        let aac_step_100ns =
            ((i128::from(AAC_FRAME_SAMPLES) * i128::from(SECOND)) / i128::from(AUDIO_SAMPLE_RATE))
                as i64;
        let audio_packets: Vec<EncodedPacket> = (0..audio_packet_count)
            .map(|i| EncodedPacket {
                pts: audio_t0 + (i as i64) * aac_step_100ns,
                is_keyframe: true,
                data: aac.clone(),
            })
            .collect();

        ClipSnapshot::from_clip(Clip {
            format: VideoFormat {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps: 60,
                ten_bit: false,
                extradata: Vec::new(),
            },
            video: vec![
                EncodedPacket {
                    pts: video_t0,
                    is_keyframe: true,
                    data: f0.clone(),
                },
                EncodedPacket {
                    pts: video_t0 + SECOND,
                    is_keyframe: true,
                    data: f0,
                },
            ],
            audio: vec![audio_packets],
            audio_names: vec!["Mix".to_string()],
        })
    }

    #[test]
    fn audio_elst_delayed_start_positive_offset() {
        // Audio starts 120 ms AFTER video -> 2 elst entries: empty edit + priming media edit.
        let video_t0 = 10 * SECOND;
        let audio_t0 = video_t0 + 120 * (SECOND / 1000);
        let clip = build_audio_sync_test_clip(video_t0, audio_t0, 50);

        let mut mp4 = Vec::new();
        mux_clip_to_writer(&clip, &mut mp4).expect("mux should succeed");

        let top = parse_boxes(&mp4, 0);
        let moov_c = parse_boxes(top[1].payload, top[1].file_offset + top[1].header_len);
        let traks: Vec<&Mp4Box<'_>> = moov_c.iter().filter(|b| &b.tag == b"trak").collect();
        assert_eq!(traks.len(), 2);

        let audio_c = parse_boxes(traks[1].payload, traks[1].file_offset + traks[1].header_len);
        // Verify ISO/IEC 14496-12 box order: tkhd -> edts -> mdia.
        assert_eq!(&audio_c[0].tag, b"tkhd");
        assert_eq!(&audio_c[1].tag, b"edts");
        assert_eq!(&audio_c[2].tag, b"mdia");

        let edts_c = parse_boxes(
            audio_c[1].payload,
            audio_c[1].file_offset + audio_c[1].header_len,
        );
        let elst = find_box(&edts_c, b"elst");
        let entries = parse_elst_v1(elst.payload);

        let expected_empty_ticks = 10_800u64; // 0.120s * 90_000 Hz
        let playable_samples = 50u64 * u64::from(AAC_FRAME_SAMPLES) - AAC_PRIMING_SAMPLES;
        let expected_audio_dur = audio_samples_to_movie_ticks(playable_samples);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0], (expected_empty_ticks, -1, 1, 0));
        assert_eq!(
            entries[1],
            (expected_audio_dur, AAC_PRIMING_SAMPLES as i64, 1, 0)
        );

        let tkhd_dur = parse_tkhd_duration(audio_c[0].payload);
        assert_eq!(tkhd_dur, expected_empty_ticks + expected_audio_dur);
    }

    #[test]
    fn audio_elst_leading_start_negative_offset() {
        // Audio starts 50 ms BEFORE video -> 1 elst entry skipping lead_samples + AAC_PRIMING_SAMPLES.
        let video_t0 = 10 * SECOND;
        let audio_t0 = video_t0 - 50 * (SECOND / 1000);
        let clip = build_audio_sync_test_clip(video_t0, audio_t0, 50);

        let mut mp4 = Vec::new();
        mux_clip_to_writer(&clip, &mut mp4).expect("mux should succeed");

        let top = parse_boxes(&mp4, 0);
        let moov_c = parse_boxes(top[1].payload, top[1].file_offset + top[1].header_len);
        let traks: Vec<&Mp4Box<'_>> = moov_c.iter().filter(|b| &b.tag == b"trak").collect();
        let audio_c = parse_boxes(traks[1].payload, traks[1].file_offset + traks[1].header_len);
        assert_eq!(&audio_c[0].tag, b"tkhd");
        assert_eq!(&audio_c[1].tag, b"edts");
        assert_eq!(&audio_c[2].tag, b"mdia");

        let edts_c = parse_boxes(
            audio_c[1].payload,
            audio_c[1].file_offset + audio_c[1].header_len,
        );
        let elst = find_box(&edts_c, b"elst");
        let entries = parse_elst_v1(elst.payload);

        let lead_samples = 2_400u64; // 0.050s * 48_000 Hz
        let expected_media_time = lead_samples + AAC_PRIMING_SAMPLES;
        let remaining_samples = 50u64 * u64::from(AAC_FRAME_SAMPLES) - expected_media_time;
        let expected_dur = audio_samples_to_movie_ticks(remaining_samples);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0], (expected_dur, expected_media_time as i64, 1, 0));
        assert_eq!(parse_tkhd_duration(audio_c[0].payload), expected_dur);
    }

    #[test]
    fn audio_elst_zero_offset_and_clamping() {
        // 1. Zero offset: audio_t0 == video_t0 -> 1 elst entry with media_time == AAC_PRIMING_SAMPLES.
        let video_t0 = 5 * SECOND;
        let clip = build_audio_sync_test_clip(video_t0, video_t0, 50);

        let mut mp4 = Vec::new();
        mux_clip_to_writer(&clip, &mut mp4).expect("mux should succeed");

        let top = parse_boxes(&mp4, 0);
        let moov_c = parse_boxes(top[1].payload, top[1].file_offset + top[1].header_len);
        let traks: Vec<&Mp4Box<'_>> = moov_c.iter().filter(|b| &b.tag == b"trak").collect();
        let audio_c = parse_boxes(traks[1].payload, traks[1].file_offset + traks[1].header_len);
        let edts_c = parse_boxes(
            audio_c[1].payload,
            audio_c[1].file_offset + audio_c[1].header_len,
        );
        let elst = find_box(&edts_c, b"elst");
        let entries = parse_elst_v1(elst.payload);

        let remaining_samples = 50u64 * u64::from(AAC_FRAME_SAMPLES) - AAC_PRIMING_SAMPLES;
        let expected_dur = audio_samples_to_movie_ticks(remaining_samples);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0], (expected_dur, AAC_PRIMING_SAMPLES as i64, 1, 0));
        assert_eq!(parse_tkhd_duration(audio_c[0].payload), expected_dur);

        // 2. Extreme lead exceeding total audio duration clamps media_time safely < total_samples.
        let short_clip = build_audio_sync_test_clip(10 * SECOND, 0, 2);
        let mut short_mp4 = Vec::new();
        mux_clip_to_writer(&short_clip, &mut short_mp4).expect("clamped mux should succeed");
        let top = parse_boxes(&short_mp4, 0);
        let moov_c = parse_boxes(top[1].payload, top[1].file_offset + top[1].header_len);
        let traks: Vec<&Mp4Box<'_>> = moov_c.iter().filter(|b| &b.tag == b"trak").collect();
        let audio_c = parse_boxes(traks[1].payload, traks[1].file_offset + traks[1].header_len);
        let edts_c = parse_boxes(
            audio_c[1].payload,
            audio_c[1].file_offset + audio_c[1].header_len,
        );
        let entries = parse_elst_v1(find_box(&edts_c, b"elst").payload);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].0 >= 1);
        assert_eq!(entries[0].1, (2 * u64::from(AAC_FRAME_SAMPLES) - 1) as i64);
    }

    /// Helper to encode Exp-Golomb `ue(v)` bits into an MSB-first bit buffer.
    fn push_ue(bits: &mut Vec<u8>, val: u32) {
        let code_num = val + 1;
        let num_bits = 32 - code_num.leading_zeros();
        for _ in 0..(num_bits - 1) {
            bits.push(0);
        }
        for i in (0..num_bits).rev() {
            bits.push(((code_num >> i) & 1) as u8);
        }
    }

    /// Build a minimal valid H.264 SPS NAL with the given profile and optional extended fields.
    fn build_h264_sps(
        profile_idc: u8,
        chroma_format_idc: Option<u32>,
        bit_depth_luma_minus8: u32,
        bit_depth_chroma_minus8: u32,
    ) -> Vec<u8> {
        let mut nal = vec![0x67, profile_idc, 0x00, 0x2A];
        let mut bits = Vec::new();
        push_ue(&mut bits, 0); // seq_parameter_set_id
        if let Some(cf) = chroma_format_idc {
            push_ue(&mut bits, cf);
            if cf == 3 {
                bits.push(0); // separate_colour_plane_flag
            }
            push_ue(&mut bits, bit_depth_luma_minus8);
            push_ue(&mut bits, bit_depth_chroma_minus8);
        }
        bits.push(1); // rbsp_stop_one_bit
        while !bits.len().is_multiple_of(8) {
            bits.push(0);
        }
        for chunk in bits.as_chunks::<8>().0 {
            nal.push(chunk.iter().fold(0u8, |acc, &b| (acc << 1) | b));
        }
        nal
    }

    #[test]
    fn avcc_emits_extended_bytes_for_high_profiles_and_omits_for_baseline_main() {
        let pps = vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];

        // 1. High (100), 4:2:0, 8-bit -> [0xFD, 0xF8, 0xF8, 0x00]
        let sps_high = build_h264_sps(100, Some(1), 0, 0);
        let mut buf = Vec::new();
        write_avcc(
            &mut buf,
            &H264Config {
                sps: sps_high.clone(),
                pps: pps.clone(),
            },
        )
        .unwrap();
        let boxes = parse_boxes(&buf, 0);
        let avcc = &boxes[0].payload;
        let base_len = 11 + sps_high.len() + pps.len();
        assert_eq!(avcc.len(), base_len + 4);
        assert_eq!(&avcc[base_len..], &[0xFD, 0xF8, 0xF8, 0x00]);

        // 2. High 10 (110), 4:2:0, 10-bit -> [0xFD, 0xFA, 0xFA, 0x00]
        let sps_high10 = build_h264_sps(110, Some(1), 2, 2);
        buf.clear();
        write_avcc(
            &mut buf,
            &H264Config {
                sps: sps_high10.clone(),
                pps: pps.clone(),
            },
        )
        .unwrap();
        let boxes = parse_boxes(&buf, 0);
        let avcc = &boxes[0].payload;
        let base_len = 11 + sps_high10.len() + pps.len();
        assert_eq!(avcc.len(), base_len + 4);
        assert_eq!(&avcc[base_len..], &[0xFD, 0xFA, 0xFA, 0x00]);

        // 3. High 4:2:2 (122), 4:2:2, 10-bit -> [0xFE, 0xFA, 0xFA, 0x00]
        let sps_422 = build_h264_sps(122, Some(2), 2, 2);
        buf.clear();
        write_avcc(
            &mut buf,
            &H264Config {
                sps: sps_422.clone(),
                pps: pps.clone(),
            },
        )
        .unwrap();
        let boxes = parse_boxes(&buf, 0);
        let avcc = &boxes[0].payload;
        let base_len = 11 + sps_422.len() + pps.len();
        assert_eq!(avcc.len(), base_len + 4);
        assert_eq!(&avcc[base_len..], &[0xFE, 0xFA, 0xFA, 0x00]);

        // 4. High 4:4:4 Predictive (244), 4:4:4, 10-bit luma / 8-bit chroma -> [0xFF, 0xFA, 0xF8, 0x00]
        let sps_444 = build_h264_sps(244, Some(3), 2, 0);
        buf.clear();
        write_avcc(
            &mut buf,
            &H264Config {
                sps: sps_444.clone(),
                pps: pps.clone(),
            },
        )
        .unwrap();
        let boxes = parse_boxes(&buf, 0);
        let avcc = &boxes[0].payload;
        let base_len = 11 + sps_444.len() + pps.len();
        assert_eq!(avcc.len(), base_len + 4);
        assert_eq!(&avcc[base_len..], &[0xFF, 0xFA, 0xF8, 0x00]);

        // 5. All other ISO/IEC 14496-15 extended profiles emit the 4 trailing bytes.
        for profile in [44u8, 83, 86, 118, 128, 138, 139, 134, 135] {
            let sps_ext = build_h264_sps(profile, Some(1), 0, 0);
            buf.clear();
            write_avcc(
                &mut buf,
                &H264Config {
                    sps: sps_ext.clone(),
                    pps: pps.clone(),
                },
            )
            .unwrap();
            let boxes = parse_boxes(&buf, 0);
            let avcc = &boxes[0].payload;
            let base_len = 11 + sps_ext.len() + pps.len();
            assert_eq!(
                avcc.len(),
                base_len + 4,
                "profile {profile} must include 4 extended bytes"
            );
            assert_eq!(&avcc[base_len..], &[0xFD, 0xF8, 0xF8, 0x00]);
        }

        // 6. Baseline (66), Main (77), Extended (88) must NOT emit the 4 extended bytes.
        for profile in [66u8, 77, 88] {
            let sps_std = build_h264_sps(profile, None, 0, 0);
            buf.clear();
            write_avcc(
                &mut buf,
                &H264Config {
                    sps: sps_std.clone(),
                    pps: pps.clone(),
                },
            )
            .unwrap();
            let boxes = parse_boxes(&buf, 0);
            let avcc = &boxes[0].payload;
            let base_len = 11 + sps_std.len() + pps.len();
            assert_eq!(
                avcc.len(),
                base_len,
                "profile {profile} must NOT emit extended avcC bytes"
            );
        }
    }

    #[test]
    fn end_box_checks_bounds_and_writes_size() {
        let mut buf = Vec::new();
        let start = begin_box(&mut buf, b"test");
        buf.extend_from_slice(&[1, 2, 3, 4]);
        end_box(&mut buf, start).expect("valid box size should succeed");
        assert_eq!(u32::from_be_bytes(buf[0..4].try_into().unwrap()), 12);

        // Invalid start > buf.len() returns Err instead of panicking or truncating.
        let oob_start = buf.len() + 1;
        assert!(end_box(&mut buf, oob_start).is_err());
    }

    #[test]
    fn empty_audio_track0_enables_first_non_empty_audio_track() {
        let sps = vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9];
        let pps = vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
        let idr = vec![0x65, 0x88, 0x84, 0x21, 0xA0];
        let mut f0 = Vec::new();
        for nal in [&sps, &pps, &idr] {
            f0.extend_from_slice(&[0, 0, 0, 1]);
            f0.extend_from_slice(nal);
        }
        let aac_sys = vec![0x21, 0x10, 0x04, 0x11, 0x22, 0x33];
        let aac_mic = vec![0x21, 0x10, 0x04, 0x44, 0x55, 0x66];

        // Track 0 (Mix) has 0 packets; Track 1 (System) and Track 2 (Microphone) have packets.
        let clip = ClipSnapshot::from_clip(Clip {
            format: VideoFormat {
                codec: VideoCodec::H264,
                width: 1280,
                height: 720,
                fps: 60,
                ten_bit: false,
                extradata: Vec::new(),
            },
            video: vec![EncodedPacket {
                pts: 0,
                is_keyframe: true,
                data: f0,
            }],
            audio: vec![
                Vec::new(), // Track 0 (Mix) empty!
                vec![EncodedPacket {
                    pts: 0,
                    is_keyframe: true,
                    data: aac_sys,
                }],
                vec![EncodedPacket {
                    pts: 0,
                    is_keyframe: true,
                    data: aac_mic,
                }],
            ],
            audio_names: vec!["Mix".into(), "System".into(), "Microphone".into()],
        });

        let mut mp4 = Vec::new();
        mux_clip_to_writer(&clip, &mut mp4).expect("mux with empty Track 0 should succeed");

        let top = parse_boxes(&mp4, 0);
        let moov_c = parse_boxes(top[1].payload, top[1].file_offset + top[1].header_len);
        let traks: Vec<&Mp4Box<'_>> = moov_c.iter().filter(|b| &b.tag == b"trak").collect();
        // 1 video + 2 non-empty audio tracks
        assert_eq!(traks.len(), 3);

        // First non-empty audio track ("System") must be enabled (tkhd flags = 3).
        let sys_c = parse_boxes(traks[1].payload, traks[1].file_offset + traks[1].header_len);
        let sys_tkhd = find_box(&sys_c, b"tkhd");
        let sys_flags =
            u32::from_be_bytes([0, sys_tkhd.payload[1], sys_tkhd.payload[2], sys_tkhd.payload[3]]);
        assert_eq!(sys_flags, 3, "first non-empty audio track must be enabled");

        // Second non-empty audio track ("Microphone") remains alternate (tkhd flags = 2).
        let mic_c = parse_boxes(traks[2].payload, traks[2].file_offset + traks[2].header_len);
        let mic_tkhd = find_box(&mic_c, b"tkhd");
        let mic_flags =
            u32::from_be_bytes([0, mic_tkhd.payload[1], mic_tkhd.payload[2], mic_tkhd.payload[3]]);
        assert_eq!(mic_flags, 2, "subsequent audio tracks must stay disabled/alternate");
    }

    #[test]
    fn mux_multichunk_interleaving_two_entry_stsc_and_empty_tracks0_1() {
        let sps = vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9];
        let pps = vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
        let fps = 60u32;
        let video_count = 135usize; // 2 full chunks of 60 + 1 partial chunk of 15 -> 2-entry stsc!
        let audio_count = 100usize; // 2 full chunks of 47 + 1 partial chunk of 6 -> 2-entry stsc!

        let mut video = Vec::with_capacity(video_count);
        for i in 0..video_count {
            let is_kf = i % 60 == 0;
            let mut pkt = Vec::new();
            if is_kf {
                pkt.extend_from_slice(&[0, 0, 0, 1]);
                pkt.extend_from_slice(&sps);
                pkt.extend_from_slice(&[0, 0, 0, 1]);
                pkt.extend_from_slice(&pps);
            }
            let nal_hdr = if is_kf { 0x65 } else { 0x41 };
            let tag = (i as u16).to_be_bytes();
            pkt.extend_from_slice(&[0, 0, 0, 1, nal_hdr, 0x88, tag[0], tag[1], 0xAA]);
            video.push(EncodedPacket {
                pts: (i as i64 * SECOND) / i64::from(fps),
                is_keyframe: is_kf,
                data: pkt,
            });
        }

        let aac_step_100ns =
            ((i128::from(AAC_FRAME_SAMPLES) * i128::from(SECOND)) / i128::from(AUDIO_SAMPLE_RATE))
                as i64;
        let mut audio_t2 = Vec::with_capacity(audio_count);
        for i in 0..audio_count {
            let tag = (i as u16).to_be_bytes();
            audio_t2.push(EncodedPacket {
                pts: (i as i64) * aac_step_100ns,
                is_keyframe: true,
                data: vec![0x21, 0x10, 0x04, tag[0], tag[1], 0x5A],
            });
        }

        // Tracks 0 & 1 are empty; Track 2 ("Microphone") has 100 packets and must become enabled (flags=3).
        let clip = ClipSnapshot::from_clip(Clip {
            format: VideoFormat {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps,
                ten_bit: false,
                extradata: Vec::new(),
            },
            video,
            audio: vec![Vec::new(), Vec::new(), audio_t2],
            audio_names: vec!["Mix".into(), "System".into(), "Microphone".into()],
        });

        let mut mp4 = Vec::new();
        mux_clip_to_writer(&clip, &mut mp4).expect("multi-chunk mux should succeed");

        let top = parse_boxes(&mp4, 0);
        let moov_c = parse_boxes(top[1].payload, top[1].file_offset + top[1].header_len);
        let traks: Vec<&Mp4Box<'_>> = moov_c.iter().filter(|b| &b.tag == b"trak").collect();
        assert_eq!(traks.len(), 2); // 1 video + 1 non-empty audio

        let parse_stsc_entries = |stsc_payload: &[u8]| -> Vec<(u32, u32, u32)> {
            let n = u32::from_be_bytes(stsc_payload[4..8].try_into().unwrap()) as usize;
            (0..n)
                .map(|i| {
                    let off = 8 + i * 12;
                    (
                        u32::from_be_bytes(stsc_payload[off..off + 4].try_into().unwrap()),
                        u32::from_be_bytes(stsc_payload[off + 4..off + 8].try_into().unwrap()),
                        u32::from_be_bytes(stsc_payload[off + 8..off + 12].try_into().unwrap()),
                    )
                })
                .collect()
        };
        let parse_co64_offsets = |co64_payload: &[u8]| -> Vec<usize> {
            let n = u32::from_be_bytes(co64_payload[4..8].try_into().unwrap()) as usize;
            (0..n)
                .map(|i| {
                    let off = 8 + i * 8;
                    u64::from_be_bytes(co64_payload[off..off + 8].try_into().unwrap()) as usize
                })
                .collect()
        };

        // Video stbl: 2-entry stsc [(1, 60, 1), (3, 15, 1)], 3 co64 offsets.
        let v_c = parse_boxes(traks[0].payload, traks[0].file_offset + traks[0].header_len);
        let v_mdia = find_box(&v_c, b"mdia");
        let v_mdia_c = parse_boxes(v_mdia.payload, v_mdia.file_offset + v_mdia.header_len);
        let v_minf = find_box(&v_mdia_c, b"minf");
        let v_minf_c = parse_boxes(v_minf.payload, v_minf.file_offset + v_minf.header_len);
        let v_stbl = find_box(&v_minf_c, b"stbl");
        let v_stbl_c = parse_boxes(v_stbl.payload, v_stbl.file_offset + v_stbl.header_len);
        assert_eq!(
            parse_stsc_entries(find_box(&v_stbl_c, b"stsc").payload),
            vec![(1, 60, 1), (3, 15, 1)]
        );
        let v_offsets = parse_co64_offsets(find_box(&v_stbl_c, b"co64").payload);
        assert_eq!(v_offsets.len(), 3);

        // Audio stbl: tkhd flags=3, 2-entry stsc [(1, 47, 1), (3, 6, 1)], 3 co64 offsets.
        let a_c = parse_boxes(traks[1].payload, traks[1].file_offset + traks[1].header_len);
        let a_tkhd = find_box(&a_c, b"tkhd");
        let a_flags = u32::from_be_bytes([0, a_tkhd.payload[1], a_tkhd.payload[2], a_tkhd.payload[3]]);
        assert_eq!(a_flags, 3);
        let a_mdia = find_box(&a_c, b"mdia");
        let a_mdia_c = parse_boxes(a_mdia.payload, a_mdia.file_offset + a_mdia.header_len);
        let a_minf = find_box(&a_mdia_c, b"minf");
        let a_minf_c = parse_boxes(a_minf.payload, a_minf.file_offset + a_minf.header_len);
        let a_stbl = find_box(&a_minf_c, b"stbl");
        let a_stbl_c = parse_boxes(a_stbl.payload, a_stbl.file_offset + a_stbl.header_len);
        assert_eq!(
            parse_stsc_entries(find_box(&a_stbl_c, b"stsc").payload),
            vec![(1, 47, 1), (3, 6, 1)]
        );
        let a_offsets = parse_co64_offsets(find_box(&a_stbl_c, b"co64").payload);
        assert_eq!(a_offsets.len(), 3);

        // Chunks are interleaved V0, A0, V1, A1, V2, A2 in mdat.
        assert!(v_offsets[0] < a_offsets[0]);
        assert!(a_offsets[0] < v_offsets[1]);
        assert!(v_offsets[1] < a_offsets[1]);
        assert!(a_offsets[1] < v_offsets[2]);
        assert!(v_offsets[2] < a_offsets[2]);

        // Verify sample payloads in the partial tail chunks (video chunk 2, audio chunk 2).
        let v_chunk2_sample0_off = v_offsets[2]; // sample index 120 (IDR keyframe)
        assert_eq!(
            &mp4[v_chunk2_sample0_off..v_chunk2_sample0_off + 9],
            &[0, 0, 0, 5, 0x65, 0x88, 0, 120, 0xAA]
        );
        let a_chunk2_sample0_off = a_offsets[2]; // sample index 94
        assert_eq!(
            &mp4[a_chunk2_sample0_off..a_chunk2_sample0_off + 6],
            &[0x21, 0x10, 0x04, 0, 94, 0x5A]
        );
    }

    #[test]
    fn compute_video_stts_clamps_duplicate_backward_and_oversized_deltas() {
        let dummy_pkt = PacketRef {
            pts: 0,
            is_keyframe: false,
            chunk_index: 0,
            offset: 0,
            len: 0,
        };
        let make_sample = |pts: i64| PreparedVideoSample {
            pts,
            is_keyframe: false,
            pkt: dummy_pkt,
            mp4_len: 10,
        };

        let samples = vec![
            make_sample(1_000_000),
            make_sample(1_000_000), // duplicate PTS -> raw_delta=0 -> clamped to 1
            make_sample(900_000),   // backward PTS -> raw_delta<0 -> clamped to 1
            make_sample(1_000_000 + 10 * SECOND), // 10s idle gap -> clamped to 450_000 (and leaves >450_000 catch-up for next frame)
            make_sample(1_000_000 + 10 * SECOND + SECOND / 60), // catches up remainder -> clamped to 450_000
            make_sample(1_000_000 + 10 * SECOND + 2 * (SECOND / 60)), // normal 1/60s step -> 1_500 (approx after catch-up)
        ];

        // With fps = 0, nominal_dur falls back to 90_000 (1s).
        // Note at i=4: target_next_90k = 903_000, prev_end_90k = 900_002 -> delta = 2_998.
        let (stts, total_dur) = compute_video_stts(&samples, 0);
        assert_eq!(
            stts,
            vec![
                (2, 1),
                (2, MAX_VFR_FRAME_TICKS as u32),
                (1, 2_998),
                (1, 90_000),
            ]
        );
        assert_eq!(
            total_dur,
            2 + 2 * MAX_VFR_FRAME_TICKS as u64 + 2_998 + 90_000
        );

        // With fps = 60, nominal_dur = 1500.
        let (stts60, total_dur60) = compute_video_stts(&samples, 60);
        assert_eq!(
            stts60,
            vec![
                (2, 1),
                (2, MAX_VFR_FRAME_TICKS as u32),
                (1, 2_998),
                (1, 1_500),
            ]
        );
        assert_eq!(
            total_dur60,
            2 + 2 * MAX_VFR_FRAME_TICKS as u64 + 2_998 + 1_500
        );
    }
}
