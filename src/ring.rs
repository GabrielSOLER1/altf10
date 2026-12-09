//! Low-fragmentation chunked ring buffer with zero-copy `Arc<Vec<u8>>` snapshots.
//!
//! Stores compressed video and multi-track audio payloads inside lazily allocated
//! 512 KiB slab chunks managed in a `VecDeque`, avoiding tens of thousands of rotating
//! per-packet heap allocations over a 2m30 (150 s) replay window.
//!
//! Taking a snapshot clones only the `Arc` handles of the referenced chunks (zero payload copies,
//! zero RAM spike). If the active tail chunk is shared with a live snapshot (`Arc::strong_count > 1`),
//! the next append immediately seals that chunk and starts a fresh chunk so shared chunks remain
//! strictly immutable without ever triggering copy-on-write full-chunk clones.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::clock::SECOND;
use crate::types::{ClipSnapshot, EncodedPacket, PacketRef, VideoFormat};

/// Backing size for standard slab chunks (512 KiB).
const CHUNK_SIZE: usize = 512 * 1024;

/// Maximum number of empty 512 KiB chunks retained for immediate reuse during steady-state rotation.
/// Excess chunks are dropped promptly so process RSS shrinks during idle/VFR periods.
const MAX_RECYCLE_CHUNKS: usize = 1;

/// Compact metadata describing a single packet stored inside `ChunkedSlab`.
#[derive(Clone, Copy, Debug)]
struct StoredPacket {
    pts: i64,
    chunk_id: u64,
    offset: u32,
    len: u32,
    is_keyframe: bool,
}

struct Chunk {
    id: u64,
    buf: Option<Arc<Vec<u8>>>,
    live_count: u32,
    is_oversized: bool,
}

/// Chunked byte arena with O(1) indexed access, zero-copy `Arc` sharing, lazy growth,
/// and front-to-back reclamation.
struct ChunkedSlab {
    chunks: VecDeque<Chunk>,
    /// Strictly consecutive chunk IDs: `chunks[idx].id == base_id + idx as u64`.
    base_id: u64,
    next_id: u64,
    recycle_pool: Vec<Vec<u8>>,
}

impl ChunkedSlab {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            base_id: 0,
            next_id: 0,
            recycle_pool: Vec::new(),
        }
    }

    fn alloc(&mut self, bytes: &[u8]) -> (u64, u32, u32) {
        if bytes.is_empty() {
            return (0, 0, 0);
        }

        let len = bytes.len();
        let len_u32 = u32::try_from(len).expect("encoded packet exceeds 4 GiB");

        // Packets larger than CHUNK_SIZE get a dedicated chunk so they never fail or fragment.
        if len > CHUNK_SIZE {
            let id = self.next_id;
            self.next_id += 1;
            self.chunks.push_back(Chunk {
                id,
                buf: Some(Arc::new(bytes.to_vec())),
                live_count: 1,
                is_oversized: true,
            });
            return (id, 0, len_u32);
        }

        // Append to the active tail chunk if it is a standard chunk, is NOT shared with any
        // live ClipSnapshot (`Arc::strong_count == 1`), and has enough remaining capacity.
        // If `strong_count > 1`, we seal the tail chunk immediately and start a fresh chunk
        // so shared chunks stay immutable with zero copy-on-write clones.
        if let Some(back) = self.chunks.back_mut()
            && !back.is_oversized
            && let Some(arc) = back.buf.as_mut()
            && Arc::strong_count(arc) == 1
            && let Some(vec) = Arc::get_mut(arc)
        {
            if back.live_count == 0 {
                vec.clear();
            }
            if vec.capacity().saturating_sub(vec.len()) >= len {
                let offset = vec.len() as u32;
                vec.extend_from_slice(bytes);
                back.live_count += 1;
                return (back.id, offset, len_u32);
            }
        }

        // Otherwise pop a recycled 512 KiB chunk or allocate a fresh one lazily.
        let mut buf = self
            .recycle_pool
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(CHUNK_SIZE));
        buf.clear();
        buf.extend_from_slice(bytes);

        let id = self.next_id;
        self.next_id += 1;
        self.chunks.push_back(Chunk {
            id,
            buf: Some(Arc::new(buf)),
            live_count: 1,
            is_oversized: false,
        });
        (id, 0, len_u32)
    }

    fn release(&mut self, pkt: StoredPacket) {
        if pkt.len == 0 {
            return;
        }
        let idx = (pkt.chunk_id - self.base_id) as usize;
        let live = {
            let chunk = &mut self.chunks[idx];
            debug_assert!(chunk.live_count > 0);
            chunk.live_count -= 1;
            chunk.live_count
        };

        if live == 0 {
            if idx == 0 {
                self.reclaim_front();
            } else if idx + 1 == self.chunks.len() {
                // Tail chunk became empty (including oversized or snapshot-sealed chunks):
                // pop empty tail chunks so their backing Arcs are reclaimed immediately.
                self.reclaim_back();
            } else {
                // Sealed interior chunk became empty before an older pinned chunk:
                // release its backing Arc immediately so RSS does not wait.
                let is_oversized = self.chunks[idx].is_oversized;
                if let Some(arc) = self.chunks[idx].buf.take() {
                    self.recycle_or_drop(arc, is_oversized);
                }
            }
        }
    }

    fn reclaim_front(&mut self) {
        while self.chunks.front().is_some_and(|c| c.live_count == 0) {
            let chunk = self.chunks.pop_front().unwrap();
            self.base_id += 1;
            if let Some(arc) = chunk.buf {
                self.recycle_or_drop(arc, chunk.is_oversized);
            }
        }
    }

    fn reclaim_back(&mut self) {
        while self.chunks.back().is_some_and(|c| c.live_count == 0) {
            let chunk = self.chunks.pop_back().unwrap();
            debug_assert_eq!(chunk.id + 1, self.next_id);
            self.next_id -= 1;
            if let Some(arc) = chunk.buf {
                self.recycle_or_drop(arc, chunk.is_oversized);
            }
        }
    }

    fn recycle_or_drop(&mut self, arc: Arc<Vec<u8>>, is_oversized: bool) {
        if let Ok(mut buf) = Arc::try_unwrap(arc)
            && !is_oversized
            && buf.capacity() == CHUNK_SIZE
            && self.recycle_pool.len() < MAX_RECYCLE_CHUNKS
        {
            buf.clear();
            self.recycle_pool.push(buf);
        }
        // Otherwise `arc` (or unwrapped `buf`) drops here. If a ClipSnapshot still holds
        // a clone of `arc`, the chunk remains alive until the save thread finishes.
    }

    fn clear(&mut self) {
        self.chunks.clear();
        self.recycle_pool.clear();
        self.base_id = self.next_id;
    }

    fn clear_and_shrink(&mut self) {
        self.chunks.clear();
        self.chunks.shrink_to_fit();
        self.recycle_pool.clear();
        self.recycle_pool.shrink_to_fit();
        self.base_id = self.next_id;
    }

    fn allocated_bytes(&self) -> usize {
        let active: usize = self
            .chunks
            .iter()
            .filter_map(|c| c.buf.as_ref())
            .map(|a| a.capacity())
            .sum();
        let pooled: usize = self.recycle_pool.iter().map(Vec::capacity).sum();
        active + pooled
    }
}

