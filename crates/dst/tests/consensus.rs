//! The consensus cluster under deterministic simulation.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use dst::cluster::{ClusterPlan, ClusterSim, Crash, Sabotage};
use dst::net::Partition;
use dst::runner::{self, Simulation};

#[test]
fn a_quiet_cluster_commits_the_target_height() {
    let sim = ClusterSim::default();
    let plan = ClusterPlan::quiet(4, 5);
    let run = runner::run_one(&sim, 1, &plan);
    let summary = run
        .result
        .unwrap_or_else(|v| panic!("{v}\n{:#?}", run.tail));
    assert!(summary.starts_with("heights ["), "{summary}");
    assert!(summary.contains("restarts 0"), "{summary}");
    assert!(run.events > 0);
}

#[test]
fn a_faulty_run_replays_bit_for_bit() {
    let sim = ClusterSim::default();
    let mut plan = ClusterPlan::quiet(4, 4);
    plan.net.drop_per_mille = 100;
    plan.net.dup_per_mille = 50;
    plan.net.max_delay_ms = 400;
    plan.skew_ms = vec![0, 150, -200, 30];
    plan.crashes = vec![Crash {
        node: 2,
        at_ms: 4_000,
        down_ms: 3_000,
    }];
    plan.partitions = vec![Partition {
        start_ms: 2_000,
        end_ms: 6_000,
        groups: vec![vec![0]],
    }];
    plan.byzantine = vec![3];
    let digest = runner::check_determinism(&sim, 7, &plan).unwrap();
    // A different network seed gives a different schedule.
    let other = runner::run_one(&sim, 8, &plan);
    assert_ne!(other.digest, digest);
}

#[test]
fn generated_plans_heal_and_stay_within_fault_bounds() {
    let sim = ClusterSim::default();
    let mut shapes = std::collections::BTreeSet::new();
    for seed in 0..300 {
        let p = sim.plan(seed);
        let n = p.validators;
        assert!(
            (sim.min_validators..=sim.max_validators).contains(&n),
            "{p:?}"
        );
        assert!(
            p.byzantine.len() <= (n - 1) / 3,
            "more than f byzantine: {p:?}"
        );
        assert!(p.byzantine.iter().all(|&b| b < n));
        for c in &p.crashes {
            assert!(c.node < n);
            assert!(c.at_ms + c.down_ms <= p.heal_ms, "{p:?}");
        }
        for part in &p.partitions {
            assert!(part.end_ms <= p.heal_ms, "{p:?}");
            assert!(part.groups.iter().flatten().all(|&x| x < n));
        }
        assert!(p.skew_ms.is_empty() || p.skew_ms.len() == n);
        assert!(p.sabotage.is_none(), "generated plans are honest");
        shapes.insert((n, p.crashes.len(), p.partitions.len(), p.byzantine.len()));
    }
    assert!(shapes.len() > 10, "plans barely vary: {shapes:?}");
}

#[test]
fn plans_round_trip_through_json() {
    let sim = ClusterSim::default();
    let p = sim.plan(11);
    let back: ClusterPlan = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
    assert_eq!(back, p);
}

#[test]
fn shrink_candidates_are_smaller() {
    let sim = ClusterSim::default();
    let p = sim.plan(3);
    for c in sim.shrink(&p) {
        assert_ne!(c, p);
        assert!(c.weight() < p.weight(), "{c:?} is not smaller than {p:?}");
    }
}

/// The invariant checks work: a node whose application forks its state
/// is caught, and shrinking strips every unrelated fault from the plan.
#[test]
fn a_planted_app_hash_fork_is_caught_and_shrunk() {
    let sim = ClusterSim::default();
    let mut plan = ClusterPlan::quiet(4, 6);
    plan.net.drop_per_mille = 50;
    plan.net.max_delay_ms = 200;
    plan.crashes = vec![Crash {
        node: 1,
        at_ms: 1_000,
        down_ms: 2_000,
    }];
    plan.skew_ms = vec![10, 0, 0, -10];
    plan.sabotage = Some(Sabotage::AppHashFork { node: 2, height: 3 });
    let run = runner::run_one(&sim, 5, &plan);
    let v = run.result.clone().unwrap_err();
    assert_eq!(v.kind, "safety", "{v}");
    assert!(v.message.contains("app hash"), "{v}");

    let (min, run) = runner::shrink(&sim, 5, plan, 40);
    assert_eq!(run.result.unwrap_err().kind, "safety");
    assert!(min.crashes.is_empty(), "{min:?}");
    assert!(min.skew_ms.is_empty(), "{min:?}");
    assert_eq!(min.net.drop_per_mille, 0, "{min:?}");
    assert!(min.sabotage.is_some());
}

