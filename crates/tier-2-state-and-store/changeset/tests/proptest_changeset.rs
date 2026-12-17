//! Property tests for the changeset format, the file reader, the stream
//! over a bundle directory, `expected.tsv` and the applier.
//!
//! Frames are checked against CRC-32C computed here, the store set a
//! stream tracks against a set kept by the test, and the applier against a
//! multi-store that receives the same writes directly.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use changeset::applier::{Applier, ApplyError, Options};
use changeset::expected::{ExpectedError, Reader, Row, header_line};
use changeset::format::{
    FILE_MAGIC, FileReader, ReadError, StoreInfo, decode_block, encode_block, valid_store_name,
    write_frame,
};
use changeset::{Block, Op, StoreDecl, StoreOps, StoreType, StreamError, Upgrade, stream};
use multistore::kvdb::{KvBackend, MemBackend};
use multistore::{StoreKind, StoreOptions};
use proptest::prelude::*;

const NAMES: [&str; 9] = [
    "acc",
    "bank",
    "blob",
    "gov",
    "ibc",
    "mint",
    "staking",
    "a.b:c-d_e",
    "X012345678901234567890123456789012345678901234567890123456789012",
];

fn names(max: usize) -> impl Strategy<Value = Vec<String>> {
    proptest::sample::subsequence(NAMES.to_vec(), 0..=max)
        .prop_map(|names| names.into_iter().map(str::to_owned).collect())
}

fn sorted(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names
}

fn store_type() -> impl Strategy<Value = StoreType> {
    prop_oneof![
        Just(StoreType::Iavl),
        Just(StoreType::Memory),
        Just(StoreType::Transient),
        Just(StoreType::Db),
    ]
}

fn bytes(max: usize) -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..=max)
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (bytes(5), bytes(9)).prop_map(|(k, v)| Op::Set(k, v)),
        1 => bytes(5).prop_map(Op::Delete),
    ]
}

fn version() -> impl Strategy<Value = i64> {
    prop_oneof![0i64..300, Just(i64::MAX), 0i64..=i64::MAX]
}

/// An upgrade whose names are distinct over all three lists, in any order.
fn upgrade() -> impl Strategy<Value = Upgrade> {
    (names(6).prop_shuffle(), 0usize..4, 0usize..4).prop_map(|(mut names, added, deleted)| {
        let added = names.split_off(names.len().saturating_sub(added));
        let deleted = names.split_off(names.len().saturating_sub(deleted));
        let renamed = names
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[old, new]| (old.clone(), new.clone()))
            .collect();
        Upgrade {
            added,
            deleted,
            renamed,
        }
    })
}

/// Any block the format can hold.
fn block() -> impl Strategy<Value = Block> {
    let manifest = proptest::option::of(names(9).prop_flat_map(|names| {
        let count = names.len();
        (
            Just(sorted(names)),
            proptest::collection::vec(store_type(), count),
        )
            .prop_map(|(names, kinds)| {
                names
                    .into_iter()
                    .zip(kinds)
                    .map(|(name, kind)| StoreDecl { name, kind })
                    .collect::<Vec<_>>()
            })
    }));
    let stores = names(5).prop_flat_map(|names| {
        let count = names.len();
        (
            Just(sorted(names)),
            proptest::collection::vec(proptest::collection::vec(op(), 0..5), count),
        )
            .prop_map(|(names, ops)| {
                names
                    .into_iter()
                    .zip(ops)
                    .map(|(name, ops)| StoreOps { name, ops })
                    .collect::<Vec<_>>()
            })
    });
    let infos = proptest::option::of(names(5).prop_flat_map(|names| {
        let count = names.len();
        (
            Just(sorted(names)),
            proptest::collection::vec((version(), bytes(33)), count),
        )
            .prop_map(|(names, values)| {
                names
                    .into_iter()
                    .zip(values)
                    .map(|(name, (version, hash))| StoreInfo {
                        name,
                        version,
                        hash,
                    })
                    .collect::<Vec<_>>()
            })
    }));
    (
        version(),
        manifest,
        prop_oneof![3 => Just(0i64), 1 => version()],
        proptest::option::of(upgrade()),
        stores,
        bytes(33),
        infos,
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(
                height,
                manifest,
                initial_version,
                upgrade,
                stores,
                app_hash,
                store_infos,
                upgrade_at_load,
                store_v1,
            )| Block {
                height,
                manifest,
                initial_version,
                upgrade,
                stores,
                app_hash,
                store_infos,
                upgrade_at_load,
                store_v1,
            },
        )
}

