//! The clocks a listen is stamped with besides the wall clock: a monotonic
//! clock that keeps counting while the machine sleeps, the boot it counts
//! from, and the zone the machine is in. None can be backfilled, so every
//! listen and every send records them. See "Clocks and monotonic age dating"
//! in docs/internals/history.md.
//!
//! Monotonic readings compare within one boot. A platform identifier lets a
//! new server run date a crash-interrupted listen by its age. On iOS, the
//! app recognizes the kernel boot timestamp and stamps listens with a random
//! ID kept in its sandbox. A container uses its host's boot ID and clock.
//! When the platform cannot identify the boot, [`clock_boot`] uses the
//! server run ID, so only readings from the same run compare.

use std::fmt::Debug;
use std::sync::OnceLock;

use crate::Id;

/// Where the player reads the monotonic clock and the zone.
pub trait Timekeeper: Debug + Send + Sync {
    /// Milliseconds on a clock that only goes forward and keeps counting
    /// while the machine sleeps.
    fn mono_ms(&self) -> i64;
    /// An identifier shared by readings from this boot, when available.
    fn boot(&self) -> Option<Id>;
    /// The IANA name of the zone the machine is in now. `None` when the
    /// system does not say.
    fn zone(&self) -> Option<String>;
}

/// The boot ID every listen and every send is stamped with: the machine's,
/// or this run of the server where the machine's cannot be read.
pub fn clock_boot(timekeeper: &dyn Timekeeper, run: Id) -> Id {
    timekeeper.boot().unwrap_or(run)
}

/// The system's monotonic clock, boot identifier and time zone. The clock
/// counts through sleep using `CLOCK_BOOTTIME` on Linux, `CLOCK_MONOTONIC`
/// on macOS and iOS, and precise interrupt time on Windows.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemTimekeeper;

/// The platform's identifier for this boot, read once.
fn platform_boot() -> Option<Id> {
    static BOOT: OnceLock<Option<Id>> = OnceLock::new();
    *BOOT.get_or_init(crate::platform::read_boot)
}

impl Timekeeper for SystemTimekeeper {
    fn mono_ms(&self) -> i64 {
        crate::platform::mono_ms()
    }

    fn boot(&self) -> Option<Id> {
        platform_boot()
    }

    fn zone(&self) -> Option<String> {
        jiff::tz::TimeZone::try_system()
            .ok()
            .and_then(|zone| zone.iana_name().map(str::to_owned))
    }
}

#[cfg(test)]
pub(crate) mod fixed {
    //! A timekeeper whose clock moves when the test moves it.

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, Ordering};

    use super::Timekeeper;
    use crate::Id;

    /// A monotonic clock, the boot it counts from, and a zone, all set by
    /// the test.
    #[derive(Debug)]
    pub(crate) struct FixedTimekeeper {
        mono: AtomicI64,
        boot: Mutex<Option<Id>>,
        zone: Mutex<Option<String>>,
    }

    impl FixedTimekeeper {
        pub(crate) fn new(mono_ms: i64, zone: Option<&str>) -> Self {
            Self {
                mono: AtomicI64::new(mono_ms),
                boot: Mutex::new(Some(Id::from_bytes([0xba; 16]))),
                zone: Mutex::new(zone.map(str::to_owned)),
            }
        }

        pub(crate) fn advance(&self, ms: i64) {
            self.mono.fetch_add(ms, Ordering::SeqCst);
        }

        /// The machine restarts: a new boot, and its clock starts again.
        pub(crate) fn reboot(&self, boot: Option<Id>, mono_ms: i64) {
            *self.boot.lock().unwrap() = boot;
            self.mono.store(mono_ms, Ordering::SeqCst);
        }

        pub(crate) fn set_zone(&self, zone: Option<&str>) {
            *self.zone.lock().unwrap() = zone.map(str::to_owned);
        }
    }

    impl Timekeeper for FixedTimekeeper {
        fn mono_ms(&self) -> i64 {
            self.mono.load(Ordering::SeqCst)
        }

        fn boot(&self) -> Option<Id> {
            *self.boot.lock().unwrap()
        }

        fn zone(&self) -> Option<String> {
            self.zone.lock().unwrap().clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_monotonic_clock_goes_forward_and_the_zone_is_a_name_or_nothing() {
        let keeper = SystemTimekeeper;
        let (first, second) = (keeper.mono_ms(), keeper.mono_ms());
        assert!(first > 0 && second >= first);
        if let Some(zone) = keeper.zone() {
            assert!(!zone.is_empty());
        }
    }

    #[test]
    fn the_kernels_boot_id_is_the_same_each_time() {
        let keeper = SystemTimekeeper;
        let boot = keeper.boot();
        assert_eq!(keeper.boot(), boot);
        let run = Id::from_bytes([0x5e; 16]);
        assert_eq!(clock_boot(&keeper, run), boot.unwrap_or(run));
    }
}
