//! Block store write/prune soak: saves synthetic blocks of `--mib` MiB of
//! incompressible data at consecutive heights, as block sync does (block
//! with parts and seen commit, then tx info), prunes below
//! `height - --retain` after every block as a node with `min-retain-blocks`
//! does, and reports the bytes the process wrote to disk against the bytes
//! it saved (write amplification) and the database size.
//!
//! ```sh
//! cargo run --release -p celestia-rs --example blockstore_soak -- \
//!   --dir /data/soak --blocks 20000 --mib 3.8 --retain 3000 [--report-every 1000]
//! ```
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "soak test output on stdout and stderr is the point of this example"
)]

use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context as _, anyhow, bail};
use ctypes::{BLOCK_PART_SIZE_BYTES, Block, Commit, Tx};
use nodestore::{BlockStore, State};

#[cfg(all(feature = "mimalloc", not(feature = "jemalloc")))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn proc_write_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("write_bytes: ")?.trim().parse().ok())
        })
        .unwrap_or(0)
}

fn dir_bytes(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir).map_or(0, |rd| {
        rd.filter_map(Result::ok)
            .filter_map(|e| e.metadata().ok())
            .filter(std::fs::Metadata::is_file)
            .map(|m| m.len())
            .sum()
    })
}

/// Incompressible bytes (xorshift64*), different for every height.
fn payload(height: i64, len: usize) -> Vec<u8> {
    let mut x =
        0x9E37_79B9_7F4A_7C15_u64 ^ height.unsigned_abs().wrapping_mul(0xD1B5_4A32_D192_ED03);
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        out.extend_from_slice(&x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
    }
    out.truncate(len);
    out
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "example code: sizes and rates are small and only printed"
)]
fn main() -> anyhow::Result<()> {
    let (mut dir, mut blocks, mut mib, mut retain, mut every) =
        (PathBuf::new(), 20_000i64, 3.8f64, 3_000i64, 1_000i64);
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().with_context(|| format!("{k} needs a value"))?;
        match k.as_str() {
            "--dir" => dir = v.into(),
            "--blocks" => blocks = v.parse()?,
            "--mib" => mib = v.parse()?,
            "--retain" => retain = v.parse()?,
            "--report-every" => every = v.parse()?,
            _ => bail!("unknown argument {k}"),
        }
    }
    anyhow::ensure!(!dir.as_os_str().is_empty(), "--dir is required");
    std::fs::create_dir_all(&dir)?;
    // What `celestia-rs start` opens (`node::open_db`).
    let db = kvdb::open_backend(
        &dir,
        "blockstore",
        &kvdb::DbOptions {
            cache_size: 64 << 20,
            ..kvdb::DbOptions::default()
        },
    )
    .map_err(|e| anyhow!("{e}"))?;
    let path = kvdb::BackendKind::default().db_path(&dir, "blockstore");
    let bs = BlockStore::new(db).map_err(|e| anyhow!("{e}"))?;
    let len = (mib * 1_048_576.0) as usize;
    let mut state =
        State::from_proto(&ctypes::proto::state::State::default()).map_err(|e| anyhow!("{e}"))?;
    let (started, written0) = (Instant::now(), proc_write_bytes());
    let mut window = (Instant::now(), written0, 0u64);
    let mut saved = 0u64;
    for h in 1..=blocks {
        // a well-formed last commit, so the stored block decodes again
        let last_commit = if h > 1 {
            Commit {
                height: h - 1,
                block_id: ctypes::BlockId {
                    hash: vec![1; 32],
                    part_set_header: ctypes::PartSetHeader {
                        total: 1,
                        hash: vec![1; 32],
                    },
                },
                signatures: vec![ctypes::CommitSig::absent()],
                ..Commit::default()
            }
        } else {
            Commit::default()
        };
        let data = ctypes::Data {
            txs: vec![Tx(payload(h, len))],
            ..ctypes::Data::default()
        };
        let mut block = Block::make(h, data, Some(last_commit), Vec::new());
        block.header.version.block = ctypes::header::BLOCK_PROTOCOL;
        block.header.chain_id = "soak".into();
        block.header.proposer_address = vec![1; 20];
        block.header.time = ctypes::Time::from_unix(1_700_000_000 + h * 6, 0);
        let parts = block.make_part_set(BLOCK_PART_SIZE_BYTES)?;
        let seen = Commit {
            height: h,
            ..Commit::default()
        };
        bs.save_block(&mut block, &parts, &seen)
            .map_err(|e| anyhow!("save {h}: {e}"))?;
        bs.save_tx_info(&block, &[ctypes::proto::abci::ExecTxResult::default()])
            .map_err(|e| anyhow!("tx info {h}: {e}"))?;
        saved += len as u64;
        state.last_block_height = h;
        state.last_block_time = block.header.time;
        if retain > 0 && h > retain {
            bs.prune_blocks(h - retain, &state)
                .map_err(|e| anyhow!("prune {h}: {e}"))?;
        }
        if every > 0 && h % every == 0 {
            let now = Instant::now();
            let w = proc_write_bytes();
            println!(
                "height {h}: {:.1} blocks/s, window write amp {:.2}, total write amp {:.2}, db {:.2} GiB",
                every as f64 / (now - window.0).as_secs_f64(),
                (w - window.1) as f64 / (saved - window.2).max(1) as f64,
                (w - written0) as f64 / saved.max(1) as f64,
                dir_bytes(&path) as f64 / f64::from(1u32 << 30),
            );
            window = (now, w, saved);
        }
    }
    let w = proc_write_bytes() - written0;
    println!("blocks: {blocks}");
    println!("saved_gib: {:.2}", saved as f64 / f64::from(1u32 << 30));
    println!("written_gib: {:.2}", w as f64 / f64::from(1u32 << 30));
    println!("write_amp: {:.2}", w as f64 / saved.max(1) as f64);
    println!(
        "db_gib: {:.2}",
        dir_bytes(&path) as f64 / f64::from(1u32 << 30)
    );
    println!("secs: {:.1}", started.elapsed().as_secs_f64());
    Ok(())
}
