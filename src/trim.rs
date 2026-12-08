//! Lossless MP4 trimmer (zero re-encoding, pure Rust ISO BMFF).
//!
//! Parses ISO BMFF (`ftyp`/`moov`/`mdat`) metadata without loading media payloads into RAM,
//! snaps the trim start down to the nearest keyframe (`stss`), preserves codec headers (`stsd`)
//! and track metadata (`udta`/`meta`) verbatim, maintains sample-accurate A/V sync via `edts`/`elst`,
//! and streams raw sample bytes atomically into a faststart MP4 (`ftyp` -> `moov` -> `mdat`).

use std::fs::{self, File};
use std::io::{self, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const FILE_BUFFER_CAPACITY: usize = 256 * 1024;
const STREAM_COPY_BUF_SIZE: usize = 64 * 1024;
const MAX_MOOV_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FTYP_BYTES: u64 = 1024 * 1024;
const DEFAULT_VIDEO_CHUNK_SAMPLES: usize = 60;
const DEFAULT_AUDIO_CHUNK_SAMPLES: usize = 47;
const UNITY_MATRIX: [u8; 36] = [
    0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
];

/// Summary metadata extracted from an MP4 file for the trim UI.
#[derive(Clone, Debug)]
pub struct Mp4Info {
    pub duration_secs: f64,
    pub file_size_bytes: u64,
    pub video_width: u32,
    pub video_height: u32,
    pub video_samples: usize,
    pub keyframe_count: usize,
    pub audio_track_count: usize,
}

/// Result of a lossless trim export.
#[derive(Clone, Debug)]
pub struct TrimResult {
    pub output_path: PathBuf,
    pub actual_start_secs: f64,
    pub actual_end_secs: f64,
    pub output_bytes: u64,
    pub video_samples: usize,
}

/// Inspect an MP4 file (reading `moov` metadata) to retrieve duration, size, and track counts.
pub fn probe_mp4(path: &Path) -> io::Result<Mp4Info> {
    let parsed = parse_mp4_metadata(path)?;
    let video = parsed
        .tracks
        .iter()
        .find(|t| &t.handler_type == b"vide")
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "MP4 contains no video track"))?;

    let audio_track_count = parsed
        .tracks
        .iter()
        .filter(|t| &t.handler_type == b"soun")
        .count();

    let video_samples = video.sample_count;
    let keyframe_count = match &video.stss {
        Some(stss) => stss.len(),
        None => video_samples,
    };

    let (video_width, video_height) = if video.tkhd.width > 0 && video.tkhd.height > 0 {
        (video.tkhd.width, video.tkhd.height)
    } else {
        (video.stsd_width, video.stsd_height)
    };

    let video_dur_secs = if video.mdhd.timescale > 0 {
        let total_ticks: u64 = video
            .stts
            .iter()
            .map(|&(c, d)| u64::from(c).saturating_mul(u64::from(d)))
            .sum();
        let ticks = if total_ticks > 0 {
            total_ticks
        } else {
            video.mdhd.duration
        };
        ticks as f64 / video.mdhd.timescale as f64
    } else {
        0.0
    };

    let duration_secs = if parsed.mvhd.timescale > 0 && parsed.mvhd.duration > 0 {
        parsed.mvhd.duration as f64 / parsed.mvhd.timescale as f64
    } else {
        video_dur_secs
    };

    Ok(Mp4Info {
        duration_secs,
        file_size_bytes: parsed.file_size,
        video_width,
        video_height,
        video_samples,
        keyframe_count,
        audio_track_count,
    })
}

/// Estimate output file size in bytes for trimming `[start_secs, end_secs]`.
pub fn estimate_trimmed_bytes(info: &Mp4Info, start_secs: f64, end_secs: f64) -> u64 {
    if info.duration_secs <= 0.0 || end_secs <= start_secs {
        return 0;
    }
    let ratio = ((end_secs - start_secs) / info.duration_secs).clamp(0.0, 1.0);
    ((info.file_size_bytes as f64) * ratio).round() as u64
}

