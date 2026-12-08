//! Retry delay after a failed pipeline start.

use std::time::{Duration, Instant};

/// First delay after a failure.
const FIRST: Duration = Duration::from_secs(2);
/// The delay never grows past this.
const MAX: Duration = Duration::from_secs(300);

/// Exponential backoff. Each failure doubles the delay. Only
/// [`Backoff::reset`] (the pipeline made output, or the user resumed)
/// sets it back to the first delay.
#[derive(Debug, Default)]
pub struct Backoff {
    failures: u32,
    retry_at: Option<Instant>,
}

impl Backoff {
    /// Note a failure at `now`. Returns the delay until the next try.
    pub fn fail(&mut self, now: Instant) -> Duration {
        let delay = FIRST
            .saturating_mul(1u32.checked_shl(self.failures).unwrap_or(u32::MAX))
            .min(MAX);
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(now + delay);
        delay
    }

    /// True when a new try may start at `now`.
    pub fn ready(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|t| now >= t)
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_doubles_and_is_capped() {
        let mut b = Backoff::default();
        let t = Instant::now();
        let delays: Vec<u64> = (0..12).map(|_| b.fail(t).as_secs()).collect();
        assert_eq!(&delays[..5], &[2, 4, 8, 16, 32]);
        assert!(delays.iter().all(|&d| d <= 300));
        assert_eq!(*delays.last().unwrap(), 300);
    }

    #[test]
    fn waits_until_the_delay_passed() {
        let mut b = Backoff::default();
        let t = Instant::now();
        assert!(b.ready(t));
        b.fail(t);
        assert!(!b.ready(t + Duration::from_secs(1)));
        assert!(b.ready(t + Duration::from_secs(2)));
    }

    #[test]
    fn reset_starts_over() {
        let mut b = Backoff::default();
        let t = Instant::now();
        b.fail(t);
        b.fail(t);
        b.reset();
        assert!(b.ready(t));
        assert_eq!(b.fail(t), FIRST);
    }
}
