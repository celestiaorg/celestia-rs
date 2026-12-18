//! Syncer behavior (ports of celestia-core `statesync/syncer_test.go`):
//! snapshot selection and rejection, offer / apply result codes, chunk
//! refetching, sender rejection, retries and app verification.
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use celestia_core_proto::tendermint::abci;
use celestia_core_proto::tendermint::statesync as pbss;
use ctypes::Commit;
use statesync::chunks::ChunkQueue;
use statesync::messages::{CHUNK_CHANNEL, Msg};
use statesync::syncer::{Config, SyncError, Syncer};
use statesync::{AppConn, PeerHandle, PeerRef, Snapshot, State, StateProvider};

use abci::response_apply_snapshot_chunk::Result as ApplyR;
use abci::response_offer_snapshot::Result as OfferR;

#[derive(Default)]
struct Script {
    offers: VecDeque<i32>,
    applies: VecDeque<abci::ResponseApplySnapshotChunk>,
    info: Option<abci::ResponseInfo>,
    offered: Vec<(u64, u32, Vec<u8>, u64)>,
    applied: Vec<(u32, Vec<u8>, String)>,
    /// The app connection fails this call ("offer", "apply" or "info").
    fail_call: Option<&'static str>,
}

#[derive(Default)]
struct ScriptConn(Mutex<Script>);

impl AppConn for ScriptConn {
    fn list_snapshots(&self) -> Result<abci::ResponseListSnapshots, String> {
        Ok(abci::ResponseListSnapshots::default())
    }
    fn load_snapshot_chunk(
        &self,
        _: abci::RequestLoadSnapshotChunk,
    ) -> Result<abci::ResponseLoadSnapshotChunk, String> {
        Ok(abci::ResponseLoadSnapshotChunk::default())
    }
    fn offer_snapshot(
        &self,
        req: abci::RequestOfferSnapshot,
    ) -> Result<abci::ResponseOfferSnapshot, String> {
        let mut s = self.0.lock().unwrap();
        if s.fail_call == Some("offer") {
            return Err("app connection lost".into());
        }
        let snap = req.snapshot.unwrap();
        s.offered
            .push((snap.height, snap.format, req.app_hash, req.app_version));
        let result = s.offers.pop_front().expect("unexpected offer");
        Ok(abci::ResponseOfferSnapshot { result })
    }
    fn apply_snapshot_chunk(
        &self,
        req: abci::RequestApplySnapshotChunk,
    ) -> Result<abci::ResponseApplySnapshotChunk, String> {
        let mut s = self.0.lock().unwrap();
        if s.fail_call == Some("apply") {
            return Err("app connection lost".into());
        }
        s.applied.push((req.index, req.chunk, req.sender));
        Ok(s.applies.pop_front().expect("unexpected apply"))
    }
    fn info(&self, _: abci::RequestInfo) -> Result<abci::ResponseInfo, String> {
        if self.0.lock().unwrap().fail_call == Some("info") {
            return Err("app connection lost".into());
        }
        Ok(self.0.lock().unwrap().info.clone().unwrap())
    }
}

struct MockState {
    fail: Option<light::Error>,
    min_height: u64,
}

fn app_hash_for(h: u64) -> Vec<u8> {
    h.to_be_bytes().repeat(4)
}

impl StateProvider for MockState {
    fn minimum_snapshot_height(&self) -> u64 {
        self.min_height
    }
    fn app_hash(&self, height: u64) -> light::Result<Vec<u8>> {
        if let Some(e) = &self.fail {
            return Err(e.clone());
        }
        Ok(app_hash_for(height))
    }
    fn commit(&self, height: u64) -> light::Result<Commit> {
        Ok(Commit {
            height: i64::try_from(height).unwrap(),
            ..Commit::default()
        })
    }
    fn state(&self, height: u64) -> light::Result<State> {
        let mut s = statesync::empty_state("c", ctypes::Consensus { block: 11, app: 10 }, 1);
        s.last_block_height = i64::try_from(height).unwrap();
        s.app_hash = app_hash_for(height);
        s.consensus_params.version.app = 10;
        Ok(s)
    }
}

/// A peer that forwards chunk requests to a responder.
struct ReqPeer {
    id: String,
    tx: Mutex<mpsc::SyncSender<(String, pbss::ChunkRequest)>>,
}