/// Losslessly trim `input_path` to `[start_secs, end_secs]` (snapping start down to the
/// nearest keyframe `<= start_secs`) and write atomically to `output_path`.
pub fn trim_mp4(
    input_path: &Path,
    output_path: &Path,
    start_secs: f64,
    end_secs: f64,
) -> io::Result<TrimResult> {
    if !start_secs.is_finite() || !end_secs.is_finite() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "trim timestamps must be finite numbers",
        ));
    }

    let parsed = parse_mp4_metadata(input_path)?;
    let video_idx = parsed
        .tracks
        .iter()
        .position(|t| &t.handler_type == b"vide")
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "MP4 contains no video track"))?;
    let video = &parsed.tracks[video_idx];

    if video.sample_count == 0 || video.mdhd.timescale == 0 || video.stts.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "video track contains no samples",
        ));
    }

    let (v_dts, v_durs) = expand_stts(&video.stts, video.sample_count)?;
    let v_total_ticks = *v_dts.last().unwrap_or(&0);
    if v_total_ticks == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "video track has zero duration",
        ));
    }

    let v_timescale = video.mdhd.timescale;
    let video_dur_secs = v_total_ticks as f64 / v_timescale as f64;
    let movie_dur_secs = if parsed.mvhd.timescale > 0 && parsed.mvhd.duration > 0 {
        parsed.mvhd.duration as f64 / parsed.mvhd.timescale as f64
    } else {
        video_dur_secs
    };
    let max_dur_secs = movie_dur_secs.max(video_dur_secs);

    let clamped_start = start_secs.clamp(0.0, max_dur_secs);
    let clamped_end = end_secs.clamp(0.0, max_dur_secs);
    if clamped_end <= clamped_start || clamped_start >= video_dur_secs {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid or empty trim range",
        ));
    }

    // 1. Snap start down to the latest video keyframe <= clamped_start.
    let start_ticks = ((clamped_start * v_timescale as f64) + 1e-6).floor().max(0.0) as u64;
    let v_start = find_keyframe_at_or_before(&v_dts, video.stss.as_deref(), start_ticks);
    let actual_start_ticks = v_dts[v_start];
    let actual_start_secs = actual_start_ticks as f64 / v_timescale as f64;

    // 2. Find end video sample (exclusive) covering up to clamped_end (at least 1 sample).
    let end_ticks = (clamped_end * v_timescale as f64).round().max(0.0) as u64;
    let mut v_end = v_start + 1;
    while v_end < video.sample_count && v_dts[v_end] < end_ticks {
        v_end += 1;
    }

    // Build trimmed video sample durations, clamping an overly long VFR idle hold on the last frame
    // if it extends well past `end_ticks`.
    let mut trimmed_v_durs: Vec<u32> = v_durs[v_start..v_end].to_vec();
    if let Some(last_dur) = trimmed_v_durs.last_mut() {
        let last_start = v_dts[v_end - 1];
        let last_end = last_start.saturating_add(u64::from(*last_dur));
        let vfr_hold_threshold = u64::from(v_timescale) / 5; // 200 ms
        if end_ticks > last_start
            && last_end > end_ticks
            && u64::from(*last_dur) > vfr_hold_threshold
        {
            let clamped = (end_ticks - last_start).max(1);
            *last_dur = u32::try_from(clamped).unwrap_or(u32::MAX);
        }
    }

    let trimmed_v_media_dur: u64 = trimmed_v_durs.iter().map(|&d| u64::from(d)).sum();
    let actual_end_ticks = actual_start_ticks.saturating_add(trimmed_v_media_dur);
    let actual_end_secs = actual_end_ticks as f64 / v_timescale as f64;

    let out_movie_timescale = if parsed.mvhd.timescale > 0 {
        parsed.mvhd.timescale
    } else {
        v_timescale
    };
    let trimmed_v_movie_dur = scale_ticks(trimmed_v_media_dur, v_timescale, out_movie_timescale);

    // Resolve sample file locations for video.
    let v_locations = resolve_sample_locations(video, parsed.file_size)?;
    let trimmed_v_locations = &v_locations[v_start..v_end];

    let trimmed_v_stts = rle_compress_u32(&trimmed_v_durs);
    let trimmed_v_ctts = match &video.ctts {
        Some((version, entries)) => {
            let expanded = expand_ctts(entries, video.sample_count)?;
            Some((*version, rle_compress_i64(&expanded[v_start..v_end])))
        }
        None => None,
    };
    let trimmed_v_stss = video.stss.as_ref().map(|orig_stss| {
        orig_stss
            .iter()
            .filter_map(|&s| {
                let idx0 = s.checked_sub(1)? as usize;
                if idx0 >= v_start && idx0 < v_end {
                    Some((idx0 - v_start + 1) as u32)
                } else {
                    None
                }
            })
            .collect::<Vec<u32>>()
    });

    // 3. Prepare all trimmed audio tracks with exact `edts`/`elst` A/V sync.
    let mut trimmed_audio: Vec<PreparedTrimAudio<'_>> = Vec::new();
    for track in &parsed.tracks {
        if &track.handler_type != b"soun" || track.sample_count == 0 || track.mdhd.timescale == 0 {
            continue;
        }
        let Some(prep) = prepare_trimmed_audio(
            track,
            parsed.mvhd.timescale,
            out_movie_timescale,
            actual_start_secs,
            actual_end_secs,
            trimmed_v_movie_dur,
            parsed.file_size,
        )?
        else {
            continue;
        };
        trimmed_audio.push(prep);
    }

    // 4. Plan interleaved ~1-second chunks across video and audio tracks.
    let v_chunk_size = estimate_video_chunk_size(v_timescale, &trimmed_v_durs);
    let video_chunks = build_track_chunks(trimmed_v_locations, v_chunk_size);
    let audio_chunks: Vec<Vec<ChunkSpec>> = trimmed_audio
        .iter()
        .map(|a| build_track_chunks(&a.locations, DEFAULT_AUDIO_CHUNK_SAMPLES))
        .collect();

    let max_chunks = audio_chunks
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .max(video_chunks.len());

    let mut chunk_plan: Vec<PlannedChunk> =
        Vec::with_capacity(video_chunks.len() + audio_chunks.iter().map(Vec::len).sum::<usize>());
    let mut video_rel_offsets = Vec::with_capacity(video_chunks.len());
    let mut audio_rel_offsets: Vec<Vec<u64>> = audio_chunks
        .iter()
        .map(|c| Vec::with_capacity(c.len()))
        .collect();
    let mut mdat_payload_size: u64 = 0;

    for chunk_idx in 0..max_chunks {
        if chunk_idx < video_chunks.len() {
            let spec = video_chunks[chunk_idx];
            video_rel_offsets.push(mdat_payload_size);
            mdat_payload_size = mdat_payload_size.checked_add(spec.byte_len).ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidData, "trimmed mdat size overflow")
            })?;
            chunk_plan.push(PlannedChunk {
                track: None,
                start_sample: spec.start_sample,
                end_sample: spec.end_sample,
            });
        }
        for (a_idx, chunks) in audio_chunks.iter().enumerate() {
            if chunk_idx < chunks.len() {
                let spec = chunks[chunk_idx];
                audio_rel_offsets[a_idx].push(mdat_payload_size);
                mdat_payload_size =
                    mdat_payload_size.checked_add(spec.byte_len).ok_or_else(|| {
                        io::Error::new(ErrorKind::InvalidData, "trimmed mdat size overflow")
                    })?;
                chunk_plan.push(PlannedChunk {
                    track: Some(a_idx),
                    start_sample: spec.start_sample,
                    end_sample: spec.end_sample,
                });
            }
        }
    }

    // 5. Build `ftyp` and `moov` (faststart) with patched `co64` offsets.
    let ftyp = match &parsed.raw_ftyp {
        Some(raw) => raw.clone(),
        None => build_default_ftyp(),
    };

    let mut movie_duration = trimmed_v_movie_dur;
    for a in &trimmed_audio {
        if a.tkhd_duration > movie_duration {
            movie_duration = a.tkhd_duration;
        }
    }

    let mut moov = Vec::with_capacity(4096 + (v_end - v_start) * 4);
    let mut co64_patches: Vec<(usize, u64)> = Vec::with_capacity(chunk_plan.len());

    let moov_start = begin_box(&mut moov, b"moov");
    let next_track_id = (2 + trimmed_audio.len()) as u32;
    write_mvhd(&mut moov, out_movie_timescale, movie_duration, next_track_id);

    // Video track (track_id = 1)
    let video_stsc: Vec<(u32, u32)> = video_chunks
        .iter()
        .map(|c| ((c.end_sample - c.start_sample) as u32, c.sample_desc_index))
        .collect();
    write_trimmed_video_trak(
        &mut moov,
        video,
        trimmed_v_movie_dur,
        trimmed_v_media_dur,
        &trimmed_v_stts,
        trimmed_v_ctts.as_ref(),
        trimmed_v_stss.as_deref(),
        &video_stsc,
        trimmed_v_locations,
        &video_rel_offsets,
        &mut co64_patches,
    );

    // Audio tracks (track_id = 2..)
    for (i, audio) in trimmed_audio.iter().enumerate() {
        let track_id = (2 + i) as u32;
        let audio_stsc: Vec<(u32, u32)> = audio_chunks[i]
            .iter()
            .map(|c| ((c.end_sample - c.start_sample) as u32, c.sample_desc_index))
            .collect();
        write_trimmed_audio_trak(
            &mut moov,
            track_id,
            audio,
            &audio_stsc,
            &audio_rel_offsets[i],
            &mut co64_patches,
        );
    }

    for extra_box in &parsed.moov_extra_boxes {
        moov.extend_from_slice(extra_box);
    }
    end_box(&mut moov, moov_start)?;

    let mdat_use_64bit = mdat_payload_size + 8 > u64::from(u32::MAX);
    let mdat_header_size: u64 = if mdat_use_64bit { 16 } else { 8 };
    let mdat_data_start = ftyp.len() as u64 + moov.len() as u64 + mdat_header_size;

    for (patch_pos, rel_offset) in co64_patches {
        let abs_offset = mdat_data_start + rel_offset;
        moov[patch_pos..patch_pos + 8].copy_from_slice(&abs_offset.to_be_bytes());
    }

    // 6. Atomically stream `ftyp` + `moov` + `mdat` payloads to `<output_path>.tmp`, then rename.
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let mut tmp_os = output_path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);

    let write_result = (|| -> io::Result<()> {
        let mut reader = File::open(input_path)?;
        let out_file = File::create(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(FILE_BUFFER_CAPACITY, out_file);

        writer.write_all(&ftyp)?;
        writer.write_all(&moov)?;

        if mdat_use_64bit {
            writer.write_all(&1u32.to_be_bytes())?;
            writer.write_all(b"mdat")?;
            writer.write_all(&(mdat_payload_size + 16).to_be_bytes())?;
        } else {
            writer.write_all(&((mdat_payload_size + 8) as u32).to_be_bytes())?;
            writer.write_all(b"mdat")?;
        }

        let mut copy_buf = vec![0u8; STREAM_COPY_BUF_SIZE];
        for planned in &chunk_plan {
            let locs = match planned.track {
                None => &trimmed_v_locations[planned.start_sample..planned.end_sample],
                Some(a_idx) => {
                    &trimmed_audio[a_idx].locations[planned.start_sample..planned.end_sample]
                }
            };
            copy_sample_locations(&mut reader, &mut writer, locs, &mut copy_buf)?;
        }

        writer.flush()?;
        let out_file = writer.into_inner().map_err(|e| e.into_error())?;
        out_file.sync_data()?;
        // Explicitly close both handles before rename (required on Windows, including in-place trim).
        drop(out_file);
        drop(reader);
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, output_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    let output_bytes = mdat_data_start + mdat_payload_size;
    Ok(TrimResult {
        output_path: output_path.to_path_buf(),
        actual_start_secs,
        actual_end_secs,
        output_bytes,
        video_samples: v_end - v_start,
    })
}

/// Compute a non-colliding sibling output path `<stem>_trim.mp4` (or `_trim2.mp4`, etc.).
pub fn default_trim_output_path(input_path: &Path) -> PathBuf {
    let parent = input_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let first = parent.join(format!("{stem}_trim.mp4"));
    if !first.exists() {
        return first;
    }
    for n in 2..1000u32 {
        let candidate = parent.join(format!("{stem}_trim{n}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem}_trim_out.mp4"))
}

// ============================================================================
// ISO BMFF Metadata Parsing
// ============================================================================

struct ParsedMp4 {
    file_size: u64,
    raw_ftyp: Option<Vec<u8>>,
    mvhd: ParsedMvhd,
    tracks: Vec<ParsedTrack>,
    moov_extra_boxes: Vec<Vec<u8>>,
}

struct ParsedMvhd {
    timescale: u32,
    duration: u64,
}

#[derive(Clone)]
struct ParsedTkhd {
    flags: u32,
    layer: u16,
    alternate_group: u16,
    volume: u16,
    matrix: [u8; 36],
    width: u32,
    height: u32,
}

struct ParsedMdhd {
    timescale: u32,
    duration: u64,
    language: u16,
}

#[derive(Clone, Copy, Debug)]
struct ElstEntry {
    segment_duration: u64,
    media_time: i64,
    media_rate_integer: i16,
    media_rate_fraction: i16,
}

#[derive(Clone, Copy, Debug)]
struct StscEntry {
    first_chunk: u32,
    samples_per_chunk: u32,
    sample_description_index: u32,
}

struct ParsedTrack {
    tkhd: ParsedTkhd,
    elst: Vec<ElstEntry>,
    mdhd: ParsedMdhd,
    handler_type: [u8; 4],
    raw_hdlr: Vec<u8>,
    raw_media_header: Option<Vec<u8>>, // vmhd or smhd
    raw_stsd: Vec<u8>,
    stsd_width: u32,
    stsd_height: u32,
    stts: Vec<(u32, u32)>,
    ctts: Option<(u8, Vec<(u32, i64)>)>,
    stss: Option<Vec<u32>>,
    sample_count: usize,
    fixed_sample_size: u32,
    sample_sizes: Vec<u32>,
    stsc: Vec<StscEntry>,
    chunk_offsets: Vec<u64>,
    extra_boxes: Vec<Vec<u8>>, // udta, meta, etc.
}

#[derive(Clone, Copy, Debug)]
struct SampleLocation {
    file_offset: u64,
    size: u32,
    sample_desc_index: u32,
}

struct PreparedTrimAudio<'a> {
    orig: &'a ParsedTrack,
    locations: Vec<SampleLocation>,
    stts: Vec<(u32, u32)>,
    media_duration: u64,
    tkhd_duration: u64,
    elst: Vec<ElstEntry>,
}

#[derive(Clone, Copy)]
struct ChunkSpec {
    start_sample: usize,
    end_sample: usize,
    sample_desc_index: u32,
    byte_len: u64,
}

struct PlannedChunk {
    track: Option<usize>,
    start_sample: usize,
    end_sample: usize,
}

struct BoxSlice<'a> {
    tag: [u8; 4],
    raw: &'a [u8],
    payload: &'a [u8],
}

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg.into())
}

fn read_bytes<const N: usize>(data: &[u8], off: usize, what: &str) -> io::Result<[u8; N]> {
    let end = off
        .checked_add(N)
        .ok_or_else(|| invalid_data(format!("offset overflow reading {what}")))?;
    let slice = data
        .get(off..end)
        .ok_or_else(|| invalid_data(format!("truncated {what} in MP4 box")))?;
    slice
        .try_into()
        .map_err(|_| invalid_data(format!("truncated {what} in MP4 box")))
}

fn read_u16_be(data: &[u8], off: usize) -> io::Result<u16> {
    Ok(u16::from_be_bytes(read_bytes(data, off, "u16")?))
}

fn read_i16_be(data: &[u8], off: usize) -> io::Result<i16> {
    Ok(i16::from_be_bytes(read_bytes(data, off, "i16")?))
}

fn read_u32_be(data: &[u8], off: usize) -> io::Result<u32> {
    Ok(u32::from_be_bytes(read_bytes(data, off, "u32")?))
}

fn read_i32_be(data: &[u8], off: usize) -> io::Result<i32> {
    Ok(i32::from_be_bytes(read_bytes(data, off, "i32")?))
}

fn read_u64_be(data: &[u8], off: usize) -> io::Result<u64> {
    Ok(u64::from_be_bytes(read_bytes(data, off, "u64")?))
}

fn read_i64_be(data: &[u8], off: usize) -> io::Result<i64> {
    Ok(i64::from_be_bytes(read_bytes(data, off, "i64")?))
}

fn iter_boxes(data: &[u8]) -> io::Result<Vec<BoxSlice<'_>>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if data.len() - pos < 8 {
            return Err(invalid_data("truncated MP4 box header"));
        }
        let size32 = u64::from(read_u32_be(data, pos)?);
        let tag = read_bytes::<4>(data, pos + 4, "box tag")?;
        let (total_size, header_len) = match size32 {
            0 => ((data.len() - pos) as u64, 8usize),
            1 => {
                if data.len() - pos < 16 {
                    return Err(invalid_data("truncated 64-bit MP4 box header"));
                }
                let size64 = read_u64_be(data, pos + 8)?;
                (size64, 16usize)
            }
            n => (n, 8usize),
        };
        let total_usize = usize::try_from(total_size)
            .map_err(|_| invalid_data("MP4 box size exceeds addressable memory"))?;
        if total_usize < header_len || pos.checked_add(total_usize).is_none_or(|e| e > data.len()) {
            return Err(invalid_data("MP4 box size out of bounds"));
        }
        out.push(BoxSlice {
            tag,
            raw: &data[pos..pos + total_usize],
            payload: &data[pos + header_len..pos + total_usize],
        });
        pos += total_usize;
    }
    Ok(out)
}