fn strictly_increasing<'a>(mut names: impl Iterator<Item = &'a str>) -> bool {
    let mut previous: Option<&str> = None;
    names.all(|name| {
        let ok = valid_store_name(name) && previous.is_none_or(|p| p < name);
        previous = Some(name);
        ok
    })
}

/// What `decode_block` promises about a block it returns.
fn well_formed(block: &Block) -> bool {
    let manifest = block
        .manifest
        .as_ref()
        .is_none_or(|m| strictly_increasing(m.iter().map(|d| d.name.as_str())));
    let stores = strictly_increasing(block.stores.iter().map(|s| s.name.as_str()));
    let infos = block.store_infos.as_ref().is_none_or(|i| {
        strictly_increasing(i.iter().map(|s| s.name.as_str())) && i.iter().all(|s| s.version >= 0)
    });
    let upgrade = block.upgrade.as_ref().is_none_or(|u| {
        let all: Vec<&String> = u
            .added
            .iter()
            .chain(&u.deleted)
            .chain(u.renamed.iter().flat_map(|(old, new)| [old, new]))
            .collect();
        let distinct: BTreeSet<&String> = all.iter().copied().collect();
        distinct.len() == all.len() && all.iter().all(|name| valid_store_name(name))
    });
    block.height >= 0 && block.initial_version >= 0 && manifest && stores && infos && upgrade
}

fn upper_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    bytes
        .iter()
        .flat_map(|b| [DIGITS[usize::from(b >> 4)], DIGITS[usize::from(b & 15)]])
        .map(char::from)
        .collect()
}

fn crc32c(data: &[u8]) -> u32 {
    crc::Crc::<u32>::new(&crc::CRC_32_ISCSI).checksum(data)
}

fn frame(block: &Block) -> Vec<u8> {
    let mut out = Vec::new();
    write_frame(&mut out, &encode_block(block)).unwrap();
    out
}

/// Reads a file to its end: the blocks, and how the file ended.
fn read_file(path: &Path) -> (Vec<Block>, Result<(), ReadError>) {
    let mut reader = match FileReader::open(path) {
        Ok(reader) => reader,
        Err(e) => return (Vec::new(), Err(e)),
    };
    let mut blocks = Vec::new();
    loop {
        match reader.next_block() {
            Ok(Some(block)) => blocks.push(block),
            Ok(None) => return (blocks, Ok(())),
            Err(e) => return (blocks, Err(e)),
        }
    }
}

fn write_file(path: &Path, bytes: &[u8]) {
    if path.extension().is_some_and(|e| e == "zst") {
        std::fs::write(path, zstd::encode_all(bytes, 1).unwrap()).unwrap();
    } else {
        std::fs::write(path, bytes).unwrap();
    }
}

// --- the stream model -----------------------------------------------------

/// A recorded chain: the blocks from `base` on, and the store set before
/// each of them.
#[derive(Debug, Clone)]
struct Chain {
    blocks: Vec<Block>,
    sets: Vec<Vec<StoreDecl>>,
}

fn chain() -> impl Strategy<Value = Chain> {
    (
        1i64..5,
        proptest::sample::subsequence(NAMES[..7].to_vec(), 1..=4),
        proptest::collection::vec(
            (
                proptest::option::weighted(
                    0.3,
                    (
                        any::<prop::sample::Index>(),
                        any::<prop::sample::Index>(),
                        0u8..3,
                    ),
                ),
                proptest::collection::vec(op(), 0..3),
                any::<bool>(),
            ),
            1..9,
        ),
    )
        .prop_map(|(base, initial, steps)| {
            let mut set: BTreeSet<&str> = initial.into_iter().collect();
            let mut blocks = Vec::new();
            let mut sets = Vec::new();
            for (offset, (change, ops, extra_manifest)) in steps.into_iter().enumerate() {
                let decls: Vec<StoreDecl> = set
                    .iter()
                    .map(|name| StoreDecl {
                        name: (*name).to_owned(),
                        kind: StoreType::Iavl,
                    })
                    .collect();
                let upgrade = change.and_then(|(add, delete, what)| {
                    let absent: Vec<&str> = NAMES[..7]
                        .iter()
                        .copied()
                        .filter(|n| !set.contains(n))
                        .collect();
                    let present: Vec<&str> = set.iter().copied().collect();
                    let mut upgrade = Upgrade::default();
                    if what != 1 && !absent.is_empty() {
                        upgrade
                            .added
                            .push(absent[add.index(absent.len())].to_owned());
                    }
                    if what != 0 && present.len() > 1 {
                        upgrade
                            .deleted
                            .push(present[delete.index(present.len())].to_owned());
                    }
                    (!upgrade.added.is_empty() || !upgrade.deleted.is_empty()).then_some(upgrade)
                });
                let stores = set
                    .iter()
                    .next()
                    .map(|name| StoreOps {
                        name: (*name).to_owned(),
                        ops,
                    })
                    .into_iter()
                    .collect();
                if let Some(upgrade) = &upgrade {
                    for name in &upgrade.deleted {
                        set.remove(name.as_str());
                    }
                    for name in &upgrade.added {
                        set.insert(NAMES.iter().find(|n| *n == name).unwrap());
                    }
                }
                blocks.push(Block {
                    height: base + i64::try_from(offset).unwrap(),
                    manifest: extra_manifest.then(|| decls.clone()),
                    upgrade,
                    stores,
                    app_hash: vec![u8::try_from(offset).unwrap(); 32],
                    store_v1: true,
                    upgrade_at_load: true,
                    ..Block::default()
                });
                sets.push(decls);
            }
            Chain { blocks, sets }
        })
}

