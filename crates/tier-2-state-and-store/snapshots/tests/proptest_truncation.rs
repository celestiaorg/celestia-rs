//! Property test: a snapshot whose zlib stream is cut short is refused.
//!
//! Go reads the items through `compress/zlib`, which reports
//! `unexpected EOF` when the deflate data or the Adler-32 trailer ends
//! early. A peer chooses the chunk hashes it offers, so the hashes do not
//! protect the end of the stream.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use multistore::{PruningOptions, Store, StoreKind};
use proptest::prelude::*;
use snapshots::{CURRENT_FORMAT, Manager, Snapshot, SnapshotOptions};

const KEEP_ALL: SnapshotOptions = SnapshotOptions {
    interval: 0,
    keep_recent: 0,
};

fn empty_store() -> Store {
    let mut store = Store::new();
    store.set_pruning(PruningOptions::nothing());
    for name in ["acc", "bank"] {
        store.mount_store(name, StoreKind::Iavl).unwrap();
    }
    store.load_latest_version().unwrap();
    store
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Every strict prefix of the chunk bytes is refused, however it is
    /// cut into chunks; the complete bytes restore.
    #[test]
    fn a_cut_stream_is_refused(
        writes in proptest::collection::vec(
            (0usize..2, proptest::collection::vec(0u8..6, 1..=2), proptest::collection::vec(any::<u8>(), 1..40)),
            0..14,
        ),
        // Most cuts are in the last bytes: the end of the deflate data and
        // the trailer.
        cut in prop_oneof![
            3 => (1usize..=6).prop_map(Err),
            1 => any::<prop::sample::Index>().prop_map(Ok),
        ],
        chunk_size in 4usize..200,
    ) {
        let mut store = empty_store();
        for (index, key, value) in writes {
            store.get_store_mut(["acc", "bank"][index]).unwrap().set(key, value).unwrap();
        }
        store.commit().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let source = Manager::new(dir.path().join("source"), KEEP_ALL).unwrap();
        let snapshot = source.create(&store, 1).unwrap();
        prop_assert_eq!(snapshot.chunks, 1);
        let stream = source.load_chunk(1, CURRENT_FORMAT, 0).unwrap().unwrap();

        let restore = |name: &str, bytes: &[u8]| {
            let chunks: Vec<&[u8]> = if bytes.is_empty() {
                vec![bytes]
            } else {
                bytes.chunks(chunk_size).collect()
            };
            let mut manager = Manager::new(dir.path().join(name), KEEP_ALL).unwrap();
            let mut restored = empty_store();
            manager
                .begin_restore(Snapshot {
                    height: 1,
                    format: CURRENT_FORMAT,
                    chunks: u32::try_from(chunks.len()).unwrap(),
                    hash: hash::sha256(bytes).to_vec(),
                    chunk_hashes: chunks.iter().map(|c| hash::sha256(c).to_vec()).collect(),
                })
                .unwrap();
            let mut result = Ok(None);
            for chunk in chunks {
                result = manager.restore_chunk(&mut restored, chunk);
                if result.is_err() {
                    break;
                }
            }
            result
        };
        prop_assert_eq!(restore("whole", &stream).unwrap(), Some(store.last_commit_id().unwrap()));
        let keep = match cut {
            Err(from_end) => stream.len().saturating_sub(from_end),
            Ok(index) => index.index(stream.len()),
        };
        let result = restore("cut", &stream[..keep]);
        prop_assert!(result.is_err(), "{} of {} bytes restored: {:?}", keep, stream.len(), result);
    }
}