/// Scan top-level boxes on disk using Seek/Read without loading `mdat` into RAM.
fn parse_mp4_metadata(path: &Path) -> io::Result<ParsedMp4> {
    let mut file = File::open(path)?;
    let file_size = file.metadata()?.len();

    let mut raw_ftyp: Option<Vec<u8>> = None;
    let mut moov_payload: Option<Vec<u8>> = None;

    let mut offset: u64 = 0;
    while offset < file_size {
        if file_size - offset < 8 {
            return Err(invalid_data("truncated top-level MP4 box header"));
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut hdr = [0u8; 8];
        file.read_exact(&mut hdr)?;
        let size32 = u64::from(u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]));
        let tag: [u8; 4] = [hdr[4], hdr[5], hdr[6], hdr[7]];

        let (total_size, header_len) = match size32 {
            0 => (file_size - offset, 8u64),
            1 => {
                if file_size - offset < 16 {
                    return Err(invalid_data("truncated 64-bit top-level MP4 box header"));
                }
                let mut ext = [0u8; 8];
                file.read_exact(&mut ext)?;
                (u64::from_be_bytes(ext), 16u64)
            }
            n => (n, 8u64),
        };

        if total_size < header_len
            || offset
                .checked_add(total_size)
                .is_none_or(|end| end > file_size)
        {
            return Err(invalid_data("invalid top-level MP4 box size"));
        }

        if &tag == b"ftyp" && raw_ftyp.is_none() && total_size <= MAX_FTYP_BYTES {
            file.seek(SeekFrom::Start(offset))?;
            let mut buf = vec![0u8; total_size as usize];
            file.read_exact(&mut buf)?;
            raw_ftyp = Some(buf);
        } else if &tag == b"moov" && moov_payload.is_none() {
            let payload_len = total_size - header_len;
            if payload_len > MAX_MOOV_BYTES {
                return Err(invalid_data("moov box exceeds maximum supported size"));
            }
            let mut buf = vec![0u8; payload_len as usize];
            file.read_exact(&mut buf)?;
            moov_payload = Some(buf);
        }

        offset += total_size;
    }

    let moov_bytes = moov_payload.ok_or_else(|| invalid_data("MP4 file is missing moov box"))?;
    let moov_children = iter_boxes(&moov_bytes)?;

    let mut mvhd: Option<ParsedMvhd> = None;
    let mut tracks: Vec<ParsedTrack> = Vec::new();
    let mut moov_extra_boxes: Vec<Vec<u8>> = Vec::new();

    for b in moov_children {
        match &b.tag {
            b"mvhd" => mvhd = Some(parse_mvhd(b.payload)?),
            b"trak" => tracks.push(parse_trak(b.payload)?),
            b"udta" | b"meta" => moov_extra_boxes.push(b.raw.to_vec()),
            _ => {}
        }
    }

    let mvhd = mvhd.ok_or_else(|| invalid_data("moov is missing mvhd box"))?;
    Ok(ParsedMp4 {
        file_size,
        raw_ftyp,
        mvhd,
        tracks,
        moov_extra_boxes,
    })
}

fn parse_mvhd(payload: &[u8]) -> io::Result<ParsedMvhd> {
    let version = *payload
        .first()
        .ok_or_else(|| invalid_data("empty mvhd box"))?;
    match version {
        0 => Ok(ParsedMvhd {
            timescale: read_u32_be(payload, 12)?,
            duration: u64::from(read_u32_be(payload, 16)?),
        }),
        1 => Ok(ParsedMvhd {
            timescale: read_u32_be(payload, 20)?,
            duration: read_u64_be(payload, 24)?,
        }),
        _ => Err(invalid_data("unsupported mvhd version")),
    }
}

fn parse_tkhd(payload: &[u8]) -> io::Result<ParsedTkhd> {
    if payload.len() < 4 {
        return Err(invalid_data("truncated tkhd box"));
    }
    let version = payload[0];
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    let tail_off = match version {
        0 => 32usize,
        1 => 44usize,
        _ => return Err(invalid_data("unsupported tkhd version")),
    };
    if payload.len() < tail_off + 52 {
        return Err(invalid_data("truncated tkhd fields"));
    }
    let layer = read_u16_be(payload, tail_off)?;
    let alternate_group = read_u16_be(payload, tail_off + 2)?;
    let volume = read_u16_be(payload, tail_off + 4)?;
    let mut matrix = [0u8; 36];
    matrix.copy_from_slice(&payload[tail_off + 8..tail_off + 44]);
    let width = read_u32_be(payload, tail_off + 44)? >> 16;
    let height = read_u32_be(payload, tail_off + 48)? >> 16;

    Ok(ParsedTkhd {
        flags,
        layer,
        alternate_group,
        volume,
        matrix,
        width,
        height,
    })
}

fn parse_mdhd(payload: &[u8]) -> io::Result<ParsedMdhd> {
    let version = *payload
        .first()
        .ok_or_else(|| invalid_data("empty mdhd box"))?;
    match version {
        0 => Ok(ParsedMdhd {
            timescale: read_u32_be(payload, 12)?,
            duration: u64::from(read_u32_be(payload, 16)?),
            language: read_u16_be(payload, 20)?,
        }),
        1 => Ok(ParsedMdhd {
            timescale: read_u32_be(payload, 20)?,
            duration: read_u64_be(payload, 24)?,
            language: read_u16_be(payload, 32)?,
        }),
        _ => Err(invalid_data("unsupported mdhd version")),
    }
}

fn parse_elst(payload: &[u8]) -> io::Result<Vec<ElstEntry>> {
    if payload.len() < 8 {
        return Err(invalid_data("truncated elst box"));
    }
    let version = payload[0];
    let count = read_u32_be(payload, 4)? as usize;
    let entry_size = match version {
        0 => 12usize,
        1 => 20usize,
        _ => return Err(invalid_data("unsupported elst version")),
    };
    let needed = 8usize
        .checked_add(count.checked_mul(entry_size).ok_or_else(|| invalid_data("elst overflow"))?)
        .ok_or_else(|| invalid_data("elst overflow"))?;
    if payload.len() < needed {
        return Err(invalid_data("truncated elst entries"));
    }
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let off = 8 + i * entry_size;
        let (segment_duration, media_time, rate_off) = if version == 1 {
            (
                read_u64_be(payload, off)?,
                read_i64_be(payload, off + 8)?,
                off + 16,
            )
        } else {
            (
                u64::from(read_u32_be(payload, off)?),
                i64::from(read_i32_be(payload, off + 4)?),
                off + 8,
            )
        };
        entries.push(ElstEntry {
            segment_duration,
            media_time,
            media_rate_integer: read_i16_be(payload, rate_off)?,
            media_rate_fraction: read_i16_be(payload, rate_off + 2)?,
        });
    }
    Ok(entries)
}

fn parse_trak(payload: &[u8]) -> io::Result<ParsedTrack> {
    let children = iter_boxes(payload)?;
    let mut tkhd: Option<ParsedTkhd> = None;
    let mut elst: Vec<ElstEntry> = Vec::new();
    let mut mdia_payload: Option<&[u8]> = None;
    let mut extra_boxes: Vec<Vec<u8>> = Vec::new();

    for b in children {
        match &b.tag {
            b"tkhd" => tkhd = Some(parse_tkhd(b.payload)?),
            b"edts" => {
                for eb in iter_boxes(b.payload)? {
                    if &eb.tag == b"elst" {
                        elst = parse_elst(eb.payload)?;
                    }
                }
            }
            b"mdia" => mdia_payload = Some(b.payload),
            b"udta" | b"meta" => extra_boxes.push(b.raw.to_vec()),
            _ => {}
        }
    }

    let tkhd = tkhd.ok_or_else(|| invalid_data("trak is missing tkhd"))?;
    let mdia_payload = mdia_payload.ok_or_else(|| invalid_data("trak is missing mdia"))?;

    let mut mdhd: Option<ParsedMdhd> = None;
    let mut hdlr: Option<([u8; 4], Vec<u8>)> = None;
    let mut minf_payload: Option<&[u8]> = None;

    for b in iter_boxes(mdia_payload)? {
        match &b.tag {
            b"mdhd" => mdhd = Some(parse_mdhd(b.payload)?),
            b"hdlr" => {
                let htype = read_bytes::<4>(b.payload, 8, "hdlr handler_type")?;
                hdlr = Some((htype, b.raw.to_vec()));
            }
            b"minf" => minf_payload = Some(b.payload),
            _ => {}
        }
    }

    let mdhd = mdhd.ok_or_else(|| invalid_data("mdia is missing mdhd"))?;
    let (handler_type, raw_hdlr) = hdlr.ok_or_else(|| invalid_data("mdia is missing hdlr"))?;
    let minf_payload = minf_payload.ok_or_else(|| invalid_data("mdia is missing minf"))?;

    let mut raw_media_header: Option<Vec<u8>> = None;
    let mut stbl_payload: Option<&[u8]> = None;
    for b in iter_boxes(minf_payload)? {
        match &b.tag {
            b"vmhd" | b"smhd" | b"nmhd" | b"hmhd" => raw_media_header = Some(b.raw.to_vec()),
            b"stbl" => stbl_payload = Some(b.payload),
            _ => {}
        }
    }

    let stbl_payload = stbl_payload.ok_or_else(|| invalid_data("minf is missing stbl"))?;

    let mut raw_stsd: Option<Vec<u8>> = None;
    let mut stsd_width = 0u32;
    let mut stsd_height = 0u32;
    let mut stts: Vec<(u32, u32)> = Vec::new();
    let mut ctts: Option<(u8, Vec<(u32, i64)>)> = None;
    let mut stss: Option<Vec<u32>> = None;
    let mut sample_count = 0usize;
    let mut fixed_sample_size = 0u32;
    let mut sample_sizes: Vec<u32> = Vec::new();
    let mut stsc: Vec<StscEntry> = Vec::new();
    let mut chunk_offsets: Vec<u64> = Vec::new();

    for b in iter_boxes(stbl_payload)? {
        match &b.tag {
            b"stsd" => {
                raw_stsd = Some(b.raw.to_vec());
                if &handler_type == b"vide"
                    && b.payload.len() >= 8
                    && let Ok(entries) = iter_boxes(&b.payload[8..])
                    && let Some(first) = entries.first()
                    && first.payload.len() >= 28
                {
                    stsd_width = u32::from(read_u16_be(first.payload, 24).unwrap_or(0));
                    stsd_height = u32::from(read_u16_be(first.payload, 26).unwrap_or(0));
                }
            }
            b"stts" => stts = parse_stts(b.payload)?,
            b"ctts" => ctts = Some(parse_ctts(b.payload)?),
            b"stss" => stss = Some(parse_stss(b.payload)?),
            b"stsz" => {
                let (cnt, fixed, sizes) = parse_stsz(b.payload)?;
                sample_count = cnt;
                fixed_sample_size = fixed;
                sample_sizes = sizes;
            }
            b"stsc" => stsc = parse_stsc(b.payload)?,
            b"stco" => chunk_offsets = parse_stco(b.payload)?,
            b"co64" => chunk_offsets = parse_co64(b.payload)?,
            _ => {}
        }
    }

    let raw_stsd = raw_stsd.ok_or_else(|| invalid_data("stbl is missing stsd"))?;
    Ok(ParsedTrack {
        tkhd,
        elst,
        mdhd,
        handler_type,
        raw_hdlr,
        raw_media_header,
        raw_stsd,
        stsd_width,
        stsd_height,
        stts,
        ctts,
        stss,
        sample_count,
        fixed_sample_size,
        sample_sizes,
        stsc,
        chunk_offsets,
        extra_boxes,
    })
}

