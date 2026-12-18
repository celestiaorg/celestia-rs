//! State sync bookkeeping of what peers advertise and send: the snapshot
//! pool (`SnapshotsResponse` from peers) and the chunk queue
//! (`ChunkResponse`). `p2p_msgs` covers the decoding of these messages and
//! `snapshot_restore` the chunk contents; this target covers the two
//! structures between them, against a simple model.
//!
//! Input: `[chunks, operations...]`, each operation `[op, arguments...]`
//! (see [`run`]).
//!
//! Checked beyond "does not panic":
//! - the pool ranks snapshots by height, format, then peer count, lists a
//!   snapshot only while a peer that is not rejected offers it, and never
//!   lists a rejected snapshot, format or a rejected peer's offer again;
//! - the queue accepts a chunk only for its snapshot and only once, hands
//!   out every index once, and returns chunks in index order with the bytes
//!   and the sender of the chunk that was accepted for that index.
#![no_main]

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use libfuzzer_sys::fuzz_target;
use statesync::chunks::{Chunk, ChunkError, ChunkQueue};
use statesync::snapshots::{PeerHandle, PeerRef, Snapshot, SnapshotPool};

const PEERS: [&str; 3] = ["peer-a", "peer-b", "peer-c"];
const OPS_MAX: usize = 64;
const HEIGHT: u64 = 7;
const FORMAT: u32 = 3;

#[derive(Debug)]
struct Peer(&'static str);

impl PeerHandle for Peer {
    fn id(&self) -> String {
        self.0.to_owned()
    }
    fn send(&self, _: u8, _: Vec<u8>) -> bool {
        true
    }
}

fn scratch_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        std::env::temp_dir().join(format!("fuzz-statesync-queue-{}", std::process::id()))
    })
}

/// A few distinct snapshots.
fn snapshot(choice: u8) -> Snapshot {
    Snapshot {
        height: u64::from(choice % 3) + 5,
        format: [2, 3, 9][usize::from(choice / 3) % 3],
        chunks: 1 + u32::from(choice / 9) % 2,
        hash: vec![choice / 18 % 2],
        ..Snapshot::default()
    }
}

struct Script<'a>(&'a [u8]);

impl<'a> Script<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (&first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(first)
    }
    fn take(&mut self, len: usize) -> &'a [u8] {
        let (bytes, rest) = self.0.split_at(len.min(self.0.len()));
        self.0 = rest;
        bytes
    }
}

/// What the pool should hold.
#[derive(Default)]
struct PoolModel {
    /// Snapshot choice to the peers that offer it.
    offers: BTreeMap<u8, BTreeSet<&'static str>>,
    rejected_snapshots: BTreeSet<[u8; 32]>,
    rejected_formats: BTreeSet<u32>,
    rejected_peers: BTreeSet<&'static str>,
}

fn check_pool(pool: &SnapshotPool, model: &PoolModel) {
    let ranked = pool.ranked();
    assert_eq!(pool.best(), ranked.first().cloned());
    let mut listed = BTreeSet::new();
    for pair in ranked.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let peers = |s: &Snapshot| pool.get_peers(s).len();
        assert!(
            (a.height, a.format, peers(a)) >= (b.height, b.format, peers(b)),
            "snapshots are not ranked by height, format and peers"
        );
    }
    for snapshot in &ranked {
        let key = snapshot.key();
        assert!(listed.insert(key), "a snapshot is listed twice");
        assert!(
            !model.rejected_snapshots.contains(&key),
            "a rejected snapshot is listed"
        );
        assert!(!model.rejected_formats.contains(&snapshot.format));
        let peers: BTreeSet<String> = pool.get_peers(snapshot).iter().map(|p| p.id()).collect();
        assert!(!peers.is_empty(), "a snapshot without a peer is listed");
        let offered: BTreeSet<String> = model
            .offers
            .iter()
            .filter(|(choice, _)| crate::snapshot(**choice).key() == key)
            .flat_map(|(_, peers)| peers.iter().map(|p| (*p).to_owned()))
            .collect();
        assert_eq!(
            peers, offered,
            "the peers of a snapshot differ from the offers"
        );
    }
}