/// A sweep over generated fault plans. `DST_SEEDS=a..b` widens it (the
/// nightly job runs thousands in release); a failure prints its seed, plan
/// and the command that replays it.
#[test]
fn seed_sweep() {
    let seeds = dst::seeds_from_env("DST_SEEDS", 0..3).unwrap();
    let sim = ClusterSim::default();
    let report = runner::sweep(&sim, seeds.clone(), 1);
    if let Some(f) = report.failures.first() {
        panic!("{f}");
    }
    assert_eq!(report.runs, seeds.count());
}

/// Found by the sweep (seed 1755), shrunk by `dst shrink`: a liveness
/// stall after restarts, in the state machine (celestia-core v0.42.3 has
/// the same logic). All three validators crash around height 6. On restart
/// validator 1 replays its own round-0 prevote from the WAL, but not the
/// proposal's block parts (`only_internal_wal`), so it waits in Propose.
/// The last missing prevote arrives there: +2/3 prevotes for anything, but
/// PrevoteWait is only entered from `addVote` at step Prevote or later.
/// When the parts arrive it enters Prevote; its vote is already in the set,
/// so nothing is added and no timeout is ever scheduled. The other two
/// wait in Precommit for its precommit. Nobody has a timeout: the chain
/// halts.
///
/// This test pins the reproduction. When the stall is fixed it fails:
/// then assert that the plan passes instead, and keep it as a regression
/// test.
#[test]
fn known_bug_prevote_wait_stall_after_restart_reproduces() {
    let sim = ClusterSim::default();
    let plan: ClusterPlan = serde_json::from_str(include_str!(
        "../findings/cluster-1755-prevote-wait-stall.json"
    ))
    .unwrap();
    let run = runner::run_one(&sim, 1755, &plan);
    let v = run.result.unwrap_err();
    assert_eq!(v.kind, "liveness", "{v}");
    assert!(
        v.message.contains("n1 6/0/Prevote timeout none"),
        "the stall changed shape: {v}"
    );
}

fn full_trace_sim() -> ClusterSim {
    ClusterSim {
        trace_tail: 1_000_000,
        ..ClusterSim::default()
    }
}

/// Simulated milliseconds of each trace line that ends with `suffix`.
fn times_of(tail: &[String], suffix: &str) -> Vec<i128> {
    tail.iter()
        .filter(|l| l.ends_with(suffix))
        .map(|l| {
            (l.split(' ').next().unwrap().parse::<i128>().unwrap() - 1_800_000_000_000_000_000)
                / 1_000_000
        })
        .collect()
}

#[test]
fn overlapping_crashes_keep_the_node_down_until_the_last_one_ends() {
    let sim = full_trace_sim();
    let mut plan = ClusterPlan::quiet(4, 3);
    plan.heal_ms = 3_000;
    plan.crashes = vec![
        Crash {
            node: 0,
            at_ms: 100,
            down_ms: 1_000,
        },
        Crash {
            node: 0,
            at_ms: 200,
            down_ms: 2_000,
        },
    ];
    let run = runner::run_one(&sim, 1, &plan);
    assert!(run.result.is_ok(), "{:?}", run.result);
    assert_eq!(
        times_of(&run.tail, "restart n0"),
        vec![2_200],
        "{:?}",
        times_of(&run.tail, "restart n0")
    );
}

#[test]
fn a_restarted_node_gossips_at_the_normal_rate() {
    let sim = full_trace_sim();
    let mut plan = ClusterPlan::quiet(4, 3);
    plan.heal_ms = 10_000;
    // Short crashes before the first tick of each boot fires.
    plan.crashes = (0..5)
        .map(|k| Crash {
            node: 0,
            at_ms: 100 + k * 100,
            down_ms: 20,
        })
        .collect();
    let run = runner::run_one(&sim, 1, &plan);
    assert!(run.result.is_ok(), "{:?}", run.result);
    let ticks: Vec<i128> = times_of(&run.tail, "gossip n0")
        .into_iter()
        .filter(|t| (5_000..8_000).contains(t))
        .collect();
    // One tick per 300 ms: 10 in 3 s.
    assert!(
        (9..=11).contains(&ticks.len()),
        "{} ticks: {ticks:?}",
        ticks.len()
    );
}