/// Cuts a chain of `count` blocks into files `(first, last)` (indexes):
/// each file starts after the start of the one before it and at or before
/// its end + 1, so files may overlap but leave no gap.
fn cut(count: usize, shape: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut files: Vec<(usize, usize)> = Vec::new();
    let mut shape = shape.iter();
    loop {
        let (len, overlap) = shape.next().copied().unwrap_or((count, 0));
        let start = match files.last() {
            None => 0,
            Some((first, last)) => (last + 1).saturating_sub(overlap).max(first + 1),
        };
        if start >= count {
            return files;
        }
        let end = (start + len - 1).min(count - 1);
        let end = files.last().map_or(end, |(_, last)| end.max(*last));
        files.push((start, end));
        if end == count - 1 {
            return files;
        }
    }
}

/// Writes the files of a bundle; the first block of each file carries the
/// store set before it, as the recorder writes it.
fn write_bundle(
    dir: &Path,
    chain: &Chain,
    files: &[(usize, usize)],
    compressed: &[bool],
    torn: &[bool],
) {
    std::fs::create_dir_all(dir).unwrap();
    for (index, (first, last)) in files.iter().enumerate() {
        let mut bytes = FILE_MAGIC.to_vec();
        for at in *first..=*last {
            let mut block = chain.blocks[at].clone();
            if at == *first {
                block.manifest = Some(chain.sets[at].clone());
            }
            bytes.extend(frame(&block));
        }
        if torn.get(index).copied().unwrap_or(false) {
            // A recorder that crashed while writing its next frame.
            let next = frame(&chain.blocks[*last]);
            bytes.extend(&next[..next.len() - 1]);
        }
        let name = format!("cs-{}.bin", chain.blocks[*first].height);
        if compressed.get(index).copied().unwrap_or(false) {
            write_file(&dir.join(format!("{name}.zst")), &bytes);
            // The uncompressed file not yet removed: it is not read.
            std::fs::write(dir.join(name), b"not a changeset file").unwrap();
        } else {
            write_file(&dir.join(name), &bytes);
        }
    }
}

fn collect(dir: &Path, from: i64) -> (Vec<Block>, Result<(), StreamError>) {
    let mut blocks = Vec::new();
    let result = stream(dir, from, |block| {
        blocks.push(block);
        Ok(())
    });
    (blocks, result)
}

// --- the applier model ----------------------------------------------------

const APP_STORES: [&str; 3] = ["acc", "bank", "staking"];

type Content = BTreeMap<String, BTreeMap<Vec<u8>, Vec<u8>>>;

