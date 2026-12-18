//! Differential fuzzer driver.
//!
//! ```text
//! fuzz-diff [--app-version 10] [--ops tx,blobtx,iw,amino_dec,amino_enc]
//!           [--iters N] [--max-secs S] [--seed S] [--findings DIR]
//!           [--corpus DIR]...
//! ```
//!
//! Seeds every op with the real-tx corpus (devnet fixtures, txdecode and
//! amino vectors, plus every file of each `--corpus` directory, e.g. a
//! cargo-fuzz corpus), then sends batches of mutated inputs to the Go oracle
//! and to the Rust code. Each distinct mismatch is printed and written to
//! `DIR/<n>.json` (`{app_version, op, input, go, rust, diff}`); the exit
//! status is 1 if any was found.
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::many_single_char_names,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    reason = "a CLI that prints its findings; commands stay whole and follow the Go oracle"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Context;
use fuzz_diff::mutate::Mutator;
use fuzz_diff::oracle::Oracle;
use fuzz_diff::{compare, corpus, rust_out};
use serde::Serialize;

#[derive(Debug, Default, Serialize)]
struct SeedOutcomeCoverage {
    inputs: u64,
    oracle_errors: u64,
    fields: BTreeMap<String, BTreeMap<&'static str, u64>>,
}

fn seed_outcome_class(field: &str, value: &str) -> &'static str {
    if field == "panic" || value.starts_with("panic:") {
        "panic"
    } else if value == "ok" || value == "true" {
        "success"
    } else if value == "false" {
        "false"
    } else if value.starts_with("err:") {
        "error"
    } else if value.starts_with("skip:") {
        "skip"
    } else {
        "data"
    }
}

fn record_seed_outcomes(
    coverage: &mut BTreeMap<String, SeedOutcomeCoverage>,
    op: &str,
    outcome: &fuzz_diff::Out,
) {
    let report = coverage.entry(op.to_owned()).or_default();
    report.inputs += 1;
    if !outcome.ok {
        report.oracle_errors += 1;
        return;
    }
    for line in outcome.out.lines() {
        let (field, value) = line.split_once('=').unwrap_or((line, ""));
        let class = seed_outcome_class(field, value);
        *report
            .fields
            .entry(field.to_owned())
            .or_default()
            .entry(class)
            .or_default() += 1;
    }
}

struct Args {
    app_version: u64,
    ops: Vec<String>,
    iters: u64,
    max_secs: u64,
    seed: u64,
    findings: Option<PathBuf>,
    corpus_dirs: Vec<PathBuf>,
    batch: usize,
}

fn args() -> anyhow::Result<Args> {
    let mut a = Args {
        app_version: 10,
        ops: vec!["tx".into(), "blobtx".into(), "iw".into()],
        iters: 100_000,
        max_secs: 0,
        seed: 1,
        findings: None,
        corpus_dirs: Vec::new(),
        batch: 256,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut v = || it.next().context("missing value");
        match k.as_str() {
            "--app-version" => a.app_version = v()?.parse()?,
            "--ops" => a.ops = v()?.split(',').map(str::to_owned).collect(),
            "--iters" => a.iters = v()?.parse()?,
            "--max-secs" => a.max_secs = v()?.parse()?,
            "--seed" => a.seed = v()?.parse()?,
            "--findings" => a.findings = Some(v()?.into()),
            "--corpus" => a.corpus_dirs.push(v()?.into()),
            "--batch" => a.batch = v()?.parse()?,
            _ => anyhow::bail!("unknown argument {k}"),
        }
    }
    Ok(a)
}

/// A mismatch signature: the first line with hex runs and numbers removed,
/// so one bug is reported once.
fn signature(op: &str, diff: &str) -> String {
    let first = diff.lines().next().unwrap_or_default();
    let mut s = String::new();
    let mut prev_digit = false;
    for c in first.chars() {
        let d = c.is_ascii_hexdigit() && !c.is_ascii_alphabetic() || c.is_ascii_digit();
        if d {
            if !prev_digit {
                s.push('#');
            }
        } else {
            s.push(c);
        }
        prev_digit = d;
    }
    format!("{op}: {}", s.chars().take(160).collect::<String>())
}

