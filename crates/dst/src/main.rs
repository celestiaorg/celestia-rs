//! `dst`: sweep seeds, replay a failing seed, shrink its fault plan.
//!
//! ```text
//! dst sweep cluster --seeds 0..10000 --max-secs 1800 --findings findings
//! dst replay cluster --seed 4711
//! dst shrink cluster --seed 4711
//! dst replay cluster --seed 4711 --plan '{"validators":4,...}'
//! dst plan cluster --seed 4711
//! ```

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a command-line tool: results go to stdout, progress and errors to stderr"
)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use dst::cluster::ClusterSim;
use dst::runner::{self, Failure, Simulation};

#[derive(Parser)]
#[command(about = "Deterministic simulation testing for celestia-rs")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the generated fault plan of every seed in a range.
    Sweep {
        /// The simulation (`cluster`).
        sim: String,
        /// Seeds: `a..b`, or a count `n` for `0..n`.
        #[arg(long, default_value = "0..100")]
        seeds: String,
        /// Stop after this many failing seeds.
        #[arg(long, default_value_t = 1)]
        max_failures: usize,
        /// Stop starting new seeds after this many seconds (0: no limit).
        #[arg(long, default_value_t = 0)]
        max_secs: u64,
        /// Also run every Nth seed twice and compare the traces (0: never).
        #[arg(long, default_value_t = 10)]
        determinism_every: u64,
        /// Write each failure (seed, plan, violation, last events) here.
        #[arg(long)]
        findings: Option<PathBuf>,
    },
    /// Run one seed and print its outcome and last events.
    Replay {
        /// The simulation.
        sim: String,
        /// The seed.
        #[arg(long)]
        seed: u64,
        /// A plan as JSON (or `@file`) instead of the seed's generated one.
        #[arg(long)]
        plan: Option<String>,
    },
    /// Shrink a failing seed's plan to a minimal plan that fails the same way.
    Shrink {
        /// The simulation.
        sim: String,
        /// The seed.
        #[arg(long)]
        seed: u64,
        /// A plan as JSON (or `@file`) instead of the seed's generated one.
        #[arg(long)]
        plan: Option<String>,
        /// Most runs to spend.
        #[arg(long, default_value_t = 200)]
        budget: usize,
    },
    /// Print the plan a seed generates.
    Plan {
        /// The simulation.
        sim: String,
        /// The seed.
        #[arg(long)]
        seed: u64,
    },
}

fn main() -> ExitCode {
    match dispatch(Cli::parse().cmd) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn dispatch(cmd: Cmd) -> Result<bool> {
    let name = match &cmd {
        Cmd::Sweep { sim, .. }
        | Cmd::Replay { sim, .. }
        | Cmd::Shrink { sim, .. }
        | Cmd::Plan { sim, .. } => sim.clone(),
    };
    match name.as_str() {
        "cluster" => command(&ClusterSim::default(), cmd),
        other => bail!("unknown simulation `{other}` (known: cluster)"),
    }
}

fn load_plan<S: Simulation>(sim: &S, seed: u64, plan: Option<&str>) -> Result<S::Plan> {
    let Some(arg) = plan else {
        return Ok(sim.plan(seed));
    };
    let json = match arg.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?,
        None => arg.to_owned(),
    };
    serde_json::from_str(&json).context("parsing the plan")
}

fn command<S: Simulation>(sim: &S, cmd: Cmd) -> Result<bool> {
    match cmd {
        Cmd::Plan { seed, .. } => {
            println!("{}", serde_json::to_string_pretty(&sim.plan(seed))?);
            Ok(true)
        }
        Cmd::Replay { seed, plan, .. } => {
            let plan = load_plan(sim, seed, plan.as_deref())?;
            println!("plan: {}", serde_json::to_string(&plan)?);
            let run = runner::run_one(sim, seed, &plan);
            println!("{} events, trace digest {:016x}", run.events, run.digest);
            for line in &run.tail {
                println!("  {line}");
            }
            match &run.result {
                Ok(summary) => println!("ok: {summary}"),
                Err(v) => println!("FAILED: {v}"),
            }
            if let Err(v) = runner::check_determinism(sim, seed, &plan) {
                println!("FAILED: {v}");
                return Ok(false);
            }
            Ok(run.result.is_ok())
        }
        Cmd::Shrink {
            seed, plan, budget, ..
        } => {
            let plan = load_plan(sim, seed, plan.as_deref())?;
            let (min, run) = runner::shrink(sim, seed, plan, budget);
            let json = serde_json::to_string(&min)?;
            match run.result {
                Ok(_) => {
                    println!("seed {seed} does not fail with this plan; nothing to shrink");
                    Ok(true)
                }
                Err(v) => {
                    println!("minimal plan failing with {v}");
                    println!("{}", serde_json::to_string_pretty(&min)?);
                    for line in &run.tail {
                        println!("  {line}");
                    }
                    println!("replay:");
                    println!(
                        "  cargo run --release -p dst -- replay {} --seed {seed} --plan '{json}'",
                        sim.name()
                    );
                    Ok(false)
                }
            }
        }
        Cmd::Sweep {
            seeds,
            max_failures,
            max_secs,
            determinism_every,
            findings,
            ..
        } => sweep(
            sim,
            &seeds,
            max_failures,
            max_secs,
            determinism_every,
            findings.as_deref(),
        ),
    }
}

fn sweep<S: Simulation>(
    sim: &S,
    seeds: &str,
    max_failures: usize,
    max_secs: u64,
    determinism_every: u64,
    findings: Option<&std::path::Path>,
) -> Result<bool> {
    let range = dst::parse_seeds(seeds).context("--seeds: expected `a..b` or a count")?;
    let started = Instant::now();
    let mut failures: Vec<Failure> = Vec::new();
    let mut runs = 0u64;
    for seed in range {
        if failures.len() >= max_failures
            || (max_secs > 0 && started.elapsed().as_secs() >= max_secs)
        {
            break;
        }
        let report = runner::sweep(sim, [seed], 1);
        runs += 1;
        let mut found = report.failures;
        if found.is_empty() && determinism_every > 0 && seed.is_multiple_of(determinism_every) {
            let plan = sim.plan(seed);
            if let Err(v) = runner::check_determinism(sim, seed, &plan) {
                found.push(Failure {
                    sim: sim.name().to_owned(),
                    seed,
                    plan_json: serde_json::to_string(&plan)?,
                    violation: v,
                    tail: Vec::new(),
                });
            }
        }
        for f in found {
            println!("{f}\n");
            if let Some(dir) = findings {
                write_finding(dir, &f)?;
            }
            failures.push(f);
        }
        if runs.is_multiple_of(50) {
            eprintln!(
                "{runs} seeds, {} failing, {:?}",
                failures.len(),
                started.elapsed()
            );
        }
    }
    println!(
        "{runs} seeds run in {:.0?}, {} failing",
        started.elapsed(),
        failures.len()
    );
    Ok(failures.is_empty())
}

fn write_finding(dir: &std::path::Path, f: &Failure) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}-{}.txt", f.sim, f.seed));
    std::fs::write(&path, f.to_string()).with_context(|| format!("writing {}", path.display()))?;
    std::fs::write(
        dir.join(format!("{}-{}.plan.json", f.sim, f.seed)),
        &f.plan_json,
    )?;
    Ok(())
}