impl PeerHandle for ReqPeer {
    fn id(&self) -> String {
        self.id.clone()
    }
    fn send(&self, ch: u8, msg: Vec<u8>) -> bool {
        if ch == CHUNK_CHANNEL
            && let Ok(Msg::ChunkRequest(r)) = Msg::decode(&msg)
        {
            let _ = self.tx.lock().unwrap().send((self.id.clone(), r));
        }
        true
    }
}

fn chunk_body(h: u64, f: u32, i: u32) -> Vec<u8> {
    [
        h.to_be_bytes().as_slice(),
        &f.to_be_bytes(),
        &i.to_be_bytes(),
    ]
    .concat()
}

struct Harness {
    syncer: Arc<Syncer>,
    conn: Arc<ScriptConn>,
    peers: Vec<PeerRef>,
    dir: tempfile::TempDir,
}

fn harness(peer_ids: &[&str], fail: Option<light::Error>) -> Harness {
    harness_answering(peer_ids, fail, u32::MAX, 0)
}

/// A harness whose peers only answer chunk requests below `answer_below`.
fn harness_answering(
    peer_ids: &[&str],
    fail: Option<light::Error>,
    answer_below: u32,
    min_height: u64,
) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let conn = Arc::new(ScriptConn::default());
    let cfg = Config {
        temp_dir: dir.path().to_path_buf(),
        chunk_request_timeout: Duration::from_millis(300),
        chunk_fetchers: 2,
        chunk_timeout: Duration::from_secs(5),
        ..Config::default()
    };
    let syncer = Arc::new(Syncer::new(
        cfg,
        Arc::clone(&conn) as Arc<dyn AppConn>,
        Arc::new(MockState { fail, min_height }),
    ));
    // The answering thread drains the queue; a full queue holds back the
    // syncer's next request.
    let (tx, rx) = mpsc::sync_channel::<(String, pbss::ChunkRequest)>(64);
    let peers: Vec<PeerRef> = peer_ids
        .iter()
        .map(|id| {
            Arc::new(ReqPeer {
                id: (*id).to_owned(),
                tx: Mutex::new(tx.clone()),
            }) as PeerRef
        })
        .collect();
    let s2 = Arc::clone(&syncer);
    std::thread::spawn(move || {
        while let Ok((peer, r)) = rx.recv() {
            if r.index >= answer_below {
                continue;
            }
            let _ = s2.add_chunk(&statesync::chunks::Chunk {
                height: r.height,
                format: r.format,
                index: r.index,
                chunk: chunk_body(r.height, r.format, r.index),
                sender: peer,
            });
        }
    });
    Harness {
        syncer,
        conn,
        peers,
        dir,
    }
}

fn snap(height: u64, format: u32, chunks: u32) -> Snapshot {
    Snapshot {
        height,
        format,
        chunks,
        hash: vec![1, 2, 3],
        metadata: vec![],
        ..Snapshot::default()
    }
}

fn accept() -> abci::ResponseApplySnapshotChunk {
    abci::ResponseApplySnapshotChunk {
        result: ApplyR::Accept as i32,
        ..Default::default()
    }
}

fn info(h: u64) -> abci::ResponseInfo {
    abci::ResponseInfo {
        app_version: 10,
        last_block_height: i64::try_from(h).unwrap(),
        last_block_app_hash: app_hash_for(h),
        timeout_info: Some(app::timeout_info()),
        ..Default::default()
    }
}

