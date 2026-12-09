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
const STREAM_COPY_BUF_SIZE: usize = 512 * 1024;
const MAX_MOOV_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FTYP_BYTES: u64 = 1024 * 1024;
const DEFAULT_VIDEO_CHUNK_SAMPLES: usize = 60;
const DEFAULT_AUDIO_CHUNK_SAMPLES: usize = 47;
const UNITY_MATRIX: [u8; 36] = [
    0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
];

#[derive(Clone, Debug)]
struct AudioTrackSizeIndex {
    t_anchor_secs: f64,
    end_secs: f64,
    times_secs: Vec<f64>,
    cum_bytes: Vec<u64>,
    fixed_overhead_bytes: u64,
}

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
    keyframe_times: Vec<f64>,
    keyframe_sample_indices: Vec<usize>,
    video_suffix_min_times: Vec<f64>,
    video_cum_bytes: Vec<u64>,
    video_empty_secs: f64,
    video_end_secs: f64,
    video_chunk_samples: usize,
    video_stts_entries: usize,
    video_ctts_entries: usize,
    fixed_container_bytes: u64,
    audio_indices: Vec<AudioTrackSizeIndex>,
}

impl Mp4Info {
    /// Sorted movie-timeline timestamps (in seconds) of all video keyframes (`stss`).
    pub fn keyframe_times_secs(&self) -> &[f64] {
        &self.keyframe_times
    }

    /// Snap `start_secs` down to the actual movie-timeline start timestamp (in seconds)
    /// that `trim_mp4` will cut at (the nearest keyframe `<= start_secs`).
    pub fn snapped_start_secs(&self, start_secs: f64) -> f64 {
        if !start_secs.is_finite() || self.duration_secs <= 0.0 {
            return 0.0;
        }
        let max_dur = self.duration_secs.max(self.video_end_secs);
        let clamped = start_secs.clamp(0.0, max_dur);
        let (_, actual_start_secs, _) = self.resolve_start(clamped);
        actual_start_secs
    }

    /// Exact GOP/sample-level estimate of output MP4 size in bytes for trimming
    /// `[start_secs, end_secs]`, accounting for keyframe start-snap, variable sample sizes
    /// across video and all audio tracks, and MP4 container box overhead.
    pub fn estimate_trimmed_bytes_exact(&self, start_secs: f64, end_secs: f64) -> u64 {
        if !start_secs.is_finite()
            || !end_secs.is_finite()
            || self.duration_secs <= 0.0
            || self.video_samples == 0
            || self.video_cum_bytes.len() <= self.video_samples
            || self.video_suffix_min_times.len() < self.video_samples
        {
            return 0;
        }
        let max_dur = self.duration_secs.max(self.video_end_secs);
        let clamped_start = start_secs.clamp(0.0, max_dur);
        let clamped_end = end_secs.clamp(0.0, max_dur);
        if clamped_end <= clamped_start
            || clamped_start >= self.video_end_secs
            || clamped_end <= self.video_empty_secs
        {
            return 0;
        }

        let (v_start, actual_start_secs, kf_start_idx) = self.resolve_start(clamped_start);
        if v_start >= self.video_samples {
            return 0;
        }

        let v_end = self
            .video_suffix_min_times
            .partition_point(|&t| t < clamped_end - 1e-9)
            .max(v_start + 1)
            .min(self.video_samples);

        let (bytes, _) = self.estimate_for_sample_range(
            v_start,
            actual_start_secs,
            kf_start_idx,
            v_end,
            Some(clamped_end),
        );
        bytes
    }

    /// Find the largest end timestamp (in seconds) `> start_secs` such that trimming
    /// `[start_secs, end_secs]` fits within `max_bytes` (including container overhead).
    /// Returns `None` if no valid non-empty trim starting from `start_secs` fits.
    pub fn fit_end_for_max_bytes(&self, start_secs: f64, max_bytes: u64) -> Option<f64> {
        if !start_secs.is_finite()
            || self.duration_secs <= 0.0
            || self.video_samples == 0
            || self.video_cum_bytes.len() <= self.video_samples
            || self.video_suffix_min_times.len() < self.video_samples
            || max_bytes == 0
        {
            return None;
        }
        let max_dur = self.duration_secs.max(self.video_end_secs);
        let clamped_start = start_secs.clamp(0.0, max_dur);
        if clamped_start >= self.video_end_secs {
            return None;
        }

        let (v_start, actual_start_secs, kf_start_idx) = self.resolve_start(clamped_start);
        if v_start >= self.video_samples {
            return None;
        }

        // Minimum v_end whose presentation end is strictly after `clamped_start`.
        let min_v_end = self
            .video_suffix_min_times
            .partition_point(|&t| t <= clamped_start + 1e-9)
            .max(v_start + 1)
            .min(self.video_samples);

        let (min_bytes, _) =
            self.estimate_for_sample_range(v_start, actual_start_secs, kf_start_idx, min_v_end, None);
        if min_bytes > max_bytes {
            return None;
        }

        // Binary search for the largest `v_end` in `[min_v_end, self.video_samples]` fitting in `max_bytes`.
        let mut lo = min_v_end;
        let mut hi = self.video_samples;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            let (bytes, _) =
                self.estimate_for_sample_range(v_start, actual_start_secs, kf_start_idx, mid, None);
            if bytes <= max_bytes {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }

        let (_, mut end_secs) =
            self.estimate_for_sample_range(v_start, actual_start_secs, kf_start_idx, lo, None);
        if lo == self.video_samples {
            end_secs = self.duration_secs.max(end_secs);
        }
        if end_secs > self.duration_secs {
            end_secs = self.duration_secs;
        }
        if end_secs <= clamped_start {
            return None;
        }
        Some(end_secs)
    }

    /// Resolve snapped `(v_start, actual_start_secs, kf_start_idx)` for `clamped_start`.
    fn resolve_start(&self, clamped_start: f64) -> (usize, f64, usize) {
        if self.keyframe_times.is_empty() {
            return (0, self.video_empty_secs.max(0.0), 0);
        }
        if clamped_start < self.video_empty_secs {
            return (self.keyframe_sample_indices[0], clamped_start, 0);
        }
        let pos = self
            .keyframe_times
            .partition_point(|&t| t <= clamped_start + 1e-6);
        let kf_idx = pos.saturating_sub(1);
        (
            self.keyframe_sample_indices[kf_idx],
            self.keyframe_times[kf_idx],
            kf_idx,
        )
    }

    /// Monotonic size estimator for trimming video samples `[v_start..v_end]`, returning
    /// `(estimated_total_bytes, effective_end_secs)`.
    fn estimate_for_sample_range(
        &self,
        v_start: usize,
        actual_start_secs: f64,
        kf_start_idx: usize,
        v_end: usize,
        requested_end_secs: Option<f64>,
    ) -> (u64, f64) {
        let mut end_secs = if v_end < self.video_samples {
            self.video_suffix_min_times[v_end]
        } else {
            self.video_end_secs
        };
        if let Some(req_end) = requested_end_secs
            && end_secs > req_end + 0.2
        {
            // Account for trim_mp4's 200 ms VFR idle hold clamp on the last frame.
            end_secs = req_end;
        }
        end_secs = end_secs.max(actual_start_secs);

        let video_sample_count = v_end.saturating_sub(v_start);
        let video_bytes = self.video_cum_bytes[v_end].saturating_sub(self.video_cum_bytes[v_start]);

        let mut audio_bytes: u64 = 0;
        let mut audio_samples_total: u64 = 0;
        let mut audio_chunks_total: u64 = 0;
        let mut audio_fixed_overhead: u64 = 0;

        for track in &self.audio_indices {
            let n = track.times_secs.len();
            if n == 0 || end_secs <= track.t_anchor_secs {
                continue;
            }
            let a_start = if actual_start_secs < track.t_anchor_secs {
                let j_anchor = track
                    .times_secs
                    .partition_point(|&t| t <= track.t_anchor_secs + 1e-6)
                    .saturating_sub(1);
                j_anchor.saturating_sub(1)
            } else {
                if actual_start_secs >= track.end_secs {
                    continue;
                }
                let j_target = track
                    .times_secs
                    .partition_point(|&t| t <= actual_start_secs + 1e-6)
                    .saturating_sub(1);
                j_target.saturating_sub(1)
            };
            let a_end = track
                .times_secs
                .partition_point(|&t| t < end_secs - 1e-9)
                .max(a_start + 1)
                .min(n);

            let cnt = a_end.saturating_sub(a_start);
            audio_bytes = audio_bytes
                .saturating_add(track.cum_bytes[a_end].saturating_sub(track.cum_bytes[a_start]));
            audio_samples_total = audio_samples_total.saturating_add(cnt as u64);
            audio_chunks_total =
                audio_chunks_total.saturating_add(cnt.div_ceil(DEFAULT_AUDIO_CHUNK_SAMPLES) as u64);
            audio_fixed_overhead = audio_fixed_overhead.saturating_add(track.fixed_overhead_bytes);
        }

        let mdat_payload = video_bytes.saturating_add(audio_bytes);
        let mdat_header = if mdat_payload.saturating_add(8) > u64::from(u32::MAX) {
            16u64
        } else {
            8u64
        };

        let video_chunks = video_sample_count.div_ceil(self.video_chunk_samples.max(1)) as u64;
        let kf_end_idx = self
            .keyframe_sample_indices
            .partition_point(|&idx| idx < v_end);
        let kf_in_range = kf_end_idx.saturating_sub(kf_start_idx) as u64;

        let total_v = self.video_samples.max(1) as u64;
        let est_stts_entries = ((self.video_stts_entries as u64)
            .saturating_mul(video_sample_count as u64)
            .div_ceil(total_v))
        .clamp(1, (video_sample_count as u64).max(1));
        let est_ctts_entries = if self.video_ctts_entries > 0 {
            ((self.video_ctts_entries as u64)
                .saturating_mul(video_sample_count as u64)
                .div_ceil(total_v))
            .clamp(1, (video_sample_count as u64).max(1))
        } else {
            0
        };

        let variable_moov_bytes = (video_sample_count as u64)
            .saturating_mul(4) // video stsz
            .saturating_add(video_chunks.saturating_mul(8)) // video co64
            .saturating_add(kf_in_range.saturating_mul(4)) // video stss
            .saturating_add(est_stts_entries.saturating_mul(8)) // video stts
            .saturating_add(est_ctts_entries.saturating_mul(8)) // video ctts
            .saturating_add(audio_samples_total.saturating_mul(4)) // audio stsz
            .saturating_add(audio_chunks_total.saturating_mul(8)); // audio co64

        let total = self
            .fixed_container_bytes
            .saturating_add(audio_fixed_overhead)
            .saturating_add(variable_moov_bytes)
            .saturating_add(mdat_header)
            .saturating_add(mdat_payload);

        (total, end_secs)
    }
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

/// Inspect an MP4 file (reading `moov` metadata) to retrieve duration, size, track counts,
/// and build an exact GOP/sample byte index for trim estimation.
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

