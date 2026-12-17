//! Property tests for state-sync snapshots.
//!
//! A multistore is filled from random operations over several versions and
//! kept next to a `BTreeMap` model. The item stream is decoded here with
//! `prost` and a hand-written length prefix reader, the chunk files are
//! joined and inflated with `flate2` directly, and a restored store is
//! compared with the model and with the commit ID of the source.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path;

use multistore::{CommitId, PruningOptions, Store, StoreKind};
use proptest::prelude::*;
use prost::Message as _;
use snapshots::proto::snapshot_item::Item;
use snapshots::proto::{SnapshotIavlItem, SnapshotItem, SnapshotStoreItem};
use snapshots::{
    CURRENT_FORMAT, Error, FORMAT_V046, Manager, Snapshot, SnapshotOptions, compare_dirs,
    read_items, write_items,
};

type Content = BTreeMap<String, BTreeMap<Vec<u8>, Vec<u8>>>;

/// Sorted by name, as the snapshot lists them.
const STORES: [&str; 3] = ["acc", "bank", "staking"];

const KEEP_ALL: SnapshotOptions = SnapshotOptions {
    interval: 0,
    keep_recent: 0,
};

/// One write: store, key, and the value (`None` deletes).
type Write = (usize, Vec<u8>, Option<Vec<u8>>);

fn write() -> impl Strategy<Value = Write> {
    (
        // The last store is written rarely, so it is often empty.
        prop_oneof![4 => 0usize..2, 1 => Just(2usize)],
        proptest::collection::vec(0u8..6, 1..=2),
        proptest::option::weighted(0.8, proptest::collection::vec(any::<u8>(), 1..40)),
    )
}

/// The writes of each version, version 1 first.
fn history() -> impl Strategy<Value = Vec<Vec<Write>>> {
    proptest::collection::vec(proptest::collection::vec(write(), 0..14), 1..5)
}

fn empty_store() -> Store {
    let mut store = Store::new();
    store.set_pruning(PruningOptions::nothing());
    for name in STORES {
        store.mount_store(name, StoreKind::Iavl).unwrap();
    }
    store.load_latest_version().unwrap();
    store
}

/// A store with `history` committed, and the content after each version.
fn build(history: &[Vec<Write>]) -> (Store, Vec<Content>) {
    let mut store = empty_store();
    let mut content: Content = STORES
        .iter()
        .map(|name| ((*name).to_owned(), BTreeMap::new()))
        .collect();
    let mut versions = Vec::new();
    for writes in history {
        for (index, key, value) in writes {
            let kv = store.get_store_mut(STORES[*index]).unwrap();
            let model = content.get_mut(STORES[*index]).unwrap();
            if let Some(value) = value {
                kv.set(key.clone(), value.clone()).unwrap();
                model.insert(key.clone(), value.clone());
            } else {
                kv.delete(key).unwrap();
                model.remove(key);
            }
        }
        store.commit().unwrap();
        versions.push(content.clone());
    }
    (store, versions)
}

fn content(store: &Store) -> Content {
    STORES
        .iter()
        .map(|name| {
            let entries = store
                .get_store(name)
                .unwrap()
                .iter(None, None)
                .unwrap()
                .map(|entry| (entry.key, entry.value))
                .collect();
            ((*name).to_owned(), entries)
        })
        .collect()
}

fn commit_id(store: &Store, height: u64) -> CommitId {
    store
        .get_commit_info(i64::try_from(height).unwrap())
        .unwrap()
        .commit_id()
        .unwrap()
}

fn item_bytes(store: &Store, height: u64) -> Vec<u8> {
    let mut out = Vec::new();
    write_items(store, height, &mut out).unwrap();
    out
}

/// Splits a stream of uvarint-length-prefixed protobuf messages.
fn decode_items(mut stream: &[u8]) -> Vec<Item> {
    let mut items = Vec::new();
    while !stream.is_empty() {
        let mut len = 0usize;
        let mut shift = 0;
        loop {
            let byte = stream[0];
            stream = &stream[1..];
            len |= usize::from(byte & 0x7f) << shift;
            shift += 7;
            if byte < 0x80 {
                break;
            }
        }
        let (message, rest) = stream.split_at(len);
        stream = rest;
        items.push(SnapshotItem::decode(message).unwrap().item.unwrap());
    }
    items
}

