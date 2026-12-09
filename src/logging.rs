//! Lightweight rotating file logger. Zero allocations on the hot path when not logging.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_LOG_BYTES: u64 = 512 * 1024;

/// When rotation fails (e.g. `altf10.log.old` is open in an editor), keep appending to the active
/// log and only retry rotation after this many further bytes, so we never truncate live history.
const ROTATE_RETRY_BYTES: u64 = 64 * 1024;

struct Logger {
    path: PathBuf,
    file: Option<File>,
    written: u64,
    /// Byte count at which the next rotation attempt happens (normally `MAX_LOG_BYTES`).
    rotate_at: u64,
}

impl Logger {
    fn open(path: &Path) -> Self {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let existing_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let rotated = existing_len >= MAX_LOG_BYTES && rotate_to_old(path);
        let (file, written) = open_log(path, rotated, existing_len);
        Self {
            path: path.to_path_buf(),
            file,
            written,
            rotate_at: next_rotate_at(written, rotated || existing_len < MAX_LOG_BYTES),
        }
    }

    fn write_formatted_line(&mut self, line: &str) {
        if self.written + line.len() as u64 > self.rotate_at {
            self.file = None;
            let rotated = rotate_to_old(&self.path);
            let (file, written) = open_log(&self.path, rotated, self.written);
            self.file = file;
            self.written = written;
            self.rotate_at = next_rotate_at(written, rotated);
        }
        if let Some(f) = self.file.as_mut()
            && f.write_all(line.as_bytes()).is_ok()
        {
            let _ = f.flush();
            self.written += line.len() as u64;
        }
    }
}

/// Moves the active log to `.log.old`. Returns `true` only when the active log no longer exists
/// at `path` (so it is safe to start a fresh, empty file there).
fn rotate_to_old(path: &Path) -> bool {
    let old_path = path.with_extension("log.old");
    let _ = std::fs::remove_file(&old_path);
    match std::fs::rename(path, &old_path) {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Opens the active log. After a successful rotation the file is created fresh; otherwise it is
/// opened in append mode so existing content is never truncated.
fn open_log(path: &Path, rotated: bool, previous_len: u64) -> (Option<File>, u64) {
    let mut opts = OpenOptions::new();
    opts.create(true);
    if rotated {
        opts.write(true).truncate(true);
    } else {
        opts.append(true);
    }
    let file = opts.open(path).ok();
    let written = if rotated {
        0
    } else {
        file.as_ref()
            .and_then(|f| f.metadata().ok())
            .map(|m| m.len())
            .unwrap_or(previous_len)
    };
    (file, written)
}

fn next_rotate_at(written: u64, rotation_ok: bool) -> u64 {
    if rotation_ok {
        MAX_LOG_BYTES
    } else {
        written.max(MAX_LOG_BYTES) + ROTATE_RETRY_BYTES
    }
}

#[cfg(windows)]
fn current_hms() -> (u16, u16, u16) {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (st.wHour, st.wMinute, st.wSecond)
}

#[cfg(not(windows))]
fn current_hms() -> (u16, u16, u16) {
    use std::time::{SystemTime, UNIX_EPOCH};

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = ((secs / 3600) % 24) as u16;
    let m = ((secs / 60) % 60) as u16;
    let s = (secs % 60) as u16;
    (h, m, s)
}

static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();

pub fn init(path: &Path) {
    let _ = LOGGER.get_or_init(|| Mutex::new(Logger::open(path)));
}

pub fn write_line(msg: &str) {
    let (h, m, s) = current_hms();
    let line = format!("[{h:02}:{m:02}:{s:02}] {msg}\n");

    #[cfg(debug_assertions)]
    eprint!("{line}");

    if let Some(lock) = LOGGER.get()
        && let Ok(mut guard) = lock.lock()
    {
        guard.write_formatted_line(&line);
    }
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::logging::write_line(&format!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_moves_oversized_log_to_old_and_opens_fresh_file() {
        let unique = format!(
            "altf10_log_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("altf10.log");
        let old_path = dir.join("altf10.log.old");

        // 1. Rotation during open/init when existing file >= MAX_LOG_BYTES.
        let oversized = vec![b'A'; MAX_LOG_BYTES as usize];
        std::fs::write(&log_path, &oversized).unwrap();

        let mut logger = Logger::open(&log_path);
        assert!(old_path.exists(), "oversized log should be moved to .log.old");
        assert_eq!(std::fs::metadata(&old_path).unwrap().len(), MAX_LOG_BYTES);
        assert_eq!(std::fs::metadata(&log_path).unwrap().len(), 0);
        assert_eq!(logger.written, 0);

        // 2. Rotation during write_formatted_line when written + line.len() > MAX_LOG_BYTES.
        let big_line = format!("{}\n", "B".repeat(MAX_LOG_BYTES as usize - 10));
        logger.write_formatted_line(&big_line);
        assert_eq!(std::fs::metadata(&log_path).unwrap().len(), big_line.len() as u64);

        let trigger_line = "[00:00:00] rotated!\n";
        logger.write_formatted_line(trigger_line);
        assert_eq!(std::fs::metadata(&old_path).unwrap().len(), big_line.len() as u64);
        assert_eq!(std::fs::read_to_string(&log_path).unwrap(), trigger_line);
        assert_eq!(logger.written, trigger_line.len() as u64);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_rotation_does_not_truncate_active_log() {
        let unique = format!(
            "altf10_log_fail_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("altf10.log");
        let old_path = dir.join("altf10.log.old");

        // Block rotation by putting a non-empty directory at altf10.log.old.
        std::fs::create_dir_all(&old_path).unwrap();
        std::fs::write(old_path.join("lock"), b"held").unwrap();

        let oversized = vec![b'X'; MAX_LOG_BYTES as usize];
        std::fs::write(&log_path, &oversized).unwrap();

        let mut logger = Logger::open(&log_path);
        assert_eq!(std::fs::metadata(&log_path).unwrap().len(), MAX_LOG_BYTES);
        assert_eq!(logger.written, MAX_LOG_BYTES);

        let extra = "[00:00:00] still here\n";
        logger.write_formatted_line(extra);
        let after_len = std::fs::metadata(&log_path).unwrap().len();
        assert_eq!(after_len, MAX_LOG_BYTES + extra.len() as u64);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
