//! The simulation core: RNG, scheduler, network, trace and runner.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::sync::atomic::{AtomicU64, Ordering};

use dst::net::{NetConfig, Partition};
use dst::rng::SimRng;
use dst::runner::{self, Run, Simulation, Violation};
use dst::sched::Scheduler;
use dst::trace::Trace;

#[test]
fn rng_is_a_function_of_the_seed() {
    let a: Vec<u64> = {
        let mut r = SimRng::new(42);
        (0..16).map(|_| r.next_u64()).collect()
    };
    let b: Vec<u64> = {
        let mut r = SimRng::new(42);
        (0..16).map(|_| r.next_u64()).collect()
    };
    let c: Vec<u64> = {
        let mut r = SimRng::new(43);
        (0..16).map(|_| r.next_u64()).collect()
    };
    assert_eq!(a, b);
    assert_ne!(a, c);
    // Seed 0 is a valid seed, not a stuck generator.
    let mut z = SimRng::new(0);
    assert_ne!(z.next_u64(), z.next_u64());
}

#[test]
fn rng_helpers_stay_in_range() {
    let mut r = SimRng::new(7);
    for _ in 0..1000 {
        assert!(r.below(5) < 5);
        let x = r.range(10, 20);
        assert!((10..=20).contains(&x));
    }
    assert_eq!(r.below(0), 0);
    assert!(!r.chance(0));
    assert!(r.chance(1000));
    let items = [1, 2, 3];
    assert!(items.contains(r.pick(&items)));
}

#[test]
fn forked_streams_are_independent_of_later_draws() {
    // A fork depends on the parent's seed and the stream label only, so
    // adding draws to one subsystem does not change another's stream.
    let a = SimRng::new(9);
    let fa = a.fork(1).next_u64();
    let mut b = SimRng::new(9);
    b.next_u64();
    b.next_u64();
    let fb = b.fork(1).next_u64();
    assert_eq!(fa, fb);
    assert_ne!(
        SimRng::new(9).fork(1).next_u64(),
        SimRng::new(9).fork(2).next_u64()
    );
}

#[test]
fn scheduler_orders_by_time_then_insertion() {
    let mut s = Scheduler::new(1_000);
    s.at(3_000, "c");
    s.at(2_000, "a");
    s.at(2_000, "b");
    s.after(500, "first");
    assert_eq!(s.len(), 4);
    assert_eq!(s.peek_time(), Some(1_500));
    let order: Vec<_> = std::iter::from_fn(|| s.pop()).collect();
    assert_eq!(
        order,
        vec![(1_500, "first"), (2_000, "a"), (2_000, "b"), (3_000, "c")]
    );
    assert_eq!(s.now(), 3_000);
}

#[test]
fn scheduler_never_goes_back_in_time() {
    let mut s = Scheduler::new(10);
    s.at(5, "past");
    assert_eq!(s.pop(), Some((10, "past")));
    assert_eq!(s.now(), 10);
}

#[test]
fn network_drops_duplicates_and_partitions() {
    let mut r = SimRng::new(1);
    let reliable = NetConfig {
        drop_per_mille: 0,
        dup_per_mille: 0,
        min_delay_ms: 5,
        max_delay_ms: 10,
    };
    for _ in 0..100 {
        let d = reliable.route(&[], 0, 1, 0, &mut r);
        assert_eq!(d.len(), 1);
        assert!((5_000_000..=10_000_000).contains(&d[0]), "{d:?}");
    }
    let lossy = NetConfig {
        drop_per_mille: 1000,
        ..reliable
    };
    assert!(lossy.route(&[], 0, 1, 0, &mut r).is_empty());
    let dup = NetConfig {
        dup_per_mille: 1000,
        ..reliable
    };
    assert_eq!(dup.route(&[], 0, 1, 0, &mut r).len(), 2);

    let p = Partition {
        start_ms: 100,
        end_ms: 200,
        groups: vec![vec![0]],
    };
    assert!(p.separates(0, 1, 150));
    assert!(p.separates(1, 0, 150));
    assert!(!p.separates(1, 2, 150));
    assert!(!p.separates(0, 1, 99));
    assert!(!p.separates(0, 1, 200));
    assert!(
        reliable
            .route(std::slice::from_ref(&p), 0, 1, 150, &mut r)
            .is_empty()
    );
    assert_eq!(reliable.route(&[p], 1, 2, 150, &mut r).len(), 1);
}

#[test]
fn trace_digest_depends_on_every_event_and_keeps_a_tail() {
    let mut a = Trace::new(2);
    let mut b = Trace::new(2);
    for (t, e) in [(1, "x"), (2, "y"), (3, "z")] {
        a.record(t, e);
        b.record(t, e);
    }
    assert_eq!(a.digest(), b.digest());
    assert_eq!(a.events(), 3);
    assert_eq!(a.tail(), ["2 y", "3 z"]);
    b.record(4, "w");
    assert_ne!(a.digest(), b.digest());
    let mut c = Trace::new(0);
    c.record(1, "x");
    c.record(3, "z");
    c.record(2, "y");
    assert_ne!(a.digest(), c.digest(), "order matters");
}

// ----------------------------------------------------------------------
// A toy system with a planted bug: it fails when its plan holds both
// fault 3 and fault 7, in any order and among any other faults.