fn parse_stts(payload: &[u8]) -> io::Result<Vec<(u32, u32)>> {
    if payload.len() < 8 {
        return Err(invalid_data("truncated stts box"));
    }
    let count = read_u32_be(payload, 4)? as usize;
    let needed = 8usize
        .checked_add(count.checked_mul(8).ok_or_else(|| invalid_data("stts overflow"))?)
        .ok_or_else(|| invalid_data("stts overflow"))?;
    if payload.len() < needed {
        return Err(invalid_data("truncated stts entries"));
    }
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let off = 8 + i * 8;
        entries.push((read_u32_be(payload, off)?, read_u32_be(payload, off + 4)?));
    }
    Ok(entries)
}

fn parse_ctts(payload: &[u8]) -> io::Result<(u8, Vec<(u32, i64)>)> {
    if payload.len() < 8 {
        return Err(invalid_data("truncated ctts box"));
    }
    let version = payload[0];
    let count = read_u32_be(payload, 4)? as usize;
    let needed = 8usize
        .checked_add(count.checked_mul(8).ok_or_else(|| invalid_data("ctts overflow"))?)
        .ok_or_else(|| invalid_data("ctts overflow"))?;
    if payload.len() < needed {
        return Err(invalid_data("truncated ctts entries"));
    }
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let off = 8 + i * 8;
        let sample_count = read_u32_be(payload, off)?;
        let offset = if version == 1 {
            i64::from(read_i32_be(payload, off + 4)?)
        } else {
            i64::from(read_u32_be(payload, off + 4)?)
        };
        entries.push((sample_count, offset));
    }
    Ok((version, entries))
}

fn parse_stss(payload: &[u8]) -> io::Result<Vec<u32>> {
    if payload.len() < 8 {
        return Err(invalid_data("truncated stss box"));
    }
    let count = read_u32_be(payload, 4)? as usize;
    let needed = 8usize
        .checked_add(count.checked_mul(4).ok_or_else(|| invalid_data("stss overflow"))?)
        .ok_or_else(|| invalid_data("stss overflow"))?;
    if payload.len() < needed {
        return Err(invalid_data("truncated stss entries"));
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        out.push(read_u32_be(payload, 8 + i * 4)?);
    }
    Ok(out)
}

fn parse_stsz(payload: &[u8]) -> io::Result<(usize, u32, Vec<u32>)> {
    if payload.len() < 12 {
        return Err(invalid_data("truncated stsz box"));
    }
    let sample_size = read_u32_be(payload, 4)?;
    let sample_count = read_u32_be(payload, 8)? as usize;
    if sample_size != 0 {
        return Ok((sample_count, sample_size, Vec::new()));
    }
    let needed = 12usize
        .checked_add(
            sample_count
                .checked_mul(4)
                .ok_or_else(|| invalid_data("stsz overflow"))?,
        )
        .ok_or_else(|| invalid_data("stsz overflow"))?;
    if payload.len() < needed {
        return Err(invalid_data("truncated stsz entries"));
    }
    let mut sizes = Vec::with_capacity(sample_count);
    for i in 0..sample_count {
        sizes.push(read_u32_be(payload, 12 + i * 4)?);
    }
    Ok((sample_count, 0, sizes))
}

fn parse_stsc(payload: &[u8]) -> io::Result<Vec<StscEntry>> {
    if payload.len() < 8 {
        return Err(invalid_data("truncated stsc box"));
    }
    let count = read_u32_be(payload, 4)? as usize;
    let needed = 8usize
        .checked_add(count.checked_mul(12).ok_or_else(|| invalid_data("stsc overflow"))?)
        .ok_or_else(|| invalid_data("stsc overflow"))?;
    if payload.len() < needed {
        return Err(invalid_data("truncated stsc entries"));
    }
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let off = 8 + i * 12;
        entries.push(StscEntry {
            first_chunk: read_u32_be(payload, off)?,
            samples_per_chunk: read_u32_be(payload, off + 4)?,
            sample_description_index: read_u32_be(payload, off + 8)?,
        });
    }
    Ok(entries)
}

fn parse_stco(payload: &[u8]) -> io::Result<Vec<u64>> {
    if payload.len() < 8 {
        return Err(invalid_data("truncated stco box"));
    }
    let count = read_u32_be(payload, 4)? as usize;
    let needed = 8usize
        .checked_add(count.checked_mul(4).ok_or_else(|| invalid_data("stco overflow"))?)
        .ok_or_else(|| invalid_data("stco overflow"))?;
    if payload.len() < needed {
        return Err(invalid_data("truncated stco entries"));
    }
    let mut offsets = Vec::with_capacity(count);
    for i in 0..count {
        offsets.push(u64::from(read_u32_be(payload, 8 + i * 4)?));
    }
    Ok(offsets)
}

fn parse_co64(payload: &[u8]) -> io::Result<Vec<u64>> {
    if payload.len() < 8 {
        return Err(invalid_data("truncated co64 box"));
    }
    let count = read_u32_be(payload, 4)? as usize;
    let needed = 8usize
        .checked_add(count.checked_mul(8).ok_or_else(|| invalid_data("co64 overflow"))?)
        .ok_or_else(|| invalid_data("co64 overflow"))?;
    if payload.len() < needed {
        return Err(invalid_data("truncated co64 entries"));
    }
    let mut offsets = Vec::with_capacity(count);
    for i in 0..count {
        offsets.push(read_u64_be(payload, 8 + i * 8)?);
    }
    Ok(offsets)
}

// ============================================================================
// Timeline & Sample Resolution Helpers
// ============================================================================

/// Expand `stts` into cumulative DTS (`len == sample_count + 1`) and per-sample durations.
fn expand_stts(stts: &[(u32, u32)], sample_count: usize) -> io::Result<(Vec<u64>, Vec<u32>)> {
    let mut dts = Vec::with_capacity(sample_count + 1);
    let mut durs = Vec::with_capacity(sample_count);
    let mut cursor = 0u64;
    dts.push(0);

    for &(count, delta) in stts {
        for _ in 0..count {
            if durs.len() == sample_count {
                break;
            }
            durs.push(delta);
            cursor = cursor.saturating_add(u64::from(delta));
            dts.push(cursor);
        }
        if durs.len() == sample_count {
            break;
        }
    }

    if durs.len() < sample_count {
        let fallback_delta = stts.last().map(|&(_, d)| d).unwrap_or(1);
        while durs.len() < sample_count {
            durs.push(fallback_delta);
            cursor = cursor.saturating_add(u64::from(fallback_delta));
            dts.push(cursor);
        }
    }

    Ok((dts, durs))
}

fn expand_ctts(ctts: &[(u32, i64)], sample_count: usize) -> io::Result<Vec<i64>> {
    let mut out = Vec::with_capacity(sample_count);
    for &(count, offset) in ctts {
        for _ in 0..count {
            if out.len() == sample_count {
                break;
            }
            out.push(offset);
        }
        if out.len() == sample_count {
            break;
        }
    }
    out.resize(sample_count, 0);
    Ok(out)
}

fn rle_compress_u32(values: &[u32]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for &v in values {
        if let Some(last) = out.last_mut()
            && last.1 == v
        {
            last.0 += 1;
            continue;
        }
        out.push((1, v));
    }
    out
}

fn rle_compress_i64(values: &[i64]) -> Vec<(u32, i64)> {
    let mut out: Vec<(u32, i64)> = Vec::new();
    for &v in values {
        if let Some(last) = out.last_mut()
            && last.1 == v
        {
            last.0 += 1;
            continue;
        }
        out.push((1, v));
    }
    out
}

/// Find the 0-based video sample index of the largest keyframe whose DTS is `<= target_ticks`.
fn find_keyframe_at_or_before(dts: &[u64], stss: Option<&[u32]>, target_ticks: u64) -> usize {
    let sample_count = dts.len().saturating_sub(1);
    if sample_count == 0 {
        return 0;
    }
    match stss {
        Some(syncs) if !syncs.is_empty() => {
            let mut chosen: Option<usize> = None;
            let mut first_valid: Option<usize> = None;
            for &sync_1based in syncs {
                let Some(idx) = sync_1based.checked_sub(1).map(|i| i as usize) else {
                    continue;
                };
                if idx >= sample_count {
                    continue;
                }
                if first_valid.is_none() {
                    first_valid = Some(idx);
                }
                if dts[idx] <= target_ticks {
                    chosen = Some(idx);
                } else {
                    break;
                }
            }
            chosen.or(first_valid).unwrap_or(0)
        }
        _ => {
            // Absent `stss` means all samples are sync samples per ISO/IEC 14496-12.
            let pos = dts[..sample_count].partition_point(|&t| t <= target_ticks);
            pos.saturating_sub(1)
        }
    }
}

fn resolve_sample_locations(
    track: &ParsedTrack,
    file_size: u64,
) -> io::Result<Vec<SampleLocation>> {
    let mut locations = Vec::with_capacity(track.sample_count);
    let num_chunks = track.chunk_offsets.len();
    let mut sample_idx = 0usize;

    for (entry_i, entry) in track.stsc.iter().enumerate() {
        if entry.first_chunk == 0 {
            return Err(invalid_data("invalid 0-based first_chunk in stsc"));
        }
        let chunk_start = (entry.first_chunk - 1) as usize;
        if chunk_start >= num_chunks {
            break;
        }
        let chunk_end = if entry_i + 1 < track.stsc.len() {
            let next_first = track.stsc[entry_i + 1].first_chunk;
            if next_first == 0 {
                return Err(invalid_data("invalid 0-based first_chunk in stsc"));
            }
            ((next_first - 1) as usize).min(num_chunks)
        } else {
            num_chunks
        };

        for chunk_idx in chunk_start..chunk_end {
            let mut offset = track.chunk_offsets[chunk_idx];
            for _ in 0..entry.samples_per_chunk {
                if sample_idx >= track.sample_count {
                    break;
                }
                let size = if track.fixed_sample_size != 0 {
                    track.fixed_sample_size
                } else {
                    *track
                        .sample_sizes
                        .get(sample_idx)
                        .ok_or_else(|| invalid_data("stsz sample count mismatch"))?
                };
                if offset
                    .checked_add(u64::from(size))
                    .is_none_or(|end| end > file_size)
                {
                    return Err(invalid_data("sample byte range extends past end of MP4 file"));
                }
                locations.push(SampleLocation {
                    file_offset: offset,
                    size,
                    sample_desc_index: entry.sample_description_index.max(1),
                });
                offset += u64::from(size);
                sample_idx += 1;
            }
            if sample_idx >= track.sample_count {
                break;
            }
        }
        if sample_idx >= track.sample_count {
            break;
        }
    }

    if locations.len() != track.sample_count {
        return Err(invalid_data(format!(
            "stsc/stco resolved {} samples but stsz declared {}",
            locations.len(),
            track.sample_count
        )));
    }
    Ok(locations)
}

