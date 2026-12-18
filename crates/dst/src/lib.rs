//! Deterministic simulation testing (DST) for celestia-rs.
//!
//! A [`runner::Simulation`] runs real node components on simulated time
//! ([`sched::Scheduler`]) and a simulated network ([`net`]), with every
//! random choice drawn from a seeded [`rng::SimRng`]. A seed generates a
//! fault plan; a run checks invariants as it goes and records a
//! [`trace::Trace`]. The [`runner`] sweeps seeds, checks that a run replays
//! bit for bit, and shrinks a failing plan to a minimal one. [`cluster`]
//! is the validator-cluster simulation. See `docs/dst.md`.
pub mod cluster;
pub mod net;
pub mod rng;
pub mod runner;
pub mod sched;
pub mod trace;

/// Seeds from the environment variable `var` (`a..b`, or a count `n`
/// meaning `0..n`), or `default` when it is unset.
pub fn seeds_from_env(
    var: &str,
    default: std::ops::Range<u64>,
) -> Result<std::ops::Range<u64>, String> {
    match std::env::var(var) {
        Ok(v) => parse_seeds(&v).ok_or_else(|| format!("{var}={v}: expected `a..b` or a count")),
        Err(_) => Ok(default),
    }
}

/// Parses `a..b` or a count `n` (`0..n`).
#[must_use]
pub fn parse_seeds(s: &str) -> Option<std::ops::Range<u64>> {
    let s = s.trim();
    if let Some((a, b)) = s.split_once("..") {
        return Some(a.trim().parse().ok()?..b.trim().parse().ok()?);
    }
    Some(0..s.parse().ok()?)
}
