//! Unix clocks.

use rustix::time::ClockId;

/// Milliseconds on the clock `clock`.
pub(super) fn clock_ms(clock: ClockId) -> i64 {
    let now = rustix::time::clock_gettime(clock);
    now.tv_sec
        .saturating_mul(1000)
        .saturating_add(now.tv_nsec / 1_000_000)
}