#[inline]
fn scale_ticks(ticks: u64, from_timescale: u32, to_timescale: u32) -> u64 {
    if from_timescale == 0 {
        return 0;
    }
    if from_timescale == to_timescale {
        return ticks;
    }
    ((u128::from(ticks) * u128::from(to_timescale) + u128::from(from_timescale) / 2)
        / u128::from(from_timescale)) as u64
}

/// Trim an audio track to `[actual_start_secs, actual_end_secs]`, respecting any input
/// `edts`/`elst` offset and emitting a new `edts`/`elst` for exact A/V sync.
fn prepare_trimmed_audio<'a>(
    track: &'a ParsedTrack,
    in_movie_timescale: u32,
    out_movie_timescale: u32,
    actual_start_secs: f64,
    actual_end_secs: f64,
    trimmed_video_movie_dur: u64,
    file_size: u64,
) -> io::Result<Option<PreparedTrimAudio<'a>>> {
    let (a_dts, a_durs) = expand_stts(&track.stts, track.sample_count)?;
    let a_total = *a_dts.last().unwrap_or(&0);
    if a_total == 0 {
        return Ok(None);
    }

    // Derive anchor (t_anchor_secs on movie timeline <-> m_anchor_samples on audio media timeline)
    // from the input track's `elst` (if present).
    let (t_anchor_secs, m_anchor_samples): (f64, u64) = if track.elst.is_empty() {
        (0.0, 0)
    } else {
        let mut empty_movie_ticks = 0u64;
        let mut found_media: Option<u64> = None;
        for entry in &track.elst {
            if entry.media_time < 0 {
                empty_movie_ticks = empty_movie_ticks.saturating_add(entry.segment_duration);
            } else {
                found_media = Some(entry.media_time as u64);
                break;
            }
        }
        let Some(media_t) = found_media else {
            return Ok(None);
        };
        let ts = if in_movie_timescale > 0 {
            in_movie_timescale
        } else {
            out_movie_timescale
        };
        (empty_movie_ticks as f64 / ts as f64, media_t)
    };

    if actual_end_secs <= t_anchor_secs {
        // Audio doesn't begin until at or after the end of the trimmed range.
        return Ok(None);
    }

    let a_timescale = track.mdhd.timescale;
    let (new_empty_movie_ticks, a_start, raw_media_time) = if actual_start_secs < t_anchor_secs {
        // Audio still begins after `actual_start_secs`: preserve remaining empty delay + priming.
        let remaining_delay_secs = t_anchor_secs - actual_start_secs;
        let empty_ticks = (remaining_delay_secs * out_movie_timescale as f64)
            .round()
            .max(0.0) as u64;
        let j_anchor = a_dts[..track.sample_count]
            .partition_point(|&t| t <= m_anchor_samples)
            .saturating_sub(1);
        // Keep 1 priming packet before `j_anchor` when available (AAC MDCT overlap).
        let start_idx = j_anchor.saturating_sub(1);
        let rel_media_time = m_anchor_samples.saturating_sub(a_dts[start_idx]);
        (empty_ticks, start_idx, rel_media_time)
    } else {
        let elapsed_secs = actual_start_secs - t_anchor_secs;
        let m_target = m_anchor_samples
            .saturating_add((elapsed_secs * a_timescale as f64).round().max(0.0) as u64);
        if m_target >= a_total {
            return Ok(None);
        }
        let j_target = a_dts[..track.sample_count]
            .partition_point(|&t| t <= m_target)
            .saturating_sub(1);
        // Keep 1 priming packet before `j_target` when available so AAC MDCT warms up cleanly.
        let start_idx = j_target.saturating_sub(1);
        let rel_media_time = m_target.saturating_sub(a_dts[start_idx]);
        (0u64, start_idx, rel_media_time)
    };

    let m_end = m_anchor_samples.saturating_add(
        ((actual_end_secs - t_anchor_secs) * a_timescale as f64)
            .ceil()
            .max(0.0) as u64,
    );
    let mut a_end = a_start + 1;
    while a_end < track.sample_count && a_dts[a_end] < m_end {
        a_end += 1;
    }

    let all_locations = resolve_sample_locations(track, file_size)?;
    let locations = all_locations[a_start..a_end].to_vec();
    let trimmed_durs = &a_durs[a_start..a_end];
    let stts = rle_compress_u32(trimmed_durs);
    let media_duration: u64 = trimmed_durs.iter().map(|&d| u64::from(d)).sum();
    if media_duration == 0 {
        return Ok(None);
    }

    let media_time = raw_media_time.min(media_duration.saturating_sub(1));
    let playable_samples = media_duration.saturating_sub(media_time);
    let mut playable_movie_dur = scale_ticks(playable_samples, a_timescale, out_movie_timescale);
    let max_movie_dur = trimmed_video_movie_dur.saturating_sub(new_empty_movie_ticks);
    if max_movie_dur > 0 && playable_movie_dur > max_movie_dur {
        playable_movie_dur = max_movie_dur;
    }
    playable_movie_dur = playable_movie_dur.max(1);

    let mut elst = Vec::with_capacity(2);
    if new_empty_movie_ticks > 0 {
        elst.push(ElstEntry {
            segment_duration: new_empty_movie_ticks,
            media_time: -1,
            media_rate_integer: 1,
            media_rate_fraction: 0,
        });
    }
    elst.push(ElstEntry {
        segment_duration: playable_movie_dur,
        media_time: media_time as i64,
        media_rate_integer: 1,
        media_rate_fraction: 0,
    });

    let tkhd_duration = new_empty_movie_ticks.saturating_add(playable_movie_dur);
    Ok(Some(PreparedTrimAudio {
        orig: track,
        locations,
        stts,
        media_duration,
        tkhd_duration,
        elst,
    }))
}

fn estimate_video_chunk_size(timescale: u32, durs: &[u32]) -> usize {
    if durs.is_empty() || timescale == 0 {
        return DEFAULT_VIDEO_CHUNK_SAMPLES;
    }
    let total_ticks: u64 = durs.iter().map(|&d| u64::from(d)).sum();
    if total_ticks == 0 {
        return DEFAULT_VIDEO_CHUNK_SAMPLES;
    }
    let avg_fps = ((durs.len() as u128 * u128::from(timescale)) / u128::from(total_ticks)) as usize;
    avg_fps.clamp(15, 240)
}

/// Group samples into chunks of up to `target_chunk_samples`, splitting if `sample_desc_index` changes.
fn build_track_chunks(locations: &[SampleLocation], target_chunk_samples: usize) -> Vec<ChunkSpec> {
    let mut chunks = Vec::new();
    let max_per_chunk = target_chunk_samples.max(1);
    let mut i = 0usize;
    while i < locations.len() {
        let desc = locations[i].sample_desc_index;
        let start = i;
        let mut byte_len = 0u64;
        while i < locations.len()
            && (i - start) < max_per_chunk
            && locations[i].sample_desc_index == desc
        {
            byte_len += u64::from(locations[i].size);
            i += 1;
        }
        chunks.push(ChunkSpec {
            start_sample: start,
            end_sample: i,
            sample_desc_index: desc,
            byte_len,
        });
    }
    chunks
}

/// Stream-copy a chunk's samples from `reader` into `writer`, coalescing contiguous byte runs
/// to minimize syscalls and never loading large payloads into RAM.
fn copy_sample_locations<W: Write>(
    reader: &mut File,
    writer: &mut W,
    locs: &[SampleLocation],
    copy_buf: &mut [u8],
) -> io::Result<()> {
    let mut i = 0usize;
    while i < locs.len() {
        if locs[i].size == 0 {
            i += 1;
            continue;
        }
        let run_start = locs[i].file_offset;
        let mut run_len = u64::from(locs[i].size);
        i += 1;
        while i < locs.len() && locs[i].file_offset == run_start + run_len {
            run_len += u64::from(locs[i].size);
            i += 1;
        }

        reader.seek(SeekFrom::Start(run_start))?;
        let mut remaining = run_len;
        while remaining > 0 {
            let to_read = (remaining as usize).min(copy_buf.len());
            reader.read_exact(&mut copy_buf[..to_read])?;
            writer.write_all(&copy_buf[..to_read])?;
            remaining -= to_read as u64;
        }
    }
    Ok(())
}

// ============================================================================
// ISO BMFF Box Writers
// ============================================================================

fn build_default_ftyp() -> Vec<u8> {
    let mut buf = Vec::with_capacity(28);
    let start = begin_box(&mut buf, b"ftyp");
    buf.extend_from_slice(b"isom");
    buf.extend_from_slice(&512u32.to_be_bytes());
    buf.extend_from_slice(b"isom");
    buf.extend_from_slice(b"mp42");
    buf.extend_from_slice(b"iso6");
    let _ = end_box(&mut buf, start);
    buf
}

fn write_mvhd(buf: &mut Vec<u8>, timescale: u32, duration: u64, next_track_id: u32) {
    let start = begin_box(buf, b"mvhd");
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
    buf.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate = 1.0
    buf.extend_from_slice(&0x0100u16.to_be_bytes()); // volume = 1.0
    buf.extend_from_slice(&[0u8; 10]); // reserved
    buf.extend_from_slice(&UNITY_MATRIX);
    buf.extend_from_slice(&[0u8; 24]); // pre_defined
    buf.extend_from_slice(&next_track_id.to_be_bytes());
    let _ = end_box(buf, start);
}

fn write_tkhd(buf: &mut Vec<u8>, track_id: u32, tkhd: &ParsedTkhd, duration: u64) {
    let start = begin_box(buf, b"tkhd");
    let flag_bytes = tkhd.flags.to_be_bytes();
    if duration <= u64::from(u32::MAX) {
        buf.push(0);
        buf.extend_from_slice(&flag_bytes[1..4]);
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&track_id.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&(duration as u32).to_be_bytes());
    } else {
        buf.push(1);
        buf.extend_from_slice(&flag_bytes[1..4]);
        buf.extend_from_slice(&0u64.to_be_bytes());
        buf.extend_from_slice(&0u64.to_be_bytes());
        buf.extend_from_slice(&track_id.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&duration.to_be_bytes());
    }
    buf.extend_from_slice(&[0u8; 8]); // reserved
    buf.extend_from_slice(&tkhd.layer.to_be_bytes());
    buf.extend_from_slice(&tkhd.alternate_group.to_be_bytes());
    buf.extend_from_slice(&tkhd.volume.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes()); // reserved
    buf.extend_from_slice(&tkhd.matrix);
    buf.extend_from_slice(&(tkhd.width << 16).to_be_bytes());
    buf.extend_from_slice(&(tkhd.height << 16).to_be_bytes());
    let _ = end_box(buf, start);
}