/// `TestSyncer_SyncAny`: format and snapshot rejection, chunk retry with
/// refetch, retry-snapshot, then a successful restore.
#[test]
fn sync_any_full_flow() {
    let h = harness(&["aa", "bb"], None);
    // s(2,2) best, then s(2,1), then s(1,1)
    assert!(h.syncer.add_snapshot(&h.peers[0], snap(1, 1, 3)));
    assert!(!h.syncer.add_snapshot(&h.peers[1], snap(1, 1, 3)));
    assert!(h.syncer.add_snapshot(&h.peers[0], snap(2, 2, 3)));
    assert!(h.syncer.add_snapshot(&h.peers[1], snap(2, 1, 3)));
    {
        let mut s = h.conn.0.lock().unwrap();
        s.offers = [
            OfferR::RejectFormat as i32,
            OfferR::Reject as i32,
            OfferR::Accept as i32,
            OfferR::Accept as i32,
        ]
        .into();
        s.applies = [
            accept(),
            // chunk 1: retry and refetch it
            abci::ResponseApplySnapshotChunk {
                result: ApplyR::Retry as i32,
                refetch_chunks: vec![1],
                ..Default::default()
            },
            accept(),
            // chunk 2: retry the whole snapshot
            abci::ResponseApplySnapshotChunk {
                result: ApplyR::RetrySnapshot as i32,
                ..Default::default()
            },
            accept(),
            accept(),
            accept(),
        ]
        .into();
        s.info = Some(info(1));
    }
    let (state, commit) = h.syncer.sync_any(Duration::ZERO, &|| {}).unwrap();
    assert_eq!(state.last_block_height, 1);
    assert_eq!(commit.height, 1);
    assert_eq!(
        state.timeouts.commit,
        ctypes::time::duration_from_proto(app::timeout_info().timeout_commit.as_ref()).unwrap()
    );
    let s = h.conn.0.lock().unwrap();
    let offered: Vec<(u64, u32)> = s.offered.iter().map(|o| (o.0, o.1)).collect();
    // after RetrySnapshot the same snapshot is offered again
    assert_eq!(offered, vec![(2, 2), (2, 1), (1, 1), (1, 1)]);
    assert!(
        s.offered
            .iter()
            .all(|o| o.2 == app_hash_for(o.0) && o.3 == 10)
    );
    let applied: Vec<u32> = s.applied.iter().map(|a| a.0).collect();
    assert_eq!(applied, vec![0, 1, 1, 2, 0, 1, 2]);
    assert!(s.applied.iter().all(|a| a.1 == chunk_body(1, 1, a.0)));
    assert!(s.applied.iter().all(|a| a.2 == "aa" || a.2 == "bb"));
}

#[test]
fn sync_any_no_snapshots() {
    let h = harness(&["aa"], None);
    assert_eq!(
        h.syncer.sync_any(Duration::ZERO, &|| {}).err(),
        Some(SyncError::NoSnapshots)
    );
}

#[test]
fn discovery_retries_after_only_pre_anchor_offers() {
    // Heights from mainnet operator run 4A.
    let anchor = 16_214_000;
    let recent = 16_216_500;
    let h = harness_answering(&["aa"], None, u32::MAX, anchor);
    let peer = &h.peers[0];
    // Filling the per-peer quota with stale offers must not hide a later one.
    for i in 0..statesync::messages::RECENT_SNAPSHOTS {
        let height = 11_643_500 + u64::try_from(i).unwrap();
        assert!(!h.syncer.add_snapshot(peer, snap(height, 1, 1)));
    }
    assert_eq!(
        h.syncer.sync_any(Duration::ZERO, &|| {}).err(),
        Some(SyncError::NoSnapshots)
    );
    {
        let mut s = h.conn.0.lock().unwrap();
        s.offers = [OfferR::Accept as i32].into();
        s.applies = [accept()].into();
        s.info = Some(info(recent));
    }
    let (state, commit) = h
        .syncer
        .sync_any(statesync::syncer::MINIMUM_DISCOVERY_TIME, &|| {
            // On the next request this same peer supplies the newest snapshot
            // first, followed by the snapshot exactly at the trusted height.
            assert!(h.syncer.add_snapshot(peer, snap(recent, 1, 1)));
            assert!(h.syncer.add_snapshot(peer, snap(anchor, 1, 1)));
        })
        .unwrap();
    let expected = i64::try_from(recent).unwrap();
    assert_eq!(
        (state.last_block_height, commit.height),
        (expected, expected)
    );
    assert_eq!(h.conn.0.lock().unwrap().offered.len(), 1);
}

