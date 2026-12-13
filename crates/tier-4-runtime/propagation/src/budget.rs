//! `consensus/propagation/budget.go`: the token bucket that limits how
//! many block parts are loaded from the block store per second.

use std::time::Instant;

/// `tokenBucket`: holds at most `burst` tokens and refills at `rate`
/// tokens per second.
#[derive(Debug, Clone)]
pub struct TokenBucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    /// `newTokenBucket`: a full bucket.
    #[must_use]
    pub fn new(rate: f64, burst: f64) -> Self {
        Self {
            rate,
            burst,
            tokens: burst,
            last: Instant::now(),
        }
    }

    /// `allow`: takes one token and reports whether one was available.
    pub fn allow(&mut self) -> bool {
        self.allow_at(Instant::now())
    }

    /// [`Self::allow`] at a given time (Go's `now` hook).
    pub fn allow_at(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        }
        self.last = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_bucket_gives_its_burst_and_then_refills_at_its_rate() {
        let mut b = TokenBucket::new(10.0, 3.0);
        let start = b.last;
        assert!(b.allow_at(start));
        assert!(b.allow_at(start));
        assert!(b.allow_at(start));
        assert!(!b.allow_at(start), "the burst is used up");
        // 10 tokens per second: one token after 100 ms.
        let t = start + Duration::from_millis(100);
        assert!(b.allow_at(t));
        assert!(!b.allow_at(t));
        // A long pause fills the bucket to its burst, not above it.
        let t = t + Duration::from_secs(60);
        assert!(b.allow_at(t));
        assert!(b.allow_at(t));
        assert!(b.allow_at(t));
        assert!(!b.allow_at(t));
    }

    #[test]
    fn an_empty_bucket_without_refill_gives_nothing() {
        let mut b = TokenBucket::new(0.0, 0.0);
        let later = b.last + Duration::from_secs(3600);
        assert!(!b.allow());
        assert!(!b.allow_at(later));
    }

    #[test]
    fn a_time_before_the_last_one_adds_nothing() {
        let mut b = TokenBucket::new(1000.0, 1.0);
        let earlier = b.last + Duration::from_millis(500);
        let start = b.last + Duration::from_secs(1);
        assert!(b.allow_at(start));
        assert!(!b.allow_at(earlier));
    }
}
