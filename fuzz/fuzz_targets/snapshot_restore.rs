//! State-sync snapshot restore: the chunks a peer sends are applied before
//! anything authenticates them (the chunk hashes come from the same peer's
//! snapshot metadata; the app hash is compared only after the restore).
//!
//! Input: `[mode, chunks, height, trailer, body...]`.
//!
//! - `mode` even: `body` is the uncompressed item stream. The harness
//!   compresses it, cuts it into `chunks` chunks and sends it through the
//!   ABCI path (`Snapshot::from_abci`, `begin_restore`, `restore_chunk`)
//!   as well as through `read_items`.
//! - `mode` odd: `body` is one chunk as a peer sends it (zlib bytes).
//!
//! Checked beyond "does not panic":
//! - the chunked, compressed restore into a storage-backed store and
//!   `read_items` into an in-memory store agree on accept / reject and on
//!   the commit ID;
//! - a restored store exports (`write_items`) a stream that restores to the
//!   same commit ID;
//! - bytes after the zlib stream are refused, except Go's duplicated
//!   Adler-32 trailer.
#![no_main]

use std::collections::BTreeSet;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use libfuzzer_sys::fuzz_target;
use multistore::{CommitId, Store, StoreKind, StoreOptions};
use prost::Message as _;
use snapshots::proto::{SnapshotItem, snapshot_item::Item};
use snapshots::{CURRENT_FORMAT, FORMAT_V046, Manager, Snapshot, SnapshotOptions};

/// The harness inflates at most this much of a peer chunk.
const INFLATED_BYTES_MAX: u64 = 32 << 20;
/// A real snapshot has about 20 stores.
const STORES_MAX: usize = 32;

/// The store names of an item stream, as far as it parses.
fn store_names(mut stream: &[u8]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    while let Ok(item) = SnapshotItem::decode_length_delimited(&mut stream) {
        if let Some(Item::Store(s)) = item.item {
            names.insert(s.name);
            if names.len() == STORES_MAX {
                break;
            }
        }
    }
    names
}

fn mount(store: &mut Store, names: &BTreeSet<String>) -> bool {
    names
        .iter()
        .all(|name| store.mount_store(name.clone(), StoreKind::Iavl).is_ok())
}

fn memory_store(names: &BTreeSet<String>) -> Option<Store> {
    let mut store = Store::new();
    mount(&mut store, names).then_some(store)
}

fn backed_store(names: &BTreeSet<String>) -> Option<Store> {
    let mut store = Store::open(Arc::new(kvdb::MemBackend::new()), StoreOptions::default());
    if !mount(&mut store, names) {
        return None;
    }
    store.load_latest_version().ok()?;
    Some(store)
}

fn scratch_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        std::env::temp_dir().join(format!("fuzz-snapshot-restore-{}", std::process::id()))
    })
}

/// The ABCI path: `OfferSnapshot` (metadata decoding), then one
/// `ApplySnapshotChunk` per chunk.
fn restore_chunks(
    store: &mut Store,
    height: u64,
    format: u32,
    chunks: &[&[u8]],
) -> snapshots::Result<CommitId> {
    let chunk_hashes: Vec<Vec<u8>> = chunks.iter().map(|c| hash::sha256(c).to_vec()).collect();
    let metadata = snapshots::proto::Metadata { chunk_hashes }.encode_to_vec();
    let count = u32::try_from(chunks.len()).expect("a few chunks");
    // `RequestOfferSnapshot.hash`: SHA-256 over all chunks (`Manager::create`).
    let snapshot_hash = hash::sha256(&chunks.concat()).to_vec();
    let snapshot = Snapshot::from_abci(height, format, count, snapshot_hash, &metadata)?;
    let mut manager = Manager::new(scratch_dir(), SnapshotOptions::default())?;
    manager.begin_restore(snapshot)?;
    let mut done = None;
    for chunk in chunks {
        assert!(done.is_none(), "restore finished before the last chunk");
        done = manager.restore_chunk(store, chunk)?;
    }
    assert!(!manager.restoring());
    Ok(done.expect("the last chunk finishes the restore"))
}