/// `TestSyncer_SyncAny_abort` / `_reject_sender` / `_abciError` and the
/// offer result table of `TestSyncer_offerSnapshot`.
#[test]
fn offer_results() {
    let cases = [
        (OfferR::Abort as i32, Err(SyncError::Abort)),
        (
            7,
            Err(SyncError::Msg(
                "snapshot restoration failed: unknown ResponseOfferSnapshot result 7".into(),
            )),
        ),
        (
            OfferR::Unknown as i32,
            Err(SyncError::Msg(
                "snapshot restoration failed: unknown ResponseOfferSnapshot result UNKNOWN".into(),
            )),
        ),
    ];
    for (result, want) in cases {
        let h = harness(&["aa"], None);
        h.syncer.add_snapshot(&h.peers[0], snap(1, 1, 1));
        h.conn.0.lock().unwrap().offers = [result].into();
        assert_eq!(
            h.syncer.sync_any(Duration::ZERO, &|| {}).map(|_| ()),
            want,
            "{result}"
        );
    }
    // reject sender: every peer of the snapshot is blacklisted, then none left
    let h = harness(&["aa", "bb", "cc"], None);
    h.syncer.add_snapshot(&h.peers[0], snap(2, 1, 1));
    h.syncer.add_snapshot(&h.peers[1], snap(2, 1, 1));
    h.syncer.add_snapshot(&h.peers[2], snap(1, 1, 1));
    h.conn.0.lock().unwrap().offers = [OfferR::RejectSender as i32, OfferR::Abort as i32].into();
    assert_eq!(
        h.syncer.sync_any(Duration::ZERO, &|| {}).err(),
        Some(SyncError::Abort)
    );
    let offered: Vec<u64> = h
        .conn
        .0
        .lock()
        .unwrap()
        .offered
        .iter()
        .map(|o| o.0)
        .collect();
    assert_eq!(offered, vec![2, 1]);
    assert!(!h.syncer.add_snapshot(&h.peers[0], snap(3, 1, 1)));
    assert!(h.syncer.add_snapshot(&h.peers[2], snap(3, 1, 1)));
}

/// `TestSyncer_applyChunks_Results` and `_RejectSenders`.
#[test]
fn apply_results() {
    let cases: [(i32, Option<SyncError>); 4] = [
        (ApplyR::Abort as i32, Some(SyncError::Abort)),
        (
            ApplyR::RejectSnapshot as i32,
            None, // rejected, then no more snapshots
        ),
        (
            ApplyR::Unknown as i32,
            Some(SyncError::Msg(
                "snapshot restoration failed: unknown ResponseApplySnapshotChunk result UNKNOWN"
                    .into(),
            )),
        ),
        (
            9,
            Some(SyncError::Msg(
                "snapshot restoration failed: unknown ResponseApplySnapshotChunk result 9".into(),
            )),
        ),
    ];
    for (result, want) in cases {
        let h = harness(&["aa"], None);
        h.syncer.add_snapshot(&h.peers[0], snap(1, 1, 2));
        {
            let mut s = h.conn.0.lock().unwrap();
            s.offers = [OfferR::Accept as i32].into();
            s.applies = [abci::ResponseApplySnapshotChunk {
                result,
                ..Default::default()
            }]
            .into();
        }
        let got = h.syncer.sync_any(Duration::ZERO, &|| {}).err();
        assert_eq!(
            got,
            Some(want.unwrap_or(SyncError::NoSnapshots)),
            "{result}"
        );
    }
}

/// Rejected senders: their unreturned chunks are discarded and refetched
/// from other peers, the peer is blacklisted and the callback fires.
#[test]
fn reject_senders() {
    let h = harness_answering(&["aa"], None, 1, 0);
    let rejected = Arc::new(Mutex::new(Vec::new()));
    let r2 = Arc::clone(&rejected);
    let running = Arc::downgrade(&h.syncer);
    h.syncer.set_on_peer_rejected(Arc::new(move |p: &str| {
        let late = statesync::chunks::Chunk {
            height: 1,
            format: 1,
            index: 1,
            chunk: vec![1],
            sender: p.to_owned(),
        };
        assert!(!running.upgrade().unwrap().add_chunk(&late).unwrap());
        r2.lock().unwrap().push(p.to_owned());
    }));
    h.syncer.add_snapshot(&h.peers[0], snap(1, 1, 2));
    {
        let mut s = h.conn.0.lock().unwrap();
        s.offers = [OfferR::Accept as i32].into();
        s.applies = [
            abci::ResponseApplySnapshotChunk {
                result: ApplyR::Accept as i32,
                reject_senders: vec![String::new(), "aa".into()],
                ..Default::default()
            },
            // no peer left for chunk 1: the chunk never arrives
        ]
        .into();
    }
    let dir = tempfile::tempdir().unwrap();
    let q = Arc::new(
        ChunkQueue::new(&snap(1, 1, 2), dir.path())
            .unwrap()
            .with_chunk_timeout(Duration::from_secs(1)),
    );
    let mut s = snap(1, 1, 2);
    let res = h.syncer.sync(&mut s, &q);
    assert_eq!(res.err(), Some(SyncError::Timeout));
    assert_eq!(*rejected.lock().unwrap(), vec!["aa".to_owned()]);
    assert!(!h.syncer.add_snapshot(&h.peers[0], snap(5, 1, 1)));
}

