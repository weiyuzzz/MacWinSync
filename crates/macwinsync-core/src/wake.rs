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
//! Compare both clocks since some monotonic clocks pause during sleep.
//! A forward clock adjustment may also trigger safe recovery. A backwards
//! adjustment must not hide an actual gap in monotonic time.
//! The desktop watchers share one detector so the slower watcher doesn't
//! tear down a link that the faster one just re-established.

use std::time::{Duration, Instant, SystemTime};

/// A gap between loop iterations longer than this is treated as a
/// sleep/wake cycle. 10 s: far above the 300 ms clipboard poll and
/// the 5 s network watch, far below any real lid-closed sleep.
pub const WAKE_JUMP_THRESHOLD: Duration = Duration::from_secs(10);

/// Clock-jump detector shared by short-interval polling loops.
///
/// Call `tick()` once per iteration, after the loop's sleep. It
/// returns `Some(slept)` when the time since the previous tick
/// exceeds the threshold — i.e. the machine slept between ticks —
/// and `None` otherwise.
pub struct WakeDetector {
    last_tick: Instant,
    last_wall: SystemTime,
    threshold: Duration,
}

impl WakeDetector {
    pub fn new(threshold: Duration) -> Self {
        Self {
            last_tick: Instant::now(),
            last_wall: SystemTime::now(),
            threshold,
        }
    }

    /// Record a tick; `Some(gap)` when the gap since the last tick
    /// exceeds the threshold (the machine slept), `None` otherwise.
    /// The reference tick is always advanced, so one sleep reports
    /// exactly once.
    pub fn tick(&mut self) -> Option<Duration> {
        let now = Instant::now();
        let wall = SystemTime::now();
        let gap = now
            .duration_since(self.last_tick)
            .max(wall.duration_since(self.last_wall).unwrap_or_default());
        self.last_wall = wall;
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
    fn paused_monotonic_clock_and_two_watchers_trigger_one_recovery() {
        let mut d = WakeDetector::new(WAKE_JUMP_THRESHOLD);
        d.last_wall = SystemTime::now() - Duration::from_secs(600);
        assert!(d.tick().unwrap() >= Duration::from_secs(600));
        d.set_last_tick(Instant::now() - Duration::from_secs(5));
        assert_eq!(d.tick(), None);
    }

    #[test]
    fn backwards_wall_clock_does_not_hide_a_gap() {
        let mut d = WakeDetector::new(WAKE_JUMP_THRESHOLD);
        d.last_wall = SystemTime::now() + Duration::from_secs(60);
        d.set_last_tick(Instant::now() - Duration::from_secs(30));
        assert!(d.tick().is_some());
        assert_eq!(d.tick(), None);
    }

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