/// GOP-aligned, memory-bounded replay ring buffer for video + multi-track audio.
pub struct RingBuffer {
    keep_seconds: u32,
    max_bytes: usize,
    format: Option<VideoFormat>,
    slab: ChunkedSlab,
    video: VecDeque<StoredPacket>,
    audio: Vec<VecDeque<StoredPacket>>,
    audio_names: Vec<String>,
    bytes_used: usize,
}

impl RingBuffer {
    /// Create an empty replay ring buffer targeting `keep_seconds` retention and `max_bytes` ceiling.
    pub fn new(keep_seconds: u32, max_bytes: usize) -> Self {
        Self {
            keep_seconds,
            max_bytes,
            format: None,
            slab: ChunkedSlab::new(),
            video: VecDeque::new(),
            audio: Vec::new(),
            audio_names: Vec::new(),
            bytes_used: 0,
        }
    }

    /// Update retention duration, memory cap, and audio track layout at runtime.
    pub fn reconfigure(&mut self, keep_seconds: u32, max_bytes: usize, audio_names: Vec<String>) {
        self.keep_seconds = keep_seconds;
        self.max_bytes = max_bytes;

        if self.audio_names != audio_names {
            for track in &mut self.audio {
                while let Some(pkt) = track.pop_front() {
                    self.bytes_used = self.bytes_used.saturating_sub(pkt.len as usize);
                    self.slab.release(pkt);
                }
            }
            self.audio.resize_with(audio_names.len(), VecDeque::new);
            self.audio_names = audio_names;
        }

        self.trim_video();
        self.trim_audio();
    }

    /// Set or update the active video format.
    ///
    /// Clears existing buffered packets if codec, dimensions, FPS, or bit depth changed.
    /// If only `extradata` was previously empty (or updated on the same stream format),
    /// updates `extradata` in place without discarding buffered footage.
    pub fn set_format(&mut self, format: VideoFormat) {
        if let Some(existing) = &mut self.format {
            let same_stream = existing.codec == format.codec
                && existing.width == format.width
                && existing.height == format.height
                && existing.fps == format.fps
                && existing.ten_bit == format.ten_bit;
            if same_stream {
                if !format.extradata.is_empty() {
                    existing.extradata = format.extradata;
                }
                return;
            }
            self.clear();
        }
        self.format = Some(format);
    }

    /// Clear all buffered video and audio packets and release all slab memory.
    pub fn clear(&mut self) {
        self.video.clear();
        for track in &mut self.audio {
            track.clear();
        }
        self.slab.clear();
        self.bytes_used = 0;
    }

    /// Clear all buffered packets, active format, slab chunks, and recycle pool,
    /// shrinking internal queues so `allocated_bytes() == 0` (used by Pause mode).
    pub fn clear_and_shrink(&mut self) {
        self.format = None;
        self.video.clear();
        self.video.shrink_to_fit();
        for track in &mut self.audio {
            track.clear();
            track.shrink_to_fit();
        }
        self.slab.clear_and_shrink();
        self.bytes_used = 0;
    }

    /// Push a compressed video frame slice into the ring buffer without intermediate allocation.
    ///
    /// Leading non-keyframes arriving before the first keyframe are ignored so the
    /// buffer always begins on a decodable GOP boundary.
    pub fn push_video_slice(&mut self, pts: i64, is_keyframe: bool, data: &[u8]) {
        if self.video.is_empty() && !is_keyframe {
            return;
        }

        let (chunk_id, offset, len) = self.slab.alloc(data);
        self.video.push_back(StoredPacket {
            pts,
            chunk_id,
            offset,
            len,
            is_keyframe,
        });
        self.bytes_used += len as usize;

        self.trim_video();
        self.trim_audio();
    }

    /// Push a compressed AAC audio frame slice onto `track` (track 0 = full mix)
    /// without intermediate allocation.
    pub fn push_audio_slice(&mut self, track: usize, pts: i64, is_keyframe: bool, data: &[u8]) {
        if track >= self.audio.len() {
            self.audio.resize_with(track + 1, VecDeque::new);
        }

        let (chunk_id, offset, len) = self.slab.alloc(data);
        self.audio[track].push_back(StoredPacket {
            pts,
            chunk_id,
            offset,
            len,
            is_keyframe,
        });
        self.bytes_used += len as usize;

        if self.video.front().is_some() && self.max_bytes > 0 && self.bytes_used > self.max_bytes {
            // If audio pushed total bytes over `max_bytes`, drop oldest video GOPs first,
            // then `trim_audio()` evicts oldest audio if only 1 video GOP remains.
            self.trim_video();
        }
        self.trim_audio();
    }

    /// Push an owned compressed video packet into the ring buffer.
    pub fn push_video(&mut self, pkt: EncodedPacket) {
        self.push_video_slice(pkt.pts, pkt.is_keyframe, &pkt.data);
    }

    /// Push an owned compressed AAC audio packet onto `track` (track 0 = full mix).
    pub fn push_audio(&mut self, track: usize, pkt: EncodedPacket) {
        self.push_audio_slice(track, pkt.pts, pkt.is_keyframe, &pkt.data);
    }

