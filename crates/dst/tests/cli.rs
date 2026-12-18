//! The `dst` command line.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::process::{Command, Output};

use dst::runner::Simulation;

fn dst(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dst"))
        .args(args)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn plan_prints_the_seeds_plan_as_json() {
    let o = dst(&["plan", "cluster", "--seed", "3"]);
    assert!(o.status.success());
    let plan: dst::cluster::ClusterPlan = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(plan, dst::cluster::ClusterSim::default().plan(3));
}

#[test]
fn sweep_and_replay_of_a_passing_seed_succeed() {
    let o = dst(&[
        "sweep",
        "cluster",
        "--seeds",
        "0..1",
        "--determinism-every",
        "1",
    ]);
    assert!(o.status.success(), "{}", stdout(&o));
    assert!(stdout(&o).contains("1 seeds run"), "{}", stdout(&o));
    let o = dst(&["replay", "cluster", "--seed", "0"]);
    assert!(o.status.success(), "{}", stdout(&o));
    assert!(stdout(&o).contains("ok: heights"), "{}", stdout(&o));
}

#[test]
fn replay_of_a_failing_plan_exits_non_zero_and_says_why() {
    let plan = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/findings/cluster-1755-prevote-wait-stall.json"
    );
    let o = dst(&[
        "replay",
        "cluster",
        "--seed",
        "1755",
        "--plan",
        &format!("@{plan}"),
    ]);
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    assert!(stdout(&o).contains("FAILED: liveness"), "{}", stdout(&o));
}

#[test]
fn unknown_simulation_is_a_usage_error() {
    let o = dst(&["plan", "nope", "--seed", "1"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("unknown simulation"));
}