    let in_movie_timescale = if parsed.mvhd.timescale > 0 {
        parsed.mvhd.timescale
    } else {
        video.mdhd.timescale
    };

    let mut keyframe_times = Vec::new();
    let mut keyframe_sample_indices = Vec::new();
    let mut video_suffix_min_times = Vec::new();
    let mut video_cum_bytes = Vec::new();
    let mut video_empty_secs = 0.0f64;
    let mut video_end_secs = 0.0f64;
    let mut video_chunk_samples = DEFAULT_VIDEO_CHUNK_SAMPLES;

    let video_dur_secs = if video.sample_count > 0 && video.mdhd.timescale > 0 && !video.stts.is_empty()
    {
        let v_tl = compute_video_timeline(video, in_movie_timescale)?;
        video_empty_secs = v_tl.empty_secs;
        video_end_secs = v_tl.movie_end_secs;
        video_chunk_samples = estimate_video_chunk_size(video.mdhd.timescale, &v_tl.durs);

        // Cumulative video sample sizes.
        video_cum_bytes = build_cumulative_sample_bytes(video)?;

        // Per-sample movie presentation times -> monotonic suffix-minimum table.
        let v_ts = video.mdhd.timescale as f64;
        let mut sample_times = Vec::with_capacity(video.sample_count);
        for &pts in &v_tl.pts {
            let t = v_tl.empty_secs + (pts - v_tl.elst_media_time) as f64 / v_ts;
            sample_times.push(t);
        }
        video_suffix_min_times = vec![0.0f64; video.sample_count];
        let mut running_min = f64::INFINITY;
        for i in (0..video.sample_count).rev() {
            if sample_times[i] < running_min {
                running_min = sample_times[i];
            }
            video_suffix_min_times[i] = running_min;
        }

        // Keyframe timestamps & sample indices (sorted).
        let mut kf_pairs: Vec<(f64, usize)> = match &video.stss {
            Some(syncs) if !syncs.is_empty() => syncs
                .iter()
                .filter_map(|&s| {
                    let idx = s.checked_sub(1)? as usize;
                    if idx < video.sample_count {
                        let start_pts = v_tl.pts[idx].max(v_tl.elst_media_time);
                        let t = v_tl.empty_secs
                            + (start_pts - v_tl.elst_media_time) as f64 / v_ts;
                        Some((t.max(0.0), idx))
                    } else {
                        None
                    }
                })
                .collect(),
            _ => (0..video.sample_count)
                .map(|idx| {
                    let start_pts = v_tl.pts[idx].max(v_tl.elst_media_time);
                    let t = v_tl.empty_secs + (start_pts - v_tl.elst_media_time) as f64 / v_ts;
                    (t.max(0.0), idx)
                })
                .collect(),
        };
        kf_pairs.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        keyframe_times.reserve(kf_pairs.len());
        keyframe_sample_indices.reserve(kf_pairs.len());
        for (t, idx) in kf_pairs {
            keyframe_times.push(t);
            keyframe_sample_indices.push(idx);
        }

        v_tl.movie_end_secs
    } else if video.mdhd.timescale > 0 {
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

    // Build per-audio-track exact timing and cumulative byte indices.
    let mut audio_indices = Vec::with_capacity(audio_track_count);
    for track in &parsed.tracks {
        if &track.handler_type != b"soun" || track.sample_count == 0 || track.mdhd.timescale == 0 {
            continue;
        }
        let (a_dts, _) = expand_stts(&track.stts, track.sample_count)?;
        let a_total = *a_dts.last().unwrap_or(&0);
        if a_total == 0 {
            continue;
        }
        let Some((empty_ticks, m_anchor)) = extract_elst_anchor(&track.elst) else {
            continue;
        };
        let ts = if in_movie_timescale > 0 {
            in_movie_timescale
        } else {
            track.mdhd.timescale
        };
        let t_anchor_secs = empty_ticks as f64 / ts as f64;
        let a_ts = track.mdhd.timescale as f64;
        let end_secs =
            t_anchor_secs + (a_total as i128 - m_anchor as i128) as f64 / a_ts;
        let mut times_secs = Vec::with_capacity(track.sample_count);
        for &dts in &a_dts[..track.sample_count] {
            times_secs.push(t_anchor_secs + (dts as i128 - m_anchor as i128) as f64 / a_ts);
        }
        let cum_bytes = build_cumulative_sample_bytes(track)?;
        let fixed_overhead_bytes = estimate_audio_track_fixed_overhead(track);
        audio_indices.push(AudioTrackSizeIndex {
            t_anchor_secs,
            end_secs,
            times_secs,
            cum_bytes,
            fixed_overhead_bytes,
        });
    }

    let fixed_container_bytes = estimate_fixed_container_overhead(&parsed, video);

    let duration_secs = if parsed.mvhd.timescale > 0 && parsed.mvhd.duration > 0 {
        parsed.mvhd.duration as f64 / parsed.mvhd.timescale as f64
    } else {
        video_dur_secs
    };

    let video_stts_entries = video.stts.len();
    let video_ctts_entries = video.ctts.as_ref().map_or(0, |(_, e)| e.len());

    Ok(Mp4Info {
        duration_secs,
        file_size_bytes: parsed.file_size,
        video_width,
        video_height,
        video_samples,
        keyframe_count,
        audio_track_count,
        keyframe_times,
        keyframe_sample_indices,
        video_suffix_min_times,
        video_cum_bytes,
        video_empty_secs,
        video_end_secs,
        video_chunk_samples,
        video_stts_entries,
        video_ctts_entries,
        fixed_container_bytes,
        audio_indices,
    })
}

/// Estimate output file size in bytes for trimming `[start_secs, end_secs]`.
pub fn estimate_trimmed_bytes(info: &Mp4Info, start_secs: f64, end_secs: f64) -> u64 {
    info.estimate_trimmed_bytes_exact(start_secs, end_secs)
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

    let v_timescale = video.mdhd.timescale;
    let in_movie_timescale = if parsed.mvhd.timescale > 0 {
        parsed.mvhd.timescale
    } else {
        v_timescale
    };
    let out_movie_timescale = in_movie_timescale;

    let v_tl = compute_video_timeline(video, in_movie_timescale)?;
    let v_total_ticks = *v_tl.dts.last().unwrap_or(&0);
    if v_total_ticks == 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "video track has zero duration",
        ));
    }

    let movie_dur_secs = if parsed.mvhd.timescale > 0 && parsed.mvhd.duration > 0 {
        parsed.mvhd.duration as f64 / parsed.mvhd.timescale as f64
    } else {
        v_tl.movie_end_secs
    };
    let max_dur_secs = movie_dur_secs.max(v_tl.movie_end_secs);

    let clamped_start = start_secs.clamp(0.0, max_dur_secs);
    let clamped_end = end_secs.clamp(0.0, max_dur_secs);
    if clamped_end <= clamped_start
        || clamped_start >= v_tl.movie_end_secs
        || clamped_end <= v_tl.empty_secs
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid or empty trim range",
        ));
    }

    // 1. Snap start down to the latest video keyframe whose presentation time (DTS + ctts,
    // mapped via input video elst) is <= clamped_start.
    let (v_start, start_media_pts, new_v_empty_movie_ticks, actual_start_secs) =
        if clamped_start < v_tl.empty_secs {
            let first_kf = find_first_keyframe(video.sample_count, video.stss.as_deref());
            let start_pts = v_tl.pts[first_kf].max(v_tl.elst_media_time);
            let remaining_empty_secs = v_tl.empty_secs - clamped_start;
            let empty_ticks = (remaining_empty_secs * out_movie_timescale as f64)
                .round()
                .max(0.0) as u64;
            (first_kf, start_pts, empty_ticks, clamped_start)
        } else {
            let target_pts = v_tl.elst_media_time.saturating_add(
                ((clamped_start - v_tl.empty_secs) * v_timescale as f64 + 1e-6)
                    .floor()
                    .max(0.0) as i64,
            );
            let kf_idx =
                find_keyframe_at_or_before_pts(&v_tl.pts, video.stss.as_deref(), target_pts);
            let start_pts = v_tl.pts[kf_idx].max(v_tl.elst_media_time);
            let start_secs_out = v_tl.empty_secs
                + (start_pts - v_tl.elst_media_time) as f64 / v_timescale as f64;
            (kf_idx, start_pts, 0u64, start_secs_out)
        };

    // 2. Find end video sample (exclusive) covering all frames presented before `clamped_end`
    // (for B-frame streams, also retaining any preceding reference frames needed to decode them).
    let end_pts_ticks = v_tl.elst_media_time.saturating_add(
        ((clamped_end - v_tl.empty_secs) * v_timescale as f64)
            .round()
            .max(0.0) as i64,
    );
    let mut v_end = v_start + 1;
    if v_tl.ctts.is_some() {
        for (i, &pts) in v_tl.pts.iter().enumerate().skip(v_start + 1) {
            if pts < end_pts_ticks {
                v_end = i + 1;
            }
        }
    } else {
        while v_end < video.sample_count && v_tl.pts[v_end] < end_pts_ticks {
            v_end += 1;
        }
    }

    // Build trimmed video sample durations, clamping an overly long VFR idle hold on the last frame
    // if it extends well past `end_pts_ticks`.
    let mut trimmed_v_durs: Vec<u32> = v_tl.durs[v_start..v_end].to_vec();
    if let Some(last_dur) = trimmed_v_durs.last_mut() {
        let last_pts = v_tl.pts[v_end - 1];
        let last_end = last_pts.saturating_add(i64::from(*last_dur));
        let vfr_hold_threshold = i64::from(v_timescale) / 5; // 200 ms
        if end_pts_ticks > last_pts
            && last_end > end_pts_ticks
            && i64::from(*last_dur) > vfr_hold_threshold
        {
            let clamped = (end_pts_ticks - last_pts).max(1) as u64;
            *last_dur = u32::try_from(clamped).unwrap_or(u32::MAX);
        }
    }

    let trimmed_v_media_dur: u64 = trimmed_v_durs.iter().map(|&d| u64::from(d)).sum();
    // Compute presentation end PTS over frames presented before `end_pts_ticks` (always including `v_start`)
    // so trailing future reference frames kept only for B-frame decoding don't inflate clip duration.
    let mut pres_end_pts = v_tl.pts[v_start].saturating_add(i64::from(trimmed_v_durs[0]));
    for (j, &dur) in trimmed_v_durs.iter().enumerate().skip(1) {
        let sample_pts = v_tl.pts[v_start + j];
        if v_tl.ctts.is_none() || sample_pts < end_pts_ticks {
            let sample_end = sample_pts.saturating_add(i64::from(dur));
            if sample_end > pres_end_pts {
                pres_end_pts = sample_end;
            }
        }
    }
    let pres_dur_ticks = pres_end_pts.saturating_sub(start_media_pts).max(1) as u64;
    let actual_end_secs =
        v_tl.empty_secs + (pres_end_pts - v_tl.elst_media_time) as f64 / v_timescale as f64;

    let trimmed_v_playable_movie_dur =
        scale_ticks(pres_dur_ticks, v_timescale, out_movie_timescale).max(1);
    let trimmed_v_movie_dur =
        new_v_empty_movie_ticks.saturating_add(trimmed_v_playable_movie_dur);

    // Resolve sample file locations for video.
    let v_locations = resolve_sample_locations(video, parsed.file_size)?;
    let trimmed_v_locations = &v_locations[v_start..v_end];

    let trimmed_v_stts = rle_compress_u32(&trimmed_v_durs);

    // Compute trimmed video `ctts` and `edts`/`elst`, preserving B-frame presentation alignment
    // and any input video `elst` delay/media_time without emitting invalid negative `media_time`.
    let rel_media_time_signed = start_media_pts.saturating_sub(v_tl.dts[v_start] as i64);
    let (ctts_shift, rel_v_media_time) = if rel_media_time_signed < 0 {
        (-rel_media_time_signed, 0u64)
    } else {
        (0i64, rel_media_time_signed as u64)
    };
    let trimmed_v_ctts = v_tl.ctts.as_ref().map(|(version, expanded)| {
        let slice = &expanded[v_start..v_end];
        if ctts_shift != 0 {
            let shifted: Vec<i64> = slice.iter().map(|&v| v.saturating_add(ctts_shift)).collect();
            (*version, rle_compress_i64(&shifted))
        } else {
            (*version, rle_compress_i64(slice))
        }
    });

    let full_media_movie_dur =
        scale_ticks(trimmed_v_media_dur, v_timescale, out_movie_timescale).max(1);
    let mut trimmed_v_elst: Vec<ElstEntry> = Vec::new();
    if new_v_empty_movie_ticks > 0
        || rel_v_media_time > 0
        || trimmed_v_playable_movie_dur != full_media_movie_dur
    {
        if new_v_empty_movie_ticks > 0 {
            trimmed_v_elst.push(ElstEntry {
                segment_duration: new_v_empty_movie_ticks,
                media_time: -1,
                media_rate_integer: 1,
                media_rate_fraction: 0,
            });
        }
        trimmed_v_elst.push(ElstEntry {
            segment_duration: trimmed_v_playable_movie_dur,
            media_time: rel_v_media_time as i64,
            media_rate_integer: 1,
            media_rate_fraction: 0,
        });
    }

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
        if &track.handler_type != b"soun" || track.sample_count == 0 {
            continue;
        }
        if track.stts.is_empty() {
            return Err(invalid_data("audio track has samples but empty stts"));
        }
        if track.mdhd.timescale == 0 {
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
        &trimmed_v_elst,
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
            b"trak" => tracks.push(parse_trak(b.payload, file_size)?),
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

fn parse_trak(payload: &[u8], file_size: u64) -> io::Result<ParsedTrack> {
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

    if sample_count > 0 {
        if fixed_sample_size != 0 {
            let total_fixed_bytes = u64::try_from(sample_count)
                .ok()
                .and_then(|c| c.checked_mul(u64::from(fixed_sample_size)))
                .ok_or_else(|| invalid_data("stsz fixed sample size overflow"))?;
            if total_fixed_bytes > file_size {
                return Err(invalid_data(
                    "stsz fixed sample byte size exceeds MP4 file size",
                ));
            }
        }
        validate_stsz_against_chunks(
            sample_count,
            fixed_sample_size,
            &stsc,
            &chunk_offsets,
            file_size,
        )?;
        if &handler_type == b"soun" && stts.is_empty() {
            return Err(invalid_data("audio track has samples but empty stts"));
        }
    }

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

/// Validate `stsz` `sample_count` against `stsc`/`stco`/`co64` chunk capacity and `file_size`
/// without allocating per-sample vectors, preventing OOM panics on malformed files (especially
/// when `fixed_sample_size != 0` allows a 12-byte `stsz` box to claim billions of samples).
fn validate_stsz_against_chunks(
    sample_count: usize,
    fixed_sample_size: u32,
    stsc: &[StscEntry],
    chunk_offsets: &[u64],
    file_size: u64,
) -> io::Result<()> {
    let num_chunks = chunk_offsets.len();
    let mut remaining = sample_count as u64;
    for (i, entry) in stsc.iter().enumerate() {
        if entry.first_chunk == 0 {
            return Err(invalid_data("invalid 0-based first_chunk in stsc"));
        }
        let chunk_start = (entry.first_chunk - 1) as usize;
        if chunk_start >= num_chunks {
            break;
        }
        let chunk_end = if i + 1 < stsc.len() {
            let next_first = stsc[i + 1].first_chunk;
            if next_first == 0 {
                return Err(invalid_data("invalid 0-based first_chunk in stsc"));
            }
            if next_first < entry.first_chunk {
                return Err(invalid_data("non-monotonic first_chunk in stsc"));
            }
            ((next_first - 1) as usize).min(num_chunks)
        } else {
            num_chunks
        };
        let spc = u64::from(entry.samples_per_chunk);
        if fixed_sample_size != 0 && spc > 0 {
            for &chunk_off in &chunk_offsets[chunk_start..chunk_end] {
                if remaining == 0 {
                    break;
                }
                let in_chunk = spc.min(remaining);
                let chunk_bytes = in_chunk
                    .checked_mul(u64::from(fixed_sample_size))
                    .ok_or_else(|| invalid_data("fixed sample chunk size overflow"))?;
                if chunk_off
                    .checked_add(chunk_bytes)
                    .is_none_or(|end| end > file_size)
                {
                    return Err(invalid_data(
                        "fixed-size sample chunk extends past end of MP4 file",
                    ));
                }
                remaining -= in_chunk;
            }
        } else {
            let run_samples = ((chunk_end - chunk_start) as u64).saturating_mul(spc);
            remaining = remaining.saturating_sub(run_samples);
        }
        if remaining == 0 {
            break;
        }
    }
    if remaining > 0 {
        return Err(invalid_data(
            "stsz sample_count exceeds stsc/stco chunk bounds",
        ));
    }
    Ok(())
}

/// Extract `(empty_movie_ticks, media_time)` from an `elst` box.
/// Returns `Some((0, 0))` when `elst` is empty, or `None` when all entries are empty edits.
fn extract_elst_anchor(elst: &[ElstEntry]) -> Option<(u64, u64)> {
    if elst.is_empty() {
        return Some((0, 0));
    }
    let mut empty_movie_ticks = 0u64;
    for entry in elst {
        if entry.media_time < 0 {
            empty_movie_ticks = empty_movie_ticks.saturating_add(entry.segment_duration);
        } else {
            return Some((empty_movie_ticks, entry.media_time as u64));
        }
    }
    None
}

struct VideoTimeline {
    dts: Vec<u64>,
    durs: Vec<u32>,
    ctts: Option<(u8, Vec<i64>)>,
    pts: Vec<i64>,
    empty_secs: f64,
    elst_media_time: i64,
    movie_end_secs: f64,
}

fn compute_video_timeline(video: &ParsedTrack, in_movie_timescale: u32) -> io::Result<VideoTimeline> {
    let (dts, durs) = expand_stts(&video.stts, video.sample_count)?;
    let ctts = match &video.ctts {
        Some((ver, entries)) => Some((*ver, expand_ctts(entries, video.sample_count)?)),
        None => None,
    };

    let mut pts = Vec::with_capacity(video.sample_count);
    for i in 0..video.sample_count {
        let base = i64::try_from(dts[i]).unwrap_or(i64::MAX);
        let offset = ctts.as_ref().map_or(0, |(_, offsets)| offsets[i]);
        pts.push(base.saturating_add(offset));
    }

    let (empty_movie_ticks, media_time_u64) = extract_elst_anchor(&video.elst).unwrap_or((0, 0));
    let movie_ts = if in_movie_timescale > 0 {
        in_movie_timescale
    } else {
        video.mdhd.timescale.max(1)
    };
    let empty_secs = empty_movie_ticks as f64 / movie_ts as f64;
    let elst_media_time = i64::try_from(media_time_u64).unwrap_or(i64::MAX);

    let v_max_end_pts = (0..video.sample_count)
        .map(|i| pts[i].saturating_add(i64::from(durs[i])))
        .max()
        .unwrap_or(0);
    let movie_end_secs = empty_secs
        + v_max_end_pts.saturating_sub(elst_media_time).max(0) as f64
            / video.mdhd.timescale.max(1) as f64;

    Ok(VideoTimeline {
        dts,
        durs,
        ctts,
        pts,
        empty_secs,
        elst_media_time,
        movie_end_secs,
    })
}

fn build_cumulative_sample_bytes(track: &ParsedTrack) -> io::Result<Vec<u64>> {
    let mut cum = Vec::with_capacity(track.sample_count + 1);
    cum.push(0);
    let mut acc = 0u64;
    if track.fixed_sample_size != 0 {
        let sz = u64::from(track.fixed_sample_size);
        for _ in 0..track.sample_count {
            acc = acc.saturating_add(sz);
            cum.push(acc);
        }
    } else {
        if track.sample_sizes.len() < track.sample_count {
            return Err(invalid_data("stsz sample count mismatch"));
        }
        for &sz in &track.sample_sizes[..track.sample_count] {
            acc = acc.saturating_add(u64::from(sz));
            cum.push(acc);
        }
    }
    Ok(cum)
}

fn estimate_fixed_container_overhead(parsed: &ParsedMp4, video: &ParsedTrack) -> u64 {
    let ftyp = parsed.raw_ftyp.as_ref().map_or(28u64, |b| b.len() as u64);
    let moov_extra: u64 = parsed.moov_extra_boxes.iter().map(|b| b.len() as u64).sum();
    let video_extra: u64 = video.extra_boxes.iter().map(|b| b.len() as u64).sum();
    let vmhd = video.raw_media_header.as_ref().map_or(20u64, |b| b.len() as u64);
    // moov(8) + mvhd(120) + video trak/tkhd/edts/mdia/mdhd/minf/dinf/stbl/table headers + small margin
    let video_fixed_headers = 512u64
        .saturating_add(video.raw_hdlr.len() as u64)
        .saturating_add(vmhd)
        .saturating_add(video.raw_stsd.len() as u64)
        .saturating_add(video_extra);
    ftyp.saturating_add(128)
        .saturating_add(moov_extra)
        .saturating_add(video_fixed_headers)
}

fn estimate_audio_track_fixed_overhead(track: &ParsedTrack) -> u64 {
    let extra: u64 = track.extra_boxes.iter().map(|b| b.len() as u64).sum();
    let smhd = track.raw_media_header.as_ref().map_or(16u64, |b| b.len() as u64);
    // trak/tkhd/edts/mdia/mdhd/minf/dinf/stbl/stts/stsc/stsz+co64 headers + small margin
    448u64
        .saturating_add(track.raw_hdlr.len() as u64)
        .saturating_add(smhd)
        .saturating_add(track.raw_stsd.len() as u64)
        .saturating_add(extra)
}

/// Expand `stts` into cumulative DTS (`len == sample_count + 1`) and per-sample durations.
fn expand_stts(stts: &[(u32, u32)], sample_count: usize) -> io::Result<(Vec<u64>, Vec<u32>)> {
    if sample_count > 0 && stts.is_empty() {
        return Err(invalid_data("track has samples but empty stts"));
    }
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

/// Find the 0-based index of the first valid sync sample (or 0 if absent).
fn find_first_keyframe(sample_count: usize, stss: Option<&[u32]>) -> usize {
    if sample_count == 0 {
        return 0;
    }
    if let Some(syncs) = stss {
        for &sync_1based in syncs {
            if let Some(idx) = sync_1based.checked_sub(1).map(|i| i as usize)
                && idx < sample_count
            {
                return idx;
            }
        }
    }
    0
}

/// Find the 0-based video sample index of the keyframe with the largest presentation time (PTS)
/// `<= target_pts`. Falls back to the first valid keyframe if all keyframes are after `target_pts`.
fn find_keyframe_at_or_before_pts(pts: &[i64], stss: Option<&[u32]>, target_pts: i64) -> usize {
    let sample_count = pts.len();
    if sample_count == 0 {
        return 0;
    }
    match stss {
        Some(syncs) if !syncs.is_empty() => {
            let mut chosen: Option<(i64, usize)> = None;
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
                let p = pts[idx];
                if p <= target_pts && chosen.is_none_or(|(best_p, _)| p >= best_p) {
                    chosen = Some((p, idx));
                }
            }
            chosen.map(|(_, idx)| idx).or(first_valid).unwrap_or(0)
        }
        _ => {
            // Absent `stss` means all samples are sync samples per ISO/IEC 14496-12.
            let mut chosen: Option<(i64, usize)> = None;
            for (idx, &p) in pts.iter().enumerate() {
                if p <= target_pts && chosen.is_none_or(|(best_p, _)| p >= best_p) {
                    chosen = Some((p, idx));
                }
            }
            chosen.map(|(_, idx)| idx).unwrap_or(0)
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
    if track.sample_count > 0 && track.stts.is_empty() {
        return Err(invalid_data("audio track has samples but empty stts"));
    }
    let (a_dts, a_durs) = expand_stts(&track.stts, track.sample_count)?;
    let a_total = *a_dts.last().unwrap_or(&0);
    if a_total == 0 {
        return Ok(None);
    }

    // Derive anchor (t_anchor_secs on movie timeline <-> m_anchor_samples on audio media timeline)
    // from the input track's `elst` (if present).
    let Some((empty_movie_ticks, m_anchor_samples)) = extract_elst_anchor(&track.elst) else {
        return Ok(None);
    };
    let ts = if in_movie_timescale > 0 {
        in_movie_timescale
    } else {
        out_movie_timescale
    };
    let t_anchor_secs = empty_movie_ticks as f64 / ts as f64;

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
    let max_movie_dur = trimmed_video_movie_dur.saturating_sub(new_empty_movie_ticks);
    if max_movie_dur == 0 {
        // Empty edit delay rounded up to or beyond the trimmed video duration: no playable audio
        // falls within the trimmed clip range.
        return Ok(None);
    }
    let playable_movie_dur = scale_ticks(playable_samples, a_timescale, out_movie_timescale)
        .min(max_movie_dur)
        .max(1);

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
            let to_read = remaining.min(copy_buf.len() as u64) as usize;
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
    elst: &[ElstEntry],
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
    write_edts(buf, elst);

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

        // estimate_trimmed_bytes delegates to exact GOP/sample estimation and tracks real output.
        let info = probe_mp4(&input_path).unwrap();
        assert_eq!(estimate_trimmed_bytes(&info, 4.0, 2.0), 0);
        assert_eq!(info.keyframe_times_secs(), &[0.0, 2.0, 4.0, 6.0]);
        let half_end = info.duration_secs / 2.0;
        let half_est = estimate_trimmed_bytes(&info, 0.0, half_end);
        assert_eq!(half_est, info.estimate_trimmed_bytes_exact(0.0, half_end));
        let half_out = dir.join("half.mp4");
        let half_res = trim_mp4(&input_path, &half_out, 0.0, half_end).unwrap();
        assert!(
            half_est >= half_res.output_bytes
                && half_est - half_res.output_bytes < 1024,
            "exact estimate {half_est} should closely track actual output {}",
            half_res.output_bytes
        );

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

    /// Build a synthetic B-frame MP4 on disk (video with `ctts` + optional `elst`, plus 48 kHz AAC audio)
    /// to test OBS/ShadowPlay/iPhone B-frame preservation and A/V sync.
    fn write_synthetic_bframe_mp4(
        path: &Path,
        video_elst: &[ElstEntry],
        ctts_version: u8,
        ctts_pattern: &[i64; 4],
        num_gops: usize,
    ) {
        let v_timescale = 90_000u32;
        let frame_dur = 3_000u32; // 30 fps
        let gop_frames = 12usize; // 0.4s per GOP (3 mini-GOPs of 4 frames)
        let total_v_frames = num_gops * gop_frames;

        let mut mdat_payload = Vec::new();
        let mut v_locs = Vec::with_capacity(total_v_frames);
        for i in 0..total_v_frames {
            let off = mdat_payload.len() as u64;
            let b = (i as u16).to_be_bytes();
            let sample = [0, 0, 0, 6, 0x41, b[0], b[1], 0xAA, 0xBB, 0xCC];
            mdat_payload.extend_from_slice(&sample);
            v_locs.push(SampleLocation {
                file_offset: off,
                size: sample.len() as u32,
                sample_desc_index: 1,
            });
        }

        // Audio: 48 kHz AAC, 1024 samples/frame (~21.33 ms), covering full clip + priming.
        let total_secs = (total_v_frames as f64 / 30.0) + 0.5;
        let a_count = ((total_secs * 48_000.0) / 1024.0).ceil() as usize;
        let mut a_locs = Vec::with_capacity(a_count);
        for i in 0..a_count {
            let off = mdat_payload.len() as u64;
            let b = (i as u16).to_be_bytes();
            let sample = [0x21, 0x10, b[0], b[1], 0x5A, 0xA5];
            mdat_payload.extend_from_slice(&sample);
            a_locs.push(SampleLocation {
                file_offset: off,
                size: sample.len() as u32,
                sample_desc_index: 1,
            });
        }

        let v_media_dur = total_v_frames as u64 * u64::from(frame_dur);
        let v_empty_ticks: u64 = video_elst
            .iter()
            .filter(|e| e.media_time < 0)
            .map(|e| e.segment_duration)
            .sum();
        let movie_dur = v_empty_ticks + v_media_dur;

        let mut v_ctts_expanded = Vec::with_capacity(total_v_frames);
        for i in 0..total_v_frames {
            v_ctts_expanded.push(ctts_pattern[i % 4]);
        }
        let v_ctts_rle = rle_compress_i64(&v_ctts_expanded);
        let v_stss: Vec<u32> = (0..num_gops).map(|g| (g * gop_frames + 1) as u32).collect();

        let v_track = ParsedTrack {
            tkhd: ParsedTkhd {
                flags: 3,
                layer: 0,
                alternate_group: 0,
                volume: 0,
                matrix: UNITY_MATRIX,
                width: 1920,
                height: 1080,
            },
            elst: video_elst.to_vec(),
            mdhd: ParsedMdhd {
                timescale: v_timescale,
                duration: v_media_dur,
                language: 0x55C4,
            },
            handler_type: *b"vide",
            raw_hdlr: minimal_hdlr_vide_box(),
            raw_media_header: None,
            raw_stsd: minimal_stsd_box(),
            stsd_width: 1920,
            stsd_height: 1080,
            stts: vec![(total_v_frames as u32, frame_dur)],
            ctts: Some((ctts_version, v_ctts_rle.clone())),
            stss: Some(v_stss.clone()),
            sample_count: total_v_frames,
            fixed_sample_size: 0,
            sample_sizes: v_locs.iter().map(|l| l.size).collect(),
            stsc: vec![StscEntry {
                first_chunk: 1,
                samples_per_chunk: total_v_frames as u32,
                sample_description_index: 1,
            }],
            chunk_offsets: vec![0],
            extra_boxes: Vec::new(),
        };

        let mut hdlr_soun = vec![0u8; 24];
        hdlr_soun[8..12].copy_from_slice(b"soun");
        let a_media_dur = a_count as u64 * 1024;
        let a_track = ParsedTrack {
            tkhd: ParsedTkhd {
                flags: 3,
                layer: 0,
                alternate_group: 1,
                volume: 0x0100,
                matrix: UNITY_MATRIX,
                width: 0,
                height: 0,
            },
            elst: vec![ElstEntry {
                segment_duration: scale_ticks(a_media_dur - 1024, 48_000, v_timescale),
                media_time: 1024,
                media_rate_integer: 1,
                media_rate_fraction: 0,
            }],
            mdhd: ParsedMdhd {
                timescale: 48_000,
                duration: a_media_dur,
                language: 0x55C4,
            },
            handler_type: *b"soun",
            raw_hdlr: make_box(b"hdlr", &hdlr_soun),
            raw_media_header: None,
            raw_stsd: minimal_stsd_box(),
            stsd_width: 0,
            stsd_height: 0,
            stts: vec![(a_count as u32, 1024)],
            ctts: None,
            stss: None,
            sample_count: a_count,
            fixed_sample_size: 0,
            sample_sizes: a_locs.iter().map(|l| l.size).collect(),
            stsc: vec![StscEntry {
                first_chunk: 1,
                samples_per_chunk: a_count as u32,
                sample_description_index: 1,
            }],
            chunk_offsets: vec![a_locs[0].file_offset],
            extra_boxes: Vec::new(),
        };

        let a_prep = PreparedTrimAudio {
            orig: &a_track,
            locations: a_locs.clone(),
            stts: vec![(a_count as u32, 1024)],
            media_duration: a_media_dur,
            tkhd_duration: a_track.elst[0].segment_duration,
            elst: a_track.elst.clone(),
        };

        let ftyp = build_default_ftyp();
        let mut moov = Vec::new();
        let mut co64_patches = Vec::new();
        let moov_start = begin_box(&mut moov, b"moov");
        write_mvhd(&mut moov, v_timescale, movie_dur, 3);
        write_trimmed_video_trak(
            &mut moov,
            &v_track,
            movie_dur,
            video_elst,
            v_media_dur,
            &[(total_v_frames as u32, frame_dur)],
            Some(&(ctts_version, v_ctts_rle)),
            Some(&v_stss),
            &[(total_v_frames as u32, 1)],
            &v_locs,
            &[0],
            &mut co64_patches,
        );
        write_trimmed_audio_trak(
            &mut moov,
            2,
            &a_prep,
            &[(a_count as u32, 1)],
            &[a_locs[0].file_offset],
            &mut co64_patches,
        );
        end_box(&mut moov, moov_start).unwrap();

        let mdat_data_start = ftyp.len() as u64 + moov.len() as u64 + 8;
        for (pos, rel) in co64_patches {
            moov[pos..pos + 8].copy_from_slice(&(mdat_data_start + rel).to_be_bytes());
        }

        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&moov);
        out.extend_from_slice(&((mdat_payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(&mdat_payload);
        fs::write(path, out).unwrap();
    }

    #[test]
    fn trim_bframe_mp4_preserves_video_elst_and_ctts_av_sync() {
        let dir = unique_temp_dir("bframe");

        // 1. OBS/FFmpeg style: ctts v0 [6000, 12000, 3000, 3000] + video elst media_time = 6000.
        //    4 GOPs * 12 frames = 48 frames (1.6s at 30 fps), keyframes at 0.0, 0.4, 0.8, 1.2s.
        let obs_in = dir.join("obs_bframe.mp4");
        write_synthetic_bframe_mp4(
            &obs_in,
            &[ElstEntry {
                segment_duration: 144_000,
                media_time: 6_000,
                media_rate_integer: 1,
                media_rate_fraction: 0,
            }],
            0,
            &[6_000, 12_000, 3_000, 3_000],
            4,
        );

        let obs_info = probe_mp4(&obs_in).unwrap();
        assert_eq!(obs_info.keyframe_times_secs(), &[0.0, 0.4, 0.8, 1.2]);
        assert!((obs_info.snapped_start_secs(0.5) - 0.4).abs() < 1e-6);

        // Trim [0.5s, 1.2s] -> snaps to keyframe 12 (0.4s), ends at 1.2s (24 frames).
        let obs_out = dir.join("obs_trim.mp4");
        let res = trim_mp4(&obs_in, &obs_out, 0.5, 1.2).unwrap();
        assert!((res.actual_start_secs - 0.4).abs() < 1e-6);
        assert!((res.actual_end_secs - 1.2).abs() < 1e-6);
        assert_eq!(res.video_samples, 24);

        let trimmed_meta = parse_mp4_metadata(&obs_out).unwrap();
        let tv = trimmed_meta
            .tracks
            .iter()
            .find(|t| &t.handler_type == b"vide")
            .unwrap();
        assert_eq!(tv.elst.len(), 1, "trimmed B-frame video must preserve elst");
        assert_eq!(tv.elst[0].media_time, 6_000);
        assert_eq!(tv.elst[0].segment_duration, 72_000); // 0.8s @ 90 kHz
        assert!(tv.ctts.is_some());

        // Verify audio starts aligned at 0.4s (zero B-frame 66.7ms drift):
        // At 0.4s, m_target = 1024 + 0.4 * 48000 = 20224 samples.
        // j_target = floor(20224 / 1024) = 19, start_idx = 18 (dts = 18432), media_time = 20224 - 18432 = 1792.
        let ta = trimmed_meta
            .tracks
            .iter()
            .find(|t| &t.handler_type == b"soun")
            .unwrap();
        assert_eq!(ta.elst.len(), 1);
        assert_eq!(ta.elst[0].media_time, 1792);

        // 2. Mid-mini-GOP cut [0.4s, 0.4 + 2/30s]: P-frame at idx 13 has pts = 0.5s >= end,
        //    but B-frame at idx 14 has pts = 0.4333s < end, so idx 13 AND 14 must be retained
        //    and video elst must cap presentation duration to 2/30s (6000 ticks).
        let mid_out = dir.join("obs_mid_gop.mp4");
        let mid_res = trim_mp4(&obs_in, &mid_out, 0.4, 0.4 + 2.0 / 30.0).unwrap();
        assert_eq!(
            mid_res.video_samples, 3,
            "must retain reference P-frame + dependent B-frame"
        );
        assert!((mid_res.actual_end_secs - (0.4 + 2.0 / 30.0)).abs() < 1e-6);
        let mid_meta = parse_mp4_metadata(&mid_out).unwrap();
        let mid_v = mid_meta
            .tracks
            .iter()
            .find(|t| &t.handler_type == b"vide")
            .unwrap();
        assert_eq!(mid_v.elst.len(), 1);
        assert_eq!(mid_v.elst[0].media_time, 6_000);
        assert_eq!(mid_v.elst[0].segment_duration, 6_000); // 2/30s

        // 3. Input video elst with leading 200 ms empty delay (18000 ticks @ 90 kHz):
        let delayed_in = dir.join("delayed_video.mp4");
        write_synthetic_bframe_mp4(
            &delayed_in,
            &[
                ElstEntry {
                    segment_duration: 18_000,
                    media_time: -1,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                },
                ElstEntry {
                    segment_duration: 144_000,
                    media_time: 6_000,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                },
            ],
            0,
            &[6_000, 12_000, 3_000, 3_000],
            4,
        );
        let delayed_out = dir.join("delayed_trim.mp4");
        let delayed_res = trim_mp4(&delayed_in, &delayed_out, 0.05, 1.0).unwrap();
        assert!((delayed_res.actual_start_secs - 0.05).abs() < 1e-6);
        let delayed_meta = parse_mp4_metadata(&delayed_out).unwrap();
        let dv = delayed_meta
            .tracks
            .iter()
            .find(|t| &t.handler_type == b"vide")
            .unwrap();
        assert_eq!(dv.elst.len(), 2);
        assert_eq!(dv.elst[0].media_time, -1);
        assert_eq!(dv.elst[0].segment_duration, 13_500); // 150 ms remaining empty edit
        assert_eq!(dv.elst[1].media_time, 6_000);

        // 4. QuickTime/iPhone ctts v1 with negative offset on keyframe -> shifted cleanly so
        //    output never emits invalid negative media_time in elst.
        let qt_in = dir.join("qt_neg_ctts.mp4");
        write_synthetic_bframe_mp4(&qt_in, &[], 1, &[-3_000, 3_000, -6_000, -6_000], 3);
        let qt_out = dir.join("qt_trim.mp4");
        let qt_res = trim_mp4(&qt_in, &qt_out, 0.45, 1.0).unwrap();
        assert!(qt_res.video_samples > 0);
        let qt_meta = parse_mp4_metadata(&qt_out).unwrap();
        let qv = qt_meta
            .tracks
            .iter()
            .find(|t| &t.handler_type == b"vide")
            .unwrap();
        for e in &qv.elst {
            assert!(
                e.media_time >= -1,
                "elst media_time must never be < -1 (got {})",
                e.media_time
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_fixed_stsz_and_empty_audio_stts_rejected_without_oom() {
        let dir = unique_temp_dir("stsz_audio_malformed");
        let out_path = dir.join("out.mp4");

        // 1. Fixed sample size != 0 with sample_count = u32::MAX (would OOM if unchecked!).
        let stsz_huge_fixed = make_box(
            b"stsz",
            &[
                0, 0, 0, 0, // version + flags
                0, 0, 0, 1, // fixed_sample_size = 1
                0xFF, 0xFF, 0xFF, 0xFF, // sample_count = u32::MAX!
            ],
        );
        let stbl_huge = make_box(
            b"stbl",
            &[
                minimal_stsd_box(),
                make_box(b"stts", &[0, 0, 0, 0, 0, 0, 0, 1, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 1]),
                stsz_huge_fixed,
                make_box(b"stsc", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 1]),
                make_box(b"stco", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]),
            ]
            .concat(),
        );
        let huge_fixed_mp4 = make_box(
            b"moov",
            &[
                minimal_mvhd_box(),
                make_box(
                    b"trak",
                    &[
                        minimal_tkhd_box(),
                        make_box(
                            b"mdia",
                            &[minimal_mdhd_box(), minimal_hdlr_vide_box(), make_box(b"minf", &stbl_huge)]
                                .concat(),
                        ),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        let p_huge = dir.join("huge_fixed_stsz.mp4");
        fs::write(&p_huge, &huge_fixed_mp4).unwrap();
        assert!(probe_mp4(&p_huge).is_err());
        assert!(trim_mp4(&p_huge, &out_path, 0.0, 1.0).is_err());

        // 2. Fixed sample size != 0 where total bytes fit in file, but stsc/stco only covers 2 samples
        //    while stsz declares 10 samples -> rejected by chunk-bounds validation.
        let stsz_over_chunks = make_box(
            b"stsz",
            &[0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 10], // fixed_size=4, count=10 (40 bytes)
        );
        let stbl_over = make_box(
            b"stbl",
            &[
                minimal_stsd_box(),
                make_box(b"stts", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 10, 0, 0, 0, 1]),
                stsz_over_chunks,
                make_box(b"stsc", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 1]),
                make_box(b"stco", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]),
            ]
            .concat(),
        );
        let over_chunks_mp4 = make_box(
            b"moov",
            &[
                minimal_mvhd_box(),
                make_box(
                    b"trak",
                    &[
                        minimal_tkhd_box(),
                        make_box(
                            b"mdia",
                            &[minimal_mdhd_box(), minimal_hdlr_vide_box(), make_box(b"minf", &stbl_over)]
                                .concat(),
                        ),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        let p_over = dir.join("over_chunks_fixed.mp4");
        fs::write(&p_over, &over_chunks_mp4).unwrap();
        assert!(probe_mp4(&p_over).is_err());
        assert!(trim_mp4(&p_over, &out_path, 0.0, 1.0).is_err());

        // 3. Audio track with sample_count > 0 and empty stts must be rejected.
        let mut hdlr_soun = vec![0u8; 24];
        hdlr_soun[8..12].copy_from_slice(b"soun");
        let valid_v_stbl = make_box(
            b"stbl",
            &[
                minimal_stsd_box(),
                make_box(b"stts", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 30]),
                make_box(b"stsz", &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 4]),
                make_box(b"stsc", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]),
                make_box(b"stco", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]),
            ]
            .concat(),
        );
        let empty_stts_a_stbl = make_box(
            b"stbl",
            &[
                minimal_stsd_box(),
                make_box(b"stts", &[0, 0, 0, 0, 0, 0, 0, 0]), // 0 entries!
                make_box(b"stsz", &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 4]),
                make_box(b"stsc", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]),
                make_box(b"stco", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]),
            ]
            .concat(),
        );
        let bad_audio_mp4 = make_box(
            b"moov",
            &[
                minimal_mvhd_box(),
                make_box(
                    b"trak",
                    &[
                        minimal_tkhd_box(),
                        make_box(
                            b"mdia",
                            &[minimal_mdhd_box(), minimal_hdlr_vide_box(), make_box(b"minf", &valid_v_stbl)]
                                .concat(),
                        ),
                    ]
                    .concat(),
                ),
                make_box(
                    b"trak",
                    &[
                        minimal_tkhd_box(),
                        make_box(
                            b"mdia",
                            &[
                                minimal_mdhd_box(),
                                make_box(b"hdlr", &hdlr_soun),
                                make_box(b"minf", &empty_stts_a_stbl),
                            ]
                            .concat(),
                        ),
                    ]
                    .concat(),
                ),
            ]
            .concat(),
        );
        let p_bad_audio = dir.join("empty_audio_stts.mp4");
        fs::write(&p_bad_audio, &bad_audio_mp4).unwrap();
        assert!(probe_mp4(&p_bad_audio).is_err());
        assert!(trim_mp4(&p_bad_audio, &out_path, 0.0, 1.0).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_trimmed_audio_drops_track_when_max_movie_dur_rounds_to_zero() {
        // Construct an audio track whose `t_anchor_secs` is just 0.3 ms before `actual_end_secs`,
        // while `out_movie_timescale` is 1000 Hz (1 tick = 1 ms), so `new_empty_movie_ticks`
        // rounds UP to `trimmed_video_movie_dur` -> `max_movie_dur == 0`.
        // Previously this bypassed the clamp and returned a full audio track exceeding video duration!
        let mut hdlr_soun = vec![0u8; 24];
        hdlr_soun[8..12].copy_from_slice(b"soun");
        let track = ParsedTrack {
            tkhd: ParsedTkhd {
                flags: 3,
                layer: 0,
                alternate_group: 1,
                volume: 0x0100,
                matrix: UNITY_MATRIX,
                width: 0,
                height: 0,
            },
            // Empty edit of 999_700 ticks at 1_000_000 Hz -> t_anchor_secs = 0.9997 s.
            elst: vec![
                ElstEntry {
                    segment_duration: 999_700,
                    media_time: -1,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                },
                ElstEntry {
                    segment_duration: 500_000,
                    media_time: 1024,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                },
            ],
            mdhd: ParsedMdhd {
                timescale: 48_000,
                duration: 4 * 1024,
                language: 0x55C4,
            },
            handler_type: *b"soun",
            raw_hdlr: make_box(b"hdlr", &hdlr_soun),
            raw_media_header: None,
            raw_stsd: minimal_stsd_box(),
            stsd_width: 0,
            stsd_height: 0,
            stts: vec![(4, 1024)],
            ctts: None,
            stss: None,
            sample_count: 4,
            fixed_sample_size: 4,
            sample_sizes: Vec::new(),
            stsc: vec![StscEntry {
                first_chunk: 1,
                samples_per_chunk: 4,
                sample_description_index: 1,
            }],
            chunk_offsets: vec![0],
            extra_boxes: Vec::new(),
        };

        // Video range [0.0, 1.0s] with out_movie_timescale = 1000 Hz => trimmed_video_movie_dur = 1000.
        // remaining_delay_secs = 0.9997s => round(999.7) = 1000 == trimmed_video_movie_dur => max_movie_dur == 0.
        let res = prepare_trimmed_audio(&track, 1_000_000, 1_000, 0.0, 1.0, 1_000, 1024)
            .expect("should not error");
        assert!(
            res.is_none(),
            "audio track with max_movie_dur == 0 must be dropped instead of bypassing duration clamp"
        );
    }

    #[test]
    fn exact_gop_byte_index_and_fit_end_for_max_bytes() {
        let dir = unique_temp_dir("gop_index");
        let input_path = dir.join("vbr_clip.mp4");

        // Build a strongly VBR 8s 30fps H.264 clip (keyframes at 0.0, 2.0, 4.0, 6.0s):
        //   GOP 0 (frames   0..60 ):  100 B/frame  (~6 KB)
        //   GOP 1 (frames  60..120): 40 KB IDR + 3 KB/frame (~217 KB)
        //   GOP 2 (frames 120..180):  800 B/frame (~48 KB)
        //   GOP 3 (frames 180..240):  100 B/frame  (~6 KB)
        // Plus 2 AAC audio tracks (~200 B/packet each).
        let sps = vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9];
        let pps = vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
        let mut extradata = Vec::new();
        for nal in [&sps, &pps] {
            extradata.extend_from_slice(&[0, 0, 0, 1]);
            extradata.extend_from_slice(nal);
        }

        let fps = 30u32;
        let total_frames = 240usize;
        let mut video = Vec::with_capacity(total_frames);
        for i in 0..total_frames {
            let is_kf = i % 60 == 0;
            let payload_len = match i {
                0..60 => 100,
                60 => 40_000,
                61..120 => 3_000,
                120..180 => 800,
                _ => 100,
            };
            let mut data = Vec::with_capacity(5 + payload_len);
            data.extend_from_slice(&[0, 0, 0, 1, if is_kf { 0x65 } else { 0x41 }]);
            data.resize(5 + payload_len, (i & 0xFF) as u8);
            video.push(EncodedPacket {
                pts: (i as i64 * SECOND) / i64::from(fps),
                is_keyframe: is_kf,
                data,
            });
        }

        let aac_step_100ns =
            ((i128::from(AAC_FRAME_SAMPLES) * i128::from(SECOND)) / i128::from(AUDIO_SAMPLE_RATE))
                as i64;
        let mut audio = Vec::new();
        for t in 0..2u8 {
            let mut pkts = Vec::with_capacity(375);
            for p in 0..375usize {
                let mut d = vec![0x21, 0x10, t];
                d.resize(200, (p & 0xFF) as u8);
                pkts.push(EncodedPacket {
                    pts: (p as i64) * aac_step_100ns,
                    is_keyframe: true,
                    data: d,
                });
            }
            audio.push(pkts);
        }

        let clip = ClipSnapshot::from_clip(Clip {
            format: VideoFormat {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps,
                ten_bit: false,
                extradata,
            },
            video,
            audio,
            audio_names: vec!["Mix".into(), "Mic".into()],
        });
        write_clip_mp4(&clip, &input_path).unwrap();

        let info = probe_mp4(&input_path).unwrap();

        // 1. Keyframe timestamps & start snapping.
        assert_eq!(info.keyframe_times_secs(), &[0.0, 2.0, 4.0, 6.0]);
        assert_eq!(info.snapped_start_secs(0.0), 0.0);
        assert_eq!(info.snapped_start_secs(1.95), 0.0);
        assert_eq!(info.snapped_start_secs(2.0), 2.0);
        assert_eq!(info.snapped_start_secs(3.4), 2.0);
        assert_eq!(info.snapped_start_secs(6.5), 6.0);

        // 2. Non-linear VBR accuracy: GOP 1 [2.0, 4.0] is far larger than GOP 0 [0.0, 2.0],
        //    and both estimates match actual trimmed output within ~1 KiB.
        let est_gop0 = info.estimate_trimmed_bytes_exact(0.0, 2.0);
        let est_gop1 = info.estimate_trimmed_bytes_exact(2.0, 4.0);
        assert_eq!(estimate_trimmed_bytes(&info, 2.0, 4.0), est_gop1);
        assert!(
            est_gop1 > est_gop0 * 4,
            "VBR GOP 1 estimate ({est_gop1}) must reflect bitrate spike over GOP 0 ({est_gop0})"
        );

        let gop0_out = dir.join("gop0.mp4");
        let gop0_res = trim_mp4(&input_path, &gop0_out, 0.0, 2.0).unwrap();
        assert!(
            est_gop0 >= gop0_res.output_bytes && est_gop0 - gop0_res.output_bytes < 2048,
            "GOP 0 estimate {est_gop0} vs actual {}",
            gop0_res.output_bytes
        );

        let gop1_out = dir.join("gop1.mp4");
        let gop1_res = trim_mp4(&input_path, &gop1_out, 2.0, 4.0).unwrap();
        assert!(
            est_gop1 >= gop1_res.output_bytes && est_gop1 - gop1_res.output_bytes < 2048,
            "GOP 1 estimate {est_gop1} vs actual {}",
            gop1_res.output_bytes
        );

        // Start snapping is respected: [2.7, 3.2] starts at keyframe 2.0s so equals [2.0, 3.2].
        assert_eq!(
            info.estimate_trimmed_bytes_exact(2.7, 3.2),
            info.estimate_trimmed_bytes_exact(2.0, 3.2)
        );

        // 3. fit_end_for_max_bytes:
        //    a) Budget too small for container + 1 frame -> None.
        assert_eq!(info.fit_end_for_max_bytes(0.0, 500), None);

        //    b) Budget larger than whole clip -> Some(info.duration_secs).
        let fit_all = info
            .fit_end_for_max_bytes(0.0, 10 * 1024 * 1024)
            .expect("full clip fits in 10 MB");
        assert!((fit_all - info.duration_secs).abs() < 1e-6);

        //    c) Mid-GOP budget (120 KB starting at 2.0s): fits inside GOP 1, and actual trim <= budget!
        let budget = 120 * 1024u64;
        let fitted_end = info
            .fit_end_for_max_bytes(2.0, budget)
            .expect("120 KB should fit partial GOP 1");
        assert!(fitted_end > 2.0 && fitted_end < 4.0);
        assert!(info.estimate_trimmed_bytes_exact(2.0, fitted_end) <= budget);
        let fitted_out = dir.join("fitted.mp4");
        let fitted_res = trim_mp4(&input_path, &fitted_out, 2.0, fitted_end).unwrap();
        assert!(
            fitted_res.output_bytes <= budget,
            "actual trimmed size {} exceeded budget {budget}",
            fitted_res.output_bytes
        );
        // Should be close to the budget (within ~1 video frame + audio packet + overhead margin).
        assert!(
            budget - fitted_res.output_bytes < 10 * 1024,
            "fit_end_for_max_bytes left too much unused budget: {} vs {budget}",
            fitted_res.output_bytes
        );

        //    d) Budget smaller than already-snapped [2.0..2.5] when start_secs = 2.5 -> None (never returns end <= start).
        let tiny_mid_budget = 60 * 1024u64; // 40 KB IDR + 15*3 KB = 85 KB > 60 KB
        assert_eq!(info.fit_end_for_max_bytes(2.5, tiny_mid_budget), None);

        //    e) Budget spanning from non-zero snapped start (2.5 -> 2.0s) into GOP 2 ([4.0..6.0]).
        let cross_gop_budget = 260 * 1024u64; // GOP 1 (~217 KB) + part of GOP 2
        let cross_end = info
            .fit_end_for_max_bytes(2.5, cross_gop_budget)
            .expect("260 KB should span GOP 1 + partial GOP 2");
        assert!(cross_end > 4.0 && cross_end < 6.0);
        assert!(info.estimate_trimmed_bytes_exact(2.5, cross_end) <= cross_gop_budget);
        let cross_out = dir.join("cross_gop.mp4");
        let cross_res = trim_mp4(&input_path, &cross_out, 2.5, cross_end).unwrap();
        assert!((cross_res.actual_start_secs - 2.0).abs() < 1e-6);
        assert!(cross_res.output_bytes <= cross_gop_budget);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trim_vfr_idle_hold_clamping_and_rangeless_keyframe_cut() {
        let dir = unique_temp_dir("vfr_idle");
        let input_path = dir.join("vfr_idle.mp4");

        let sps = vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9];
        let pps = vec![0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];
        let mut f0 = Vec::new();
        for nal in [&sps, &pps, &vec![0x65, 0x88, 0x00]] {
            f0.extend_from_slice(&[0, 0, 0, 1]);
            f0.extend_from_slice(nal);
        }
        let p = vec![0, 0, 0, 1, 0x41, 0x9A, 0x01];
        let kf2 = vec![0, 0, 0, 1, 0x65, 0x88, 0x02];

        // VFR timeline:
        //   frame 0 @ 0.0s (KF), dur 0.5s
        //   frame 1 @ 0.5s (P),  dur 0.5s
        //   frame 2 @ 1.0s (P),  dur 3.0s (idle hold until 4.0s!)
        //   frame 3 @ 4.0s (KF), dur 0.5s
        //   frame 4 @ 4.5s (P),  nominal last dur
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
                EncodedPacket { pts: 0, is_keyframe: true, data: f0 },
                EncodedPacket { pts: SECOND / 2, is_keyframe: false, data: p.clone() },
                EncodedPacket { pts: SECOND, is_keyframe: false, data: p.clone() },
                EncodedPacket { pts: 4 * SECOND, is_keyframe: true, data: kf2 },
                EncodedPacket { pts: 4 * SECOND + SECOND / 2, is_keyframe: false, data: p },
            ],
            audio: Vec::new(),
            audio_names: Vec::new(),
        });
        write_clip_mp4(&clip, &input_path).unwrap();

        // 1. Cut [1.2s, 2.5s] has NO keyframes in [1.2, 2.5]:
        //    snaps start down to KF 0 (0.0s), retains frames 0..3, and clamps frame 2's 3.0s idle hold
        //    down to 1.5s so total trimmed duration is 2.5s (225_000 ticks @ 90 kHz).
        let out_idle = dir.join("trim_idle.mp4");
        let res_idle = trim_mp4(&input_path, &out_idle, 1.2, 2.5).unwrap();
        assert!((res_idle.actual_start_secs - 0.0).abs() < 1e-6);
        assert!((res_idle.actual_end_secs - 2.5).abs() < 1e-6);
        assert_eq!(res_idle.video_samples, 3);
        let meta_idle = parse_mp4_metadata(&out_idle).unwrap();
        let v_idle = meta_idle.tracks.iter().find(|t| &t.handler_type == b"vide").unwrap();
        assert_eq!(v_idle.stss, Some(vec![1]));
        assert_eq!(v_idle.stts, vec![(2, 45_000), (1, 135_000)]);
        assert_eq!(v_idle.mdhd.duration, 225_000);

        // 2. Cut [4.0s, 4.2s] retains single frame at 4.0s clamped to 0.2s (18_000 ticks).
        let out_tail = dir.join("trim_tail.mp4");
        let res_tail = trim_mp4(&input_path, &out_tail, 4.0, 4.2).unwrap();
        assert_eq!(res_tail.video_samples, 1);
        let meta_tail = parse_mp4_metadata(&out_tail).unwrap();
        let v_tail = meta_tail.tracks.iter().find(|t| &t.handler_type == b"vide").unwrap();
        assert_eq!(v_tail.stts, vec![(1, 18_000)]);
        assert_eq!(v_tail.mdhd.duration, 18_000);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_stsc_ctts_co64_stco_rejected_without_panic() {
        let dir = unique_temp_dir("malformed_tables");
        let out_path = dir.join("out.mp4");

        let wrap_stbl = |stbl_children: Vec<Vec<u8>>| -> Vec<u8> {
            let stbl = make_box(b"stbl", &stbl_children.concat());
            make_box(
                b"moov",
                &[
                    minimal_mvhd_box(),
                    make_box(
                        b"trak",
                        &[
                            minimal_tkhd_box(),
                            make_box(
                                b"mdia",
                                &[minimal_mdhd_box(), minimal_hdlr_vide_box(), make_box(b"minf", &stbl)]
                                    .concat(),
                            ),
                        ]
                        .concat(),
                    ),
                ]
                .concat(),
            )
        };

        let valid_stts = make_box(b"stts", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 30]);
        let valid_stsz = make_box(b"stsz", &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 4]);
        let valid_stco = make_box(b"stco", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]);

        let cases: &[(&str, Vec<u8>)] = &[
            // 1. stsc with first_chunk == 0
            (
                "stsc_zero_first_chunk.mp4",
                wrap_stbl(vec![
                    minimal_stsd_box(),
                    valid_stts.clone(),
                    valid_stsz.clone(),
                    make_box(b"stsc", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1]),
                    valid_stco.clone(),
                ]),
            ),
            // 2. stsc with non-monotonic first_chunk (2 then 1)
            (
                "stsc_non_monotonic.mp4",
                wrap_stbl(vec![
                    minimal_stsd_box(),
                    valid_stts.clone(),
                    valid_stsz.clone(),
                    make_box(
                        b"stsc",
                        &[
                            0, 0, 0, 0, 0, 0, 0, 2, // 2 entries
                            0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 1, // first_chunk = 2
                            0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, // first_chunk = 1
                        ],
                    ),
                    make_box(b"stco", &[0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 16]),
                ]),
            ),
            // 3. stsc first_chunk > stco chunk count (uncovered samples)
            (
                "stsc_mismatched_stco.mp4",
                wrap_stbl(vec![
                    minimal_stsd_box(),
                    valid_stts.clone(),
                    valid_stsz.clone(),
                    make_box(b"stsc", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 1]),
                    valid_stco.clone(),
                ]),
            ),
            // 4. truncated stco entries
            (
                "stco_trunc.mp4",
                wrap_stbl(vec![
                    minimal_stsd_box(),
                    valid_stts.clone(),
                    valid_stsz.clone(),
                    make_box(b"stsc", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]),
                    make_box(b"stco", &[0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 0]),
                ]),
            ),
            // 5. truncated co64 entries
            (
                "co64_trunc.mp4",
                wrap_stbl(vec![
                    minimal_stsd_box(),
                    valid_stts.clone(),
                    valid_stsz.clone(),
                    make_box(b"stsc", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]),
                    make_box(b"co64", &[0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0]),
                ]),
            ),
            // 6. truncated ctts header & entries
            (
                "ctts_trunc_hdr.mp4",
                wrap_stbl(vec![
                    minimal_stsd_box(),
                    valid_stts.clone(),
                    valid_stsz.clone(),
                    make_box(b"stsc", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]),
                    valid_stco.clone(),
                    make_box(b"ctts", &[0, 0, 0, 0]),
                ]),
            ),
            (
                "ctts_trunc_entries.mp4",
                wrap_stbl(vec![
                    minimal_stsd_box(),
                    valid_stts,
                    valid_stsz,
                    make_box(b"stsc", &[0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]),
                    valid_stco,
                    make_box(b"ctts", &[0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 1, 0, 0, 0, 0]),
                ]),
            ),
        ];

        for (name, bytes) in cases {
            let p = dir.join(name);
            fs::write(&p, bytes).unwrap();
            assert!(probe_mp4(&p).is_err(), "{name}: probe_mp4 should return Err");
            assert!(
                trim_mp4(&p, &out_path, 0.0, 1.0).is_err(),
                "{name}: trim_mp4 should return Err"
            );
        }

        assert!(!out_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
