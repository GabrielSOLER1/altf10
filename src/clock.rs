//! Unified monotonic clock in 100-nanosecond ticks (Media Foundation / QPC timebase).

/// Number of clock ticks per second (100 ns units).
pub const SECOND: i64 = 10_000_000;

/// Number of clock ticks per millisecond.
pub const MILLISECOND: i64 = 10_000;

#[cfg(windows)]
mod imp {
    use super::SECOND;
    use std::sync::OnceLock;
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

    static FREQ: OnceLock<i64> = OnceLock::new();

    fn frequency() -> i64 {
        *FREQ.get_or_init(|| unsafe {
            let mut f = 0i64;
            let _ = QueryPerformanceFrequency(&mut f);
            f.max(1)
        })
    }

    /// Current monotonic QPC timestamp converted to 100-nanosecond ticks.
    pub fn now() -> i64 {
        unsafe {
            let mut counter = 0i64;
            let _ = QueryPerformanceCounter(&mut counter);
            qpc_to_ticks(counter)
        }
    }

    /// Convert a raw QPC counter value (such as WASAPI's `qpc_position`) into 100-ns ticks.
    pub fn qpc_to_ticks(qpc: i64) -> i64 {
        let freq = frequency() as i128;
        ((qpc as i128 * SECOND as i128) / freq) as i64
    }
}

#[cfg(not(windows))]
mod imp {
    use std::sync::OnceLock;
    use std::time::Instant;

    static EPOCH: OnceLock<Instant> = OnceLock::new();

    pub fn now() -> i64 {
        let start = EPOCH.get_or_init(Instant::now);
        (start.elapsed().as_nanos() / 100) as i64
    }

    pub fn qpc_to_ticks(qpc: i64) -> i64 {
        qpc
    }
}

pub use imp::{now, qpc_to_ticks};
