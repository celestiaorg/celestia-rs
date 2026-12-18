//! A run's event trace: a digest of every event (to compare two runs of
//! the same seed) and the last few events in full (to read a failure).

use std::collections::VecDeque;
use std::fmt::Display;

/// FNV-1a over the rendered events, with a bounded tail.
#[derive(Debug, Clone)]
pub struct Trace {
    hash: u64,
    events: u64,
    cap: usize,
    tail: VecDeque<String>,
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

impl Trace {
    /// A trace that keeps the last `cap` events in full.
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            hash: FNV_OFFSET,
            events: 0,
            cap,
            tail: VecDeque::new(),
        }
    }

    /// Records an event at simulated time `at`.
    pub fn record(&mut self, at: i128, event: impl Display) {
        let line = format!("{at} {event}");
        for b in line.bytes().chain(std::iter::once(b'\n')) {
            self.hash ^= u64::from(b);
            self.hash = self.hash.wrapping_mul(FNV_PRIME);
        }
        self.events += 1;
        if self.cap > 0 {
            if self.tail.len() == self.cap {
                self.tail.pop_front();
            }
            self.tail.push_back(line);
        }
    }

    /// The digest of every event so far.
    #[must_use]
    pub fn digest(&self) -> u64 {
        self.hash
    }

    /// Events recorded.
    #[must_use]
    pub fn events(&self) -> u64 {
        self.events
    }

    /// The last events, oldest first.
    #[must_use]
    pub fn tail(&self) -> Vec<String> {
        self.tail.iter().cloned().collect()
    }
}