/// `fuzz-diff wire <app version> [per type] [seed] [cap per base]
/// [findings dir]`: the systematic wire-level sweep ([`fuzz_diff::wire`]).
/// Every registered message type's valid messages
/// ([`fuzz_diff::deliver::wire_bases`]) get every structural mutation at
/// every depth (`cap` > 0 samples that many per base message), each sent
/// as a tx's message, inside `MsgExec`, inside a gov proposal (ops `tx` and
/// `aminosign`) and as an ICA `CosmosTx` message (`json_ica_pb`); the
/// `TxBody` and `AuthInfo` of a valid tx are enumerated too. Prints each
/// distinct mismatch and the volume per level and class.
#[expect(
    clippy::similar_names,
    clippy::items_after_statements,
    clippy::type_complexity,
    reason = "enumerates wire variants of many types in one function, with local helper types"
)]
fn wire(args: &[String]) -> anyhow::Result<()> {
    use fuzz_diff::deliver::{WireWrap, wire_bases, wire_envelope, wire_input, wire_tx};
    use fuzz_diff::wire::enumerate;
    let av: u64 = args.first().context("app version")?.parse()?;
    let per_type: usize = args.get(1).map_or(Ok(2), |s| s.parse())?;
    let seed: u64 = args.get(2).map_or(Ok(1), |s| s.parse())?;
    let cap: usize = args.get(3).map_or(Ok(0), |s| s.parse())?;
    let findings = args.get(4).map(PathBuf::from);
    let start = Instant::now();
    let mut oracle = Oracle::start(av)?;
    let mut m = Mutator::new(seed);
    // (level, class) -> (inputs, Go accepted, mismatches)
    let stats: std::cell::RefCell<BTreeMap<(String, String), (u64, u64, u64)>> =
        std::cell::RefCell::default();
    let found: std::cell::RefCell<BTreeMap<String, usize>> = std::cell::RefCell::default();
    let done = std::cell::Cell::new(0u64);
    type Item = (String, &'static str, String, &'static str, Vec<u8>);
    let flush = |batch: &mut Vec<Item>, oracle: &mut Oracle| -> anyhow::Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        if done.get() / fuzz_diff::oracle::RESTART_EVERY
            != (done.get() + batch.len() as u64) / fuzz_diff::oracle::RESTART_EVERY
        {
            *oracle = Oracle::start(av)?;
        }
        let reqs: Vec<(&str, &[u8])> = batch.iter().map(|x| (x.3, x.4.as_slice())).collect();
        let go = oracle.query_batch(&reqs)?;
        for ((level, class, path, op, input), g) in batch.iter().zip(&go) {
            done.set(done.get() + 1);
            if g.err == fuzz_diff::oracle::TOO_LARGE {
                continue;
            }
            let r = rust_out(av, op, input);
            let mut stats = stats.borrow_mut();
            let st = stats
                .entry((format!("{level}/{op}"), (*class).to_owned()))
                .or_default();
            st.0 += 1;
            if g.ok {
                st.1 += 1;
            }
            if let Some(diff) = compare(op, g, &r) {
                st.2 += 1;
                let sig = format!("{class}: {}", signature(op, &diff));
                let mut found = found.borrow_mut();
                let n = found.len();
                let e = found.entry(sig.clone()).or_insert(0);
                *e += 1;
                if *e > 1 {
                    continue;
                }
                println!(
                    "MISMATCH #{n} [{sig}] level {level} path {path}\n  input {op} {}\n  {diff}",
                    hex::encode(input)
                );
                if let Some(dir) = &findings {
                    std::fs::create_dir_all(dir)?;
                    let j = serde_json::json!({
                        "app_version": av, "op": op, "level": level, "class": class,
                        "path": path, "input": hex::encode(input), "go": g, "rust": r,
                        "diff": diff,
                    });
                    std::fs::write(
                        dir.join(format!("wire-v{av}-{n}.json")),
                        serde_json::to_vec_pretty(&j)?,
                    )?;
                }
            }
        }
        batch.clear();
        Ok(())
    };
    let mut batch: Vec<Item> = Vec::new();
    // The envelope: TxBody and AuthInfo themselves.
    let (body, auth) = wire_envelope();
    for (name, level) in [
        ("cosmos.tx.v1beta1.TxBody", "body"),
        ("cosmos.tx.v1beta1.AuthInfo", "auth_info"),
    ] {
        let src = if level == "body" { &body } else { &auth };
        for mu in enumerate(name, src) {
            let tx = if level == "body" {
                wire_tx(&mu.bytes, &auth)
            } else {
                wire_tx(&body, &mu.bytes)
            };
            batch.push((level.into(), mu.class, mu.path.clone(), "tx", tx.clone()));
            batch.push((level.into(), mu.class, mu.path, "aminosign", tx));
        }
    }
    flush(&mut batch, &mut oracle)?;
    let bases = wire_bases(av, seed, per_type);
    eprintln!("app version {av}: {} base messages", bases.len());
    for (bi, base) in bases.iter().enumerate() {
        let name = base.type_url.rsplit('/').next().unwrap_or_default();
        let mut muts = enumerate(name, &base.value);
        if cap > 0 && muts.len() > cap {
            // Every class at least once, then a sample.
            let mut seen = std::collections::BTreeSet::new();
            let mut keep = Vec::new();
            let mut rest = Vec::new();
            for mu in muts {
                if seen.insert(mu.class) {
                    keep.push(mu);
                } else {
                    rest.push(mu);
                }
            }
            while keep.len() < cap && !rest.is_empty() {
                let k = m.rng.below(rest.len());
                keep.push(rest.swap_remove(k));
            }
            muts = keep;
        }
        muts.push(fuzz_diff::wire::Mutation {
            class: "none",
            path: String::new(),
            bytes: base.value.clone(),
        });
        for mu in muts {
            let any = celestia_proto::Any {
                type_url: base.type_url.clone(),
                value: mu.bytes,
            };
            for w in [
                WireWrap::Direct,
                WireWrap::Exec,
                WireWrap::Gov,
                WireWrap::Ica,
            ] {
                for (op, input) in wire_input(&any, w) {
                    batch.push((
                        format!("{w:?}").to_lowercase(),
                        mu.class,
                        format!("{}{}", base.type_url, mu.path),
                        op,
                        input,
                    ));
                }
            }
            if batch.len() >= 8000 {
                flush(&mut batch, &mut oracle)?;
            }
        }
        if batch.len() >= 4000 || bi + 1 == bases.len() {
            flush(&mut batch, &mut oracle)?;
            eprintln!(
                "  {}/{} bases, {} inputs, {} distinct mismatches, {:.0}s",
                bi + 1,
                bases.len(),
                done.get(),
                found.borrow().len(),
                start.elapsed().as_secs_f64()
            );
        }
    }
    flush(&mut batch, &mut oracle)?;
    eprintln!(
        "done: {} inputs in {:.0}s",
        done.get(),
        start.elapsed().as_secs_f64()
    );
    let found = found.into_inner();
    for ((level, class), (n, ok, mm)) in &stats.into_inner() {
        println!("STAT {level} {class} inputs={n} go_ok={ok} mismatches={mm}");
    }
    for (sig, n) in &found {
        eprintln!("  {n:6}  {sig}");
    }
    if !found.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

