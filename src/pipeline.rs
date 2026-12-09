//! Owns the video and audio capture threads.
//! Stopping joins both threads cleanly so a restart or pause never leaves encoders holding GPU resources.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::audio;
use crate::capture;
use crate::config::Config;
use crate::log_info;
use crate::ring::RingBuffer;
use crate::types::PipelineStatus;

pub struct Pipeline {
    stop: Arc<AtomicBool>,
    mic_muted: Arc<AtomicBool>,
    mic_level: Arc<AtomicU32>,
    threads: Vec<JoinHandle<()>>,
    status: Arc<Mutex<PipelineStatus>>,
}

impl Pipeline {
    pub fn start(cfg: &Config, ring: Arc<Mutex<RingBuffer>>) -> Self {
        let audio_cfg = cfg.audio_config();
        let audio_tracks = audio_cfg.track_names();
        if let Ok(mut guard) = ring.lock() {
            guard.reconfigure(cfg.replay_seconds, cfg.ring_max_bytes(), audio_tracks.clone());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let mic_muted = Arc::new(AtomicBool::new(cfg.mic_muted));
        let mic_level = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let status = Arc::new(Mutex::new(PipelineStatus::default()));
        let mut threads = Vec::with_capacity(2);

        let video_cfg = cfg.video_config();
        {
            let ring = Arc::clone(&ring);
            let stop = Arc::clone(&stop);
            let status_for_thread = Arc::clone(&status);
            match thread::Builder::new()
                .name("altf10-video".to_string())
                .spawn(move || capture::run(video_cfg, ring, stop, status_for_thread))
            {
                Ok(handle) => threads.push(handle),
                Err(e) => {
                    log_info!("Failed to spawn altf10-video thread: {e}");
                    if let Ok(mut guard) = status.lock() {
                        guard.active = false;
                        guard.message = format!("Video thread failed to start: {e}");
                    }
                }
            }
        }

        if !audio_tracks.is_empty() {
            let ring = Arc::clone(&ring);
            let stop = Arc::clone(&stop);
            let mic_muted = Arc::clone(&mic_muted);
            let mic_level = Arc::clone(&mic_level);
            match thread::Builder::new()
                .name("altf10-audio".to_string())
                .spawn(move || audio::run(audio_cfg, ring, stop, mic_muted, mic_level))
            {
                Ok(handle) => threads.push(handle),
                Err(e) => {
                    log_info!("Failed to spawn altf10-audio thread: {e}");
                }
            }
        }

        Self {
            stop,
            mic_muted,
            mic_level,
            threads,
            status,
        }
    }

    /// Hot-toggle microphone mute in captured clips without restarting WASAPI or touching Windows volume.
    pub fn set_mic_muted(&self, muted: bool) {
        self.mic_muted.store(muted, Ordering::Relaxed);
    }

    pub fn is_mic_muted(&self) -> bool {
        self.mic_muted.load(Ordering::Relaxed)
    }

    /// Shared atomic holding the latest microphone RMS peak level (`f32::to_bits()`, `0.0..=1.0`).
    pub fn mic_level_handle(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.mic_level)
    }

    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.mic_level.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    pub fn status(&self) -> PipelineStatus {
        self.status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.mic_level.store(0.0f32.to_bits(), Ordering::Relaxed);
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop_inner();
    }
}
