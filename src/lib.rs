//! Library root for `altf10`.
//! Platform-independent modules (`audio_dsp`, `clock`, `config`, `logging`, `types`, `ring`, `nal`,
//! `mux`, `trim`, `util_pure`) compile and test natively on any OS; Windows capture/encode/audio/UI
//! modules compile on Windows.

pub mod audio_dsp;
pub mod clock;
pub mod config;
pub mod logging;
pub mod mux;
pub mod nal;
pub mod ring;
pub mod trim;
pub mod types;
pub mod util_pure;

#[cfg(windows)]
pub mod app;
#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
pub mod cursor_gpu;
#[cfg(windows)]
pub mod encoder;
#[cfg(windows)]
pub mod pipeline;
#[cfg(windows)]
pub mod settings;
#[cfg(windows)]
pub mod util;
