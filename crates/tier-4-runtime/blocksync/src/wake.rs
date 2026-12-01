//! Wakes the block executor when the pool received a block, so it does not
//! have to poll.

use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// A notification counter: [`Wake::notify`] bumps it, [`Wake::wait`]
/// returns once it differs from the value the waiter saw before it last
/// looked at the pool (so a notification between the look and the wait is
/// not lost).
#[derive(Debug, Default)]
pub(crate) struct Wake {
    seq: Mutex<u64>,
    changed: Condvar,
}

impl Wake {
    /// The current counter value.
    pub(crate) fn seq(&self) -> u64 {
        *self.seq.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wakes every waiter.
    pub(crate) fn notify(&self) {
        let mut g = self.seq.lock().unwrap_or_else(PoisonError::into_inner);
        *g = g.wrapping_add(1);
        drop(g);
        self.changed.notify_all();
    }

    /// Blocks until the counter differs from `seen` or `timeout` passed.
    pub(crate) fn wait(&self, seen: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut g = self.seq.lock().unwrap_or_else(PoisonError::into_inner);
        while *g == seen {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            g = self
                .changed
                .wait_timeout(g, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    const LONG: Duration = Duration::from_secs(30);

    #[test]
    fn wait_returns_as_soon_as_it_is_notified() {
        let wake = Arc::new(Wake::default());
        let seen = wake.seq();
        let notifier = {
            let wake = Arc::clone(&wake);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                wake.notify();
            })
        };
        let start = Instant::now();
        wake.wait(seen, LONG);
        assert!(start.elapsed() < LONG / 2);
        assert_ne!(wake.seq(), seen);
        notifier.join().unwrap();
    }

    #[test]
    fn a_notification_before_the_wait_is_not_lost() {
        let wake = Wake::default();
        let seen = wake.seq();
        wake.notify();
        let start = Instant::now();
        wake.wait(seen, LONG);
        assert!(start.elapsed() < LONG / 2);
    }

    #[test]
    fn wait_times_out_without_a_notification() {
        let wake = Wake::default();
        let start = Instant::now();
        wake.wait(wake.seq(), Duration::from_millis(30));
        assert!(start.elapsed() >= Duration::from_millis(30));
    }
}
