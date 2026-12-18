//! A discrete-event scheduler on simulated time.

use std::collections::BTreeMap;

/// Pending events ordered by simulated time (nanoseconds), ties broken by
/// insertion order, so a run replays exactly.
#[derive(Debug)]
pub struct Scheduler<E> {
    now: i128,
    seq: u64,
    queue: BTreeMap<(i128, u64), E>,
}

impl<E> Scheduler<E> {
    /// An empty scheduler whose clock reads `start` nanoseconds.
    #[must_use]
    pub fn new(start: i128) -> Self {
        Self {
            now: start,
            seq: 0,
            queue: BTreeMap::new(),
        }
    }

    /// The current simulated time.
    #[must_use]
    pub fn now(&self) -> i128 {
        self.now
    }

    /// Schedules `ev` at `at` (an earlier time means now).
    pub fn at(&mut self, at: i128, ev: E) {
        self.seq += 1;
        self.queue.insert((at.max(self.now), self.seq), ev);
    }

    /// Schedules `ev` `delay` nanoseconds from now.
    pub fn after(&mut self, delay: i128, ev: E) {
        self.at(self.now + delay, ev);
    }

    /// The time of the next event.
    #[must_use]
    pub fn peek_time(&self) -> Option<i128> {
        self.queue.keys().next().map(|(t, _)| *t)
    }

    /// Removes the next event and advances the clock to it.
    pub fn pop(&mut self) -> Option<(i128, E)> {
        let ((at, _), ev) = self.queue.pop_first()?;
        self.now = self.now.max(at);
        Some((self.now, ev))
    }

    /// Pending events.
    #[must_use]
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// No event is pending.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}
