//! The daemon's clock. It keeps running across suspend, which
//! `Instant::now()` does not on Linux (`CLOCK_MONOTONIC`) and macOS
//! (`CLOCK_UPTIME_RAW`): a deadline that passed while the host slept is
//! overdue when it resumes.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use nix::time::{ClockId, clock_gettime};

#[cfg(any(target_os = "linux", target_os = "android"))]
const CLOCK: ClockId = ClockId::CLOCK_BOOTTIME;
// Darwin's CLOCK_MONOTONIC counts sleep. Elsewhere it may not, but
// wall time can step back and would stall every timer.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const CLOCK: ClockId = ClockId::CLOCK_MONOTONIC;

fn boottime() -> Duration {
    clock_gettime(CLOCK).map_or(Duration::ZERO, Duration::from)
}

/// Now, suspend included. Daemon code compares only these with each
/// other, never with `Instant::now()`.
pub(crate) fn now() -> Instant {
    let (instant, boot) = base();
    instant + boottime().saturating_sub(boot)
}

fn base() -> (Instant, Duration) {
    static BASE: OnceLock<(Instant, Duration)> = OnceLock::new();
    *BASE.get_or_init(|| (Instant::now(), boottime()))
}

/// What `CLOCK` reads at `at`, for an absolute timer on it.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn boottime_at(at: Instant) -> Duration {
    let (instant, boot) = base();
    boot + at.saturating_duration_since(instant)
}