fn write_edts(buf: &mut Vec<u8>, entries: &[ElstEntry]) {
    if entries.is_empty() {
        return;
    }
    let edts_start = begin_box(buf, b"edts");
    let elst_start = begin_box(buf, b"elst");
    buf.extend_from_slice(&[1, 0, 0, 0]); // version 1, flags 0
    buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for entry in entries {
        buf.extend_from_slice(&entry.segment_duration.to_be_bytes());
        buf.extend_from_slice(&entry.media_time.to_be_bytes());
        buf.extend_from_slice(&entry.media_rate_integer.to_be_bytes());
        buf.extend_from_slice(&entry.media_rate_fraction.to_be_bytes());
    }
    let _ = end_box(buf, elst_start);
    let _ = end_box(buf, edts_start);
}

fn write_mdhd(buf: &mut Vec<u8>, timescale: u32, duration: u64, language: u16) {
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
    buf.extend_from_slice(&language.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    let _ = end_box(buf, start);
}

fn write_dinf(buf: &mut Vec<u8>) {
    let dinf_start = begin_box(buf, b"dinf");
    let dref_start = begin_box(buf, b"dref");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&1u32.to_be_bytes());
    let url_start = begin_box(buf, b"url ");
    buf.extend_from_slice(&[0, 0, 0, 1]);
    let _ = end_box(buf, url_start);
    let _ = end_box(buf, dref_start);
    let _ = end_box(buf, dinf_start);
}

#[allow(clippy::too_many_arguments)]
fn write_trimmed_video_trak(
    buf: &mut Vec<u8>,
    video: &ParsedTrack,
    tkhd_duration: u64,
    media_duration: u64,
    stts: &[(u32, u32)],
    ctts: Option<&(u8, Vec<(u32, i64)>)>,
    stss: Option<&[u32]>,
    stsc_chunks: &[(u32, u32)],
    locations: &[SampleLocation],
    rel_offsets: &[u64],
    co64_patches: &mut Vec<(usize, u64)>,
) {
    let trak_start = begin_box(buf, b"trak");
    write_tkhd(buf, 1, &video.tkhd, tkhd_duration);

    let mdia_start = begin_box(buf, b"mdia");
    write_mdhd(buf, video.mdhd.timescale, media_duration, video.mdhd.language);
    buf.extend_from_slice(&video.raw_hdlr);

    let minf_start = begin_box(buf, b"minf");
    if let Some(raw_vmhd) = &video.raw_media_header {
        buf.extend_from_slice(raw_vmhd);
    } else {
        let vmhd_start = begin_box(buf, b"vmhd");
        buf.extend_from_slice(&[0, 0, 0, 1]);
        buf.extend_from_slice(&[0u8; 8]);
        let _ = end_box(buf, vmhd_start);
    }
    write_dinf(buf);

    let stbl_start = begin_box(buf, b"stbl");
    buf.extend_from_slice(&video.raw_stsd);
    write_stts(buf, stts);
    if let Some((ver, entries)) = ctts
        && !entries.is_empty()
    {
        write_ctts(buf, *ver, entries);
    }
    if let Some(syncs) = stss
        && !syncs.is_empty()
    {
        write_stss(buf, syncs);
    }
    write_stsc(buf, stsc_chunks);
    write_stsz(buf, locations);
    write_co64(buf, rel_offsets, co64_patches);

    let _ = end_box(buf, stbl_start);
    let _ = end_box(buf, minf_start);
    let _ = end_box(buf, mdia_start);

    for extra in &video.extra_boxes {
        buf.extend_from_slice(extra);
    }
    let _ = end_box(buf, trak_start);
}

fn write_trimmed_audio_trak(
    buf: &mut Vec<u8>,
    track_id: u32,
    audio: &PreparedTrimAudio<'_>,
    stsc_chunks: &[(u32, u32)],
    rel_offsets: &[u64],
    co64_patches: &mut Vec<(usize, u64)>,
) {
    let trak_start = begin_box(buf, b"trak");
    write_tkhd(buf, track_id, &audio.orig.tkhd, audio.tkhd_duration);
    write_edts(buf, &audio.elst);

    let mdia_start = begin_box(buf, b"mdia");
    write_mdhd(
        buf,
        audio.orig.mdhd.timescale,
        audio.media_duration,
        audio.orig.mdhd.language,
    );
    buf.extend_from_slice(&audio.orig.raw_hdlr);

    let minf_start = begin_box(buf, b"minf");
    if let Some(raw_smhd) = &audio.orig.raw_media_header {
        buf.extend_from_slice(raw_smhd);
    } else {
        let smhd_start = begin_box(buf, b"smhd");
        buf.extend_from_slice(&[0, 0, 0, 0]);
        buf.extend_from_slice(&[0u8; 4]);
        let _ = end_box(buf, smhd_start);
    }
    write_dinf(buf);

    let stbl_start = begin_box(buf, b"stbl");
    buf.extend_from_slice(&audio.orig.raw_stsd);
    write_stts(buf, &audio.stts);
    write_stsc(buf, stsc_chunks);
    write_stsz(buf, &audio.locations);
    write_co64(buf, rel_offsets, co64_patches);

    let _ = end_box(buf, stbl_start);
    let _ = end_box(buf, minf_start);
    let _ = end_box(buf, mdia_start);

    for extra in &audio.orig.extra_boxes {
        buf.extend_from_slice(extra);
    }
    let _ = end_box(buf, trak_start);
}

fn write_stts(buf: &mut Vec<u8>, entries: &[(u32, u32)]) {
    let start = begin_box(buf, b"stts");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(count, delta) in entries {
        buf.extend_from_slice(&count.to_be_bytes());
        buf.extend_from_slice(&delta.to_be_bytes());
    }
    let _ = end_box(buf, start);
}

fn write_ctts(buf: &mut Vec<u8>, version: u8, entries: &[(u32, i64)]) {
    let use_v1 = version == 1 || entries.iter().any(|&(_, off)| off < 0);
    let start = begin_box(buf, b"ctts");
    buf.extend_from_slice(&[u8::from(use_v1), 0, 0, 0]);
    buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(count, offset) in entries {
        buf.extend_from_slice(&count.to_be_bytes());
        if use_v1 {
            buf.extend_from_slice(&(offset as i32).to_be_bytes());
        } else {
            buf.extend_from_slice(&(offset as u32).to_be_bytes());
        }
    }
    let _ = end_box(buf, start);
}

fn write_stss(buf: &mut Vec<u8>, sync_samples: &[u32]) {
    let start = begin_box(buf, b"stss");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&(sync_samples.len() as u32).to_be_bytes());
    for &idx in sync_samples {
        buf.extend_from_slice(&idx.to_be_bytes());
    }
    let _ = end_box(buf, start);
}

fn write_stsc(buf: &mut Vec<u8>, chunk_specs: &[(u32, u32)]) {
    let mut entries: Vec<(u32, u32, u32)> = Vec::new();
    let mut prev: Option<(u32, u32)> = None;
    for (idx, &(samples_per_chunk, desc_idx)) in chunk_specs.iter().enumerate() {
        if prev != Some((samples_per_chunk, desc_idx)) {
            entries.push(((idx + 1) as u32, samples_per_chunk, desc_idx));
            prev = Some((samples_per_chunk, desc_idx));
        }
    }
    let start = begin_box(buf, b"stsc");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (first_chunk, spc, desc) in entries {
        buf.extend_from_slice(&first_chunk.to_be_bytes());
        buf.extend_from_slice(&spc.to_be_bytes());
        buf.extend_from_slice(&desc.to_be_bytes());
    }
    let _ = end_box(buf, start);
}

fn write_stsz(buf: &mut Vec<u8>, locations: &[SampleLocation]) {
    let start = begin_box(buf, b"stsz");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&0u32.to_be_bytes());
    buf.extend_from_slice(&(locations.len() as u32).to_be_bytes());
    for loc in locations {
        buf.extend_from_slice(&loc.size.to_be_bytes());
    }
    let _ = end_box(buf, start);
}