/// `fuzz-diff record <app version> <note> < lines`: each stdin line is
/// `<op> <hex input>`; prints one regression entry per line (JSON with the
/// Go outcome) for `tests/regressions.jsonl`, and reports on stderr whether
/// Rust currently agrees.
fn record(app_version: u64, note: &str) -> anyhow::Result<()> {
    let mut oracle = Oracle::start(app_version)?;
    for line in std::io::stdin().lines() {
        let line = line?;
        let Some((op, h)) = line.trim().split_once(' ') else {
            continue;
        };
        let input = hex::decode(h)?;
        let go = oracle.query(op, &input)?;
        let rust = rust_out(app_version, op, &input);
        match compare(op, &go, &rust) {
            Some(d) => eprintln!("MISMATCH {op}: {d}"),
            None => eprintln!("agree {op}"),
        }
        let j = serde_json::json!({
            "app_version": app_version,
            "op": op,
            "note": note,
            "input": h,
            "go": go,
        });
        println!("{}", serde_json::to_string(&j)?);
    }
    Ok(())
}

/// `fuzz-diff craft <home> list` prints `<case> <signer> <what>` per
/// workload tx; `fuzz-diff craft <home> <chain id> <case> <account number>
/// <sequence>` prints the signed tx (hex) of `case` (see
/// `fuzz_diff::craft`, `conformance/devnet/workloads/utf8.sh`).
fn craft(args: &[String]) -> anyhow::Result<()> {
    use fuzz_diff::craft::{Accounts, cases, sign};
    let home = PathBuf::from(args.first().context("home")?);
    let mut kr = keyring::Keyring::new(&home, keyring::Backend::Test);
    let val0 = kr.key("val0").map_err(|e| anyhow::anyhow!("{e}"))?;
    let user0 = kr.key("user0").map_err(|e| anyhow::anyhow!("{e}"))?;
    let a = Accounts {
        val0: val0.bech32("celestia"),
        val0_oper: val0.bech32("celestiavaloper"),
        user0: user0.bech32("celestia"),
    };
    let cs = cases(&a);
    if args.get(1).map(String::as_str) == Some("list") {
        for (i, c) in cs.iter().enumerate() {
            println!("{i} {} {}", c.signer, c.what);
        }
        return Ok(());
    }
    let chain_id = args.get(1).context("chain id")?;
    let i: usize = args.get(2).context("case")?.parse()?;
    let acc: u64 = args.get(3).context("account number")?.parse()?;
    let seq: u64 = args.get(4).context("sequence")?.parse()?;
    let c = cs.get(i).context("no such case")?;
    let key = if c.signer == "val0" { &val0 } else { &user0 };
    println!("{}", hex::encode(sign(c, key, chain_id, acc, seq)?));
    Ok(())
}