/// A restored store exports a stream that restores to the same commit.
fn check_reexport(store: &Store, names: &BTreeSet<String>, height: u64, commit: &CommitId) {
    assert_eq!(&store.last_commit_id().expect("restored"), commit);
    let mut exported = Vec::new();
    snapshots::write_items(store, height, &mut exported).expect("export a restored store");
    let mut again = memory_store(names).expect("mounted before");
    let commit_again = snapshots::read_items(&mut again, height, &mut exported.as_slice())
        .expect("restore an exported stream");
    assert_eq!(&commit_again, commit, "export of a restored store differs");
}

fn items(
    names: &BTreeSet<String>,
    height: u64,
    stream: &[u8],
) -> Option<snapshots::Result<CommitId>> {
    let mut store = memory_store(names)?;
    let result = snapshots::read_items(&mut store, height, &mut &*stream);
    if let Ok(commit) = &result {
        check_reexport(&store, names, height, commit);
    }
    Some(result)
}

fuzz_target!(|data: &[u8]| {
    let [mode, chunks, height, trailer, body @ ..] = data else {
        return;
    };
    let height = u64::from(*height) + 1;
    let format = if mode & 2 == 0 {
        CURRENT_FORMAT
    } else {
        FORMAT_V046
    };

    if mode & 1 == 1 {
        // One chunk straight from a peer.
        let mut stream = Vec::new();
        let mut inflater = flate2::read::ZlibDecoder::new(body).take(INFLATED_BYTES_MAX);
        let inflated = inflater.read_to_end(&mut stream).is_ok();
        let names = store_names(&stream);
        let Some(mut store) = backed_store(&names) else {
            return;
        };
        let result = restore_chunks(&mut store, height, format, &[body]);
        if let Ok(commit) = &result {
            check_reexport(&store, &names, height, commit);
            assert!(inflated, "accepted a chunk that does not inflate");
            // A stream at the cap is cut: the restore read more of it.
            if (stream.len() as u64) < INFLATED_BYTES_MAX {
                let plain = items(&names, height, &stream).expect("mounted before");
                assert_eq!(plain.ok().as_ref(), Some(commit));
            }
        }
        return;
    }

    let names = store_names(body);
    let Some(plain) = items(&names, height, body) else {
        return;
    };

    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(7));
    encoder.write_all(body).expect("write to a Vec");
    let mut compressed = encoder.finish().expect("write to a Vec");
    let adler: Vec<u8> = compressed[compressed.len() - 4..].to_vec();
    let trailer_ok = match trailer % 4 {
        // Go's `StreamWriter.Close` writes the zlib trailer twice.
        0 => {
            compressed.extend_from_slice(&adler);
            true
        }
        1 => true,
        2 => {
            compressed.push(*mode);
            false
        }
        _ => {
            compressed.extend_from_slice(&adler);
            compressed.push(*mode);
            false
        }
    };
    let count = (usize::from(*chunks) % 4 + 1).min(compressed.len());
    let size = compressed.len().div_ceil(count);
    let parts: Vec<&[u8]> = compressed.chunks(size).collect();

    let mut store = backed_store(&names).expect("mounted before");
    let chunked = restore_chunks(&mut store, height, format, &parts);
    match (&plain, &chunked) {
        (Ok(a), Ok(b)) => {
            assert!(trailer_ok, "accepted bytes after the zlib stream");
            assert_eq!(a, b, "chunked restore and read_items differ");
            check_reexport(&store, &names, height, b);
        }
        (Ok(_), Err(e)) => assert!(!trailer_ok, "only the chunked restore failed: {e}"),
        (Err(e), Ok(_)) => panic!("only read_items failed: {e}"),
        (Err(_), Err(_)) => {}
    }
});