/// Blocks recorded from a multi-store that takes the writes directly, with
/// the content after each block.
fn record(writes: &[Vec<(usize, Op)>]) -> (Vec<Block>, Vec<Content>) {
    let mut store = multistore::Store::new();
    for name in APP_STORES {
        store.mount_store(name, StoreKind::Iavl).unwrap();
    }
    store.load_latest_version().unwrap();
    let mut content: Content = APP_STORES
        .iter()
        .map(|name| ((*name).to_owned(), BTreeMap::new()))
        .collect();
    let mut blocks = Vec::new();
    let mut contents = Vec::new();
    for (index, block_writes) in writes.iter().enumerate() {
        let mut stores: BTreeMap<&str, Vec<Op>> = BTreeMap::new();
        for (at, op) in block_writes {
            let name = APP_STORES[*at];
            let kv = store.get_store_mut(name).unwrap();
            let model = content.get_mut(name).unwrap();
            match op {
                Op::Set(key, value) => {
                    kv.set(key.clone(), value.clone()).unwrap();
                    model.insert(key.clone(), value.clone());
                }
                Op::Delete(key) => {
                    kv.delete(key).unwrap();
                    model.remove(key);
                }
            }
            stores.entry(name).or_default().push(op.clone());
        }
        let id = store.commit().unwrap();
        blocks.push(Block {
            height: id.version,
            manifest: (index == 0).then(|| {
                APP_STORES
                    .iter()
                    .map(|name| StoreDecl {
                        name: (*name).to_owned(),
                        kind: StoreType::Iavl,
                    })
                    .collect()
            }),
            stores: stores
                .into_iter()
                .map(|(name, ops)| StoreOps {
                    name: name.to_owned(),
                    ops,
                })
                .collect(),
            app_hash: id.hash.to_vec(),
            store_v1: true,
            ..Block::default()
        });
        contents.push(content.clone());
    }
    (blocks, contents)
}

fn open(db: &Arc<dyn KvBackend>, options: Options) -> Applier {
    Applier::open(Arc::clone(db), StoreOptions::default(), options).unwrap()
}

