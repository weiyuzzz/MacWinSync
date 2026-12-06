//! Exponential reconnect backoff with jitter (Phase 1, Issue #8).
//!
//! The old sender worker retried every failed peer after a fixed
//! 5 s, so two machines that dropped at the same time re-dialled in
//! lockstep (thundering herd), and a peer that was simply off
//! produced a reconnect attempt — and a log line — every 5 s
//! forever. The delay now grows with consecutive failures
//! (5 s → 10 s → 20 s → 40 s, capped at 60 s) and each step is
//! jittered ±25%, so peers desynchronise.
//!
//! One `ReconnectBackoff` per peer: a global backoff would let one
//! dead peer delay redials to every other peer. A wake or network
//! change resets the state (the desktop's `reset_backoff` flag
//! clears the whole map), so recovery after sleep is immediate
//! instead of waiting out the backoff. A successful send clears the
//! failure count, so a peer that flaps does not climb the ladder
//! on stale failures.

use rand::Rng;

/// Delay after the first consecutive failure (5 s). The ladder is
/// `BASE * 2^(failures-1)` until the cap binds.
pub const BACKOFF_BASE_MS: u64 = 5_000;
/// Longest delay between reconnect attempts (60 s).
pub const BACKOFF_CAP_MS: u64 = 60_000;
/// Each delay is jittered by up to ±25% of its nominal value.
pub const BACKOFF_JITTER_FRACTION: f64 = 0.25;

/// Nominal (unjittered) delay after `failures` consecutive failures
/// (`failures` is 1-based: the first failure waits `BACKOFF_BASE_MS`).
/// 5 s → 10 s → 20 s → 40 s → 60 s (cap), then 60 s forever.
pub fn nominal_delay_ms(failures: u32) -> u64 {
    let shift = failures.saturating_sub(1).min(4);
    BACKOFF_BASE_MS
        .saturating_mul(1u64 << shift)
        .min(BACKOFF_CAP_MS)
}

/// Apply `±BACKOFF_JITTER_FRACTION` jitter to a nominal delay.
/// `jitter_fraction` is clamped to the ±25% band, so a caller bug
/// cannot produce a zero or doubled delay. Pure, so tests can pin
/// the bounds exactly.
pub fn delay_with_jitter_ms(nominal_ms: u64, jitter_fraction: f64) -> u64 {
    let f = jitter_fraction.clamp(-BACKOFF_JITTER_FRACTION, BACKOFF_JITTER_FRACTION);
    ((nominal_ms as f64) * (1.0 + f)).round().max(1.0) as u64
}

/// One uniform sample in [-25%, +25%] for a fresh delay.
fn jitter_sample() -> f64 {
    rand::rng().random_range(-BACKOFF_JITTER_FRACTION..=BACKOFF_JITTER_FRACTION)
}

/// Per-peer reconnect state: consecutive failures and the earliest
/// ms at which the next attempt may run (0 = try immediately).
#[derive(Debug, Clone, Default)]
pub struct ReconnectBackoff {
    failures: u32,
    next_attempt_ms: u64,
}

impl ReconnectBackoff {
    pub fn new() -> Self {
        Self::default()
    }

    /// Consecutive failures since the last success or reset.
    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// Earliest wall-clock ms for the next attempt (0 = now).
    pub fn next_attempt_ms(&self) -> u64 {
        self.next_attempt_ms
    }

    /// Record a failed attempt at `now_ms` and return the earliest
    /// ms for the next one (now + jittered exponential delay).
    pub fn record_failure(&mut self, now_ms: u64) -> u64 {
        self.failures = self.failures.saturating_add(1);
        let delay = delay_with_jitter_ms(nominal_delay_ms(self.failures), jitter_sample());
        self.next_attempt_ms = now_ms.saturating_add(delay);
        self.next_attempt_ms
    }

    /// Record a successful send: the peer is healthy again, so the
    /// failure count clears and the next attempt is immediate.
    pub fn record_success(&mut self) {
        self.failures = 0;
        self.next_attempt_ms = 0;
    }

    /// Forget all state (wake / network recovery): the next attempt
    /// runs immediately, as if this peer had never failed.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nominal_delay_ladder_and_cap() {
        assert_eq!(nominal_delay_ms(1), 5_000);
        assert_eq!(nominal_delay_ms(2), 10_000);
        assert_eq!(nominal_delay_ms(3), 20_000);
        assert_eq!(nominal_delay_ms(4), 40_000);
        assert_eq!(nominal_delay_ms(5), 60_000);
        assert_eq!(nominal_delay_ms(6), 60_000);
        assert_eq!(nominal_delay_ms(100), 60_000);
        // 0 failures is not a real state; it must still be the base.
        assert_eq!(nominal_delay_ms(0), 5_000);
    }

    #[test]
    fn jitter_stays_inside_plus_minus_25_percent() {
        assert_eq!(delay_with_jitter_ms(10_000, 0.25), 12_500);
        assert_eq!(delay_with_jitter_ms(10_000, -0.25), 7_500);
        assert_eq!(delay_with_jitter_ms(10_000, 0.0), 10_000);
        // Out-of-band fractions are clamped, not trusted.
        assert_eq!(delay_with_jitter_ms(10_000, 1.0), 12_500);
        assert_eq!(delay_with_jitter_ms(10_000, -1.0), 7_500);
        // The smallest nominal delay never jitters to zero.
        assert!(delay_with_jitter_ms(5_000, -0.25) >= 3_750);
    }

    #[test]
    fn record_failure_grows_within_jitter_bounds() {
        let mut b = ReconnectBackoff::new();
        let now = 1_000_000u64;
        let next = b.record_failure(now);
        assert_eq!(b.failures(), 1);
        assert!(
            (3_750..=6_250).contains(&(next - now)),
            "first delay {next}"
        );
        let next = b.record_failure(now);
        assert_eq!(b.failures(), 2);
        assert!(
            (7_500..=12_500).contains(&(next - now)),
            "second delay {next}"
        );
        // Climb to the cap: the 5th failure waits ~60 s ±25%.
        b.record_failure(now);
        b.record_failure(now);
        let next = b.record_failure(now);
        assert_eq!(b.failures(), 5);
        assert!(
            (45_000..=75_000).contains(&(next - now)),
            "capped delay {next}"
        );
        let next = b.record_failure(now);
        assert_eq!(b.failures(), 6);
        assert!(
            (45_000..=75_000).contains(&(next - now)),
            "cap holds {next}"
        );
    }

    #[test]
    fn record_success_and_reset_clear_the_ladder() {
        let mut b = ReconnectBackoff::new();
        b.record_failure(1_000);
        b.record_failure(1_000);
        assert_eq!(b.failures(), 2);
        assert!(b.next_attempt_ms() > 0);
        b.record_success();
        assert_eq!(b.failures(), 0);
        assert_eq!(b.next_attempt_ms(), 0);
        // After a success the next failure starts at the base again.
        let next = b.record_failure(2_000);
        assert_eq!(b.failures(), 1);
        assert!((3_750..=6_250).contains(&(next - 2_000)));
        b.record_failure(2_000);
        b.reset();
        assert_eq!(b.failures(), 0);
        assert_eq!(b.next_attempt_ms(), 0);
    }
}