/// `fuzz-diff seed-corpus <dir>`: small seed corpora for the cargo-fuzz
/// targets (`fuzz/corpus/<target>/`) from the real-tx corpus: distinct txs
/// (one per message-type mix and wrapper kind), the amino vectors and a
/// few devnet blocks as `square` inputs.
fn seed_corpus(dir: &std::path::Path) -> anyhow::Result<()> {
    use std::collections::BTreeMap;
    let write = |target: &str, name: &str, data: &[u8]| -> anyhow::Result<()> {
        let d = dir.join(target);
        std::fs::create_dir_all(&d)?;
        std::fs::write(d.join(name), data)?;
        Ok(())
    };
    // One tx per (wrapper, message type URLs) shape, smallest first.
    let mut shapes: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut txs = corpus::devnet_txs();
    txs.extend(corpus::txdecode_vectors());
    txs.sort_by_key(Vec::len);
    for tx in txs {
        if tx.len() > 20_000 {
            continue;
        }
        let key = match txdecode::decode(&tx).or_else(|_| txdecode::decode_v9(&tx)) {
            Ok(t) => format!(
                "{}{}{}",
                !t.blobs.is_empty(),
                !t.share_indexes.is_empty(),
                t.msgs()
                    .iter()
                    .map(|m| m.type_url.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            Err(e) => format!("err {} {}", e.codespace, e.code),
        };
        shapes.entry(key).or_insert(tx);
    }
    for (i, tx) in shapes.values().enumerate() {
        write("txdecode", &format!("tx{i:03}"), tx)?;
    }
    for (i, (op, input)) in corpus::amino_vectors().iter().enumerate() {
        write("amino", &format!("{op}{i:03}"), input)?;
    }
    for (i, (_, txs)) in corpus::devnet_blocks()
        .iter()
        .filter(|(_, t)| t.iter().map(Vec::len).sum::<usize>() < 50_000)
        .take(16)
        .enumerate()
    {
        write(
            "square",
            &format!("block{i:02}"),
            &fuzz_diff::eds_input(txs, 0),
        )?;
    }
    eprintln!("{} tx shapes", shapes.len());
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("seed-corpus") {
        return seed_corpus(&PathBuf::from(argv.get(2).context("output dir")?));
    }
    if argv.get(1).map(String::as_str) == Some("pp") {
        let scenario = argv.get(2).context("scenario")?;
        let addr = argv.get(3).context("go abci address")?;
        let per_height = argv.get(4).map_or(Ok(20), |s| s.parse())?;
        let seed = argv.get(5).map_or(Ok(1), |s| s.parse())?;
        let st = fuzz_diff::pp::run(scenario, addr, per_height, seed)?;
        if let Some(m) = &st.mainnet {
            eprintln!("MAINNET {m}");
        }
        for m in &st.mismatches {
            println!("MISMATCH {m}");
        }
        eprintln!(
            "{scenario}: {} mutated proposals, Go accepted {}, {} mismatches",
            st.compared,
            st.go_accepted,
            st.mismatches.len()
        );
        if !st.mismatches.is_empty() {
            std::process::exit(1);
        }
        return Ok(());
    }
    if argv.get(1).map(String::as_str) == Some("wire") {
        return wire(&argv[2..]);
    }
    if argv.get(1).map(String::as_str) == Some("craft") {
        return craft(&argv[2..]);
    }
    if argv.get(1).map(String::as_str) == Some("exec") {
        let scenario = argv.get(2).context("scenario")?;
        let addr = argv.get(3).context("go abci address")?;
        let grpc = argv.get(4).context("go grpc address")?;
        let per_height = argv.get(5).map_or(Ok(20), |s| s.parse())?;
        let seed = argv.get(6).map_or(Ok(1), |s| s.parse())?;
        let st = fuzz_diff::exec::run(scenario, addr, grpc, per_height, seed)?;
        for m in &st.mismatches {
            println!("MISMATCH {m}");
        }
        for m in &st.log_mismatches {
            println!("LOG {m}");
        }
        eprintln!(
            "{scenario}: {} simulated txs, Go executed {}; {} with invalid UTF-8 ({} executed); {} mismatches, {} error-text-only differences",
            st.compared,
            st.go_ok,
            st.invalid_utf8,
            st.invalid_utf8_ok,
            st.mismatches.len(),
            st.log_mismatches.len()
        );
        if !st.mismatches.is_empty() {
            std::process::exit(1);
        }
        return Ok(());
    }
    if argv.get(1).map(String::as_str) == Some("coverage") {
        print!("{}", fuzz_diff::deliver::coverage());
        return Ok(());
    }
    if argv.get(1).map(String::as_str) == Some("genesis") {
        let scenario = argv.get(2).context("scenario")?;
        println!("{}", fuzz_diff::deliver::genesis_json(scenario)?);
        return Ok(());
    }
    if argv.get(1).map(String::as_str) == Some("accounts") {
        for (i, a) in fuzz_diff::deliver::account_addresses().iter().enumerate() {
            println!("{i} {a}");
        }
        return Ok(());
    }
    if argv.get(1).map(String::as_str) == Some("deliver") {
        let scenario = argv.get(2).context("scenario")?;
        let addr = argv.get(3).context("go abci address")?;
        let blocks = argv.get(4).map_or(Ok(200), |s| s.parse())?;
        let per_block = argv.get(5).map_or(Ok(8), |s| s.parse())?;
        let seed = argv.get(6).map_or(Ok(1), |s| s.parse())?;
        let st = fuzz_diff::deliver::run(scenario, addr, blocks, per_block, seed)?;
        if let Some(m) = &st.mainnet {
            println!("MAINNET {m}");
        }
        if let Some(g) = &st.genesis_validators {
            println!("GENESIS_VALIDATORS {g}");
        }
        for m in &st.mismatches {
            println!("MISMATCH {m}");
        }
        for m in &st.log_mismatches {
            println!("LOG {m}");
        }
        for line in &st.ibc_proof_report {
            println!("{line}");
        }
        for line in &st.ibc_client_report {
            println!("{line}");
        }
        for (t, (n, ok, rej)) in &st.per_type {
            println!("TYPE {t} delivered={n} go_ok={ok} check_rejected={rej}");
        }
        for (c, n) in &st.codes {
            println!("CODE {n} {c}");
        }
        // Print the marker after the complete transaction-error totals so a
        // truncated indexed section cannot silently appear fully measured.
        println!("ERROR_ACCOUNTING sdk-message-index-v1");
        for (c, n) in &st.handler_errors {
            println!("HANDLER_ERROR {n} {c}");
        }
        for (c, n) in &st.unattributed_errors {
            println!("UNATTRIBUTED_ERROR {n} {c}");
        }
        for (k, n) in &st.ibc {
            println!("IBC {k} {n}");
        }
        for (kind, n) in &st.hl_verified {
            println!(
                "HL_VERIFIED {} {kind} {n}",
                st.hl_verification.as_deref().unwrap_or("noop")
            );
        }
        for (version_kind, n) in &st.hl_verified_versions {
            println!("HL_VERIFIED_VERSION {version_kind} {n}");
        }
        for (handler, n) in &st.hl_registry {
            println!("HL_REGISTRY {handler} {n}");
        }
        for (boundary, n) in &st.evidence_injected {
            println!("EVIDENCE_BOUNDARY {boundary} {n}");
        }
        for (case, n) in &st.hl_retried {
            println!("HL_RETRIED {case} {n}");
        }
        for failure in &st.hl_rejection_failures {
            println!("HL_REJECTION_FAILURE {failure}");
        }
        for (k, n) in &st.gov_results {
            println!("GOV {k} {n}");
        }
        for (t, n) in &st.gov_executed {
            println!("GOV_EXECUTED {t} {n}");
        }
        for (t, n) in &st.gov_failed {
            println!("GOV_FAILED {t} {n}");
        }
        for (outcome, n) in &st.gov_handler_outcomes {
            println!("GOV_HANDLER_OUTCOME {n} {outcome}");
        }
        for l in &st.script {
            println!("SCRIPT {l}");
        }
        for (p, (n, ok)) in &st.queries {
            println!("QUERY {p} sent={n} go_nonempty={ok}");
        }
        for (c, (n, ok, rej)) in &st.wire {
            println!("WIRE {c} delivered={n} go_ok={ok} check_rejected={rej}");
        }
        for l in &st.upgrade {
            println!("UPGRADE {l}");
        }
        for (p, (b, n, ok, rej)) in &st.phases {
            println!("PHASE {p}: blocks={b} delivered={n} go_ok={ok} check_rejected={rej}");
        }
        for (t, n) in &st.upgrade_built {
            println!("UPGRADE_TX {t} {n}");
        }
        for (t, n) in &st.upgrade_check {
            println!("UPGRADE_CHECK {n} {t}");
        }
        for (p, (n, rm)) in &st.recheck {
            println!("RECHECK {p}: rechecked={n} removed={rm}");
        }
        for (t, (n, ok, bad)) in &st.sim {
            println!("SIM {t} simulated={n} go_ok={ok} differed={bad}");
        }
        // Machine-readable evidence for F1.2: count finalized txs, not
        // CheckTx attempts or messages nested inside one tx.
        let mut deliver_stats = serde_json::json!({
            "scenario": scenario,
            "seed": seed,
            "requested_blocks": blocks,
            "txs_per_block": per_block,
            "blocks": st.blocks,
            "delivered": st.delivered,
            "delivered_ok": st.delivered_ok,
            "error_accounting": "sdk-message-index-v1",
            "handler_errors": st.handler_errors,
            "unattributed_errors": st.unattributed_errors,
            "evidence_required": st.evidence_required,
            "evidence_injected": st.evidence_injected,
            "mismatches": st.mismatches.len(),
            "split": st.split,
            "gov_required": st.gov_required,
            "gov_executed": st.gov_executed,
            "type_required": st.type_required,
            "direct_aux_required": st.direct_aux_required.is_some(),
            "direct_aux_completed": st.direct_aux_completed,
            "malformed_multisig_required": st.malformed_multisig_required.is_some(),
            "malformed_multisig_completed": st.malformed_multisig_completed,
            "ibc_ack_failure_required": st.ibc_ack_failure_required,
            "ibc_required": st.ibc_required,
            "ibc": st.ibc,
            "gov_failure_required": st.gov_failure_required,
            "gov_failure_type_required": st.gov_failure_type_required,
            "gov_failure_matches": st.gov_failure_matches,
            "gov_abstain_required": st.gov_abstain_required.is_some(),
            "gov_abstain_rejections": st.gov_abstain_rejections,
            "hl_verification": st.hl_verification,
            "hl_verified": st.hl_verified,
            "hl_verified_versions": st.hl_verified_versions,
            "hl_registry_required": st.hl_registry_required.is_some(),
            "hl_registry": st.hl_registry,
            "hl_preupgrade_required": st.hl_preupgrade_required,
            "hl_preupgrade_blocks": st.hl_preupgrade_blocks,
            "hl_rejection_cases": st.hl_rejection_cases,
            "hl_retried": st.hl_retried,
            "hl_rejection_failures": st.hl_rejection_failures,
            "hl_rejection_blocks": st.hl_rejection_blocks,
            "hl_rejection_complete_height": st.hl_rejection_complete_height,
        });
        deliver_stats["hl_recovery_id_required"] = st.hl_recovery_id_required.is_some().into();
        deliver_stats["gov_results"] = serde_json::to_value(&st.gov_results)?;
        deliver_stats["gov_fail_required"] = serde_json::to_value(&st.gov_fail_required)?;
        deliver_stats["gov_failed"] = serde_json::to_value(&st.gov_failed)?;
        deliver_stats["script"] = serde_json::to_value(&st.script)?;
        deliver_stats["script_incomplete"] = serde_json::to_value(st.script_incomplete)?;
        deliver_stats["hl_recovery_id_completed"] = st.hl_recovery_id_completed.into();
        deliver_stats["hl_recovery_id_failures"] =
            serde_json::to_value(&st.hl_recovery_id_failures)?;
        deliver_stats["zero_threshold_multisig_required"] =
            st.zero_threshold_multisig_required.is_some().into();
        deliver_stats["zero_threshold_multisig_completed"] =
            st.zero_threshold_multisig_completed.into();
        deliver_stats["p256_required"] = st.p256_required.is_some().into();
        deliver_stats["p256_completed"] = st.p256_completed.into();
        deliver_stats["pubkey_rejection_required"] = st.pubkey_rejection_required.is_some().into();
        deliver_stats["pubkey_rejection_completed"] = st.pubkey_rejection_completed.into();
        deliver_stats["never_bonded_unjail_required"] =
            st.never_bonded_unjail_required.is_some().into();
        deliver_stats["never_bonded_unjail_completed"] = st.never_bonded_unjail_completed.into();
        deliver_stats["unbonded_redelegation_rollback_required"] =
            st.unbonded_redelegation_rollback_required.is_some().into();
        deliver_stats["unbonded_redelegation_rollback_completed"] =
            st.unbonded_redelegation_rollback_completed.into();
        deliver_stats["gov_params_rejection_required"] =
            st.gov_params_rejection_required.is_some().into();
        deliver_stats["gov_params_rejection_completed"] = st.gov_params_rejection_completed.into();
        deliver_stats["gov_params_rejection_cases"] =
            serde_json::to_value(&st.gov_params_rejection_cases)?;
        deliver_stats["gov_handler_rejection_required"] =
            st.gov_handler_rejection_required.is_some().into();
        deliver_stats["gov_handler_rejection_completed"] =
            st.gov_handler_rejection_completed.into();
        deliver_stats["gov_handler_rejection_cases"] =
            serde_json::to_value(&st.gov_handler_rejection_cases)?;
        deliver_stats["validator_removal_rewards_required"] =
            st.validator_removal_rewards_required.is_some().into();
        deliver_stats["validator_removal_rewards_completed"] =
            st.validator_removal_rewards_completed.into();
        deliver_stats["upgrade_plan_required"] = st.upgrade_plan_required.is_some().into();
        deliver_stats["upgrade_plan_completed"] = st.upgrade_plan_completed.into();
        deliver_stats["upgrade_plan_rejections"] = st.upgrade_plan_rejections.into();
        deliver_stats["upgrade_halt_required"] = st.upgrade_halt_required.is_some().into();
        deliver_stats["upgrade_halt_completed"] = st.upgrade_halt_completed.into();
        deliver_stats["upgrade_skip_required"] = st.upgrade_skip_required.is_some().into();
        deliver_stats["upgrade_skip_completed"] = st.upgrade_skip_completed.into();
        deliver_stats["upgrade_restart_required"] = st.upgrade_restart_required.is_some().into();
        deliver_stats["upgrade_restart_completed"] = st.upgrade_restart_completed.into();
        eprintln!("DELIVER_STATS {deliver_stats}");
        eprintln!(
            "{scenario}: replayed {} heights; {} generated blocks, {} txs checked ({} accepted; multisig {} / {}), {} delivered ({} code 0); {} gas-sweep copies; {} mismatches, {} log-only differences{}",
            st.replayed,
            st.blocks,
            st.checked,
            st.check_ok,
            st.multisig.0,
            st.multisig.1,
            st.delivered,
            st.delivered_ok,
            st.swept,
            st.mismatches.len(),
            st.log_mismatches.len(),
            if st.split { "; stopped at a split" } else { "" }
        );
        if !st.mismatches.is_empty() {
            std::process::exit(1);
        }
        st.require_hl_coverage()?;
        st.require_gov_coverage()?;
        st.require_type_coverage()?;
        st.require_upgrade_switch()?;
        st.require_direct_aux_coverage()?;
        st.require_malformed_multisig_coverage()?;
        st.require_zero_threshold_multisig_coverage()?;
        st.require_p256_coverage()?;
        st.require_pubkey_rejection_coverage()?;
        st.require_never_bonded_unjail_coverage()?;
        st.require_unbonded_redelegation_rollback_coverage()?;
        st.require_gov_params_rejection_coverage()?;
        st.require_gov_handler_rejection_coverage()?;
        st.require_validator_removal_rewards_coverage()?;
        st.require_upgrade_plan_coverage()?;
        st.require_upgrade_halt_coverage()?;
        st.require_upgrade_skip_coverage()?;
        st.require_upgrade_restart_coverage()?;
        st.require_evidence_coverage()?;
        st.require_script_coverage()?;
        st.require_ibc_coverage()?;
        return Ok(());
    }
    if argv.get(1).map(String::as_str) == Some("record") {
        let av = argv.get(2).context("app version")?.parse()?;
        return record(av, argv.get(3).map_or("", String::as_str));
    }
    let a = args()?;
    let mut oracle = Oracle::start(a.app_version)?;
    let mut m = Mutator::new(a.seed);

    // Seeds per op.
    let mut tx_seeds = corpus::devnet_txs();
    tx_seeds.extend(corpus::txdecode_vectors());
    for d in &a.corpus_dirs {
        for e in std::fs::read_dir(d).with_context(|| d.display().to_string())? {
            tx_seeds.push(std::fs::read(e?.path())?);
        }
    }
    tx_seeds.sort();
    tx_seeds.dedup();
    let amino = corpus::amino_vectors();
    for s in &tx_seeds {
        m.harvest(s);
    }
    let seeds_for = |op: &str| -> Vec<Vec<u8>> {
        match op {
            "aminosign" => {
                let mut v = fuzz_diff::deliver::amino_sign_seeds(a.app_version, a.seed, 4000);
                v.extend(tx_seeds.iter().cloned());
                v
            }
            "json_ica_pb" => {
                // Also every devnet tx's messages as an ICA `CosmosTx`.
                let mut v = fuzz_diff::jsonops::seeds(op);
                for t in &tx_seeds {
                    if let Ok(tx) = txdecode::decode_for(a.app_version, t) {
                        let mut b = Vec::new();
                        for m in &tx.body.messages {
                            prost::encoding::message::encode(1, m, &mut b);
                        }
                        v.push(b);
                    }
                }
                v.sort();
                v.dedup();
                v
            }
            op if op.starts_with("json_") => fuzz_diff::jsonops::seeds(op),
            op if op.starts_with("c_") => fuzz_diff::consensus::seeds(op),
            "amino_dec" => amino
                .iter()
                .filter(|(o, _)| *o == "amino_dec")
                .map(|x| x.1.clone())
                .collect(),
            "amino_enc" => amino
                .iter()
                .filter(|(o, _)| *o == "amino_enc")
                .map(|x| x.1.clone())
                .collect(),
            // The first round sends each scenario's blocks as one square.
            "eds" => corpus::devnet_blocks()
                .into_iter()
                .map(|(av, txs)| (av, fuzz_diff::eds_input(&txs, 0)))
                .filter(|(av, _)| (*av < 10) == (a.app_version < 10))
                .map(|x| x.1)
                .collect(),
            "text" => {
                let mut v: Vec<Vec<u8>> = tx_seeds
                    .iter()
                    .flat_map(|t| fuzz_diff::text_seeds(t))
                    .collect();
                v.sort();
                v.dedup();
                v
            }
            _ => tx_seeds.clone(),
        }
    };
    let seeds: BTreeMap<String, Vec<Vec<u8>>> =
        a.ops.iter().map(|o| (o.clone(), seeds_for(o))).collect();
    eprintln!(
        "app version {}: {} tx seeds, {} amino seeds, ops {:?}",
        a.app_version,
        tx_seeds.len(),
        amino.len(),
        a.ops
    );

    let start = Instant::now();
    let mut found: BTreeMap<String, usize> = BTreeMap::new();
    let mut done = 0u64;
    let mut stats: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut seed_outcomes: BTreeMap<String, SeedOutcomeCoverage> = BTreeMap::new();
    let mut first = true;
    while done < a.iters {
        if a.max_secs > 0 && start.elapsed() > Duration::from_secs(a.max_secs) {
            break;
        }
        // The first round replays the seeds unmutated.
        let replaying_seeds = first;
        let mut batch: Vec<(String, Vec<u8>)> = Vec::new();
        if first {
            for (op, ss) in &seeds {
                for s in ss {
                    batch.push((op.clone(), s.clone()));
                }
            }
            first = false;
        } else {
            for _ in 0..a.batch {
                let op = &a.ops[m.rng.below(a.ops.len())];
                let ss = &seeds[op];
                if ss.is_empty() {
                    continue;
                }
                let s = ss[m.rng.below(ss.len())].clone();
                let k = 1 + m.rng.below(4);
                let input = if op == "eds" {
                    let x = gen_eds(&mut m, a.app_version, &tx_seeds);
                    if m.rng.one_in(4) { m.mutate(&x) } else { x }
                } else if op == "amino_enc" && !m.rng.one_in(4) {
                    json_mutate(&mut m, &s)
                } else if op == "json_ica_pb" {
                    m.mutate_n(&s, k)
                } else if op.starts_with("c_") && m.rng.one_in(8) {
                    // Valid votes, commits and signatures as they are.
                    s
                } else if op.starts_with("json_") {
                    let mut x = s;
                    for _ in 0..k {
                        x = fuzz_diff::jsonops::mutate(&mut m.rng, &x);
                    }
                    x
                } else {
                    m.mutate_n(&s, k)
                };
                batch.push((op.clone(), input));
            }
        }
        let reqs: Vec<(&str, &[u8])> = batch
            .iter()
            .map(|(o, i)| (o.as_str(), i.as_slice()))
            .collect();
        if done / fuzz_diff::oracle::RESTART_EVERY
            != (done + reqs.len() as u64) / fuzz_diff::oracle::RESTART_EVERY
        {
            oracle = Oracle::start(a.app_version)?;
        }
        let go = oracle.query_batch(&reqs)?;
        for ((op, input), g) in batch.iter().zip(&go) {
            done += 1;
            if replaying_seeds && op.starts_with("c_") {
                record_seed_outcomes(&mut seed_outcomes, op, g);
            }
            let r = rust_out(a.app_version, op, input);
            let st = stats.entry(op.clone()).or_default();
            st.0 += 1;
            if g.ok {
                st.1 += 1;
            }
            if let Some(diff) = compare(op, g, &r) {
                let sig = signature(op, &diff);
                let n = found.len();
                let e = found.entry(sig.clone()).or_insert(0);
                *e += 1;
                if *e > 1 {
                    continue;
                }
                println!(
                    "MISMATCH #{n} [{sig}]\n  input {}\n  {diff}",
                    hex::encode(input)
                );
                if let Some(dir) = &a.findings {
                    std::fs::create_dir_all(dir)?;
                    let j = serde_json::json!({
                        "app_version": a.app_version,
                        "op": op,
                        "input": hex::encode(input),
                        "go": g,
                        "rust": r,
                        "diff": diff,
                    });
                    std::fs::write(
                        dir.join(format!("v{}-{op}-{n}.json", a.app_version)),
                        serde_json::to_vec_pretty(&j)?,
                    )?;
                }
            }
        }
    }
    if !seed_outcomes.is_empty() {
        eprintln!(
            "CONSENSUS_GO_SEED_OUTCOMES={}",
            serde_json::to_string(&seed_outcomes)?
        );
    }
    eprintln!(
        "done: {done} inputs in {:.0}s; per op (inputs, Go accepts): {stats:?}",
        start.elapsed().as_secs_f64()
    );
    for (sig, n) in &found {
        eprintln!("  {n:6}  {sig}");
    }
    if !found.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

/// Blob sizes around share boundaries (first sparse share holds 478 bytes,
/// 458 with a signer; continuation shares 482).
const EDGE_SIZES: &[usize] = &[
    1, 2, 457, 458, 459, 477, 478, 479, 481, 482, 483, 939, 940, 941, 959, 960, 961, 1023, 1024,
    4096, 30_000, 63_999, 64_000, 64_001,
];

/// A random canonical `BlobTx` around `inner`.
fn synthetic_blob_tx(m: &mut Mutator, inner: &[u8]) -> Vec<u8> {
    let n = 1 + m.rng.below(4);
    let mut blobs = Vec::new();
    for _ in 0..n {
        let size = if m.rng.one_in(2) {
            EDGE_SIZES[m.rng.below(EDGE_SIZES.len())]
        } else {
            let cap = if m.rng.one_in(8) { 400_000 } else { 3000 };
            1 + m.rng.below(cap)
        };
        let mut id = vec![0u8; 28];
        for b in &mut id[18..] {
            *b = m.rng.next_u64() as u8;
        }
        if m.rng.one_in(30) {
            id[0] = 1; // invalid version-0 namespace
        }
        let share_version = u32::from(m.rng.one_in(3));
        blobs.push(sdk::tx::Blob {
            namespace_id: id,
            namespace_version: 0,
            share_version,
            data: (0..size).map(|i| (i as u8) ^ 0x5a).collect(),
            signer: if share_version == 1 {
                vec![7u8; 20]
            } else {
                Vec::new()
            },
        });
    }
    txdecode::marshal_blob_tx(inner, &blobs)
}

/// The class rc4 / v4.0.1 square construction puts a tx in, for ordering.
fn tx_class(app_version: u64, tx: &[u8]) -> u8 {
    let blob = if app_version < 10 {
        txdecode::unmarshal_blob_tx_v9(tx).is_some()
    } else {
        txdecode::unmarshal_blob_tx(tx).is_some()
    };
    if blob {
        return 1;
    }
    let fibre = if app_version < 10 {
        app::fibre_tx::try_parse_v9(tx)
    } else {
        app::fibre_tx::try_parse(tx)
    };
    if matches!(fibre, Ok(Some(_)) | Err(_)) {
        2
    } else {
        0
    }
}

/// A random `eds` input: real txs (some mutated), synthetic blob txs and
/// random normal txs, mostly in the required order, with a random max
/// square size.
fn gen_eds(m: &mut Mutator, app_version: u64, seeds: &[Vec<u8>]) -> Vec<u8> {
    let mut txs = Vec::new();
    for _ in 0..m.rng.below(10) {
        let s = &seeds[m.rng.below(seeds.len())];
        txs.push(if m.rng.one_in(3) {
            m.mutate(s)
        } else {
            s.clone()
        });
    }
    for _ in 0..m.rng.below(4) {
        let inner = seeds[m.rng.below(seeds.len())].clone();
        txs.push(synthetic_blob_tx(m, &inner));
    }
    for _ in 0..m.rng.below(3) {
        let size = if m.rng.one_in(2) {
            EDGE_SIZES[m.rng.below(EDGE_SIZES.len())]
        } else {
            1 + m.rng.below(2000)
        };
        txs.push((0..size).map(|_| m.rng.next_u64() as u8).collect());
    }
    if !m.rng.one_in(5) {
        txs.sort_by_key(|t| tx_class(app_version, t));
    }
    let max = [0u64, 0, 0, 1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 3, 1024][m.rng.below(15)];
    fuzz_diff::eds_input(&txs, max)
}

/// Mutates an amino JSON document at the value level: replaces a random
/// scalar with another JSON value, drops / duplicates keys, renames type
/// tags.
fn json_mutate(m: &mut Mutator, input: &[u8]) -> Vec<u8> {
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(input) else {
        return m.bytes(input);
    };
    let mut count = 0usize;
    count_nodes(&v, &mut count);
    let target = m.rng.below(count.max(1));
    let mut i = 0usize;
    edit_node(m, &mut v, target, &mut i);
    serde_json::to_vec(&v).unwrap_or_else(|_| input.to_vec())
}

fn count_nodes(v: &serde_json::Value, n: &mut usize) {
    *n += 1;
    match v {
        serde_json::Value::Array(a) => a.iter().for_each(|x| count_nodes(x, n)),
        serde_json::Value::Object(o) => o.values().for_each(|x| count_nodes(x, n)),
        _ => {}
    }
}

fn edit_node(m: &mut Mutator, v: &mut serde_json::Value, target: usize, i: &mut usize) {
    use serde_json::Value as J;
    if *i == target {
        *i += 1;
        let choices: [J; 16] = [
            J::Null,
            J::Bool(true),
            J::from(0),
            J::from(-1),
            J::from(1u64 << 63),
            J::from(1.5),
            J::from(""),
            J::from("0"),
            J::from("-1"),
            J::from("18446744073709551616"),
            J::from("1.000000000000000000"),
            J::from("utia"),
            J::from("AA=="),
            J::from("celestia1qypqxpq9qcrsszg2pvxq6rs0zqg3yyc5wpwh0d"),
            J::Array(vec![]),
            J::Object(serde_json::Map::new()),
        ];
        match v {
            J::Object(o) if !o.is_empty() && m.rng.one_in(2) => {
                let keys: Vec<String> = o.keys().cloned().collect();
                let k = &keys[m.rng.below(keys.len())];
                if m.rng.one_in(2) {
                    o.remove(k);
                } else if k == "type" {
                    o.insert(k.clone(), J::from("cosmos-sdk/MsgSend"));
                } else {
                    o.insert(format!("{k}x"), J::Null);
                }
            }
            J::Array(a) if !a.is_empty() && m.rng.one_in(2) => {
                let x = a[m.rng.below(a.len())].clone();
                a.push(x);
            }
            _ => *v = choices[m.rng.below(choices.len())].clone(),
        }
        return;
    }
    *i += 1;
    match v {
        J::Array(a) => a.iter_mut().for_each(|x| edit_node(m, x, target, i)),
        J::Object(o) => o.values_mut().for_each(|x| edit_node(m, x, target, i)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consensus_seed_outcomes_distinguish_result_classes() {
        let mut coverage = BTreeMap::new();
        let outcome = fuzz_diff::Out {
            ok: true,
            out: "verify=ok\nverify=false\nverify=err:bad\nproofs=4:abcd\nupdate=panic:boom\npanic=outer boom\nincrement=skip:bounded\n"
                .into(),
            ..fuzz_diff::Out::default()
        };
        record_seed_outcomes(&mut coverage, "c_example", &outcome);
        let report = &coverage["c_example"];
        assert_eq!(report.inputs, 1);
        assert_eq!(report.oracle_errors, 0);
        assert_eq!(report.fields["verify"]["success"], 1);
        assert_eq!(report.fields["verify"]["false"], 1);
        assert_eq!(report.fields["verify"]["error"], 1);
        assert_eq!(report.fields["proofs"]["data"], 1);
        assert_eq!(report.fields["update"]["panic"], 1);
        assert_eq!(report.fields["panic"]["panic"], 1);
        assert_eq!(report.fields["increment"]["skip"], 1);

        record_seed_outcomes(&mut coverage, "c_example", &fuzz_diff::Out::default());
        assert_eq!(coverage["c_example"].inputs, 2);
        assert_eq!(coverage["c_example"].oracle_errors, 1);
    }
}