fn write_co64(
    buf: &mut Vec<u8>,
    rel_offsets: &[u64],
    co64_patches: &mut Vec<(usize, u64)>,
) {
    let start = begin_box(buf, b"co64");
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&(rel_offsets.len() as u32).to_be_bytes());
    for &rel_off in rel_offsets {
        let patch_pos = buf.len();
        buf.extend_from_slice(&0u64.to_be_bytes());
        co64_patches.push((patch_pos, rel_off));
    }
    let _ = end_box(buf, start);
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
    let size = u32::try_from(buf.len() - start)
        .map_err(|_| invalid_data("moov box size exceeds 4 GiB"))?;
    buf[start..start + 4].copy_from_slice(&size.to_be_bytes());
    Ok(())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::SECOND;
    use crate::mux::write_clip_mp4;
    use crate::types::{
        AAC_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, Clip, ClipSnapshot, EncodedPacket, VideoCodec,
        VideoFormat,
    };

    fn unique_temp_dir(label: &str) -> PathBuf {
        let name = format!(
            "altf10_trim_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Build a multi-GOP test clip (8 seconds at 30 fps = 240 frames, keyframes every 2.0s at
    /// frame indices 0, 60, 120, 180) with unique identifiable payload bytes per frame & audio packet.
    fn build_multigop_clip(
        codec: VideoCodec,
        audio_offsets_ms: &[i64],
        audio_names: Vec<String>,
    ) -> ClipSnapshot {
        let fps = 30u32;
        let total_secs = 8u32;
        let total_frames = (fps * total_secs) as usize;

        let (extradata, width, height) = match codec {
            VideoCodec::H264 => {
                let sps = vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9];
                let pps = vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
                let mut extra = Vec::new();
                for nal in [&sps, &pps] {
                    extra.extend_from_slice(&[0, 0, 0, 1]);
                    extra.extend_from_slice(nal);
                }
                (extra, 1920u32, 1080u32)
            }
            VideoCodec::Hevc => {
                let vps = vec![32 << 1, 0x01, 0x0C, 0x01, 0xFF, 0xFF];
                let sps = vec![
                    33 << 1,
                    0x01,
                    0x01,
                    0x01,
                    0x60,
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
                    123,
                    0xA0,
                ];
                let pps = vec![34 << 1, 0x01, 0xC1, 0x72, 0xB4];
                let mut extra = Vec::new();
                for nal in [&vps, &sps, &pps] {
                    extra.extend_from_slice(&[0, 0, 0, 1]);
                    extra.extend_from_slice(nal);
                }
                (extra, 2560u32, 1440u32)
            }
            VideoCodec::Av1 => {
                // Minimal Sequence Header OBU (type 1, has_size=1, 2-byte payload).
                let seq_obu = vec![0x0Au8, 0x02, 0x00, 0x00];
                (seq_obu, 1280u32, 720u32)
            }
        };

        let mut video = Vec::with_capacity(total_frames);
        for i in 0..total_frames {
            let is_kf = i % (fps as usize * 2) == 0; // keyframes at 0.0s, 2.0s, 4.0s, 6.0s
            let marker = (i as u16).to_be_bytes();
            let data = match codec {
                VideoCodec::H264 => {
                    let nal_hdr = if is_kf { 0x65 } else { 0x41 };
                    vec![0, 0, 0, 1, nal_hdr, 0x88, marker[0], marker[1], 0xAA, 0xBB]
                }
                VideoCodec::Hevc => {
                    let nal_hdr = if is_kf { 19 << 1 } else { 1 << 1 };
                    vec![0, 0, 0, 1, nal_hdr, 0x01, marker[0], marker[1], 0xCC, 0xDD]
                }
                VideoCodec::Av1 => {
                    // OBU_FRAME (type 6, has_size=1, size=5)
                    let frame_byte = if is_kf { 0x00 } else { 0x20 };
                    vec![0x32, 0x05, frame_byte, marker[0], marker[1], 0xEE, 0xFF]
                }
            };
            video.push(EncodedPacket {
                pts: (i as i64 * SECOND) / i64::from(fps),
                is_keyframe: is_kf,
                data,
            });
        }

        let aac_step_100ns =
            ((i128::from(AAC_FRAME_SAMPLES) * i128::from(SECOND)) / i128::from(AUDIO_SAMPLE_RATE))
                as i64;
        // Exact 8.0s of 48 kHz AAC frames (375 * 1024 = 384,000 samples = 8.0s).
        let audio_packets_per_track = 375usize;
        let mut audio = Vec::with_capacity(audio_offsets_ms.len());
        for (t_idx, &offset_ms) in audio_offsets_ms.iter().enumerate() {
            let t0 = offset_ms * (SECOND / 1000);
            let mut track_pkts = Vec::with_capacity(audio_packets_per_track);
            for p in 0..audio_packets_per_track {
                let pm = (p as u16).to_be_bytes();
                track_pkts.push(EncodedPacket {
                    pts: t0 + (p as i64) * aac_step_100ns,
                    is_keyframe: true,
                    data: vec![0x21, 0x10, t_idx as u8, pm[0], pm[1], 0x5A],
                });
            }
            audio.push(track_pkts);
        }

        ClipSnapshot::from_clip(Clip {
            format: VideoFormat {
                codec,
                width,
                height,
                fps,
                ten_bit: false,
                extradata,
            },
            video,
            audio,
            audio_names,
        })
    }

    fn verify_faststart_and_sample_payloads(
        input_path: &Path,
        trimmed_path: &Path,
        expected_video_start_frame: usize,
        expected_video_count: usize,
    ) {
        let orig_bytes = fs::read(input_path).unwrap();
        let trim_bytes = fs::read(trimmed_path).unwrap();

        // Verify top-level faststart layout: ftyp -> moov -> mdat.
        let top = iter_boxes(&trim_bytes).expect("trimmed MP4 boxes must be valid");
        assert_eq!(top.len(), 3);
        assert_eq!(&top[0].tag, b"ftyp");
        assert_eq!(&top[1].tag, b"moov");
        assert_eq!(&top[2].tag, b"mdat");

        let mdat_start = top[0].raw.len() + top[1].raw.len() + 8;
        let mdat_end = trim_bytes.len();

        let orig_meta = parse_mp4_metadata(input_path).unwrap();
        let trim_meta = parse_mp4_metadata(trimmed_path).unwrap();

        let orig_v = orig_meta
            .tracks
            .iter()
            .find(|t| &t.handler_type == b"vide")
            .unwrap();
        let trim_v = trim_meta
            .tracks
            .iter()
            .find(|t| &t.handler_type == b"vide")
            .unwrap();

        // stsd preserved verbatim!
        assert_eq!(trim_v.raw_stsd, orig_v.raw_stsd);
        assert_eq!(trim_v.sample_count, expected_video_count);

        // Every trimmed video sample's offset is inside mdat and its bytes match the original verbatim!
        let orig_v_locs = resolve_sample_locations(orig_v, orig_meta.file_size).unwrap();
        let trim_v_locs = resolve_sample_locations(trim_v, trim_meta.file_size).unwrap();
        assert_eq!(trim_v_locs.len(), expected_video_count);
        for (i, tloc) in trim_v_locs.iter().enumerate() {
            let oloc = orig_v_locs[expected_video_start_frame + i];
            assert_eq!(tloc.size, oloc.size);
            let t_start = tloc.file_offset as usize;
            let t_end = t_start + tloc.size as usize;
            assert!(t_start >= mdat_start && t_end <= mdat_end);
            let o_start = oloc.file_offset as usize;
            let o_end = o_start + oloc.size as usize;
            assert_eq!(&trim_bytes[t_start..t_end], &orig_bytes[o_start..o_end]);
        }

        // Verify audio tracks preserved stsd, udta/name, and valid mdat sample bytes.
        let orig_audios: Vec<&ParsedTrack> = orig_meta
            .tracks
            .iter()
            .filter(|t| &t.handler_type == b"soun")
            .collect();
        let trim_audios: Vec<&ParsedTrack> = trim_meta
            .tracks
            .iter()
            .filter(|t| &t.handler_type == b"soun")
            .collect();
        assert_eq!(trim_audios.len(), orig_audios.len());

        for (ta, oa) in trim_audios.iter().zip(orig_audios.iter()) {
            assert_eq!(ta.raw_stsd, oa.raw_stsd);
            assert_eq!(ta.extra_boxes, oa.extra_boxes);
            assert!(!ta.elst.is_empty(), "trimmed audio must have elst");

            let t_locs = resolve_sample_locations(ta, trim_meta.file_size).unwrap();
            let o_locs = resolve_sample_locations(oa, orig_meta.file_size).unwrap();
            assert!(!t_locs.is_empty());
            // First trimmed audio packet must match an exact packet in original, and all subsequent
            // trimmed packets must match consecutively!
            let first_payload =
                &trim_bytes[t_locs[0].file_offset as usize..(t_locs[0].file_offset as usize + t_locs[0].size as usize)];
            let start_match = o_locs
                .iter()
                .position(|ol| {
                    &orig_bytes[ol.file_offset as usize..(ol.file_offset as usize + ol.size as usize)]
                        == first_payload
                })
                .expect("trimmed audio first packet must match original");
            for (j, tl) in t_locs.iter().enumerate() {
                let ol = o_locs[start_match + j];
                let ts = tl.file_offset as usize;
                let te = ts + tl.size as usize;
                assert!(ts >= mdat_start && te <= mdat_end);
                assert_eq!(
                    &trim_bytes[ts..te],
                    &orig_bytes[ol.file_offset as usize..(ol.file_offset as usize + ol.size as usize)]
                );
            }
        }
    }

    #[test]
    fn probe_and_trim_h264_multitrack_with_elst_sync() {
        let dir = unique_temp_dir("h264");
        let input_path = dir.join("input_h264.mp4");
        let output_path = dir.join("trimmed_h264.mp4");

        // 3 audio tracks: Mix (+120ms), System (0ms), Microphone (-50ms).
        let clip = build_multigop_clip(
            VideoCodec::H264,
            &[120, 0, -50],
            vec!["Mix".into(), "System".into(), "Microphone".into()],
        );
        write_clip_mp4(&clip, &input_path).unwrap();

        let info = probe_mp4(&input_path).unwrap();
        assert_eq!(info.video_width, 1920);
        assert_eq!(info.video_height, 1080);
        assert_eq!(info.video_samples, 240);
        assert_eq!(info.keyframe_count, 4); // 0s, 2s, 4s, 6s
        assert_eq!(info.audio_track_count, 3);
        assert!((info.duration_secs - 8.0).abs() < 0.25);
        assert_eq!(info.file_size_bytes, fs::metadata(&input_path).unwrap().len());

        // Trim [2.3s, 5.5s] -> snaps start down to keyframe at 2.0s (frame 60), ends at 5.5s (frame 165).
        let res = trim_mp4(&input_path, &output_path, 2.3, 5.5).unwrap();
        assert_eq!(res.output_path, output_path);
        assert!((res.actual_start_secs - 2.0).abs() < 1e-6);
        assert!((res.actual_end_secs - 5.5).abs() < 1e-6);
        assert_eq!(res.video_samples, 105); // (5.5 - 2.0) * 30 = 105 frames
        assert_eq!(res.output_bytes, fs::metadata(&output_path).unwrap().len());
        assert!(!dir.join("trimmed_h264.mp4.tmp").exists());

        // Re-probe trimmed MP4.
        let trimmed_info = probe_mp4(&output_path).unwrap();
        assert_eq!(trimmed_info.video_width, 1920);
        assert_eq!(trimmed_info.video_height, 1080);
        assert_eq!(trimmed_info.video_samples, 105);
        assert_eq!(trimmed_info.keyframe_count, 2); // keyframes at 2.0s (-> 0.0s) and 4.0s (-> 2.0s)
        assert_eq!(trimmed_info.audio_track_count, 3);
        assert!((trimmed_info.duration_secs - 3.5).abs() < 0.05);

        verify_faststart_and_sample_payloads(&input_path, &output_path, 60, 105);

        // Also test trimming near the start [0.0s, 3.0s] where Mix (+120ms) still keeps its empty edit!
        let early_out = dir.join("early_h264.mp4");
        let early_res = trim_mp4(&input_path, &early_out, 0.0, 3.0).unwrap();
        assert!((early_res.actual_start_secs - 0.0).abs() < 1e-6);
        let early_meta = parse_mp4_metadata(&early_out).unwrap();
        let mix_track = early_meta
            .tracks
            .iter()
            .find(|t| &t.handler_type == b"soun")
            .unwrap();
        assert_eq!(mix_track.elst.len(), 2);
        assert_eq!(mix_track.elst[0].media_time, -1);
        assert_eq!(mix_track.elst[0].segment_duration, 10_800); // 120ms @ 90kHz preserved!
        assert_eq!(mix_track.elst[1].media_time, 1024);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_and_trim_hevc_and_av1_multitrack() {
        let dir = unique_temp_dir("hevc_av1");

        // 1. HEVC + 2 audio tracks.
        let hevc_in = dir.join("hevc_in.mp4");
        let hevc_out = dir.join("hevc_out.mp4");
        let hevc_clip = build_multigop_clip(
            VideoCodec::Hevc,
            &[0, 40],
            vec!["Mix".into(), "Mic".into()],
        );
        write_clip_mp4(&hevc_clip, &hevc_in).unwrap();

        let hevc_info = probe_mp4(&hevc_in).unwrap();
        assert_eq!(hevc_info.video_width, 2560);
        assert_eq!(hevc_info.video_height, 1440);
        assert_eq!(hevc_info.keyframe_count, 4);
        assert_eq!(hevc_info.audio_track_count, 2);

        let hevc_res = trim_mp4(&hevc_in, &hevc_out, 4.1, 7.0).unwrap();
        assert!((hevc_res.actual_start_secs - 4.0).abs() < 1e-6);
        assert!((hevc_res.actual_end_secs - 7.0).abs() < 1e-6);
        assert_eq!(hevc_res.video_samples, 90);
        verify_faststart_and_sample_payloads(&hevc_in, &hevc_out, 120, 90);

        // 2. AV1 + 1 audio track.
        let av1_in = dir.join("av1_in.mp4");
        let av1_out = dir.join("av1_out.mp4");
        let av1_clip = build_multigop_clip(VideoCodec::Av1, &[0], vec!["Mix".into()]);
        write_clip_mp4(&av1_clip, &av1_in).unwrap();

        let av1_info = probe_mp4(&av1_in).unwrap();
        assert_eq!(av1_info.video_width, 1280);
        assert_eq!(av1_info.video_height, 720);
        assert_eq!(av1_info.video_samples, 240);
        assert_eq!(av1_info.audio_track_count, 1);

        let av1_res = trim_mp4(&av1_in, &av1_out, 2.3, 5.5).unwrap();
        assert!((av1_res.actual_start_secs - 2.0).abs() < 1e-6);
        assert!((av1_res.actual_end_secs - 5.5).abs() < 1e-6);
        assert_eq!(av1_res.video_samples, 105);
        verify_faststart_and_sample_payloads(&av1_in, &av1_out, 60, 105);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trim_validation_and_helpers() {
        let dir = unique_temp_dir("helpers");
        let input_path = dir.join("clip.mp4");
        let clip = build_multigop_clip(VideoCodec::H264, &[], Vec::new());
        write_clip_mp4(&clip, &input_path).unwrap();

        // Invalid ranges fail cleanly without creating output or .tmp.
        let out_bad = dir.join("bad.mp4");
        assert!(trim_mp4(&input_path, &out_bad, 4.0, 2.0).is_err());
        assert!(trim_mp4(&input_path, &out_bad, 3.0, 3.0).is_err());
        assert!(trim_mp4(&input_path, &out_bad, f64::NAN, 3.0).is_err());
        assert!(!out_bad.exists());
        assert!(!dir.join("bad.mp4.tmp").exists());

        // default_trim_output_path avoids collisions.
        let p1 = default_trim_output_path(&input_path);
        assert_eq!(p1, dir.join("clip_trim.mp4"));
        File::create(&p1).unwrap();
        let p2 = default_trim_output_path(&input_path);
        assert_eq!(p2, dir.join("clip_trim2.mp4"));

        // estimate_trimmed_bytes scales linearly.
        let info = probe_mp4(&input_path).unwrap();
        assert_eq!(estimate_trimmed_bytes(&info, 4.0, 2.0), 0);
        let half = estimate_trimmed_bytes(&info, 0.0, info.duration_secs / 2.0);
        assert!((half as i64 - (info.file_size_bytes / 2) as i64).abs() <= 1);

        let _ = fs::remove_dir_all(&dir);
    }

    fn make_box(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        out
    }

    fn minimal_mvhd_box() -> Vec<u8> {
        let mut p = vec![0u8; 96];
        p[12..16].copy_from_slice(&1000u32.to_be_bytes()); // timescale
        p[16..20].copy_from_slice(&1000u32.to_be_bytes()); // duration
        make_box(b"mvhd", &p)
    }

    fn minimal_tkhd_box() -> Vec<u8> {
        let mut p = vec![0u8; 84];
        p[3] = 1; // flags
        p[12..16].copy_from_slice(&1u32.to_be_bytes()); // track_id
        p[20..24].copy_from_slice(&1000u32.to_be_bytes()); // duration
        make_box(b"tkhd", &p)
    }

    fn minimal_mdhd_box() -> Vec<u8> {
        let mut p = vec![0u8; 24];
        p[12..16].copy_from_slice(&30u32.to_be_bytes()); // timescale
        p[16..20].copy_from_slice(&30u32.to_be_bytes()); // duration
        make_box(b"mdhd", &p)
    }

    fn minimal_hdlr_vide_box() -> Vec<u8> {
        let mut p = vec![0u8; 24];
        p[8..12].copy_from_slice(b"vide");
        make_box(b"hdlr", &p)
    }

    fn minimal_stsd_box() -> Vec<u8> {
        make_box(b"stsd", &[0, 0, 0, 0, 0, 0, 0, 0])
    }

    #[test]
    fn malformed_and_truncated_mp4_inputs_return_err_without_panic() {
        let dir = unique_temp_dir("malformed");
        let out_path = dir.join("out.mp4");

        let check_err = |name: &str, bytes: &[u8], also_trim: bool| {
            let p = dir.join(name);
            fs::write(&p, bytes).unwrap();
            assert!(
                probe_mp4(&p).is_err(),
                "{name}: probe_mp4 should return Err"
            );
            if also_trim {
                assert!(
                    trim_mp4(&p, &out_path, 0.0, 1.0).is_err(),
                    "{name}: trim_mp4 should return Err"
                );
            }
        };

        // 1. Empty file
        check_err("empty.mp4", &[], true);

        // 2. Truncated header (< 8 bytes) & truncated 64-bit header (< 16 bytes)
        check_err("trunc_hdr.mp4", &[0, 0, 0, 8, b'm', b'o'], true);
        check_err(
            "trunc_hdr64.mp4",
            &[0, 0, 0, 1, b'm', b'o', b'o', b'v', 0, 0, 0, 0],
            true,
        );

        // 3. Box size smaller than 8 (or < 16 for 64-bit)
        check_err("size_lt8.mp4", &[0, 0, 0, 4, b'f', b't', b'y', b'p'], true);
        check_err(
            "size64_lt16.mp4",
            &[0, 0, 0, 1, b'f', b't', b'y', b'p', 0, 0, 0, 0, 0, 0, 0, 12],
            true,
        );

        // 4. Box size exceeding EOF
        check_err(
            "size_gt_eof.mp4",
            &[0, 0, 1, 0, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm'],
            true,
        );

        // 5. Missing moov
        let ftyp_only = make_box(b"ftyp", b"isom\0\0\x02\0isom");
        check_err("no_moov.mp4", &ftyp_only, true);

        // 6. Missing hdlr in mdia
        let stbl_ok = make_box(
            b"stbl",
            &[
                minimal_stsd_box(),
                make_box(b"stts", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]),
                make_box(b"stsz", &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 4]),
            ]
            .concat(),
        );
        let minf_ok = make_box(b"minf", &stbl_ok);
        let no_hdlr = make_box(
            b"moov",
            &[
                minimal_mvhd_box(),
                make_box(
                    b"trak",
                    &[
                        minimal_tkhd_box(),
                        make_box(b"mdia", &[minimal_mdhd_box(), minf_ok.clone()].concat()),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        check_err("no_hdlr.mp4", &no_hdlr, true);

        // 7. Missing mdhd in mdia
        let no_mdhd = make_box(
            b"moov",
            &[
                minimal_mvhd_box(),
                make_box(
                    b"trak",
                    &[
                        minimal_tkhd_box(),
                        make_box(b"mdia", &[minimal_hdlr_vide_box(), minf_ok].concat()),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        check_err("no_mdhd.mp4", &no_mdhd, true);

        // 8. Missing stbl in minf
        let no_stbl = make_box(
            b"moov",
            &[
                minimal_mvhd_box(),
                make_box(
                    b"trak",
                    &[
                        minimal_tkhd_box(),
                        make_box(
                            b"mdia",
                            &[
                                minimal_mdhd_box(),
                                minimal_hdlr_vide_box(),
                                make_box(b"minf", &[]),
                            ]
                            .concat(),
                        ),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        check_err("no_stbl.mp4", &no_stbl, true);

        // 9. stts empty (0-byte payload -> probe & trim Err; 0-entry stts -> trim Err)
        let stts_empty_payload = make_box(
            b"moov",
            &[
                minimal_mvhd_box(),
                make_box(
                    b"trak",
                    &[
                        minimal_tkhd_box(),
                        make_box(
                            b"mdia",
                            &[
                                minimal_mdhd_box(),
                                minimal_hdlr_vide_box(),
                                make_box(
                                    b"minf",
                                    &make_box(
                                        b"stbl",
                                        &[minimal_stsd_box(), make_box(b"stts", &[])].concat(),
                                    ),
                                ),
                            ]
                            .concat(),
                        ),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        check_err("stts_empty_payload.mp4", &stts_empty_payload, true);

        let stts_zero_entries = make_box(
            b"moov",
            &[
                minimal_mvhd_box(),
                make_box(
                    b"trak",
                    &[
                        minimal_tkhd_box(),
                        make_box(
                            b"mdia",
                            &[
                                minimal_mdhd_box(),
                                minimal_hdlr_vide_box(),
                                make_box(
                                    b"minf",
                                    &make_box(
                                        b"stbl",
                                        &[
                                            minimal_stsd_box(),
                                            make_box(b"stts", &[0, 0, 0, 0, 0, 0, 0, 0]),
                                            make_box(
                                                b"stsz",
                                                &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 4],
                                            ),
                                        ]
                                        .concat(),
                                    ),
                                ),
                            ]
                            .concat(),
                        ),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        let stts_zero_path = dir.join("stts_zero_entries.mp4");
        fs::write(&stts_zero_path, &stts_zero_entries).unwrap();
        assert!(trim_mp4(&stts_zero_path, &out_path, 0.0, 1.0).is_err());

        // 10. stsz truncated (short header & declared sample_count exceeding box bytes)
        let stsz_trunc_hdr = make_box(
            b"moov",
            &[
                minimal_mvhd_box(),
                make_box(
                    b"trak",
                    &[
                        minimal_tkhd_box(),
                        make_box(
                            b"mdia",
                            &[
                                minimal_mdhd_box(),
                                minimal_hdlr_vide_box(),
                                make_box(
                                    b"minf",
                                    &make_box(
                                        b"stbl",
                                        &[minimal_stsd_box(), make_box(b"stsz", &[0, 0, 0, 0])]
                                            .concat(),
                                    ),
                                ),
                            ]
                            .concat(),
                        ),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        check_err("stsz_trunc_hdr.mp4", &stsz_trunc_hdr, true);

        let stsz_trunc_entries = make_box(
            b"moov",
            &[
                minimal_mvhd_box(),
                make_box(
                    b"trak",
                    &[
                        minimal_tkhd_box(),
                        make_box(
                            b"mdia",
                            &[
                                minimal_mdhd_box(),
                                minimal_hdlr_vide_box(),
                                make_box(
                                    b"minf",
                                    &make_box(
                                        b"stbl",
                                        &[
                                            minimal_stsd_box(),
                                            make_box(
                                                b"stsz",
                                                &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 10],
                                            ),
                                        ]
                                        .concat(),
                                    ),
                                ),
                            ]
                            .concat(),
                        ),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        check_err("stsz_trunc_entries.mp4", &stsz_trunc_entries, true);

        assert!(!out_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