fn applied_content(applier: &Applier) -> Content {
    APP_STORES
        .iter()
        .map(|name| {
            let entries = applier
                .store()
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

/// A write with a key no generated op uses (keys there are not empty).
fn app_op() -> impl Strategy<Value = (usize, Op)> {
    let key = || proptest::collection::vec(0u8..5, 1..=2);
    (
        0usize..3,
        prop_oneof![
            3 => (key(), proptest::collection::vec(any::<u8>(), 1..6)).prop_map(|(k, v)| Op::Set(k, v)),
            1 => key().prop_map(Op::Delete),
        ],
    )
}

fn hash32() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 32)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// A block survives its encoding. The encoding has one reading only:
    /// no strict prefix of it decodes, and no extension of it decodes.
    #[test]
    fn a_block_round_trips_and_its_bytes_have_one_reading(
        block in block(),
        cut in any::<prop::sample::Index>(),
        tail in proptest::collection::vec(any::<u8>(), 1..4),
    ) {
        let bytes = encode_block(&block);
        prop_assert_eq!(decode_block(&bytes).unwrap(), block);
        let prefix = &bytes[..cut.index(bytes.len())];
        prop_assert!(decode_block(prefix).is_err(), "a prefix of {} bytes decoded", prefix.len());
        prop_assert!(decode_block(&[bytes, tail].concat()).is_err());
    }

    /// Changed bytes never panic the decoder. What it accepts is well
    /// formed (valid names in strictly increasing order, an upgrade with
    /// distinct names, no negative height or version) and has `encode` as
    /// its normal form: the block encodes to bytes that are not longer and
    /// decode to the same block.
    #[test]
    fn what_decodes_is_well_formed_and_reencodes_to_itself(
        block in block(),
        edits in proptest::collection::vec(
            (any::<prop::sample::Index>(), any::<u8>(), 0u8..3),
            1..4,
        ),
    ) {
        let mut bytes = encode_block(&block);
        for (at, value, kind) in edits {
            let at = at.index(bytes.len());
            match kind {
                0 => bytes[at] = value,
                1 => bytes.insert(at, value),
                _ => {
                    bytes.remove(at);
                }
            }
            if bytes.is_empty() {
                break;
            }
        }
        if let Ok(decoded) = decode_block(&bytes) {
            prop_assert!(well_formed(&decoded), "accepted {:?}", decoded);
            let normal = encode_block(&decoded);
            prop_assert!(normal.len() <= bytes.len());
            prop_assert_eq!(decode_block(&normal).unwrap(), decoded);
        }
    }

    /// Numbers are read as Go's `binary.Uvarint` reads them: a value may
    /// have continuation bytes it does not need, up to 10 bytes in all;
    /// more bytes, or a value above the largest `int64`, is an error.
    #[test]
    fn numbers_are_read_as_go_uvarints(
        value in prop_oneof![
            any::<u64>(),
            0u64..300,
            (0u32..64).prop_map(|shift| 1u64 << shift),
            Just(i64::MAX.unsigned_abs()),
            Just(i64::MAX.unsigned_abs() + 1),
        ],
        padding in 0usize..11,
        tenth in 0u8..0x80,
    ) {
        let mut varint = Vec::new();
        let mut rest = value;
        while rest >= 0x80 {
            varint.push(u8::try_from(rest % 0x80).unwrap() | 0x80);
            rest /= 0x80;
        }
        varint.push(u8::try_from(rest).unwrap());
        for _ in 0..padding {
            *varint.last_mut().unwrap() |= 0x80;
            varint.push(0);
        }
        // A tenth byte above 1 holds bits past 64: an overflow in Go.
        let overflow = varint.len() == 10 && tenth > 1;
        if overflow {
            varint[9] = tenth;
        }
        // The height, then no flags, no stores and an empty app hash.
        let payload = [varint.clone(), vec![0, 0, 0]].concat();
        let result = decode_block(&payload);
        if varint.len() <= 10 && !overflow && i64::try_from(value).is_ok() {
            prop_assert_eq!(result.unwrap().height, i64::try_from(value).unwrap());
        } else {
            prop_assert!(result.is_err(), "{} in {} bytes decoded", value, varint.len());
        }
    }

    /// The decoder refuses what the encoder can write for a block that
    /// breaks a rule of the format: store names that are not in strictly
    /// increasing order (manifest, stores, store infos), an invalid name,
    /// and a name used twice in an upgrade.
    #[test]
    fn a_block_that_breaks_a_rule_does_not_decode(
        block in block(),
        rule in 0u8..5,
        pick in any::<prop::sample::Index>(),
        bad_name in prop_oneof![Just(String::new()), Just("a/b".to_owned()), Just("é".to_owned()), Just("x".repeat(65)), Just("a b".to_owned())],
    ) {
        let mut broken = block;
        let unsort = |names: &mut Vec<String>, pick: &prop::sample::Index| {
            if names.len() < 2 {
                // One name twice.
                let name = names.first().cloned().unwrap_or_else(|| "acc".to_owned());
                *names = vec![name.clone(), name];
            } else {
                let at = pick.index(names.len() - 1);
                if pick.index(2) == 0 {
                    names.swap(at, at + 1);
                } else {
                    names[at + 1] = names[at].clone();
                }
            }
        };
        match rule {
            0 => {
                let mut names: Vec<String> = broken.stores.iter().map(|s| s.name.clone()).collect();
                unsort(&mut names, &pick);
                broken.stores = names.into_iter().map(|name| StoreOps { name, ops: Vec::new() }).collect();
            }
            1 => {
                let mut names: Vec<String> =
                    broken.manifest.unwrap_or_default().iter().map(|d| d.name.clone()).collect();
                unsort(&mut names, &pick);
                broken.manifest =
                    Some(names.into_iter().map(|name| StoreDecl { name, kind: StoreType::Iavl }).collect());
            }
            2 => {
                let mut names: Vec<String> =
                    broken.store_infos.unwrap_or_default().iter().map(|i| i.name.clone()).collect();
                unsort(&mut names, &pick);
                broken.store_infos = Some(
                    names.into_iter().map(|name| StoreInfo { name, version: 1, hash: Vec::new() }).collect(),
                );
            }
            3 => {
                prop_assert!(!valid_store_name(&bad_name));
                broken.stores = vec![StoreOps { name: bad_name, ops: Vec::new() }];
            }
            _ => {
                let mut upgrade = broken.upgrade.unwrap_or_default();
                let used: Vec<String> = upgrade
                    .added
                    .iter()
                    .chain(&upgrade.deleted)
                    .chain(upgrade.renamed.iter().flat_map(|(old, new)| [old, new]))
                    .cloned()
                    .collect();
                let again = used.get(pick.index(used.len().max(1))).cloned().unwrap_or_else(|| "acc".to_owned());
                match pick.index(3) {
                    0 => upgrade.added.extend([again.clone(), again]),
                    1 => {
                        upgrade.added.push("zz".to_owned());
                        upgrade.deleted.push("zz".to_owned());
                    }
                    _ => upgrade.renamed.push((again.clone(), again)),
                }
                broken.upgrade = Some(upgrade);
            }
        }
        let result = decode_block(&encode_block(&broken));
        prop_assert!(result.is_err(), "rule {}: {:?}", rule, broken);
    }

    /// A frame is the payload length and its CRC-32C, little endian, then
    /// the payload. A file gives back its blocks, compressed or not. A
    /// file cut anywhere gives the complete frames before the cut and then
    /// reports a truncated last frame (or a clean end at a frame
    /// boundary). One changed payload byte is `Corrupt` in a frame that is
    /// not the last, and `Truncated` in the last frame.
    #[test]
    fn a_file_gives_its_blocks_and_reports_a_torn_or_damaged_frame(
        blocks in proptest::collection::vec(block(), 1..5),
        compressed in any::<bool>(),
        cut in any::<prop::sample::Index>(),
        damage in (any::<prop::sample::Index>(), any::<prop::sample::Index>(), 1u8..=255),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let frames: Vec<Vec<u8>> = blocks.iter().map(frame).collect();
        for (block, frame) in blocks.iter().zip(&frames) {
            let payload = encode_block(block);
            let mut expected = u32::try_from(payload.len()).unwrap().to_le_bytes().to_vec();
            expected.extend(crc32c(&payload).to_le_bytes());
            expected.extend(&payload);
            prop_assert_eq!(frame, &expected);
        }
        let whole = [FILE_MAGIC.to_vec(), frames.concat()].concat();
        let name = if compressed { "cs-1.bin.zst" } else { "cs-1.bin" };
        let path = dir.path().join(name);
        write_file(&path, &whole);
        let (read, end) = read_file(&path);
        prop_assert!(end.is_ok());
        prop_assert_eq!(&read, &blocks);

        // Cut after the magic.
        let keep = FILE_MAGIC.len() + cut.index(whole.len() - FILE_MAGIC.len());
        write_file(&path, &whole[..keep]);
        let mut complete = 0;
        let mut boundary = FILE_MAGIC.len();
        while complete < frames.len() && boundary + frames[complete].len() <= keep {
            boundary += frames[complete].len();
            complete += 1;
        }
        let (read, end) = read_file(&path);
        prop_assert_eq!(&read[..], &blocks[..complete]);
        if boundary == keep {
            prop_assert!(end.is_ok());
        } else {
            prop_assert!(matches!(end, Err(ReadError::Truncated)), "{:?}", end);
        }

        // One changed payload byte.
        let target = damage.0.index(frames.len());
        let payload_len = frames[target].len() - 8;
        if payload_len > 0 {
            let offset = FILE_MAGIC.len()
                + frames[..target].iter().map(Vec::len).sum::<usize>()
                + 8
                + damage.1.index(payload_len);
            let mut damaged = whole.clone();
            damaged[offset] ^= damage.2;
            write_file(&path, &damaged);
            let (read, end) = read_file(&path);
            prop_assert_eq!(&read[..], &blocks[..target]);
            if target + 1 == frames.len() {
                prop_assert!(matches!(end, Err(ReadError::Truncated)), "{:?}", end);
            } else {
                prop_assert!(matches!(end, Err(ReadError::Corrupt(_))), "{:?}", end);
            }
        }

        // Another magic.
        let mut other = whole;
        other[damage.1.index(FILE_MAGIC.len())] ^= damage.2;
        write_file(&path, &other);
        prop_assert!(matches!(read_file(&path).1, Err(ReadError::BadMagic(_))));
    }

    /// A stream over a bundle delivers each height once, in order, from
    /// the requested height, whatever the division into files: files that
    /// overlap after a recorder restart, compressed files, a file with a
    /// torn last frame. The first delivered block carries the store set
    /// before it (the manifests and upgrades of the blocks before it,
    /// applied in order). A start below the first recorded height, or a
    /// missing height, is a gap; a start past the last height is an error.
    #[test]
    fn a_stream_delivers_each_height_once_with_the_store_set_before_it(
        chain in chain(),
        shape in proptest::collection::vec((1usize..5, 0usize..3), 0..5),
        compressed in proptest::collection::vec(any::<bool>(), 5),
        torn in proptest::collection::vec(any::<bool>(), 5),
        from in any::<prop::sample::Index>(),
        missing in any::<prop::sample::Index>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let files = cut(chain.blocks.len(), &shape);
        let bundle = dir.path().join("bundle");
        write_bundle(&bundle, &chain, &files, &compressed, &torn);
        let base = chain.blocks[0].height;
        let last = chain.blocks.last().unwrap().height;

        // From the start, and from any height of the chain.
        let start = from.index(chain.blocks.len() + 1);
        let from_height = if start == chain.blocks.len() { 0 } else { chain.blocks[start].height };
        let first = if from_height == 0 { 0 } else { start };
        let (delivered, result) = collect(&bundle, from_height);
        prop_assert!(result.is_ok(), "{:?}", result);
        // A block is read from the first file that holds it, and the
        // first block of a file carries a manifest.
        let mut expected = chain.blocks[first..].to_vec();
        for (index, block) in expected.iter_mut().enumerate() {
            let at = first + index;
            let source = files.iter().find(|(start, end)| (*start..=*end).contains(&at)).unwrap();
            if index == 0 || source.0 == at {
                block.manifest = Some(chain.sets[at].clone());
            }
        }
        prop_assert_eq!(delivered, expected);

        // Past the end, and below the first recorded height.
        let (delivered, result) = collect(&bundle, last + 1);
        prop_assert!(delivered.is_empty());
        prop_assert!(matches!(result, Err(StreamError::NoBlock(h)) if h == last + 1), "{:?}", result);
        if base > 1 {
            let (delivered, result) = collect(&bundle, base - 1);
            prop_assert!(delivered.is_empty());
            prop_assert!(
                matches!(&result, Err(StreamError::Gap { need, found, .. }) if *need == base - 1 && *found == base),
                "{:?}", result
            );
        }

        // A bundle without one height (not the first): a gap there.
        if chain.blocks.len() > 2 {
            let gone = 1 + missing.index(chain.blocks.len() - 2);
            let gapped = dir.path().join("gapped");
            write_bundle(&gapped, &chain, &[(0, gone - 1), (gone + 1, chain.blocks.len() - 1)], &[], &[]);
            let (delivered, result) = collect(&gapped, 0);
            prop_assert_eq!(delivered.len(), gone);
            let (need, found) = (chain.blocks[gone].height, chain.blocks[gone + 1].height);
            prop_assert!(
                matches!(&result, Err(StreamError::Gap { need: n, found: f, .. }) if *n == need && *f == found),
                "{:?}", result
            );
        }
    }

    /// A row of `expected.tsv` survives its line. A reader gives the row
    /// of each height asked for in ascending order and `None` for a height
    /// the file does not have; it refuses to go back, a file whose heights
    /// do not increase, and a first line for another chain.
    #[test]
    fn expected_rows_round_trip_and_are_found_by_height(
        rows in proptest::collection::btree_map(
            0i64..60,
            (bytes(33), hash32(), bytes(33), bytes(33), bytes(33), any::<u64>()),
            1..8,
        ),
        asked in proptest::collection::btree_set(0i64..62, 1..10),
        crlf in any::<bool>(),
        swap in any::<prop::sample::Index>(),
    ) {
        let rows: Vec<Row> = rows
            .into_iter()
            .map(|(height, (app_hash, next_header_hash, last_results_hash, validators_hash, next_validators_hash, app_version))| Row {
                height,
                app_hash,
                next_header_hash,
                last_results_hash,
                validators_hash,
                next_validators_hash,
                app_version,
            })
            .collect();
        let eol = if crlf { "\r\n" } else { "\n" };
        for row in &rows {
            let line = row.to_line();
            let hex = upper_hex;
            let columns = [
                row.height.to_string(),
                hex(&row.app_hash),
                hex(&row.next_header_hash),
                hex(&row.last_results_hash),
                hex(&row.validators_hash),
                hex(&row.next_validators_hash),
                row.app_version.to_string(),
            ];
            prop_assert_eq!(&line, &columns.join("\t"));
            prop_assert_eq!(&Row::parse(&line).unwrap(), row);
            let with_eol = format!("{line}{eol}");
            prop_assert_eq!(&Row::parse(&with_eol).unwrap(), row);
            let with_column = format!("{line}\t");
            prop_assert!(Row::parse(&with_column).is_err());
        }
        let file = |rows: &[Row]| {
            let mut text = header_line("verify", "celestia", "trusted=1") + eol;
            for row in rows {
                text += &(row.to_line() + eol);
            }
            Box::new(std::io::Cursor::new(text.into_bytes()))
        };
        let mut reader = Reader::from_reader(file(&rows), "celestia").unwrap();
        let mut previous = None;
        for height in &asked {
            let expected = rows.iter().find(|row| row.height == *height);
            prop_assert_eq!(reader.row(*height).unwrap(), expected);
            prop_assert_eq!(reader.app_hash(*height).unwrap(), expected.map(|row| row.app_hash.clone()));
            if let Some(previous) = previous {
                prop_assert!(matches!(reader.row(previous), Err(ExpectedError::Backwards(..))));
            }
            previous = Some(*height - 1);
        }
        prop_assert!(Reader::from_reader(file(&rows), "celestia-2").is_err());
        prop_assert!(Reader::from_reader(file(&rows), "celesti").is_err());

        // Two rows out of order: an error when the reader reaches them.
        if rows.len() > 1 {
            let at = swap.index(rows.len() - 1);
            let mut unordered = rows.clone();
            unordered.swap(at, at + 1);
            let mut reader = Reader::from_reader(file(&unordered), "celestia").unwrap();
            prop_assert!(matches!(reader.row(i64::MAX), Err(ExpectedError::Order(..))));
        }
    }

    /// The applier replays recorded blocks to the state of the recorder:
    /// the same commit ID at each height and the same content, also when
    /// it is closed and opened again between blocks. A block is refused,
    /// and does not reach the database, when the trusted hash differs,
    /// when the recorded hash differs, when a write was added, when the
    /// height is not the next one, or when no trusted hash is given.
    #[test]
    fn the_applier_replays_blocks_and_refuses_what_does_not_match(
        writes in proptest::collection::vec(proptest::collection::vec(app_op(), 0..8), 1..5),
        reopen in proptest::collection::vec(any::<bool>(), 5),
        refusal in 0u8..5,
        at in any::<prop::sample::Index>(),
        flip in (any::<prop::sample::Index>(), 1u8..=255),
    ) {
        let (blocks, contents) = record(&writes);
        let db: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let refused_at = at.index(blocks.len());
        let mut applier = open(&db, Options::default());
        for (index, block) in blocks.iter().enumerate() {
            if reopen[index] {
                drop(applier);
                applier = open(&db, Options::default());
            }
            prop_assert_eq!(applier.latest(), i64::try_from(index).unwrap());

            if index == refused_at {
                let mut changed = block.clone();
                let mut trusted = Some(block.app_hash.clone());
                let position = flip.0.index(32);
                match refusal {
                    0 => trusted.as_mut().unwrap()[position] ^= flip.1,
                    1 => changed.app_hash[position] ^= flip.1,
                    2 => {
                        let extra = StoreOps { name: "acc".to_owned(), ops: Vec::new() };
                        if changed.stores.first().is_none_or(|s| s.name != "acc") {
                            changed.stores.insert(0, extra);
                        }
                        changed.stores[0].ops.push(Op::Set(vec![0xee, flip.1], vec![1]));
                    }
                    3 => changed.height += if flip.1 % 2 == 0 { 1 } else { -1 },
                    _ => trusted = None,
                }
                let result = applier.apply(&changed, trusted.as_deref());
                match refusal {
                    0 => prop_assert!(
                        matches!(&result, Err(ApplyError::Mismatch { source: "trusted header", computed, .. }) if *computed == block.app_hash),
                        "{:?}", result
                    ),
                    1 => prop_assert!(
                        matches!(&result, Err(ApplyError::Mismatch { want, .. }) if *want == changed.app_hash),
                        "{:?}", result
                    ),
                    2 => prop_assert!(matches!(result, Err(ApplyError::Mismatch { .. })), "{:?}", result),
                    3 => prop_assert!(matches!(result, Err(ApplyError::Invalid(_))), "{:?}", result),
                    _ => prop_assert!(matches!(result, Err(ApplyError::NoTrustedHash(h)) if h == block.height), "{:?}", result),
                }
                // The failed block is not in the database.
                drop(applier);
                applier = open(&db, Options::default());
                prop_assert_eq!(applier.latest(), i64::try_from(index).unwrap());
                let before = index.checked_sub(1).map(|i| blocks[i].app_hash.clone());
                prop_assert_eq!(applier.latest_app_hash().unwrap(), before);
            }

            let id = applier.apply(block, Some(&block.app_hash)).unwrap();
            prop_assert_eq!((id.version, id.hash.to_vec()), (block.height, block.app_hash.clone()));
            prop_assert_eq!(&applied_content(&applier), &contents[index]);
            prop_assert_eq!(applier.latest_app_hash().unwrap(), Some(block.app_hash.clone()));
        }
        // Without a trusted hash only the unverified mode replays, and it
        // still checks the recorded hash.
        let unverified_db: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let mut unverified = open(&unverified_db, Options { allow_unverified: true });
        for block in &blocks {
            unverified.apply(block, None).unwrap();
        }
        let mut mislabelled = blocks[0].clone();
        mislabelled.app_hash[flip.0.index(32)] ^= flip.1;
        let mut other = open(&(Arc::new(MemBackend::new()) as Arc<dyn KvBackend>), Options { allow_unverified: true });
        let result = other.apply(&mislabelled, None);
        prop_assert!(matches!(result, Err(ApplyError::Mismatch { source: "recorded", .. })), "{:?}", result);
        prop_assert_eq!(unverified.stats().recorded_only, blocks.len() as u64);
        prop_assert_eq!(unverified.stats().verified, 0);
        prop_assert_eq!(&applied_content(&unverified), contents.last().unwrap());
    }
}
