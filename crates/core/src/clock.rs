//! QPC (QueryPerformanceCounter) helpers. Media Foundation, WASAPI and the
//! ring buffer all use 100 ns units, so this module concentrates the conversion.

use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::core::PCWSTR;

/// Media Foundation time units per second (100 ns).
pub const UNITS_PER_SEC: i64 = 10_000_000;

/// Performance counter frequency, cached at construction.
#[derive(Debug, Clone, Copy)]
pub struct QpcClock {
    freq: i64,
}

impl Default for QpcClock {
    fn default() -> Self {
        Self::new()
    }
}

impl QpcClock {
    /// Reads the system performance counter frequency.
    pub fn new() -> Self {
        let mut freq = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
        }
        // QPC frequency is never zero on supported Windows versions; keep a sane fallback.
        Self {
            freq: if freq > 0 { freq } else { UNITS_PER_SEC },
        }
    }

    /// Counter ticks per second.
    pub fn frequency(&self) -> i64 {
        self.freq
    }

    /// Current counter value in ticks.
    pub fn now(&self) -> i64 {
        let mut ticks = 0i64;
        unsafe {
            let _ = QueryPerformanceCounter(&mut ticks);
        }
        ticks
    }

    /// Current time in 100 ns units (arbitrary origin).
    pub fn now_100ns(&self) -> i64 {
        self.ticks_to_100ns(self.now())
    }

    /// Converts a counter value to 100 ns units (rounded to nearest).
    pub fn ticks_to_100ns(&self, ticks: i64) -> i64 {
        if self.freq == UNITS_PER_SEC {
            return ticks;
        }
        let f = self.freq as i128;
        let v = (ticks as i128) * (UNITS_PER_SEC as i128);
        let q = if v >= 0 { (v + f / 2) / f } else { (v - f / 2) / f };
        q as i64
    }

    /// Signed time difference between two counter values in 100 ns units.
    pub fn delta_100ns(&self, from_ticks: i64, to_ticks: i64) -> i64 {
        self.ticks_to_100ns(to_ticks.saturating_sub(from_ticks))
    }

    /// Converts a 100 ns duration into counter ticks.
    pub fn ticks_for_100ns(&self, duration_100ns: i64) -> i64 {
        if self.freq == UNITS_PER_SEC {
            return duration_100ns;
        }
        let f = self.freq as i128;
        ((duration_100ns as i128 * f + (UNITS_PER_SEC as i128 / 2)) / (UNITS_PER_SEC as i128)) as i64
    }
}

/// High-resolution waitable timer: sub-millisecond sleeps without busy waiting.
///
/// Uses `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` (Windows 10 1803+). When the
/// system rejects that flag, [`PrecisionTimer::new`] returns `None` and callers
/// fall back to ordinary sleeps.
pub struct PrecisionTimer {
    handle: HANDLE,
}

// The timer handle is a kernel object that can be waited on from any thread.
unsafe impl Send for PrecisionTimer {}
unsafe impl Sync for PrecisionTimer {}

impl PrecisionTimer {
    /// Creates a high-resolution timer, or `None` when unsupported.
    pub fn new() -> Option<Self> {
        unsafe {
            let handle = CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .ok()?;
            Some(Self { handle })
        }
    }

    /// Sleeps for at least about `duration_100ns` (100 ns units), rounded up
    /// by the system timer granularity (usually 0.5 ms).
    pub fn sleep_100ns(&self, duration_100ns: i64) {
        if duration_100ns <= 0 {
            return;
        }
        // Relative due time for SetWaitableTimer is negative, in 100 ns units.
        let due = -duration_100ns;
        unsafe {
            if SetWaitableTimer(self.handle, &due, 0, None, None, false).is_ok() {
                let _ = WaitForSingleObject(self.handle, INFINITE);
            } else {
                std::thread::sleep(Duration::from_micros(
                    (duration_100ns / 10).clamp(1, 20_000) as u64,
                ));
            }
        }
    }
}

impl Drop for PrecisionTimer {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Converts whole seconds to 100 ns units.
pub fn secs_to_100ns(secs: u32) -> i64 {
    secs as i64 * UNITS_PER_SEC
}

/// Converts 100 ns units to whole seconds (floored).
pub fn units_to_secs(units: i64) -> i64 {
    units / UNITS_PER_SEC
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions_round_trip() {
        let clock = QpcClock::new();
        assert!(clock.frequency() > 0);
        // 1 second of ticks converts to exactly 10_000_000 units.
        assert_eq!(clock.ticks_to_100ns(clock.frequency()), UNITS_PER_SEC);
        // 16.6667 ms frame duration in ticks converts back into the same range.
        let frame = 166_667i64;
        let ticks = clock.ticks_for_100ns(frame);
        let back = clock.ticks_to_100ns(ticks);
        assert!((back - frame).abs() <= 1, "back={back}");
    }

    #[test]
    fn clock_is_monotonic() {
        let clock = QpcClock::new();
        let a = clock.now();
        let b = clock.now();
        assert!(b >= a);
        assert_eq!(clock.delta_100ns(a, a), 0);
    }

    #[test]
    fn seconds_helpers() {
        assert_eq!(secs_to_100ns(120), 1_200_000_000);
        assert_eq!(units_to_secs(600_000_000), 60);
    }
}
