//! Replays a real changeset bundle and checks every height against an
//! `expected.tsv`. Ignored by default; run with
//!
//! ```sh
//! CHANGESET_DIR=/data/cs EXPECTED_TSV=/data/expected-all.tsv.zst CHAIN_ID=celestia \
//!   TO_HEIGHT=5000 cargo test --release -p changeset --test mainnet -- --ignored --nocapture
//! ```

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    reason = "test code: failures panic, and progress goes to stdout"
)]

use std::path::PathBuf;
use std::time::Instant;

use changeset::applier::{Applier, Options};
use changeset::expected::Reader;
use multistore::{PruningOptions, StoreOptions};

/// Opens `expected.tsv`. With `EXPECTED_PROTOTYPE_HEADER=1` a first line
/// written by the prototype `fshdr` (`# fshdr chain=...`, before the mode
/// word) is accepted for `chain`.
fn open_expected(tsv: &std::path::Path, chain: &str) -> Reader {
    use std::io::{BufRead, BufReader, Read};
    if std::env::var("EXPECTED_PROTOTYPE_HEADER").as_deref() != Ok("1") {
        return Reader::open(tsv, chain).expect("expected.tsv");
    }
    let f = std::fs::File::open(tsv).expect("open");
    let raw: Box<dyn Read + Send> = if tsv.extension().is_some_and(|e| e == "zst") {
        Box::new(zstd::stream::read::Decoder::new(f).expect("zstd"))
    } else {
        Box::new(f)
    };
    let mut r = BufReader::with_capacity(1 << 20, raw);
    let mut first = String::new();
    r.read_line(&mut first).expect("first line");
    assert!(
        first.starts_with(&format!("# fshdr chain={chain} ")),
        "{first}"
    );
    let header = format!(
        "{}\n",
        changeset::expected::header_line("verify", chain, "prototype")
    );
    let chained = std::io::Cursor::new(header.into_bytes()).chain(r);
    Reader::from_reader(Box::new(BufReader::new(chained)), chain).expect("expected.tsv")
}

#[test]
#[ignore = "needs a changeset bundle and expected.tsv (CHANGESET_DIR, EXPECTED_TSV)"]
#[allow(
    clippy::print_stdout,
    reason = "progress of the replay goes to stdout, shown with --nocapture"
)]
fn replays_a_real_bundle() {
    let dir = PathBuf::from(std::env::var("CHANGESET_DIR").expect("CHANGESET_DIR"));
    let tsv = PathBuf::from(std::env::var("EXPECTED_TSV").expect("EXPECTED_TSV"));
    let chain = std::env::var("CHAIN_ID").unwrap_or_else(|_| "celestia".to_owned());
    let to: i64 = std::env::var("TO_HEIGHT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1000);
    let home = tempfile::tempdir().expect("tempdir");
    let db_options = multistore::kvdb::DbOptions {
        sync_writes: std::env::var("SYNC_WRITES").as_deref() != Ok("0"),
        ..Default::default()
    };
    let db = multistore::kvdb::open_backend(home.path(), "application", &db_options).expect("db");
    let pruning = match std::env::var("PRUNING").as_deref() {
        Ok("nothing") => PruningOptions::nothing(),
        Ok("validator") => PruningOptions::validator(),
        _ => PruningOptions::latest_only(),
    };
    let mut a = Applier::open(
        db,
        StoreOptions {
            pruning,
            ..StoreOptions::default()
        },
        Options::default(),
    )
    .expect("open");
    let mut expected = open_expected(&tsv, &chain);
    let start = Instant::now();
    let res = changeset::stream(&dir, 0, |b| {
        if b.height > to {
            return Err("done".into());
        }
        let want = expected.app_hash(b.height)?;
        a.apply(&b, want.as_deref())?;
        if b.height % 500 == 0 || b.upgrade.is_some() {
            println!(
                "height {} ok ({} ops, {:.1}s){}",
                b.height,
                b.num_ops(),
                start.elapsed().as_secs_f64(),
                if b.upgrade.is_some() { " upgrade" } else { "" }
            );
        }
        Ok(())
    });
    match res {
        Ok(()) => {}
        Err(changeset::StreamError::Callback(e)) if e.to_string() == "done" => {}
        Err(e) => panic!("{e}"),
    }
    println!("{:?} in {:.1}s", a.stats(), start.elapsed().as_secs_f64());
    assert_eq!(a.latest(), to);
    assert_eq!(a.stats().verified, u64::try_from(to).expect("to"));
}
