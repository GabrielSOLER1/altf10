//! Owns the video and audio capture threads.
//! Stopping joins both threads cleanly so a restart never leaves two encoders competing on the GPU.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::audio;
use crate::capture;
use crate::config::Config;
use crate::ring::RingBuffer;
use crate::types::PipelineStatus;

pub struct Pipeline {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    status: Arc<Mutex<PipelineStatus>>,
}

impl Pipeline {
    pub fn start(cfg: &Config, ring: Arc<Mutex<RingBuffer>>) -> Self {
        let audio_cfg = cfg.audio_config();
        let audio_tracks = audio_cfg.track_names();
        {
            if let Ok(mut guard) = ring.lock() {
                guard.reconfigure(cfg.replay_seconds, cfg.ring_max_bytes(), audio_tracks.clone());
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(PipelineStatus::default()));
        let mut threads = Vec::with_capacity(2);

        let video_cfg = cfg.video_config();
        {
            let ring = Arc::clone(&ring);
            let stop = Arc::clone(&stop);
            let status = Arc::clone(&status);
            if let Ok(handle) = thread::Builder::new()
                .name("altf10-video".to_string())
                .spawn(move || capture::run(video_cfg, ring, stop, status))
            {
                threads.push(handle);
            }
        }

        if !audio_tracks.is_empty() {
            let ring = Arc::clone(&ring);
            let stop = Arc::clone(&stop);
            if let Ok(handle) = thread::Builder::new()
                .name("altf10-audio".to_string())
                .spawn(move || audio::run(audio_cfg, ring, stop))
            {
                threads.push(handle);
            }
        }

        Self { stop, threads, status }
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