/// `TestSyncer_verifyApp`.
#[test]
fn verify_app() {
    let cases = [
        (info(1), None),
        (
            abci::ResponseInfo {
                app_version: 9,
                ..info(1)
            },
            Some(SyncError::Msg(
                "snapshot restoration failed: app version mismatch. Expected: 10, got: 9".into(),
            )),
        ),
        (
            abci::ResponseInfo {
                last_block_app_hash: vec![9; 32],
                ..info(1)
            },
            Some(SyncError::Msg(
                "snapshot restoration failed: verification failed".into(),
            )),
        ),
        (
            abci::ResponseInfo {
                last_block_height: 2,
                ..info(1)
            },
            Some(SyncError::Msg(
                "snapshot restoration failed: verification failed".into(),
            )),
        ),
    ];
    for (i, want) in cases {
        let h = harness(&["aa"], None);
        h.syncer.add_snapshot(&h.peers[0], snap(1, 1, 1));
        {
            let mut s = h.conn.0.lock().unwrap();
            s.offers = [OfferR::Accept as i32].into();
            s.applies = [accept()].into();
            s.info = Some(i);
        }
        assert_eq!(h.syncer.sync_any(Duration::ZERO, &|| {}).err(), want);
    }
}

/// State provider failures: no witnesses aborts, anything else rejects the
/// snapshot.
#[test]
fn state_provider_errors() {
    let h = harness(&["aa"], Some(light::Error::NoWitnesses));
    h.syncer.add_snapshot(&h.peers[0], snap(1, 1, 1));
    assert_eq!(
        h.syncer.sync_any(Duration::ZERO, &|| {}).err(),
        Some(SyncError::Msg(
            "snapshot restoration failed: no witnesses connected. please reset light client".into()
        ))
    );
    let h = harness(&["aa"], Some(light::Error::msg("boom")));
    h.syncer.add_snapshot(&h.peers[0], snap(1, 1, 1));
    assert_eq!(
        h.syncer.sync_any(Duration::ZERO, &|| {}).err(),
        Some(SyncError::NoSnapshots)
    );
    assert!(h.conn.0.lock().unwrap().offered.is_empty());
}

/// A stop request (node shutdown) ends snapshot discovery promptly
/// instead of sleeping out the discovery time over and over.
#[test]
fn stop_interrupts_discovery() {
    let h = harness(&["aa"], None);
    let s = Arc::clone(&h.syncer);
    let start = std::time::Instant::now();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        s.stop();
    });
    let got = h.syncer.sync_any(Duration::from_secs(60), &|| {}).err();
    stopper.join().unwrap();
    assert_eq!(got, Some(SyncError::Stopped));
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
}

/// A syncer stopped before it starts returns at once.
#[test]
fn stop_before_sync_any() {
    let h = harness(&["aa"], None);
    h.syncer.stop();
    let start = std::time::Instant::now();
    assert_eq!(
        h.syncer.sync_any(Duration::from_secs(60), &|| {}).err(),
        Some(SyncError::Stopped)
    );
    assert!(start.elapsed() < Duration::from_secs(1));
}

/// A stop while waiting for a chunk that never arrives ends the restore
/// without waiting out the chunk timeout.
#[test]
fn stop_interrupts_chunk_wait() {
    // peers answer chunk 0 only; chunk 1 never arrives
    let h = harness_answering(&["aa"], None, 1, 0);
    assert!(h.syncer.add_snapshot(&h.peers[0], snap(1, 1, 3)));
    {
        let mut s = h.conn.0.lock().unwrap();
        s.offers = [OfferR::Accept as i32].into();
        s.applies = [accept()].into();
    }
    let s = Arc::clone(&h.syncer);
    let start = std::time::Instant::now();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        s.stop();
    });
    let got = h.syncer.sync_any(Duration::ZERO, &|| {}).err();
    stopper.join().unwrap();
    assert_eq!(got, Some(SyncError::Stopped));
    // well under the harness's 5 s chunk timeout
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
}