fn run(data: &[u8]) -> Option<()> {
    let mut script = Script(data);
    let chunks = 1 + u32::from(script.byte()? % 6);
    let peers: Vec<PeerRef> = PEERS
        .iter()
        .map(|id| Arc::new(Peer(id)) as PeerRef)
        .collect();
    let pool = SnapshotPool::new();
    let mut pool_model = PoolModel::default();

    let syncing = Snapshot {
        height: HEIGHT,
        format: FORMAT,
        chunks,
        hash: vec![1],
        ..Snapshot::default()
    };
    let queue = ChunkQueue::new(&syncing, scratch_dir()).expect("queue");
    // Index to the accepted bytes and sender; the indexes still to hand
    // out and to return.
    let mut files: BTreeMap<u32, (Vec<u8>, &'static str)> = BTreeMap::new();
    let mut to_allocate: BTreeSet<u32> = (0..chunks).collect();
    let mut to_return: BTreeSet<u32> = (0..chunks).collect();

    for _ in 0..OPS_MAX {
        let op = script.byte()?;
        match op % 12 {
            // A peer offers a snapshot.
            0 | 1 => {
                let peer = usize::from(script.byte()?) % PEERS.len();
                let choice = script.byte()? % 36;
                let offered = snapshot(choice);
                let key = offered.key();
                let added = pool.add(&peers[peer], offered.clone());
                let refused = pool_model.rejected_snapshots.contains(&key)
                    || pool_model.rejected_formats.contains(&offered.format)
                    || pool_model.rejected_peers.contains(PEERS[peer]);
                if refused {
                    assert!(!added, "the pool took a rejected offer");
                } else {
                    // A peer may offer a limited number of snapshots.
                    let was_new = !pool_model.offers.contains_key(&choice);
                    let listed = pool
                        .get_peers(&offered)
                        .iter()
                        .any(|p| p.id() == PEERS[peer]);
                    if listed {
                        pool_model
                            .offers
                            .entry(choice)
                            .or_default()
                            .insert(PEERS[peer]);
                    }
                    assert!(!added || (was_new && listed));
                }
            }
            2 => {
                let choice = script.byte()? % 36;
                let rejected = snapshot(choice);
                pool.reject(&rejected);
                pool_model.rejected_snapshots.insert(rejected.key());
                pool_model.offers.remove(&choice);
            }
            3 => {
                let format = [2, 3, 9][usize::from(script.byte()?) % 3];
                pool.reject_format(format);
                pool_model.rejected_formats.insert(format);
                pool_model
                    .offers
                    .retain(|choice, _| snapshot(*choice).format != format);
            }
            4 => {
                let peer = PEERS[usize::from(script.byte()?) % PEERS.len()];
                if script.byte()? & 1 == 0 {
                    pool.reject_peer(peer);
                    pool_model.rejected_peers.insert(peer);
                } else {
                    pool.remove_peer(peer);
                }
                for offers in pool_model.offers.values_mut() {
                    offers.remove(peer);
                }
                pool_model.offers.retain(|_, offers| !offers.is_empty());
            }
            // A peer sends a chunk.
            5..=7 => {
                let sender = PEERS[usize::from(script.byte()?) % PEERS.len()];
                let flaw = script.byte()?;
                let index = u32::from(script.byte()?) % (chunks + 1);
                let len = usize::from(script.byte()?) % 9;
                let chunk = Chunk {
                    height: HEIGHT + u64::from(flaw & 3 == 3),
                    format: FORMAT + u32::from(flaw & 12 == 12),
                    index,
                    chunk: script.take(len).to_vec(),
                    sender: sender.to_owned(),
                };
                let valid = chunk.height == HEIGHT
                    && chunk.format == FORMAT
                    && index < chunks
                    && !chunk.chunk.is_empty();
                match queue.add(&chunk) {
                    Ok(true) => {
                        assert!(valid, "accepted a bad chunk");
                        assert!(!files.contains_key(&index), "accepted a bad chunk");
                        files.insert(index, (chunk.chunk, sender));
                    }
                    Ok(false) => {
                        assert!(valid);
                        assert!(files.contains_key(&index));
                    }
                    Err(_) => assert!(!valid, "refused a good chunk"),
                }
            }
            8 => match queue.allocate() {
                Ok(index) => {
                    assert_eq!(
                        Some(index),
                        to_allocate.pop_first(),
                        "allocated out of order"
                    );
                }
                Err(e) => {
                    assert_eq!(e, ChunkError::Done);
                    assert!(to_allocate.is_empty());
                }
            },
            // The next chunk, when it is there (`next` waits otherwise).
            9 => {
                let Some(&index) = to_return.first() else {
                    assert_eq!(queue.next(), Err(ChunkError::Done));
                    continue;
                };
                if let Some((bytes, sender)) = files.get(&index) {
                    let chunk = queue.next().expect("the next chunk is queued");
                    assert_eq!(chunk.index, index, "chunks returned out of order");
                    assert_eq!(&chunk.chunk, bytes, "another chunk's bytes");
                    assert_eq!(chunk.sender, *sender, "another chunk's sender");
                    assert_eq!((chunk.height, chunk.format), (HEIGHT, FORMAT));
                    to_return.remove(&index);
                }
            }
            // The app asks for a chunk again, with or without a refetch.
            10 => {
                let index = u32::from(script.byte()?) % (chunks + 1);
                if script.byte()? & 1 == 0 {
                    queue.discard(index).expect("discard");
                    if files.remove(&index).is_some() {
                        to_return.insert(index);
                        to_allocate.insert(index);
                    }
                } else {
                    queue.retry(index);
                    if index < chunks {
                        to_return.insert(index);
                    }
                }
            }
            // The app rejects a sender.
            _ => {
                let sender = PEERS[usize::from(script.byte()?) % PEERS.len()];
                queue.discard_sender(sender).expect("discard sender");
                let discarded: Vec<u32> = files
                    .iter()
                    .filter(|(index, (_, s))| *s == sender && to_return.contains(index))
                    .map(|(index, _)| *index)
                    .collect();
                for index in discarded {
                    files.remove(&index);
                    to_allocate.insert(index);
                }
            }
        }
        check_pool(&pool, &pool_model);
        assert_eq!(queue.size(), chunks);
        for index in 0..=chunks {
            assert_eq!(
                queue.has(index),
                files.contains_key(&index),
                "chunk {index}"
            );
        }
    }
    Some(())
}

fuzz_target!(|data: &[u8]| {
    let _ = run(data);
});