struct Toy;

impl Simulation for Toy {
    type Plan = Vec<u8>;

    fn name(&self) -> &'static str {
        "toy"
    }

    fn plan(&self, seed: u64) -> Vec<u8> {
        let mut r = SimRng::new(seed);
        let n = r.range(1, 12);
        (0..n).map(|_| u8::try_from(r.below(10)).unwrap()).collect()
    }

    fn run(&self, _seed: u64, plan: &Vec<u8>) -> Run {
        let mut trace = Trace::new(4);
        for (i, f) in plan.iter().enumerate() {
            trace.record(i as i128, format!("fault {f}"));
        }
        assert!(!plan.contains(&99), "the toy panicked");
        let result = if plan.contains(&3) && plan.contains(&7) {
            Err(Violation::new("safety", "faults 3 and 7 together"))
        } else {
            Ok(format!("{} faults survived", plan.len()))
        };
        Run::new(trace, result)
    }

    fn shrink(&self, plan: &Vec<u8>) -> Vec<Vec<u8>> {
        (0..plan.len())
            .map(|i| {
                let mut p = plan.clone();
                p.remove(i);
                p
            })
            .collect()
    }
}

#[test]
fn sweep_finds_the_planted_bug_and_names_a_seed_that_replays_it() {
    let report = runner::sweep(&Toy, 0..500, 1);
    let f = report.failures.first().expect("the sweep finds the bug");
    assert_eq!(report.failures.len(), 1, "stops at max_failures");
    assert_eq!(f.violation.kind, "safety");
    // The failure replays from its seed alone.
    let again = runner::run_one(&Toy, f.seed, &Toy.plan(f.seed));
    assert_eq!(again.result.unwrap_err().kind, "safety");
    let text = f.to_string();
    assert!(text.contains(&format!("--seed {}", f.seed)), "{text}");
    assert!(text.contains("toy"), "{text}");
}

#[test]
fn sweep_of_healthy_seeds_reports_no_failure() {
    let healthy: Vec<u64> = (0..200)
        .filter(|s| {
            let p = Toy.plan(*s);
            !(p.contains(&3) && p.contains(&7))
        })
        .collect();
    let report = runner::sweep(&Toy, healthy.iter().copied(), 1);
    assert!(report.failures.is_empty());
    assert_eq!(report.runs, healthy.len());
}

#[test]
fn shrink_reduces_the_plan_to_the_faults_that_matter() {
    let plan = vec![1, 3, 5, 5, 0, 7, 2, 9];
    let (min, run) = runner::shrink(&Toy, 0, plan, 1000);
    let mut sorted = min.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, vec![3, 7]);
    assert_eq!(run.result.unwrap_err().kind, "safety");
}

#[test]
fn shrink_keeps_the_same_kind_of_failure() {
    // Removing 99 turns the panic into the safety violation; the shrink
    // must not trade one bug for another.
    let plan = vec![3, 99, 7];
    let (min, run) = runner::shrink(&Toy, 0, plan, 1000);
    assert_eq!(min, vec![99]);
    assert_eq!(run.result.unwrap_err().kind, "panic");
}

#[test]
fn a_panic_is_a_violation_not_a_crash_of_the_runner() {
    let run = runner::run_one(&Toy, 0, &vec![99]);
    let v = run.result.unwrap_err();
    assert_eq!(v.kind, "panic");
    assert!(v.message.contains("the toy panicked"), "{}", v.message);
}

#[test]
fn failure_report_round_trips_its_plan() {
    let report = runner::sweep(&Toy, 0..500, 1);
    let f = &report.failures[0];
    let plan: Vec<u8> = serde_json::from_str(&f.plan_json).unwrap();
    assert_eq!(plan, Toy.plan(f.seed));
}

/// A system whose runs depend on hidden state: a counter that survives
/// between runs (as a global, a wall clock or an unseeded RNG would).
struct Leaky(AtomicU64);

impl Simulation for Leaky {
    type Plan = ();
    fn name(&self) -> &'static str {
        "leaky"
    }
    fn plan(&self, _seed: u64) {}
    fn run(&self, _seed: u64, (): &()) -> Run {
        let mut trace = Trace::new(0);
        trace.record(0, self.0.fetch_add(1, Ordering::Relaxed));
        Run::new(trace, Ok(String::new()))
    }
    fn shrink(&self, (): &()) -> Vec<()> {
        Vec::new()
    }
}

#[test]
fn determinism_check_catches_hidden_state() {
    let v = runner::check_determinism(&Leaky(AtomicU64::new(0)), 0, &()).unwrap_err();
    assert_eq!(v.kind, "nondeterminism");
    assert!(runner::check_determinism(&Toy, 5, &vec![1, 2]).is_ok());
}

#[test]
fn seed_ranges_parse() {
    assert_eq!(dst::parse_seeds("5..9"), Some(5..9));
    assert_eq!(dst::parse_seeds(" 12 "), Some(0..12));
    assert_eq!(dst::parse_seeds("x"), None);
    assert_eq!(dst::parse_seeds("1..y"), None);
    assert_eq!(
        dst::seeds_from_env("DST_TEST_UNSET_VARIABLE", 3..4).unwrap(),
        3..4
    );
}
