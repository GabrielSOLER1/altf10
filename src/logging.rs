//! Lightweight rotating file logger. Zero allocations on the hot path when not logging.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 512 * 1024;

struct Logger {
    path: PathBuf,
    file: Option<File>,
    written: u64,
}

static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();

pub fn init(path: &Path) {
    let _ = LOGGER.get_or_init(|| {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let existing_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let truncate = existing_len >= MAX_LOG_BYTES;
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .append(!truncate)
            .truncate(truncate)
            .open(path)
            .ok();
        Mutex::new(Logger {
            path: path.to_path_buf(),
            file,
            written: if truncate { 0 } else { existing_len },
        })
    });
}

pub fn write_line(msg: &str) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    let line = format!("[{h:02}:{m:02}:{s:02}] {msg}\n");

    #[cfg(debug_assertions)]
    eprint!("{line}");

    if let Some(lock) = LOGGER.get() {
        if let Ok(mut guard) = lock.lock() {
            if guard.written + line.len() as u64 > MAX_LOG_BYTES {
                guard.file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&guard.path)
                    .ok();
                guard.written = 0;
            }
            if let Some(f) = guard.file.as_mut() {
                if f.write_all(line.as_bytes()).is_ok() {
                    let _ = f.flush();
                    guard.written += line.len() as u64;
                }
            }
        }
    }
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::logging::write_line(&format!($($arg)*))
    };
}