    /// Snapshot the last `seconds` of buffered video + aligned audio tracks into a zero-copy
    /// `ClipSnapshot` backed by shared `Arc<Vec<u8>>` chunks.
    ///
    /// Starts at the latest keyframe at or before `newest - seconds * SECOND`, falling back to
    /// the earliest keyframe if less than `seconds` is buffered. Returns `None` if no video format
    /// has been set or no keyframe exists in the buffer yet.
    pub fn snapshot(&self, seconds: u32) -> Option<ClipSnapshot> {
        let format = self.format.clone()?;
        let newest = self.video.back()?.pts;
        let target = newest.saturating_sub(i64::from(seconds) * SECOND);

        let mut start_idx: Option<usize> = None;
        let mut earliest_kf: Option<usize> = None;

        for (i, pkt) in self.video.iter().enumerate() {
            if pkt.is_keyframe {
                if earliest_kf.is_none() {
                    earliest_kf = Some(i);
                }
                if pkt.pts <= target {
                    start_idx = Some(i);
                } else {
                    break;
                }
            }
        }

        let start_idx = start_idx.or(earliest_kf)?;
        let t0 = self.video[start_idx].pts;

        // O(1) mapping from slab chunk index to compact local chunk index inside ClipSnapshot.
        let mut slab_to_local = vec![u32::MAX; self.slab.chunks.len()];
        let mut chunks: Vec<Arc<Vec<u8>>> = Vec::new();
        let slab = &self.slab;

        let mut map_packet = |sp: StoredPacket| -> PacketRef {
            if sp.len == 0 {
                return PacketRef {
                    pts: sp.pts,
                    is_keyframe: sp.is_keyframe,
                    chunk_index: 0,
                    offset: 0,
                    len: 0,
                };
            }
            let slab_idx = (sp.chunk_id - slab.base_id) as usize;
            let local_idx = if slab_to_local[slab_idx] != u32::MAX {
                slab_to_local[slab_idx]
            } else {
                let idx = chunks.len() as u32;
                let arc = slab.chunks[slab_idx]
                    .buf
                    .as_ref()
                    .expect("live packet references active chunk");
                chunks.push(Arc::clone(arc));
                slab_to_local[slab_idx] = idx;
                idx
            };
            PacketRef {
                pts: sp.pts,
                is_keyframe: sp.is_keyframe,
                chunk_index: local_idx,
                offset: sp.offset,
                len: sp.len,
            }
        };

        let video_count = self.video.len() - start_idx;
        let mut video = Vec::with_capacity(video_count);
        for &sp in self.video.range(start_idx..) {
            video.push(map_packet(sp));
        }

        // Keep tail audio past `newest` during VFR `idle_frame_skip`, bounded at
        // `newest + 2 * SECOND` (matching `mux.rs` using `max(video_dur, audio_dur)`).
        let audio_end = newest.saturating_add(2 * SECOND);
        let mut audio = Vec::with_capacity(self.audio.len());
        let mut audio_names = Vec::with_capacity(self.audio.len());
        for (i, track) in self.audio.iter().enumerate() {
            let at_or_after = track.partition_point(|p| p.pts < t0);
            let mut pkts = Vec::new();
            if at_or_after < track.len() && track[at_or_after].pts <= audio_end {
                // Retain 1 audio packet strictly before `t0` (when available) for AAC MDCT priming.
                let first = at_or_after.saturating_sub(1);
                for &sp in track.range(first..) {
                    if sp.pts > audio_end {
                        break;
                    }
                    pkts.push(map_packet(sp));
                }
            }
            audio.push(pkts);

            let name = self.audio_names.get(i).cloned().unwrap_or_else(|| {
                if i == 0 {
                    "Mix".to_string()
                } else {
                    format!("Track {}", i + 1)
                }
            });
            audio_names.push(name);
        }

        // Ensure `ClipSnapshot::slice` is always safe even if all snapped packets had len == 0.
        if chunks.is_empty() {
            chunks.push(Arc::new(Vec::new()));
        }

        Some(ClipSnapshot {
            format,
            chunks,
            video,
            audio,
            audio_names,
        })
    }

    /// Approximate duration of video currently buffered, in whole seconds.
    pub fn buffered_seconds(&self) -> u32 {
        let (Some(first), Some(last)) = (self.video.front(), self.video.back()) else {
            return 0;
        };
        let span = last.pts.saturating_sub(first.pts);
        if span <= 0 {
            0
        } else {
            (span / SECOND) as u32
        }
    }

    /// Total compressed payload bytes currently retained across video and audio tracks.
    pub fn bytes_used(&self) -> usize {
        self.bytes_used
    }

    /// Total backing chunk bytes currently allocated by the slab (active chunks + recycle pool).
    pub fn allocated_bytes(&self) -> usize {
        self.slab.allocated_bytes()
    }

    /// Configured hard memory ceiling in bytes (`0` = unbounded).
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Real average buffered bitrate in megabits per second (Mbps) across video + audio payloads.
    ///
    /// Returns `0.0` when fewer than 0.5 seconds of video are buffered or no bytes are used.
    pub fn average_bitrate_mbps(&self) -> f64 {
        if self.bytes_used == 0 {
            return 0.0;
        }
        let (Some(first), Some(last)) = (self.video.front(), self.video.back()) else {
            return 0.0;
        };
        let span = last.pts.saturating_sub(first.pts);
        if span <= 0 {
            return 0.0;
        }
        let span_secs = span as f64 / SECOND as f64;
        if span_secs < 0.5 {
            return 0.0;
        }
        (self.bytes_used as f64 * 8.0) / (span_secs * 1_000_000.0)
    }

    /// Active video format, if configured.
    pub fn format(&self) -> Option<&VideoFormat> {
        self.format.as_ref()
    }

    fn trim_video(&mut self) {
        if self.video.is_empty() {
            return;
        }

        // 1. Time-based trim at GOP boundaries: advance front to the latest keyframe <= cutoff.
        let newest = self.video.back().unwrap().pts;
        let cutoff = newest.saturating_sub(i64::from(self.keep_seconds) * SECOND);

        let mut drop_count = 0usize;
        for (i, pkt) in self.video.iter().enumerate() {
            if pkt.pts > cutoff {
                break;
            }
            if pkt.is_keyframe {
                drop_count = i;
            }
        }
        if drop_count > 0 {
            self.drop_video_front(drop_count);
        }

        // 2. Hard memory ceiling enforcement: drop oldest GOPs while always retaining >= 1 GOP.
        if self.max_bytes > 0 {
            while self.bytes_used > self.max_bytes {
                let next_kf = self
                    .video
                    .iter()
                    .enumerate()
                    .skip(1)
                    .find_map(|(i, p)| p.is_keyframe.then_some(i));
                let Some(next_kf) = next_kf else {
                    break;
                };
                self.drop_video_front(next_kf);
                // Reclaim corresponding audio bytes immediately so `bytes_used` reflects the drop.
                self.trim_audio_to_video_front();
            }
        }
    }

    fn drop_video_front(&mut self, count: usize) {
        for _ in 0..count {
            if let Some(pkt) = self.video.pop_front() {
                self.bytes_used = self.bytes_used.saturating_sub(pkt.len as usize);
                self.slab.release(pkt);
            }
        }
    }

    fn trim_audio_to_video_front(&mut self) {
        let Some(first_video) = self.video.front() else {
            return;
        };
        let cutoff = first_video.pts;
        for track in &mut self.audio {
            // Retain up to 1 audio packet strictly before `cutoff` for AAC MDCT priming.
            while track.get(1).is_some_and(|p| p.pts < cutoff) {
                let pkt = track.pop_front().unwrap();
                self.bytes_used = self.bytes_used.saturating_sub(pkt.len as usize);
                self.slab.release(pkt);
            }
        }
    }

    fn trim_audio(&mut self) {
        let keep_ticks = i64::from(self.keep_seconds) * SECOND;
        if self.video.front().is_some() {
            self.trim_audio_to_video_front();
            // Also bound audio age during long static-desktop / VFR idle sessions
            // (keep_seconds + 10s GOP safety margin) so audio never bloats to max_bytes
            // or grows unboundedly when max_bytes == 0.
            let max_audio_age = keep_ticks.saturating_add(10 * SECOND);
            for track in &mut self.audio {
                let Some(newest) = track.back().map(|p| p.pts) else {
                    continue;
                };
                let cutoff = newest.saturating_sub(max_audio_age);
                while track.get(1).is_some_and(|p| p.pts < cutoff) {
                    let pkt = track.pop_front().unwrap();
                    self.bytes_used = self.bytes_used.saturating_sub(pkt.len as usize);
                    self.slab.release(pkt);
                }
            }
        } else {
            // No video packets yet: trim each audio track against its own newest timestamp.
            for track in &mut self.audio {
                let Some(newest) = track.back().map(|p| p.pts) else {
                    continue;
                };
                let cutoff = newest.saturating_sub(keep_ticks);
                while track.front().is_some_and(|p| p.pts < cutoff) {
                    let pkt = track.pop_front().unwrap();
                    self.bytes_used = self.bytes_used.saturating_sub(pkt.len as usize);
                    self.slab.release(pkt);
                }
            }
        }

        // Enforce `max_bytes` even when video is empty or only 1 video GOP remains.
        self.evict_audio_to_budget();
    }

