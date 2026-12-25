//! Lock-free monotonic idle epoch and deadline helpers.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// Returns `CLOCK_MONOTONIC` in nanoseconds (never affected by wall-clock jumps).
#[inline]
pub fn monotonic_now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    if rc != 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

/// Atomic activity epoch shared across input, compositor-notification, and idle
/// threads so any input event immediately invalidates pending dim/DPMS stages.
pub struct IdleEpoch {
    last_activity_ns: AtomicU64,
    activity_rev: AtomicU64,
    dimmed: AtomicBool,
    dpms_off: AtomicBool,
}

impl Default for IdleEpoch {
    fn default() -> Self {
        Self::new(monotonic_now_ns())
    }
}

impl IdleEpoch {
    /// Creates a new epoch anchored at `now_ns`.
    pub const fn new(now_ns: u64) -> Self {
        Self {
            last_activity_ns: AtomicU64::new(now_ns),
            activity_rev: AtomicU64::new(0),
            dimmed: AtomicBool::new(false),
            dpms_off: AtomicBool::new(false),
        }
    }

    /// Records global activity at `now_ns` (monotonically advances).
    /// Returns `(woke_from_dim, woke_from_dpms)`.
    #[inline]
    pub fn record_activity(&self, now_ns: u64) -> (bool, bool) {
        let _ = self.last_activity_ns.fetch_max(now_ns, Ordering::AcqRel);
        self.activity_rev.fetch_add(1, Ordering::Release);
        let undim = self.dimmed.swap(false, Ordering::AcqRel);
        let wake = self.dpms_off.swap(false, Ordering::AcqRel);
        (undim, wake)
    }

    /// Merges a newer activity timestamp observed from `ext-idle-notify-v1` or
    /// cross-process shared memory.
    #[inline]
    pub fn merge_external_activity(&self, external_ns: u64) -> (bool, bool) {
        let prev = self.last_activity_ns.fetch_max(external_ns, Ordering::AcqRel);
        if external_ns > prev {
            self.activity_rev.fetch_add(1, Ordering::Release);
            let undim = self.dimmed.swap(false, Ordering::AcqRel);
            let wake = self.dpms_off.swap(false, Ordering::AcqRel);
            return (undim, wake);
        }
        (false, false)
    }

    /// Latest recorded monotonic activity timestamp in nanoseconds.
    #[inline]
    pub fn last_activity_ns(&self) -> u64 {
        self.last_activity_ns.load(Ordering::Acquire)
    }

    /// Monotonic revision counter bumped on each activity update.
    #[inline]
    pub fn rev(&self) -> u64 {
        self.activity_rev.load(Ordering::Acquire)
    }

    /// Marks dim state atomically.
    #[inline]
    pub fn set_dimmed(&self, value: bool) {
        self.dimmed.store(value, Ordering::Release);
    }

    /// Current dim flag.
    #[inline]
    pub fn is_dimmed(&self) -> bool {
        self.dimmed.load(Ordering::Acquire)
    }

    /// Marks DPMS-off state atomically.
    #[inline]
    pub fn set_dpms_off(&self, value: bool) {
        self.dpms_off.store(value, Ordering::Release);
    }

    /// Current DPMS-off flag.
    #[inline]
    pub fn is_dpms_off(&self) -> bool {
        self.dpms_off.load(Ordering::Acquire)
    }

    /// Elapsed idle duration at `now_ns`.
    #[inline]
    pub fn elapsed(&self, now_ns: u64) -> Duration {
        Duration::from_nanos(now_ns.saturating_sub(self.last_activity_ns()))
    }
}

/// Computes the exact sleep duration until the next enabled idle stage so event
/// loops never wake blindly at 4 Hz to check unchanged timeouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdleDeadline {
    /// Duration until the earliest unfired stage expires, if any.
    pub next_sleep: Option<Duration>,
}

impl IdleDeadline {
    /// Given `idle_ns` and upcoming stage thresholds (in seconds), returns the
    /// earliest remaining duration.
    pub fn next_after(idle_ns: u64, stage_secs: &[u32]) -> Self {
        let mut best_ns: Option<u64> = None;
        for &sec in stage_secs {
            let target_ns = u64::from(sec).saturating_mul(1_000_000_000);
            if target_ns > idle_ns {
                let rem = target_ns - idle_ns;
                best_ns = Some(best_ns.map_or(rem, |b| b.min(rem)));
            }
        }
        Self {
            next_sleep: best_ns.map(Duration::from_nanos),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_epoch_wakes_immediately_on_external_activity() {
        let epoch = IdleEpoch::new(1_000);
        epoch.set_dimmed(true);
        epoch.set_dpms_off(true);
        assert_eq!(epoch.merge_external_activity(900), (false, false));
        assert!(epoch.is_dimmed());
        assert_eq!(epoch.merge_external_activity(2_000), (true, true));
        assert!(!epoch.is_dimmed());
        assert!(!epoch.is_dpms_off());
    }

    #[test]
    fn idle_deadline_picks_earliest_remaining_stage() {
        let d = IdleDeadline::next_after(100 * 1_000_000_000, &[570, 300, 600]);
        assert_eq!(d.next_sleep, Some(Duration::from_secs(200)));
    }
}
