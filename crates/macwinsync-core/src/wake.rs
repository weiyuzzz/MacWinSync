//! Wake detection via monotonic clock jumps (Phase 1, Issues #1/#2).
//!
//! The app must notice when the machine slept and woke, so it can
//! drop stale connections and re-register mDNS instead of waiting
//! out the 60 s read timeout / 30 s probe tick.
//!
//! Why a clock jump, not a platform wake event:
//!
//! - Tauri v2 exposes `RunEvent::Resumed`, but the underlying tao
//!   0.38 event loop only emits `Event::Resumed` on Android/iOS —
//!   never on macOS, Windows or Linux. Wiring a `RunEvent` handler
//!   would compile and then never fire on desktop.
//! - Real platform hooks (macOS `NSWorkspaceDidWakeNotification`,
//!   Windows `WM_POWERBROADCAST`, Linux logind `PrepareForSleep`
//!   over D-Bus) each need a new platform dependency and cannot be
//!   exercised on this Linux VM at all; they are follow-up work if
//!   the portable detector ever proves insufficient.
//!
//! The portable detector instead watches the monotonic clock: every
//! polling loop in the app sleeps for a known short interval (the
//! clipboard watcher 300 ms, the network watcher 5 s). While the
//! machine sleeps, the thread is frozen; when it wakes, the sleep
//! returns and the elapsed monotonic time is the whole sleep
//! duration — minutes, not milliseconds. A gap far beyond the
//! loop's own interval therefore means "we just woke up".
//!
//! False positives are harmless by design: a spurious wake only
//! triggers the idempotent recovery (drop conns, re-register mDNS,
//! re-probe), never a destructive action. The threshold (10 s) is
//! far above any normal scheduling delay for a 300 ms / 5 s loop,
//! and each loop's detector threshold must exceed that loop's own
//! sleep interval — a 30 s probe loop must NOT use this detector
//! with a 10 s threshold, or every tick would look like a wake.

use std::time::{Duration, Instant};

/// A gap between loop iterations longer than this is treated as a
/// sleep/wake cycle. 10 s: far above the 300 ms clipboard poll and
/// the 5 s network watch, far below any real lid-closed sleep.
pub const WAKE_JUMP_THRESHOLD: Duration = Duration::from_secs(10);

/// Monotonic clock-jump detector for one polling loop.
///
/// Call `tick()` once per iteration, after the loop's sleep. It
/// returns `Some(slept)` when the time since the previous tick
/// exceeds the threshold — i.e. the machine slept between ticks —
/// and `None` otherwise.
pub struct WakeDetector {
    last_tick: Instant,
    threshold: Duration,
}

impl WakeDetector {
    pub fn new(threshold: Duration) -> Self {
        Self {
            last_tick: Instant::now(),
            threshold,
        }
    }

    /// Record a tick; `Some(gap)` when the gap since the last tick
    /// exceeds the threshold (the machine slept), `None` otherwise.
    /// The reference tick is always advanced, so one sleep reports
    /// exactly once.
    pub fn tick(&mut self) -> Option<Duration> {
        let now = Instant::now();
        let gap = now.duration_since(self.last_tick);
        self.last_tick = now;
        if gap > self.threshold {
            Some(gap)
        } else {
            None
        }
    }

    #[cfg(test)]
    fn set_last_tick(&mut self, t: Instant) {
        self.last_tick = t;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_is_quiet_on_short_gaps() {
        let mut d = WakeDetector::new(Duration::from_secs(10));
        assert_eq!(d.tick(), None);
        assert_eq!(d.tick(), None);
    }

    #[test]
    fn tick_fires_once_on_a_long_gap() {
        let mut d = WakeDetector::new(Duration::from_secs(10));
        d.set_last_tick(Instant::now() - Duration::from_secs(300));
        let gap = d.tick().expect("a 5 min gap must fire");
        assert!(gap >= Duration::from_secs(300), "gap was {gap:?}");
        assert!(gap < Duration::from_secs(301), "gap was {gap:?}");
        // The reference advanced: the very next tick is quiet.
        assert_eq!(d.tick(), None);
    }

    #[test]
    fn tick_fires_on_a_gap_just_over_threshold() {
        let mut d = WakeDetector::new(Duration::from_secs(10));
        d.set_last_tick(Instant::now() - Duration::from_millis(10_001));
        assert!(d.tick().is_some());
    }

    #[test]
    fn tick_stays_quiet_just_under_threshold() {
        let mut d = WakeDetector::new(Duration::from_secs(10));
        d.set_last_tick(Instant::now() - Duration::from_millis(9_999));
        assert_eq!(d.tick(), None);
    }
}
