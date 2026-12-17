//! Running simulations: one seed, a sweep of seeds, the determinism check
//! and shrinking of a failing fault plan.

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::trace::Trace;

/// A broken invariant (or a panic) found by a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// The class of the failure (`safety`, `liveness`, `panic`, …). Shrinking
    /// keeps a plan only while it fails with the same kind.
    pub kind: String,
    /// What went wrong.
    pub message: String,
}

impl Violation {
    /// A violation of `kind`.
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

/// The result of one run.
#[derive(Debug, Clone)]
pub struct Run {
    /// Digest of the run's event trace.
    pub digest: u64,
    /// Events in the trace.
    pub events: u64,
    /// A one-line summary on success, the violation otherwise.
    pub result: Result<String, Violation>,
    /// The last events of the trace.
    pub tail: Vec<String>,
}

impl Run {
    /// A run that produced `trace`.
    #[must_use]
    pub fn new(trace: Trace, result: Result<String, Violation>) -> Self {
        Self {
            digest: trace.digest(),
            events: trace.events(),
            result,
            tail: trace.tail(),
        }
    }
}

/// A system under deterministic simulation.
///
/// `run` must be a pure function of `(seed, plan)`: all randomness from a
/// [`crate::rng::SimRng`] seeded by them, all time from the simulation's
/// scheduler. [`check_determinism`] verifies this.
pub trait Simulation {
    /// The faults injected into a run. Serialized into failure reports so
    /// a shrunk plan (which no seed generates) still replays.
    type Plan: Clone + fmt::Debug + Serialize + DeserializeOwned;

    /// The name used on the command line.
    fn name(&self) -> &'static str;

    /// The fault plan generated from `seed`.
    fn plan(&self, seed: u64) -> Self::Plan;

    /// Runs the system under `plan` and checks its invariants.
    fn run(&self, seed: u64, plan: &Self::Plan) -> Run;

    /// Smaller variants of `plan` (one fault fewer, a shorter or milder
    /// fault), most aggressive first.
    fn shrink(&self, plan: &Self::Plan) -> Vec<Self::Plan>;
}

/// Runs one seed; a panic in the system is a [`Violation`] of kind
/// `panic`.
pub fn run_one<S: Simulation + ?Sized>(sim: &S, seed: u64, plan: &S::Plan) -> Run {
    match catch_unwind(AssertUnwindSafe(|| sim.run(seed, plan))) {
        Ok(run) => run,
        Err(payload) => {
            let message = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic payload".to_owned());
            Run {
                digest: 0,
                events: 0,
                result: Err(Violation::new("panic", message)),
                tail: Vec::new(),
            }
        }
    }
}

/// A failing seed, with what is needed to replay it.
#[derive(Debug, Clone)]
pub struct Failure {
    /// The simulation's name.
    pub sim: String,
    /// The seed.
    pub seed: u64,
    /// The fault plan, as JSON.
    pub plan_json: String,
    /// What broke.
    pub violation: Violation,
    /// The last events before it broke.
    pub tail: Vec<String>,
}

impl Failure {
    fn new<S: Simulation + ?Sized>(sim: &S, seed: u64, plan: &S::Plan, run: Run) -> Option<Self> {
        let violation = run.result.err()?;
        Some(Self {
            sim: sim.name().to_owned(),
            seed,
            plan_json: serde_json::to_string(plan).unwrap_or_default(),
            violation,
            tail: run.tail,
        })
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "simulation `{}` seed {} failed: {}",
            self.sim, self.seed, self.violation
        )?;
        writeln!(f, "plan: {}", self.plan_json)?;
        if !self.tail.is_empty() {
            writeln!(f, "last events:")?;
            for line in &self.tail {
                writeln!(f, "  {line}")?;
            }
        }
        writeln!(f, "replay:")?;
        writeln!(
            f,
            "  cargo run --release -p dst -- replay {} --seed {}",
            self.sim, self.seed
        )?;
        writeln!(f, "shrink to a minimal plan:")?;
        write!(
            f,
            "  cargo run --release -p dst -- shrink {} --seed {}",
            self.sim, self.seed
        )
    }
}

/// The outcome of a sweep.
#[derive(Debug, Default)]
pub struct SweepReport {
    /// Seeds run.
    pub runs: usize,
    /// Failing seeds, in the order found.
    pub failures: Vec<Failure>,
}

/// Runs every seed's generated plan until `max_failures` seeds failed.
pub fn sweep<S: Simulation + ?Sized>(
    sim: &S,
    seeds: impl IntoIterator<Item = u64>,
    max_failures: usize,
) -> SweepReport {
    let mut report = SweepReport::default();
    for seed in seeds {
        if report.failures.len() >= max_failures {
            break;
        }
        let plan = sim.plan(seed);
        let run = run_one(sim, seed, &plan);
        report.runs += 1;
        if let Some(f) = Failure::new(sim, seed, &plan, run) {
            report.failures.push(f);
        }
    }
    report
}

/// Runs `(seed, plan)` twice and fails if the two traces or results
/// differ: some state outside the seed (a wall clock, an unseeded RNG,
/// `HashMap` order, a global) leaked into the run, so its failures would
/// not replay. Returns the trace digest.
pub fn check_determinism<S: Simulation + ?Sized>(
    sim: &S,
    seed: u64,
    plan: &S::Plan,
) -> Result<u64, Violation> {
    let a = run_one(sim, seed, plan);
    let b = run_one(sim, seed, plan);
    if a.digest != b.digest || a.events != b.events || a.result != b.result {
        return Err(Violation::new(
            "nondeterminism",
            format!(
                "seed {seed}: two runs of the same plan differ \
                 (digests {:016x} / {:016x}, events {} / {}, results {:?} / {:?})",
                a.digest, b.digest, a.events, b.events, a.result, b.result
            ),
        ));
    }
    Ok(a.digest)
}

/// Greedily shrinks a failing plan: adopts the first smaller candidate
/// that still fails with the same violation kind, until no candidate does
/// or `budget` runs are spent. Returns the smallest failing plan and its
/// run (the original plan if it does not fail).
pub fn shrink<S: Simulation + ?Sized>(
    sim: &S,
    seed: u64,
    plan: S::Plan,
    budget: usize,
) -> (S::Plan, Run) {
    let mut best_run = run_one(sim, seed, &plan);
    let mut best = plan;
    let Err(want) = best_run.result.clone() else {
        return (best, best_run);
    };
    let mut spent = 1;
    'outer: while spent < budget {
        for cand in sim.shrink(&best) {
            if spent >= budget {
                break 'outer;
            }
            let run = run_one(sim, seed, &cand);
            spent += 1;
            if matches!(&run.result, Err(v) if v.kind == want.kind) {
                best = cand;
                best_run = run;
                continue 'outer;
            }
        }
        break;
    }
    (best, best_run)
}