    fn evict_audio_to_budget(&mut self) {
        if self.max_bytes == 0 {
            return;
        }
        while self.bytes_used > self.max_bytes {
            let oldest_track = self
                .audio
                .iter()
                .enumerate()
                .filter_map(|(i, t)| t.front().map(|p| (i, p.pts)))
                .min_by_key(|&(_, pts)| pts)
                .map(|(i, _)| i);
            let Some(idx) = oldest_track else { break };
            let pkt = self.audio[idx].pop_front().unwrap();
            self.bytes_used = self.bytes_used.saturating_sub(pkt.len as usize);
            self.slab.release(pkt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::VideoCodec;

    fn sample_format(codec: VideoCodec, extradata: Vec<u8>) -> VideoFormat {
        VideoFormat {
            codec,
            width: 1920,
            height: 1080,
            fps: 60,
            ten_bit: false,
            extradata,
        }
    }

    fn make_pkt(pts_ms: i64, is_keyframe: bool, size: usize, fill: u8) -> EncodedPacket {
        EncodedPacket {
            pts: pts_ms * (SECOND / 1000),
            is_keyframe,
            data: vec![fill; size],
        }
    }

    #[test]
    fn gop_alignment_and_leading_non_keyframes() {
        let mut ring = RingBuffer::new(10, 64 * 1024 * 1024);
        ring.set_format(sample_format(VideoCodec::Hevc, vec![1, 2, 3]));

        // Leading non-keyframes before first keyframe are ignored.
        ring.push_video(make_pkt(0, false, 1000, 1));
        ring.push_video(make_pkt(100, false, 1000, 2));
        assert!(ring.snapshot(10).is_none());
        assert_eq!(ring.bytes_used(), 0);

        // Push 16 seconds of 2-second GOPs (10 fps for quick test).
        for sec in 0..16 {
            for f in 0..10 {
                let pts_ms = sec * 1000 + f * 100;
                let is_kf = (sec % 2 == 0) && f == 0;
                ring.push_video(make_pkt(pts_ms, is_kf, 500, (sec as u8).wrapping_add(1)));
            }
        }

        // Newest frame is at 15.9s, keep_seconds = 10 -> cutoff = 5.9s -> latest KF <= 5.9s is 4.0s!
        let clip = ring.snapshot(10).expect("clip should be available");
        assert!(clip.video[0].is_keyframe);
        assert_eq!(clip.video[0].pts, 4 * SECOND);
        assert_eq!(clip.video.last().unwrap().pts, 15_900 * (SECOND / 1000));
        assert!(ring.buffered_seconds() >= 10);

        // Requesting 5s snapshot starts at latest KF <= 10.9s -> 10.0s.
        let short_clip = ring.snapshot(5).expect("short clip");
        assert!(short_clip.video[0].is_keyframe);
        assert_eq!(short_clip.video[0].pts, 10 * SECOND);

        // Requesting 60s (more than buffered) falls back to earliest keyframe (4.0s).
        let full_clip = ring.snapshot(60).expect("full clip");
        assert_eq!(full_clip.video[0].pts, 4 * SECOND);
    }

    #[test]
    fn retention_150s_and_chunk_reclamation_stability() {
        // Simulate 200 seconds at 10 fps (2s GOPs) with 150s retention and ~25 KB/frame
        // (~250 KB/s => ~37.5 MiB retained at steady state).
        let mut ring = RingBuffer::new(150, 256 * 1024 * 1024);
        ring.reconfigure(150, 256 * 1024 * 1024, vec!["Mix".to_string()]);
        ring.set_format(sample_format(VideoCodec::Hevc, vec![0xAA]));

        let mut alloc_at_160s = 0usize;
        let mut alloc_at_200s = 0usize;

        for sec in 0..200 {
            for f in 0..10 {
                let pts_ms = sec * 1000 + f * 100;
                let is_kf = (sec % 2 == 0) && f == 0;
                ring.push_video(make_pkt(pts_ms, is_kf, 25_000, (sec & 0xFF) as u8));
                ring.push_audio(0, make_pkt(pts_ms, true, 512, 0x77));
            }
            if sec == 159 {
                alloc_at_160s = ring.allocated_bytes();
            }
            if sec == 199 {
                alloc_at_200s = ring.allocated_bytes();
            }
        }

        assert!(ring.buffered_seconds() >= 150);
        // Allocated bytes must stay bounded close to bytes_used (+ small chunk & recycle slack)
        // and NOT grow linearly from 160s to 200s.
        let slack = (MAX_RECYCLE_CHUNKS + 4) * CHUNK_SIZE;
        assert!(
            alloc_at_200s <= ring.bytes_used() + slack,
            "allocated {} exceeded bytes_used {} + slack {}",
            alloc_at_200s,
            ring.bytes_used(),
            slack
        );
        assert!(
            alloc_at_200s <= alloc_at_160s + 2 * CHUNK_SIZE,
            "allocated grew from {} to {}",
            alloc_at_160s,
            alloc_at_200s
        );

        let clip = ring.snapshot(150).expect("150s clip");
        assert!(clip.video[0].is_keyframe);
        let dur_ticks = clip.video.last().unwrap().pts - clip.video[0].pts;
        assert!(dur_ticks >= 150 * SECOND - 200 * (SECOND / 1000));
        assert!(!clip.audio[0].is_empty());

        // Clear releases all slab memory.
        ring.clear();
        assert_eq!(ring.bytes_used(), 0);
        assert_eq!(ring.allocated_bytes(), 0);
    }

    #[test]
    fn max_bytes_enforcement_drops_oldest_gops_keeping_latest() {
        let max_bytes = 50_000;
        let mut ring = RingBuffer::new(150, max_bytes);
        ring.set_format(sample_format(VideoCodec::H264, vec![1, 2]));

        // Push 10 GOPs of 10,000 bytes each (2 frames of 5,000 bytes per GOP).
        for gop in 0..10 {
            let base_ms = gop * 2000;
            ring.push_video(make_pkt(base_ms, true, 5_000, gop as u8));
            ring.push_video(make_pkt(base_ms + 1000, false, 5_000, gop as u8));
        }

        assert!(
            ring.bytes_used() <= max_bytes,
            "bytes_used {} > max_bytes {}",
            ring.bytes_used(),
            max_bytes
        );

        let clip = ring.snapshot(150).expect("should retain latest GOPs");
        assert!(clip.video[0].is_keyframe);
        assert_eq!(clip.video.last().unwrap().pts, 19 * SECOND);

        // Even if a single huge GOP exceeds max_bytes, the latest GOP is still preserved.
        ring.push_video(make_pkt(20_000, true, 80_000, 0xEE));
        let clip = ring.snapshot(150).expect("latest GOP must remain");
        assert_eq!(clip.video.len(), 1);
        assert_eq!(clip.slice(&clip.video[0]).len(), 80_000);
    }

    #[test]
    fn multi_track_audio_sync_and_oversized_packet() {
        let mut ring = RingBuffer::new(30, 64 * 1024 * 1024);
        ring.reconfigure(
            30,
            64 * 1024 * 1024,
            vec!["Mix".into(), "System".into(), "Microphone".into()],
        );
        ring.set_format(sample_format(VideoCodec::Hevc, vec![0x01]));

        // Push 10 seconds of video (2s GOPs) and 3 audio tracks.
        for sec in 0..10 {
            let is_kf = sec % 2 == 0;
            // Include an oversized packet (> 512 KiB) at sec == 4 to verify dedicated chunk handling.
            let size = if sec == 4 { CHUNK_SIZE + 4096 } else { 4096 };
            ring.push_video(make_pkt(sec * 1000, is_kf, size, sec as u8));
            for track in 0..3 {
                ring.push_audio(track, make_pkt(sec * 1000 + 20, true, 256, (track + 10) as u8));
            }
        }
        // Push audio packets after newest video (9s): 9.5s is within `newest + 2s` (kept for VFR
        // idle_frame_skip tail audio), while 11.5s exceeds `newest + 2s` (excluded).
        ring.push_audio(0, make_pkt(9_500, true, 256, 0xFE));
        ring.push_audio(0, make_pkt(11_500, true, 256, 0xFF));

        let clip = ring.snapshot(5).expect("snapshot should succeed");
        // Newest video is 9s, target is 4s -> starts at KF 4s (the oversized packet!).
        assert_eq!(clip.video[0].pts, 4 * SECOND);
        assert_eq!(clip.slice(&clip.video[0]).len(), CHUNK_SIZE + 4096);
        assert_eq!(clip.audio_names, vec!["Mix", "System", "Microphone"]);
        assert_eq!(clip.audio.len(), 3);

        let t0 = clip.video[0].pts;
        let newest = clip.video.last().unwrap().pts;
        let audio_end = newest + 2 * SECOND;
        for (t_idx, track) in clip.audio.iter().enumerate() {
            assert!(!track.is_empty(), "track {t_idx} should have packets");
            // First packet is the single AAC MDCT priming packet strictly before `t0` (sec 3 = 3020ms).
            assert_eq!(track[0].pts, 3_020 * (SECOND / 1000));
            assert!(track[1].pts >= t0);
            for pkt in track {
                assert!(pkt.pts <= audio_end);
                if t_idx == 0 && pkt.pts == 9_500 * (SECOND / 1000) {
                    assert_eq!(clip.slice(pkt)[0], 0xFE);
                } else {
                    assert_eq!(clip.slice(pkt)[0], (t_idx + 10) as u8);
                }
            }
        }
        // Track 0 kept the 9.5s tail packet and excluded the 11.5s packet (> newest + 2s).
        assert_eq!(clip.audio[0].last().unwrap().pts, 9_500 * (SECOND / 1000));
    }

    #[test]
    fn set_format_updates_extradata_without_clearing_and_clears_on_change() {
        let mut ring = RingBuffer::new(30, 16 * 1024 * 1024);
        ring.set_format(sample_format(VideoCodec::H264, Vec::new()));
        ring.push_video(make_pkt(0, true, 1024, 1));
        assert_eq!(ring.bytes_used(), 1024);

        // Supplying extradata for the same codec/width/height/fps preserves buffered packets.
        ring.set_format(sample_format(VideoCodec::H264, vec![0x67, 0x64]));
        assert_eq!(ring.bytes_used(), 1024);
        assert_eq!(ring.format().unwrap().extradata, vec![0x67, 0x64]);

        // Changing codec clears buffered packets.
        ring.set_format(sample_format(VideoCodec::Hevc, vec![0x40, 0x01]));
        assert_eq!(ring.bytes_used(), 0);
        assert_eq!(ring.format().unwrap().codec, VideoCodec::Hevc);

        // Changing ten_bit also clears buffered packets.
        ring.push_video(make_pkt(1000, true, 2048, 2));
        assert_eq!(ring.bytes_used(), 2048);
        let mut ten_bit_fmt = sample_format(VideoCodec::Hevc, vec![0x40, 0x01]);
        ten_bit_fmt.ten_bit = true;
        ring.set_format(ten_bit_fmt);
        assert_eq!(ring.bytes_used(), 0);
        assert!(ring.format().unwrap().ten_bit);
    }

    #[test]
    fn zero_copy_arc_snapshot_sharing_and_immutability_across_appends_and_shrink() {
        let mut ring = RingBuffer::new(30, 64 * 1024 * 1024);
        ring.reconfigure(30, 64 * 1024 * 1024, vec!["Mix".to_string()]);
        ring.set_format(sample_format(VideoCodec::Av1, vec![0x0A, 0x05]));

        let frame0: Vec<u8> = (0..4096).map(|i| (i & 0xFF) as u8).collect();
        let frame1: Vec<u8> = (0..2048).map(|i| ((i * 7) & 0xFF) as u8).collect();
        let audio0: Vec<u8> = vec![0x5A; 384];

        ring.push_video_slice(0, true, &frame0);
        ring.push_video_slice(SECOND / 60, false, &frame1);
        ring.push_audio_slice(0, 0, true, &audio0);

        // Two snapshots share the exact same underlying Arc<Vec<u8>> chunk (zero copies).
        let snap1 = ring.snapshot(30).expect("snap1");
        let snap2 = ring.snapshot(30).expect("snap2");
        assert_eq!(snap1.chunks.len(), 1);
        assert_eq!(snap2.chunks.len(), 1);
        assert!(Arc::ptr_eq(&snap1.chunks[0], &snap2.chunks[0]));
        assert_eq!(Arc::strong_count(&snap1.chunks[0]), 3); // ring + snap1 + snap2

        // Appending more data while snapshots are alive seals the shared tail chunk
        // and starts a new chunk without touching snap1/snap2's shared buffer.
        let frame2 = vec![0xCC; 4096];
        ring.push_video_slice(2 * (SECOND / 60), false, &frame2);
        let snap3 = ring.snapshot(30).expect("snap3");
        assert_eq!(snap3.chunks.len(), 2);
        assert!(Arc::ptr_eq(&snap1.chunks[0], &snap3.chunks[0]));
        assert_eq!(snap3.slice(&snap3.video[2]), frame2.as_slice());

        // Clearing & shrinking the ring releases all ring memory while live snapshots remain valid.
        ring.clear_and_shrink();
        assert_eq!(ring.allocated_bytes(), 0);
        assert_eq!(ring.bytes_used(), 0);
        assert!(ring.format().is_none());

        assert_eq!(snap1.slice(&snap1.video[0]), frame0.as_slice());
        assert_eq!(snap1.slice(&snap1.video[1]), frame1.as_slice());
        assert_eq!(snap1.slice(&snap1.audio[0][0]), audio0.as_slice());
        assert_eq!(snap2.slice(&snap2.video[0]), frame0.as_slice());
    }

    #[test]
    fn clear_and_shrink_empties_recycle_pool_to_zero_allocated_bytes() {
        let mut ring = RingBuffer::new(4, 64 * 1024 * 1024);
        ring.set_format(sample_format(VideoCodec::Hevc, vec![0x40]));

        // Push enough keyframes across multiple chunks so earlier chunks are reclaimed into recycle_pool.
        for sec in 0..10 {
            ring.push_video_slice(sec * SECOND, true, &vec![sec as u8; 300_000]);
        }
        assert!(ring.allocated_bytes() >= CHUNK_SIZE);

        ring.clear_and_shrink();
        assert_eq!(ring.allocated_bytes(), 0);
        assert_eq!(ring.bytes_used(), 0);
        assert!(ring.format().is_none());
        assert!(ring.snapshot(4).is_none());
    }

    #[test]
    fn average_bitrate_mbps_and_max_bytes() {
        let mut ring = RingBuffer::new(30, 128 * 1024 * 1024);
        assert_eq!(ring.max_bytes(), 128 * 1024 * 1024);
        assert_eq!(ring.average_bitrate_mbps(), 0.0);

        ring.reconfigure(30, 64 * 1024 * 1024, vec!["Mix".to_string()]);
        assert_eq!(ring.max_bytes(), 64 * 1024 * 1024);
        ring.set_format(sample_format(VideoCodec::H264, vec![0x67, 0x64]));

        // Single packet or < 0.5s span -> 0.0 Mbps.
        ring.push_video(make_pkt(0, true, 100_000, 1));
        assert_eq!(ring.average_bitrate_mbps(), 0.0);
        ring.push_video(make_pkt(400, false, 100_000, 2));
        assert_eq!(ring.average_bitrate_mbps(), 0.0);

        // Extend to 4.0s span with exact total bytes = 1,000,000 bytes (8,000,000 bits)
        // => 8,000,000 / 4.0 / 1,000,000 = 2.0 Mbps.
        ring.push_video(make_pkt(2000, true, 300_000, 3));
        ring.push_video(make_pkt(4000, false, 450_000, 4));
        ring.push_audio(0, make_pkt(2000, true, 50_000, 5));
        assert_eq!(ring.bytes_used(), 1_000_000);

        let mbps = ring.average_bitrate_mbps();
        assert!(
            (mbps - 2.0).abs() < 1e-9,
            "expected 2.0 Mbps, got {mbps}"
        );

        ring.clear();
        assert_eq!(ring.average_bitrate_mbps(), 0.0);
    }

    #[test]
    fn snapshot_retains_vfr_idle_tail_audio_up_to_two_second_bound() {
        let mut ring = RingBuffer::new(30, 64 * 1024 * 1024);
        ring.reconfigure(30, 64 * 1024 * 1024, vec!["Mix".into(), "Mic".into()]);
        ring.set_format(sample_format(VideoCodec::Hevc, vec![0x40]));

        // Video runs 0s..2s, then VFR idle_frame_skip produces no more video frames.
        ring.push_video(make_pkt(0, true, 4096, 1));
        ring.push_video(make_pkt(2_000, false, 4096, 2));

        // Audio keeps arriving past newest video (2.0s) through 5.0s.
        for ms in [0, 1_000, 2_000, 2_500, 3_999, 4_000, 4_001, 5_000] {
            ring.push_audio(0, make_pkt(ms, true, 256, 0xA0));
        }
        ring.push_audio(1, make_pkt(2_000, true, 256, 0xB0));
        ring.push_audio(1, make_pkt(3_500, true, 256, 0xB0));

        let clip = ring.snapshot(30).expect("snapshot should succeed");
        let mix_pts_ms: Vec<i64> = clip.audio[0]
            .iter()
            .map(|p| p.pts / (SECOND / 1000))
            .collect();
        // Kept up to newest_video_pts + 2 * SECOND (4000ms), excluding 4001ms and 5000ms.
        assert_eq!(mix_pts_ms, vec![0, 1_000, 2_000, 2_500, 3_999, 4_000]);

        let mic_pts_ms: Vec<i64> = clip.audio[1]
            .iter()
            .map(|p| p.pts / (SECOND / 1000))
            .collect();
        assert_eq!(mic_pts_ms, vec![2_000, 3_500]);
    }

    #[test]
    fn audio_priming_packet_retained_across_trim_and_snapshot() {
        let mut ring = RingBuffer::new(4, 64 * 1024 * 1024);
        ring.reconfigure(
            4,
            64 * 1024 * 1024,
            vec!["Mix".into(), "Mic".into(), "Stale".into()],
        );
        ring.set_format(sample_format(VideoCodec::H264, vec![0x67]));

        // Stale track only has one old packet at 0ms and never gets audio >= t0.
        ring.push_audio(2, make_pkt(0, true, 128, 0xCC));

        // Push 10 seconds of 2s GOPs + audio every 100ms on tracks 0 and 1.
        for sec in 0..10 {
            let is_kf = sec % 2 == 0;
            ring.push_video(make_pkt(sec * 1_000, is_kf, 2_048, sec as u8));
            for sub in 0..10 {
                let pts_ms = sec * 1_000 + sub * 100;
                ring.push_audio(0, make_pkt(pts_ms, true, 128, 0xAA));
                ring.push_audio(1, make_pkt(pts_ms + 20, true, 128, 0xBB));
            }
        }

        // Newest video is 9s, keep_seconds = 4 -> cutoff = 5s -> video.front() trimmed to KF at 4s.
        let full = ring.snapshot(30).expect("full snapshot");
        assert_eq!(full.video[0].pts, 4 * SECOND);
        // `trim_audio_to_video_front` kept exactly 1 priming packet before 4s on each active track.
        assert_eq!(full.audio[0][0].pts, 3_900 * (SECOND / 1000));
        assert_eq!(full.audio[0][1].pts, 4_000 * (SECOND / 1000));
        assert_eq!(full.audio[1][0].pts, 3_920 * (SECOND / 1000));
        assert_eq!(full.audio[1][1].pts, 4_020 * (SECOND / 1000));
        // Stale track has no packets >= t0 so snapshot emits empty track (no stray priming packet).
        assert!(full.audio[2].is_empty());

        // Shorter snapshot starting at interior KF 6s also retains exactly 1 priming packet < 6s.
        let short = ring.snapshot(3).expect("short snapshot");
        assert_eq!(short.video[0].pts, 6 * SECOND);
        assert_eq!(short.audio[0][0].pts, 5_900 * (SECOND / 1000));
        assert_eq!(short.audio[0][1].pts, 6_000 * (SECOND / 1000));
        assert_eq!(short.audio[1][0].pts, 5_920 * (SECOND / 1000));
        assert_eq!(short.audio[1][1].pts, 6_020 * (SECOND / 1000));
    }

    #[test]
    fn max_bytes_enforced_with_single_video_gop_and_continuous_audio() {
        let max_bytes = 20_000;
        let mut ring = RingBuffer::new(150, max_bytes);
        ring.reconfigure(150, max_bytes, vec!["Mix".into(), "Mic".into()]);
        ring.set_format(sample_format(VideoCodec::H264, vec![0x67]));

        // Single video GOP (8,000 bytes) remains while audio arrives continuously.
        ring.push_video(make_pkt(0, true, 8_000, 1));
        for i in 0..100 {
            let pts_ms = i * 20;
            ring.push_audio(0, make_pkt(pts_ms, true, 500, 0x10));
            ring.push_audio(1, make_pkt(pts_ms, true, 500, 0x20));
            assert!(
                ring.bytes_used() <= max_bytes,
                "bytes_used {} exceeded max_bytes {} at iter {}",
                ring.bytes_used(),
                max_bytes,
                i
            );
        }

        // The single video GOP is preserved and newest audio fits within budget.
        let clip = ring.snapshot(150).expect("single GOP must remain");
        assert_eq!(clip.video.len(), 1);
        assert_eq!(clip.video[0].pts, 0);
        assert!(!clip.audio[0].is_empty());
        assert!(!clip.audio[1].is_empty());
        assert_eq!(clip.audio[0].last().unwrap().pts, 99 * 20 * (SECOND / 1000));

        // When 2 GOPs exist and audio pushes over budget, oldest video GOP is dropped first.
        let mut ring2 = RingBuffer::new(150, 20_000);
        ring2.reconfigure(150, 20_000, vec!["Mix".into()]);
        ring2.set_format(sample_format(VideoCodec::H264, vec![0x67]));
        ring2.push_video(make_pkt(0, true, 9_000, 1));
        ring2.push_video(make_pkt(2_000, true, 9_000, 2));
        ring2.push_audio(0, make_pkt(2_000, true, 3_000, 0x33));
        assert!(ring2.bytes_used() <= 20_000);
        let clip2 = ring2.snapshot(150).expect("second GOP must remain");
        assert_eq!(clip2.video.len(), 1);
        assert_eq!(clip2.video[0].pts, 2 * SECOND);
        assert_eq!(clip2.audio[0].len(), 1);

        // When a single huge video GOP alone exceeds max_bytes, incoming audio is evicted cleanly
        // without panicking and does not accumulate unboundedly.
        ring2.push_video(make_pkt(4_000, true, 30_000, 3));
        for i in 0..20 {
            ring2.push_audio(0, make_pkt(4_000 + i * 20, true, 1_000, 0x44));
        }
        assert_eq!(ring2.bytes_used(), 30_000);
        let clip3 = ring2.snapshot(150).expect("huge single GOP must remain");
        assert_eq!(clip3.video.len(), 1);
        assert!(clip3.audio[0].is_empty());
    }

    #[test]
    fn chunked_slab_reclaims_empty_sealed_tail_chunks() {
        // 1. Oversized tail chunk becomes empty while an older chunk is still pinned.
        let mut ring = RingBuffer::new(150, 64 * 1024 * 1024);
        ring.reconfigure(150, 64 * 1024 * 1024, vec!["Mix".into()]);
        ring.set_format(sample_format(VideoCodec::Hevc, vec![0x40]));

        // Pin chunk 0 with a small video keyframe.
        ring.push_video(make_pkt(0, true, 4_096, 1));
        let base_alloc = ring.allocated_bytes();
        assert_eq!(base_alloc, CHUNK_SIZE);

        // Allocate an oversized tail chunk (> CHUNK_SIZE) via audio, then lower max_bytes so
        // only the oversized audio packet is evicted while chunk 0 remains pinned.
        let oversized_len = CHUNK_SIZE + 65_536;
        ring.push_audio(0, make_pkt(100, true, oversized_len, 0xAA));
        assert_eq!(ring.allocated_bytes(), CHUNK_SIZE + oversized_len);

        ring.reconfigure(150, CHUNK_SIZE, vec!["Mix".into()]);
        assert_eq!(ring.bytes_used(), 4_096);
        assert_eq!(
            ring.allocated_bytes(),
            CHUNK_SIZE,
            "empty oversized tail chunk must be reclaimed immediately"
        );

        // 2. Snapshot-sealed tail chunk becomes empty while chunk 0 stays pinned and snapshot lives.
        ring.reconfigure(150, 64 * 1024 * 1024, vec!["Mix".into()]);
        let snap0 = ring.snapshot(150).expect("snap0 pins chunk 0");
        // Push audio into a brand-new chunk 1 (because chunk 0 is shared with snap0).
        ring.push_audio(0, make_pkt(200, true, 16_384, 0xBB));
        let snap1 = ring.snapshot(150).expect("snap1 seals tail chunk 1");
        assert_eq!(ring.allocated_bytes(), 2 * CHUNK_SIZE);

        // Evict the audio packet in sealed tail chunk 1 while snap1 still holds an Arc to it.
        ring.reconfigure(150, 8_192, vec!["Mix".into()]);
        assert_eq!(ring.bytes_used(), 4_096);
        assert_eq!(
            ring.allocated_bytes(),
            CHUNK_SIZE,
            "empty snapshot-sealed tail chunk must be dropped from slab immediately"
        );
        // Live snapshots remain completely valid and unmodified.
        assert_eq!(snap0.slice(&snap0.video[0]), vec![1u8; 4_096].as_slice());
        assert_eq!(snap1.slice(&snap1.audio[0][0]), vec![0xBBu8; 16_384].as_slice());

        // Subsequent pushes after tail reclamation keep chunk IDs consecutive and snapshots intact.
        ring.reconfigure(150, 64 * 1024 * 1024, vec!["Mix".into()]);
        ring.push_video(make_pkt(1_000, false, 8_192, 2));
        ring.push_audio(0, make_pkt(1_000, true, 1_024, 0xCC));
        let snap2 = ring.snapshot(150).expect("snap2 after tail reclamation");
        assert_eq!(snap2.video.len(), 2);
        assert_eq!(snap2.slice(&snap2.video[1]), vec![2u8; 8_192].as_slice());
        assert_eq!(snap2.slice(&snap2.audio[0][0]), vec![0xCCu8; 1_024].as_slice());
    }

    #[test]
    fn reconfigure_changing_audio_names_preserves_held_snapshots() {
        let mut ring = RingBuffer::new(30, 64 * 1024 * 1024);
        ring.reconfigure(30, 64 * 1024 * 1024, vec!["Mix".into(), "System".into()]);
        ring.set_format(sample_format(VideoCodec::H264, vec![0x67, 0x64]));

        ring.push_video_slice(0, true, &[0x11; 2_048]);
        ring.push_audio_slice(0, 0, true, &[0xAA; 256]);
        ring.push_audio_slice(1, 0, true, &[0xBB; 256]);
        assert_eq!(ring.bytes_used(), 2_048 + 512);

        let snap_old = ring.snapshot(30).expect("snap_old");
        assert_eq!(snap_old.audio_names, vec!["Mix", "System"]);
        assert_eq!(snap_old.slice(&snap_old.audio[0][0]), &[0xAA; 256]);
        assert_eq!(snap_old.slice(&snap_old.audio[1][0]), &[0xBB; 256]);

        // Reconfigure audio_names to 3 tracks while snap_old is held:
        // existing ring audio is dropped cleanly, video remains, snap_old stays valid.
        ring.reconfigure(
            30,
            64 * 1024 * 1024,
            vec!["Mix".into(), "System".into(), "Microphone".into()],
        );
        assert_eq!(ring.bytes_used(), 2_048);

        ring.push_audio_slice(0, 100 * (SECOND / 1000), true, &[0x1A; 128]);
        ring.push_audio_slice(1, 100 * (SECOND / 1000), true, &[0x2B; 128]);
        ring.push_audio_slice(2, 100 * (SECOND / 1000), true, &[0x3C; 128]);

        let snap_mid = ring.snapshot(30).expect("snap_mid");
        assert_eq!(snap_mid.audio_names, vec!["Mix", "System", "Microphone"]);
        assert_eq!(snap_mid.audio.len(), 3);
        assert_eq!(snap_mid.slice(&snap_mid.audio[2][0]), &[0x3C; 128]);

        // Shrink audio_names down to 1 track while both snap_old and snap_mid are held.
        ring.reconfigure(30, 64 * 1024 * 1024, vec!["Solo".into()]);
        assert_eq!(ring.bytes_used(), 2_048);
        ring.push_audio_slice(0, 200 * (SECOND / 1000), true, &[0x99; 64]);

        let snap_new = ring.snapshot(30).expect("snap_new");
        assert_eq!(snap_new.audio_names, vec!["Solo"]);
        assert_eq!(snap_new.audio.len(), 1);
        assert_eq!(snap_new.slice(&snap_new.audio[0][0]), &[0x99; 64]);

        // Previously held snapshots must remain completely unmodified.
        assert_eq!(snap_old.audio_names, vec!["Mix", "System"]);
        assert_eq!(snap_old.slice(&snap_old.audio[0][0]), &[0xAA; 256]);
        assert_eq!(snap_old.slice(&snap_old.audio[1][0]), &[0xBB; 256]);
        assert_eq!(snap_mid.audio_names, vec!["Mix", "System", "Microphone"]);
        assert_eq!(snap_mid.slice(&snap_mid.audio[2][0]), &[0x3C; 128]);
    }

    #[test]
    fn push_audio_slice_enforces_budget_with_zero_vs_one_video_gop() {
        // 1. 0 video packets exist: push_audio_slice enforces max_bytes across tracks
        //    by evicting oldest audio packets by PTS.
        let max_bytes = 2_000usize;
        let mut ring = RingBuffer::new(30, max_bytes);
        ring.reconfigure(30, max_bytes, vec!["Mix".into(), "Mic".into()]);
        ring.set_format(sample_format(VideoCodec::H264, vec![0x67]));

        for i in 0..10 {
            let pts0 = (i * 2) * 20 * (SECOND / 1000);
            let pts1 = (i * 2 + 1) * 20 * (SECOND / 1000);
            ring.push_audio_slice(0, pts0, true, &[0xA0 + i as u8; 500]);
            assert!(ring.bytes_used() <= max_bytes);
            ring.push_audio_slice(1, pts1, true, &[0xB0 + i as u8; 500]);
            assert!(ring.bytes_used() <= max_bytes);
        }
        assert_eq!(ring.bytes_used(), 2_000);
        assert!(ring.snapshot(30).is_none());

        // 2. 1 video GOP exists (1,200 bytes): budget allows 800 bytes of audio (2 * 400B packets)
        //    while preserving the single video GOP.
        ring.clear();
        ring.push_video_slice(0, true, &[0x55; 1_200]);
        assert_eq!(ring.bytes_used(), 1_200);

        for i in 0..8 {
            let pts_ms = i * 20;
            ring.push_audio_slice(0, pts_ms * (SECOND / 1000), true, &[0xC0 + i as u8; 400]);
            assert!(
                ring.bytes_used() <= max_bytes,
                "bytes_used {} > max_bytes {} with 1 video GOP",
                ring.bytes_used(),
                max_bytes
            );
            ring.push_audio_slice(
                1,
                (pts_ms + 10) * (SECOND / 1000),
                true,
                &[0xD0 + i as u8; 400],
            );
            assert!(
                ring.bytes_used() <= max_bytes,
                "bytes_used {} > max_bytes {} with 1 video GOP",
                ring.bytes_used(),
                max_bytes
            );
        }

        let snap = ring.snapshot(30).expect("1 video GOP must be retained");
        assert_eq!(snap.video.len(), 1);
        assert_eq!(ring.bytes_used(), 2_000);
        assert_eq!(snap.audio[0].len(), 1);
        assert_eq!(snap.audio[1].len(), 1);
        assert_eq!(snap.slice(&snap.audio[0][0])[0], 0xC7);
        assert_eq!(snap.slice(&snap.audio[1][0])[0], 0xD7);
    }

    #[test]
    fn stress_long_session_memory_bounded_and_reclaimed() {
        // Simulate long recording + VFR static desktop + concurrent snapshots + full reclaim.
        let max_bytes = 2 * 1024 * 1024; // 2 MiB cap
        let mut ring = RingBuffer::new(15, max_bytes);
        ring.set_format(sample_format(VideoCodec::Hevc, vec![0x01, 0x02]));
        ring.reconfigure(
            15,
            max_bytes,
            vec![
                "Mix".to_string(),
                "System".to_string(),
                "Microphone".to_string(),
            ],
        );

        let frame_step = SECOND / 30;
        let audio_step = SECOND / 50;
        let mut pts = 0i64;
        let video_payload = vec![0xABu8; 4_096];
        let audio_payload = vec![0xCDu8; 256];

        // Phase 1: 600s (~10 minutes) of active 30fps video + 3-track audio + snapshots
        for frame_idx in 0..18_000u64 {
            let is_kf = frame_idx % 60 == 0;
            ring.push_video_slice(pts, is_kf, &video_payload);
            for track in 0..3 {
                ring.push_audio_slice(track, pts, true, &audio_payload);
            }
            assert!(
                ring.bytes_used() <= max_bytes,
                "active bytes_used {} exceeded max_bytes {} at frame {}",
                ring.bytes_used(),
                max_bytes,
                frame_idx
            );
            if frame_idx % 600 == 0 && frame_idx > 0 {
                let snap = ring.snapshot(15).expect("snapshot during active phase");
                assert!(!snap.video.is_empty());
                assert!(!snap.audio[0].is_empty());
                drop(snap);
            }
            pts += frame_step;
        }

        // Phase 2: 300s (5 minutes) static desktop (no new video frames) while audio continues.
        // Audio must stay bounded by keep_seconds + 10s rather than bloating to max_bytes!
        let bytes_before_idle = ring.bytes_used();
        for _ in 0..15_000u64 {
            for track in 0..3 {
                ring.push_audio_slice(track, pts, true, &audio_payload);
            }
            assert!(ring.bytes_used() <= max_bytes);
            pts += audio_step;
        }
        // Each track should hold at most ~26s of 50Hz audio (~1300 packets * 256B = ~332 KiB)
        // across 3 tracks (~1 MiB), never unbounded growth.
        for track in &ring.audio {
            assert!(
                track.len() <= 1_400,
                "idle audio track grew unboundedly to {} packets (was before idle {}B)",
                track.len(),
                bytes_before_idle
            );
        }

        // Phase 3: clear_and_shrink must release 100% of slab memory back to 0.
        ring.clear_and_shrink();
        assert_eq!(ring.bytes_used(), 0);
        assert!(ring.video.is_empty());
        assert!(ring.audio.iter().all(|t| t.is_empty()));
        assert!(ring.slab.chunks.is_empty());
    }
}
