//! A simulated network: per-message loss, duplication, delay (which also
//! reorders) and timed partitions.

use serde::{Deserialize, Serialize};

use crate::rng::SimRng;

/// Link behaviour shared by every pair of nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetConfig {
    /// Messages lost, per thousand.
    pub drop_per_mille: u64,
    /// Messages delivered twice, per thousand.
    pub dup_per_mille: u64,
    /// Shortest one-way delay.
    pub min_delay_ms: u64,
    /// Longest one-way delay.
    pub max_delay_ms: u64,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            drop_per_mille: 0,
            dup_per_mille: 0,
            min_delay_ms: 1,
            max_delay_ms: 50,
        }
    }
}

/// Nodes in each group can only reach nodes of the same group between
/// `start_ms` (inclusive) and `end_ms` (exclusive); nodes in no group
/// form one more group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Partition {
    /// Start, in simulated milliseconds since the run began.
    pub start_ms: u64,
    /// End (healed), in simulated milliseconds since the run began.
    pub end_ms: u64,
    /// The isolated groups, by node index.
    pub groups: Vec<Vec<usize>>,
}

impl Partition {
    /// Whether this partition cuts the link `a`–`b` at `t_ms`.
    #[must_use]
    pub fn separates(&self, a: usize, b: usize, t_ms: u64) -> bool {
        if t_ms < self.start_ms || t_ms >= self.end_ms {
            return false;
        }
        let group = |x: usize| self.groups.iter().position(|g| g.contains(&x));
        group(a) != group(b)
    }
}

impl NetConfig {
    /// The delays (nanoseconds) after which copies of a message sent from
    /// `from` to `to` at `t_ms` arrive: none if it is lost, two if it is
    /// duplicated. Draws the same number of values from `rng` whatever
    /// the outcome, so one lost message does not shift every later draw.
    pub fn route(
        &self,
        partitions: &[Partition],
        from: usize,
        to: usize,
        t_ms: u64,
        rng: &mut SimRng,
    ) -> Vec<i128> {
        let lost = rng.chance(self.drop_per_mille);
        let dup = rng.chance(self.dup_per_mille);
        let d1 = rng.range(self.min_delay_ms, self.max_delay_ms);
        let d2 = rng.range(self.min_delay_ms, self.max_delay_ms);
        if lost || partitions.iter().any(|p| p.separates(from, to, t_ms)) {
            return Vec::new();
        }
        let ns = |ms: u64| i128::from(ms) * 1_000_000;
        if dup {
            vec![ns(d1), ns(d2)]
        } else {
            vec![ns(d1)]
        }
    }
}