fn encode_items(items: &[Item]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in items {
        SnapshotItem {
            item: Some(item.clone()),
        }
        .encode_length_delimited(&mut out)
        .unwrap();
    }
    out
}

fn chunks_of(manager: &Manager, snapshot: &Snapshot) -> Vec<Vec<u8>> {
    (0..snapshot.chunks)
        .map(|i| {
            manager
                .load_chunk(snapshot.height, snapshot.format, i)
                .unwrap()
                .unwrap()
        })
        .collect()
}

fn manager(dir: &Path, chunk_size: usize) -> Manager {
    let mut manager = Manager::new(dir, KEEP_ALL).unwrap();
    manager.set_chunk_size(chunk_size);
    manager
}

/// The zlib checksum of `data`.
fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for byte in data {
        a = (a + u32::from(*byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

/// A snapshot descriptor for `chunks`, as a peer would offer it.
fn describe(height: u64, chunks: &[Vec<u8>]) -> Snapshot {
    Snapshot {
        height,
        format: CURRENT_FORMAT,
        chunks: u32::try_from(chunks.len()).unwrap(),
        hash: hash::sha256(&chunks.concat()).to_vec(),
        chunk_hashes: chunks.iter().map(|c| hash::sha256(c).to_vec()).collect(),
    }
}

/// Offers `snapshot` and applies `chunks` in order.
fn restore(
    dir: &Path,
    snapshot: Snapshot,
    chunks: &[Vec<u8>],
) -> (Store, snapshots::Result<Option<CommitId>>) {
    let mut manager = Manager::new(dir, KEEP_ALL).unwrap();
    let mut store = empty_store();
    manager.begin_restore(snapshot).unwrap();
    let mut result = Ok(None);
    for chunk in chunks {
        result = manager.restore_chunk(&mut store, chunk);
        if result.is_err() {
            break;
        }
    }
    (store, result)
}

/// A change to the decoded item stream.
#[derive(Debug, Clone)]
enum Tamper {
    LeafKey(prop::sample::Index, u8),
    LeafValue(prop::sample::Index, prop::sample::Index, u8),
    Version(prop::sample::Index, i64),
    Height(prop::sample::Index, i32),
    DropNode(prop::sample::Index),
    Duplicate(prop::sample::Index),
    Swap(prop::sample::Index),
    Rename(prop::sample::Index, String),
}

fn tamper() -> impl Strategy<Value = Tamper> {
    let index = any::<prop::sample::Index>;
    prop_oneof![
        (index(), 1u8..=255).prop_map(|(i, x)| Tamper::LeafKey(i, x)),
        (index(), index(), 1u8..=255).prop_map(|(i, at, x)| Tamper::LeafValue(i, at, x)),
        (index(), -1i64..8).prop_map(|(i, v)| Tamper::Version(i, v)),
        (index(), -1i32..300).prop_map(|(i, h)| Tamper::Height(i, h)),
        index().prop_map(Tamper::DropNode),
        index().prop_map(Tamper::Duplicate),
        index().prop_map(Tamper::Swap),
        (
            index(),
            proptest::sample::select(vec!["acc", "bank", "staking", "gov", ""])
        )
            .prop_map(|(i, name)| Tamper::Rename(i, name.to_owned())),
    ]
}

/// Applies `tamper`; `None` when the stream has no item it can change.
fn apply(items: &[Item], tamper: &Tamper) -> Option<Vec<Item>> {
    let positions = |want: fn(&Item) -> bool| -> Vec<usize> {
        (0..items.len()).filter(|i| want(&items[*i])).collect()
    };
    let leaves = positions(|item| matches!(item, Item::Iavl(node) if node.height == 0));
    let nodes = positions(|item| matches!(item, Item::Iavl(_)));
    let stores = positions(|item| matches!(item, Item::Store(_)));
    let pick = |from: &[usize], index: &prop::sample::Index| -> Option<usize> {
        (!from.is_empty()).then(|| from[index.index(from.len())])
    };
    let mut out = items.to_vec();
    match tamper {
        Tamper::LeafKey(index, xor) => {
            let Item::Iavl(node) = &mut out[pick(&leaves, index)?] else {
                return None;
            };
            node.key[0] ^= xor;
        }
        Tamper::LeafValue(index, at, xor) => {
            let Item::Iavl(node) = &mut out[pick(&leaves, index)?] else {
                return None;
            };
            let at = at.index(node.value.len());
            node.value[at] ^= xor;
        }
        Tamper::Version(index, version) => {
            let Item::Iavl(node) = &mut out[pick(&nodes, index)?] else {
                return None;
            };
            if node.version == *version {
                return None;
            }
            node.version = *version;
        }
        Tamper::Height(index, height) => {
            let Item::Iavl(node) = &mut out[pick(&nodes, index)?] else {
                return None;
            };
            if node.height == *height {
                return None;
            }
            node.height = *height;
        }
        Tamper::DropNode(index) => {
            out.remove(pick(&nodes, index)?);
        }
        Tamper::Duplicate(index) => {
            let at = pick(&nodes, index)?;
            out.insert(at, items[at].clone());
        }
        Tamper::Swap(index) => {
            let at = pick(&nodes, index)?;
            if !matches!(out.get(at + 1), Some(Item::Iavl(_))) || out[at] == out[at + 1] {
                return None;
            }
            out.swap(at, at + 1);
        }
        Tamper::Rename(index, name) => {
            let Item::Store(store) = &mut out[pick(&stores, index)?] else {
                return None;
            };
            if store.name == *name {
                return None;
            }
            store.name.clone_from(name);
        }
    }
    Some(out)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// The item stream of a height lists every mounted store in name
    /// order, each followed by the nodes of its tree in post-order: the
    /// leaves are the content of that height in key order, and there is
    /// one inner node less than leaves. Reading the stream into an empty
    /// store gives the content and the commit ID of that height.
    #[test]
    fn the_item_stream_holds_the_content_of_its_height_and_restores_it(
        history in history(),
        at in any::<prop::sample::Index>(),
    ) {
        let (store, versions) = build(&history);
        let height = at.index(versions.len()) as u64 + 1;
        let expected = &versions[usize::try_from(height).unwrap() - 1];
        let mut stream = Vec::new();
        let nodes = write_items(&store, height, &mut stream).unwrap();

        let mut names = Vec::new();
        let mut leaves: Content = BTreeMap::new();
        let mut order: Vec<Vec<u8>> = Vec::new();
        let mut inner = BTreeMap::<String, usize>::new();
        let mut node_items = 0u64;
        for item in decode_items(&stream) {
            match item {
                Item::Store(SnapshotStoreItem { name }) => {
                    leaves.insert(name.clone(), BTreeMap::new());
                    names.push(name);
                    order.clear();
                }
                Item::Iavl(SnapshotIavlItem { key, value, version, height: node_height }) => {
                    node_items += 1;
                    let name = names.last().expect("a node follows a store item");
                    prop_assert!(version >= 1 && version.unsigned_abs() <= height);
                    if node_height == 0 {
                        prop_assert!(order.last().is_none_or(|last| *last < key), "leaves in key order");
                        order.push(key.clone());
                        leaves.get_mut(name).unwrap().insert(key, value);
                    } else {
                        prop_assert!(node_height > 0 && value.is_empty());
                        *inner.entry(name.clone()).or_default() += 1;
                    }
                }
                other => prop_assert!(false, "unexpected item {:?}", other),
            }
        }
        prop_assert_eq!(names, STORES.to_vec());
        prop_assert_eq!(&leaves, expected);
        prop_assert_eq!(nodes, node_items);
        for (name, entries) in &leaves {
            let inner_nodes = inner.get(name).copied().unwrap_or(0);
            prop_assert_eq!(inner_nodes, entries.len().saturating_sub(1));
        }

        let mut restored = empty_store();
        let id = read_items(&mut restored, height, &mut stream.as_slice()).unwrap();
        prop_assert_eq!(&id, &commit_id(&store, height));
        prop_assert_eq!(restored.last_commit_id().unwrap(), id);
        prop_assert_eq!(&content(&restored), expected);
    }

    /// A snapshot is the zlib stream of the items cut into chunks: every
    /// chunk but the last has exactly the chunk size, the metadata holds
    /// the SHA-256 of each chunk and of all chunks, and the joined chunks
    /// inflate to the item stream. Applying the chunks over the ABCI path,
    /// and restoring the local snapshot, both give the source's commit ID
    /// and content.
    #[test]
    fn chunks_hold_the_compressed_items_and_restore_the_height(
        history in history(),
        at in any::<prop::sample::Index>(),
        chunk_size in prop_oneof![1usize..40, 40usize..2000],
        format in prop_oneof![Just(CURRENT_FORMAT), Just(FORMAT_V046)],
    ) {
        let (store, versions) = build(&history);
        let height = at.index(versions.len()) as u64 + 1;
        let expected = &versions[usize::try_from(height).unwrap() - 1];
        let dir = tempfile::tempdir().unwrap();
        let source = manager(&dir.path().join("source"), chunk_size);
        let snapshot = source.create_with_format(&store, height, format).unwrap();
        prop_assert_eq!(source.list().unwrap(), vec![snapshot.clone()]);
        prop_assert_eq!((snapshot.height, snapshot.format), (height, format));

        let chunks = chunks_of(&source, &snapshot);
        prop_assert!(!chunks.is_empty());
        let (last, full) = chunks.split_last().unwrap();
        prop_assert!(full.iter().all(|chunk| chunk.len() == chunk_size));
        prop_assert!(!last.is_empty() && last.len() <= chunk_size);
        prop_assert_eq!(&snapshot, &Snapshot { format, ..describe(height, &chunks) });
        prop_assert!(source.load_chunk(height, format, snapshot.chunks).unwrap().is_none());
        let mut inflated = Vec::new();
        flate2::read::ZlibDecoder::new(chunks.concat().as_slice())
            .read_to_end(&mut inflated)
            .unwrap();
        prop_assert_eq!(inflated, item_bytes(&store, height));

        // The descriptor survives the ABCI fields.
        let offered = Snapshot::from_abci(
            snapshot.height,
            snapshot.format,
            snapshot.chunks,
            snapshot.hash.clone(),
            &snapshot.metadata_bytes(),
        )
        .unwrap();
        prop_assert_eq!(&offered, &snapshot);

        let (restored, result) = restore(&dir.path().join("target"), offered, &chunks);
        prop_assert_eq!(result.unwrap(), Some(commit_id(&store, height)));
        prop_assert_eq!(&content(&restored), expected);

        let mut local = empty_store();
        let id = source.restore_local(&mut local, height, format).unwrap();
        prop_assert_eq!(id, commit_id(&store, height));
        prop_assert_eq!(&content(&local), expected);
    }

    /// A chunk that is not the expected one (changed, cut, empty, or a
    /// chunk of another position) is refused with its index. The restore
    /// stays open at the same chunk and completes with the right chunks.
    #[test]
    fn a_wrong_chunk_is_refused_and_the_restore_continues(
        history in history(),
        chunk_size in 8usize..120,
        stops in proptest::collection::vec(
            (any::<prop::sample::Index>(), any::<prop::sample::Index>(), 0u8..4, 1u8..=255),
            1..4,
        ),
    ) {
        let (store, versions) = build(&history);
        let height = versions.len() as u64;
        let dir = tempfile::tempdir().unwrap();
        let source = manager(&dir.path().join("source"), chunk_size);
        let snapshot = source.create(&store, height).unwrap();
        let chunks = chunks_of(&source, &snapshot);

        let mut target = Manager::new(dir.path().join("target"), KEEP_ALL).unwrap();
        let mut restored = empty_store();
        prop_assert!(matches!(target.restore_chunk(&mut restored, &chunks[0]), Err(Error::NoRestore)));
        target.begin_restore(snapshot).unwrap();
        let mut result = None;
        for (index, chunk) in chunks.iter().enumerate() {
            for (stop, position, kind, xor) in &stops {
                if stop.index(chunks.len()) != index {
                    continue;
                }
                let mut wrong = chunk.clone();
                match kind {
                    0 => {
                        let at = position.index(wrong.len());
                        wrong[at] ^= xor;
                    }
                    1 => wrong.truncate(position.index(wrong.len())),
                    2 => wrong.clear(),
                    _ => wrong.clone_from(&chunks[position.index(chunks.len())]),
                }
                if wrong == *chunk {
                    continue;
                }
                let refused = target.restore_chunk(&mut restored, &wrong);
                let expected_index = u32::try_from(index).unwrap();
                prop_assert!(
                    matches!(refused, Err(Error::ChunkHashMismatch(i)) if i == expected_index),
                    "chunk {} accepted or refused otherwise: {:?}", index, refused
                );
                prop_assert!(target.restoring());
            }
            result = target.restore_chunk(&mut restored, chunk).unwrap();
            prop_assert_eq!(result.is_some(), index + 1 == chunks.len());
        }
        prop_assert!(!target.restoring());
        prop_assert_eq!(result, Some(commit_id(&store, height)));
        prop_assert_eq!(&content(&restored), versions.last().unwrap());
    }

    /// A changed item never restores silently to the state of the source:
    /// a changed leaf key, value, version or height, a dropped, repeated
    /// or moved node, or a renamed store, makes the restore fail or gives
    /// another commit hash. (The key of an inner node is not covered: it
    /// is not in the IAVL hash, in Go as here.)
    #[test]
    fn a_changed_item_fails_or_changes_the_commit_hash(
        history in history(),
        tamper in tamper(),
    ) {
        let (store, versions) = build(&history);
        let height = versions.len() as u64;
        let items = decode_items(&item_bytes(&store, height));
        prop_assert_eq!(encode_items(&items), item_bytes(&store, height));
        if let Some(changed) = apply(&items, &tamper) {
            let mut restored = empty_store();
            let result = read_items(&mut restored, height, &mut encode_items(&changed).as_slice());
            let original = commit_id(&store, height);
            prop_assert!(
                result.as_ref().map_or(true, |id| id.hash != original.hash),
                "{:?} restored the source's commit hash", tamper
            );
        }
    }

    /// After the zlib stream only Go's repeated Adler-32 trailer is
    /// accepted: a snapshot with these 4 bytes appended restores, a
    /// snapshot with any other bytes appended does not. A changed byte in
    /// the chunks never restores another state, and a changed trailer is
    /// refused.
    #[test]
    fn only_the_repeated_zlib_trailer_may_follow_the_stream(
        history in history(),
        chunk_size in 16usize..400,
        tail in proptest::collection::vec(any::<u8>(), 1..7),
        change in (any::<prop::sample::Index>(), 1u8..=255),
    ) {
        let (store, versions) = build(&history);
        let height = versions.len() as u64;
        let dir = tempfile::tempdir().unwrap();
        let source = manager(&dir.path().join("source"), chunk_size);
        let chunks = chunks_of(&source, &source.create(&store, height).unwrap());
        let trailer = adler32(&item_bytes(&store, height)).to_be_bytes();
        let joined = chunks.concat();
        prop_assert_eq!(&joined[joined.len() - 4..], &trailer[..]);

        let with_tail = |tail: &[u8]| {
            let mut chunks = chunks.clone();
            chunks.last_mut().unwrap().extend_from_slice(tail);
            chunks
        };
        let go = with_tail(&trailer);
        let (restored, result) = restore(&dir.path().join("go"), describe(height, &go), &go);
        prop_assert_eq!(result.unwrap(), Some(commit_id(&store, height)));
        prop_assert_eq!(&content(&restored), versions.last().unwrap());

        if tail != trailer {
            let other = with_tail(&tail);
            let (_, result) = restore(&dir.path().join("other"), describe(height, &other), &other);
            prop_assert!(matches!(result, Err(Error::Decode(_))), "tail {:?}: {:?}", tail, result);
        }

        // A changed trailer is refused, and no changed byte restores
        // another state.
        let mut changed = chunks.concat();
        let at = change.0.index(changed.len());
        changed[at] ^= change.1;
        let trailer_changed = at + 4 >= changed.len();
        let changed = vec![changed];
        let (_, result) = restore(&dir.path().join("changed"), describe(height, &changed), &changed);
        prop_assert!(
            result.as_ref().map_or(true, |id| !trailer_changed && *id == Some(commit_id(&store, height))),
            "byte {} changed: {:?}", at, result
        );
    }

    /// `list` gives the complete snapshots, newest first (height, then
    /// format). `prune(n)` deletes all but the newest `n` and reports how
    /// many it deleted. A manager with `keep_recent = n` does the same
    /// after each snapshot it takes.
    #[test]
    fn pruning_keeps_the_newest_snapshots(
        taken in proptest::collection::vec((1u64..=6, any::<bool>()), 1..8),
        retain in 0u32..6,
        keep_recent in 1u32..4,
    ) {
        let (store, _) = build(&vec![vec![(0, vec![1], Some(vec![1]))]; 6]);
        let dir = tempfile::tempdir().unwrap();
        let all = manager(&dir.path().join("all"), 64);
        let policy = Manager::new(
            dir.path().join("policy"),
            SnapshotOptions { interval: 0, keep_recent },
        )
        .unwrap();
        let mut made = BTreeSet::new();
        let mut kept = BTreeSet::new();
        let newest_first = |set: &BTreeSet<(u64, u32)>| -> Vec<(u64, u32)> {
            set.iter().rev().copied().collect()
        };
        let listed = |manager: &Manager| -> Vec<(u64, u32)> {
            manager.list().unwrap().iter().map(|s| (s.height, s.format)).collect()
        };
        for (height, old_format) in taken {
            let format = if old_format { FORMAT_V046 } else { CURRENT_FORMAT };
            all.create_with_format(&store, height, format).unwrap();
            made.insert((height, format));
            prop_assert_eq!(listed(&all), newest_first(&made));

            policy.create_with_format(&store, height, format).unwrap();
            kept.insert((height, format));
            while kept.len() > keep_recent as usize {
                kept.pop_first();
            }
            prop_assert_eq!(listed(&policy), newest_first(&kept));
        }

        let deleted = all.prune(retain).unwrap();
        let expected: Vec<(u64, u32)> =
            newest_first(&made).into_iter().take(retain as usize).collect();
        prop_assert_eq!(deleted, (made.len() - expected.len()) as u64);
        prop_assert_eq!(listed(&all), expected.clone());
        for (height, format) in made {
            let chunk = all.load_chunk(height, format, 0).unwrap();
            prop_assert_eq!(chunk.is_some(), expected.contains(&(height, format)));
        }
    }

    /// `compare_dirs` reports no difference exactly when the two item
    /// streams are equal, whatever the chunk sizes. Otherwise it counts
    /// the items up to and including the first that differs.
    #[test]
    fn compare_dirs_finds_the_first_different_item(
        history in history(),
        extra in proptest::collection::vec(write(), 0..3),
        sizes in (8usize..300, 8usize..300),
        same_size in any::<bool>(),
    ) {
        let mut other_history = history.clone();
        other_history.last_mut().unwrap().extend(extra);
        let (a, versions) = build(&history);
        let (b, _) = build(&other_history);
        let height = versions.len() as u64;
        let sizes = if same_size { (sizes.0, sizes.0) } else { sizes };
        let dir = tempfile::tempdir().unwrap();
        let (dir_a, dir_b) = (dir.path().join("a"), dir.path().join("b"));
        let snapshot_a = manager(&dir_a, sizes.0).create(&a, height).unwrap();
        let snapshot_b = manager(&dir_b, sizes.1).create(&b, height).unwrap();

        let (items_a, items_b) = (
            decode_items(&item_bytes(&a, height)),
            decode_items(&item_bytes(&b, height)),
        );
        let common = items_a.iter().zip(&items_b).take_while(|(x, y)| x == y).count();
        let equal = items_a == items_b;
        let comparison = compare_dirs(&dir_a, &dir_b, height, CURRENT_FORMAT).unwrap();
        prop_assert_eq!(comparison.chunks, (snapshot_a.chunks, snapshot_b.chunks));
        prop_assert_eq!(comparison.first_difference.is_none(), equal);
        let counted = if equal { items_a.len() } else { common + 1 };
        prop_assert_eq!(comparison.items, counted as u64);
        prop_assert_eq!(
            comparison.chunk_bytes_identical,
            snapshot_a.chunk_hashes == snapshot_b.chunk_hashes
        );
        if equal && sizes.0 == sizes.1 {
            prop_assert!(comparison.chunk_bytes_identical);
        }
    }

    /// An offered snapshot is accepted exactly when its format is known
    /// and it has at least one chunk and one hash for each chunk.
    #[test]
    fn begin_restore_accepts_only_consistent_descriptors(
        format in 0u32..6,
        chunks in 0u32..5,
        hashes in proptest::collection::vec(any::<[u8; 32]>(), 0..5),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::new(dir.path(), KEEP_ALL).unwrap();
        let valid = (format == CURRENT_FORMAT || format == FORMAT_V046)
            && chunks > 0
            && chunks as usize == hashes.len();
        let result = manager.begin_restore(Snapshot {
            height: 1,
            format,
            chunks,
            hash: vec![0; 32],
            chunk_hashes: hashes.iter().map(|h| h.to_vec()).collect(),
        });
        prop_assert_eq!(result.is_ok(), valid);
        prop_assert_eq!(manager.restoring(), valid);
    }
}