/// A failed call to the app ends the sync with the cause. No chunk files
/// are left behind.
#[test]
fn app_connection_failures_end_the_sync_and_clean_up() {
    for (call, want) in [
        (
            "offer",
            "snapshot restoration failed: failed to offer snapshot: app connection lost",
        ),
        (
            "apply",
            "snapshot restoration failed: failed to apply chunk 0: app connection lost",
        ),
        (
            "info",
            "snapshot restoration failed: failed to query ABCI app for appHash: app connection lost",
        ),
    ] {
        let h = harness(&["aa"], None);
        h.syncer.add_snapshot(&h.peers[0], snap(1, 1, 1));
        {
            let mut s = h.conn.0.lock().unwrap();
            s.offers = [OfferR::Accept as i32].into();
            s.applies = [accept()].into();
            s.fail_call = Some(call);
        }
        let error = h.syncer.sync_any(Duration::ZERO, &|| {}).unwrap_err();
        assert_eq!(error, SyncError::Msg(want.into()), "{call}");
        assert_eq!(error.to_string(), want);
        assert_eq!(
            std::fs::read_dir(h.dir.path()).unwrap().count(),
            0,
            "{call}: chunk files left behind"
        );
        // A chunk that arrives after the sync ended is refused.
        let late = statesync::chunks::Chunk {
            height: 1,
            format: 1,
            index: 0,
            chunk: vec![1],
            sender: "aa".into(),
        };
        assert_eq!(
            h.syncer.add_chunk(&late),
            Err("no state sync in progress".into())
        );
    }
}

/// A snapshot whose chunks do not arrive in time is rejected, its files
/// are removed, and the next best snapshot is restored. The rejected
/// snapshot is not accepted again.
#[test]
fn snapshot_whose_chunks_time_out_is_rejected_and_the_next_is_tried() {
    // Peers answer chunk 0 only: the two-chunk snapshot cannot complete.
    let h = harness_answering(&["aa"], None, 1, 0);
    h.syncer.add_snapshot(&h.peers[0], snap(2, 1, 2));
    h.syncer.add_snapshot(&h.peers[0], snap(1, 1, 1));
    {
        let mut s = h.conn.0.lock().unwrap();
        s.offers = [OfferR::Accept as i32, OfferR::Accept as i32].into();
        s.applies = [accept(), accept()].into();
        s.info = Some(info(1));
    }
    let (state, commit) = h.syncer.sync_any(Duration::ZERO, &|| {}).unwrap();
    assert_eq!((state.last_block_height, commit.height), (1, 1));
    let s = h.conn.0.lock().unwrap();
    let offered: Vec<(u64, u32)> = s.offered.iter().map(|o| (o.0, o.1)).collect();
    assert_eq!(offered, vec![(2, 1), (1, 1)]);
    let applied: Vec<(u32, Vec<u8>)> = s.applied.iter().map(|a| (a.0, a.1.clone())).collect();
    assert_eq!(
        applied,
        vec![(0, chunk_body(2, 1, 0)), (0, chunk_body(1, 1, 0))]
    );
    drop(s);
    assert!(!h.syncer.add_snapshot(&h.peers[0], snap(2, 1, 2)));
    assert_eq!(std::fs::read_dir(h.dir.path()).unwrap().count(), 0);
}

/// Only one restore runs at a time; the second caller gets an error and
/// does not disturb the first.
#[test]
fn a_second_sync_is_refused_while_one_is_in_progress() {
    // No chunk is ever answered: the first sync waits for chunk 0.
    let h = harness_answering(&["aa"], None, 0, 0);
    h.syncer.add_snapshot(&h.peers[0], snap(1, 1, 1));
    h.conn.0.lock().unwrap().offers = [OfferR::Accept as i32].into();
    let dir = tempfile::tempdir().unwrap();
    let queue = |timeout| {
        Arc::new(
            ChunkQueue::new(&snap(1, 1, 1), dir.path())
                .unwrap()
                .with_chunk_timeout(timeout),
        )
    };
    let first = {
        let syncer = Arc::clone(&h.syncer);
        let q = queue(Duration::from_secs(2));
        std::thread::spawn(move || syncer.sync(&mut snap(1, 1, 1), &q))
    };
    // Wait until the first sync has offered the snapshot.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while h.conn.0.lock().unwrap().offered.is_empty() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let second = h
        .syncer
        .sync(&mut snap(1, 1, 1), &queue(Duration::from_secs(2)));
    assert_eq!(
        second.err(),
        Some(SyncError::Msg("a state sync is already in progress".into()))
    );
    // The app saw one offer, and the first sync ends on its own timeout.
    assert_eq!(h.conn.0.lock().unwrap().offered.len(), 1);
    assert_eq!(first.join().unwrap().err(), Some(SyncError::Timeout));
}
