//! Block sync between in-memory nodes (ports of the scenarios of Go's
//! `blocksync/reactor_test.go`): a fresh node syncs a chain produced by a
//! deterministic app from serving peers, verifying every block with the
//! next block's commit, executing it, and switching to consensus when
//! caught up; a peer serving a tampered block is disconnected and the
//! sync completes from the honest peer; `NoBlockResponse` redirects the
//! request.
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    clippy::type_complexity,
    clippy::items_after_statements,
    reason = "test code: failures panic; shared harness types and local helpers keep tests together"
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use blocksync::reactor::Network;
use blocksync::{CommittedDataCheck, Reactor, ReactorOptions, SwitchToConsensus};
use ctypes::proto::abci;
use ctypes::{
    BLOCK_ID_FLAG_COMMIT, BlockId, Commit, CommitSig, ExtendedCommit, PubKey, Time, Vote,
};
use kvdb::MemBackend;
use nodestore::genesis::GenesisValidator;
use nodestore::{
    AppConn, BlockExecutor, BlockStore, GenesisDoc, Handshaker, MemEvidencePool, State, StateStore,
};

#[derive(Debug, Default)]
struct TestApp {
    height: i64,
    hash: Vec<u8>,
    pending: Option<(i64, Vec<u8>)>,
    reject_height: Option<i64>,
    /// ProcessProposal fails (like the app version 1 legacy driver, which
    /// does not implement it).
    pp_unsupported: bool,
    /// FinalizeBlock at this height switches the app version (like an
    /// upgrade height on mainnet).
    upgrade: Option<(i64, u64)>,
}

impl AppConn for TestApp {
    fn info(&mut self) -> nodestore::Result<abci::ResponseInfo> {
        Ok(abci::ResponseInfo {
            last_block_height: self.height,
            last_block_app_hash: self.hash.clone(),
            app_version: 1,
            ..Default::default()
        })
    }
    fn init_chain(
        &mut self,
        _: abci::RequestInitChain,
    ) -> nodestore::Result<abci::ResponseInitChain> {
        self.hash = hash::sha256(b"genesis").to_vec();
        Ok(abci::ResponseInitChain {
            app_hash: self.hash.clone(),
            ..Default::default()
        })
    }
    fn prepare_proposal(
        &mut self,
        req: abci::RequestPrepareProposal,
    ) -> nodestore::Result<abci::ResponsePrepareProposal> {
        let txs: Vec<ctypes::Tx> = req.txs.iter().cloned().map(ctypes::Tx).collect();
        Ok(abci::ResponsePrepareProposal {
            data_root_hash: ctypes::txs_hash(&txs),
            square_size: 1,
            txs: req.txs,
        })
    }
    fn process_proposal(
        &mut self,
        req: abci::RequestProcessProposal,
    ) -> nodestore::Result<abci::ResponseProcessProposal> {
        if self.pp_unsupported {
            return Err(nodestore::Error::new("ProcessProposal is not supported"));
        }
        let reject = self.reject_height == Some(req.height);
        Ok(abci::ResponseProcessProposal {
            status: if reject {
                abci::response_process_proposal::ProposalStatus::Reject.into()
            } else {
                abci::response_process_proposal::ProposalStatus::Accept.into()
            },
        })
    }
    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> nodestore::Result<abci::ResponseFinalizeBlock> {
        assert_eq!(req.height, self.height + 1);
        let mut buf = self.hash.clone();
        buf.extend_from_slice(&req.height.to_be_bytes());
        for t in &req.txs {
            buf.extend_from_slice(t);
        }
        let h = hash::sha256(&buf).to_vec();
        self.pending = Some((req.height, h.clone()));
        Ok(abci::ResponseFinalizeBlock {
            tx_results: req
                .txs
                .iter()
                .map(|_| abci::ExecTxResult::default())
                .collect(),
            app_hash: h,
            consensus_param_updates: self.upgrade.filter(|(at, _)| *at == req.height).map(
                |(_, app)| celestia_core_proto::tendermint::types::ConsensusParams {
                    version: Some(celestia_core_proto::tendermint::types::VersionParams { app }),
                    ..Default::default()
                },
            ),
            ..Default::default()
        })
    }
    fn commit(&mut self) -> nodestore::Result<abci::ResponseCommit> {
        if let Some((h, hash)) = self.pending.take() {
            self.height = h;
            self.hash = hash;
        }
        Ok(abci::ResponseCommit::default())
    }
}

struct AcceptAll;

impl mempool::AppConnMempool for AcceptAll {
    fn check_tx(&self, _: abci::RequestCheckTx) -> Result<abci::ResponseCheckTx, String> {
        Ok(abci::ResponseCheckTx {
            gas_wanted: 1,
            ..Default::default()
        })
    }
    fn query_sequence(&self, _: &[u8]) -> Result<u64, String> {
        Ok(0)
    }
}

struct Key {
    priv_key: crypto::ed25519::PrivateKeyBytes,
    pub_key: PubKey,
}

fn key(i: u8) -> Key {
    let pk = crypto::ed25519::private_key_from_seed(&[i + 1; 32]);
    let pubk = crypto::ed25519::public_key_from_private_key(&pk).unwrap();
    Key {
        priv_key: pk,
        pub_key: PubKey::Ed25519(pubk),
    }
}

fn genesis(n: u8, vote_ext_height: i64) -> GenesisDoc {
    let mut params = ctypes::ConsensusParams::default_params();
    params.abci.vote_extensions_enable_height = vote_ext_height;
    let mut g = GenesisDoc {
        genesis_time: Time::from_unix(1_700_000_000, 0),
        chain_id: "bs-chain".into(),
        initial_height: 1,
        consensus_params: params,
        validators: (0..n)
            .map(|i| GenesisValidator {
                address: Vec::new(),
                pub_key: key(i).pub_key,
                power: 10,
                name: String::new(),
            })
            .collect(),
        app_hash: Vec::new(),
        app_state: b"{}".to_vec(),
    };
    g.validate_and_complete(Time::ZERO).unwrap();
    g
}

struct Node {
    exec: BlockExecutor,
    state: State,
    bs: BlockStore,
    ss: StateStore,
    pool: Arc<mempool::TxPool>,
}

fn open_node(g: &GenesisDoc, app: TestApp) -> Node {
    let bs = BlockStore::new(Arc::new(MemBackend::new())).unwrap();
    let ss = StateStore::new(Arc::new(MemBackend::new()));
    let state = ss.load_from_db_or_genesis(g).unwrap();
    let pool = Arc::new(mempool::TxPool::new(
        mempool::MempoolConfig::celestia_app(),
        Arc::new(AcceptAll),
        0,
    ));
    let mut exec = BlockExecutor::new(
        ss.clone(),
        bs.clone(),
        Box::new(app),
        pool.clone(),
        Box::new(MemEvidencePool::new(ss.clone(), bs.clone())),
    );
    let mut hs = Handshaker::new(
        ss.clone(),
        state,
        bs.clone(),
        g,
        Time::from_unix(1_900_000_000, 0),
    );
    let state = hs.handshake(&mut exec).unwrap();
    Node {
        exec,
        state,
        bs,
        ss,
        pool,
    }
}

fn sign_ext_commit(
    state: &State,
    keys: &[Key],
    bid: &BlockId,
    height: i64,
    t: Time,
    ext: bool,
) -> ExtendedCommit {
    let mut sigs = Vec::new();
    for (i, v) in state.validators.validators.iter().enumerate() {
        let k = keys
            .iter()
            .find(|k| k.pub_key.address() == v.address)
            .unwrap();
        let mut vote = Vote {
            vote_type: ctypes::vote::PRECOMMIT_TYPE,
            height,
            round: 0,
            block_id: bid.clone(),
            timestamp: Time::from_unix(t.seconds + 1 + i64::try_from(i).unwrap(), 0),
            validator_address: v.address.clone(),
            validator_index: i32::try_from(i).unwrap(),
            ..Default::default()
        };
        let sb = ctypes::canonical::vote_sign_bytes(&state.chain_id, &vote.to_proto()).unwrap();
        let sig = crypto::ed25519::sign(&k.priv_key, &sb).unwrap().to_vec();
        let (extension, extension_signature) = if ext {
            vote.extension = format!("ext-{height}-{i}").into_bytes();
            let eb =
                ctypes::canonical::vote_extension_sign_bytes(&state.chain_id, &vote.to_proto());
            (
                vote.extension.clone(),
                crypto::ed25519::sign(&k.priv_key, &eb).unwrap().to_vec(),
            )
        } else {
            (Vec::new(), Vec::new())
        };
        sigs.push(ctypes::ExtendedCommitSig {
            commit_sig: CommitSig {
                block_id_flag: BLOCK_ID_FLAG_COMMIT,
                validator_address: v.address.clone(),
                timestamp: vote.timestamp,
                signature: sig,
            },
            extension,
            extension_signature,
        });
    }
    ExtendedCommit {
        height,
        round: 0,
        block_id: bid.clone(),
        extended_signatures: sigs,
    }
}

impl Node {
    fn produce(&mut self, keys: &[Key]) {
        let height = self.state.last_block_height + 1;
        self.pool
            .check_tx(
                format!("tx-{height}").as_bytes(),
                mempool::TxInfo::default(),
            )
            .unwrap();
        let proposer = self.state.validators.get_proposer().unwrap().address;
        let lec = if self.state.last_block_height == 0 {
            ExtendedCommit::default()
        } else {
            let h = self.state.last_block_height;
            match self.bs.load_block_extended_commit(h).unwrap() {
                Some(ec) => ec,
                None => self
                    .bs
                    .load_seen_commit(h)
                    .unwrap()
                    .unwrap()
                    .wrapped_extended_commit(),
            }
        };
        let state = self.state.clone();
        let (mut block, parts) = self
            .exec
            .create_proposal_block(height, &state, &lec, proposer)
            .unwrap();
        let bid = nodestore::execution::block_id_of(&mut block, &parts);
        let ext = state
            .consensus_params
            .abci
            .vote_extensions_enabled(height)
            .unwrap();
        let ec = sign_ext_commit(&state, keys, &bid, height, block.header.time, ext);
        if ext {
            self.bs
                .save_block_with_extended_commit(&mut block, &parts, &ec)
                .unwrap();
        } else {
            self.bs
                .save_block(&mut block, &parts, &ec.to_commit())
                .unwrap();
        }
        self.state = self
            .exec
            .apply_verified_block(&state, bid, &mut block)
            .unwrap();
    }
}

/// In-memory network: delivers messages synchronously to the target
/// reactor; records disconnects.
#[derive(Default)]
struct Net {
    reactors: RwLock<HashMap<String, Arc<Reactor>>>,
    stopped: Mutex<Vec<(String, String)>>,
    /// Message filter per (from, to) for tampering.
    tamper: Mutex<Option<Box<dyn Fn(&str, Vec<u8>) -> Vec<u8> + Send>>>,
    /// `(node, peer, base, height)` reported to peer discovery.
    ranges: Mutex<Vec<(String, String, i64, i64)>>,
    /// `(node, height)`: the heights block sync said it needs.
    wanted: Mutex<Vec<(String, i64)>>,
    /// `(node, starved)` reported to peer discovery.
    starved: Mutex<Vec<(String, bool)>>,
}

struct Endpoint {
    me: String,
    net: Arc<Net>,
}

impl Network for Endpoint {
    fn try_send(&self, peer: &str, msg: Vec<u8>) -> bool {
        if self
            .net
            .stopped
            .lock()
            .unwrap()
            .iter()
            .any(|(p, _)| p == peer || p == &self.me)
        {
            return false;
        }
        let msg = match &*self.net.tamper.lock().unwrap() {
            Some(f) => f(&self.me, msg),
            None => msg,
        };
        let Some(r) = self.net.reactors.read().unwrap().get(peer).cloned() else {
            return false;
        };
        if let Err(e) = r.receive_bytes(&self.me, &msg) {
            self.net.stopped.lock().unwrap().push((self.me.clone(), e));
        }
        true
    }
    fn broadcast(&self, msg: Vec<u8>) {
        let peers: Vec<String> = self.net.reactors.read().unwrap().keys().cloned().collect();
        for p in peers {
            if p != self.me {
                self.try_send(&p, msg.clone());
            }
        }
    }
    fn stop_peer_for_error(&self, peer: &str, reason: &str) {
        self.net
            .stopped
            .lock()
            .unwrap()
            .push((peer.to_owned(), reason.to_owned()));
        if let Some(r) = self.net.reactors.read().unwrap().get(&self.me) {
            r.pool().remove_peer(peer);
        }
    }
    fn peer_range(&self, peer: &str, base: i64, height: i64) {
        self.net
            .ranges
            .lock()
            .unwrap()
            .push((self.me.clone(), peer.to_owned(), base, height));
    }
    fn want_height(&self, height: i64) {
        self.net
            .wanted
            .lock()
            .unwrap()
            .push((self.me.clone(), height));
    }
    fn discovery_starved(&self, starved: bool) {
        self.net
            .starved
            .lock()
            .unwrap()
            .push((self.me.clone(), starved));
    }
}

fn reactor_for(node: &Node, name: &str, net: &Arc<Net>) -> Arc<Reactor> {
    reactor_with(node, name, net, ReactorOptions::default())
}

fn reactor_with(node: &Node, name: &str, net: &Arc<Net>, opts: ReactorOptions) -> Arc<Reactor> {
    let r = Arc::new(Reactor::new(&node.state, node.bs.clone(), node.ss.clone(), 0, opts).unwrap());
    r.set_network(Arc::new(Endpoint {
        me: name.into(),
        net: Arc::clone(net),
    }));
    net.reactors
        .write()
        .unwrap()
        .insert(name.into(), Arc::clone(&r));
    r
}

fn chain(n_blocks: i64, vote_ext_height: i64) -> (GenesisDoc, Node, Vec<Key>) {
    chain_with(n_blocks, vote_ext_height, TestApp::default())
}

/// The block reactor asks for admission by height and skips loading a
/// block when the peer has insufficient byte capacity.
#[test]
fn block_replies_honor_the_queue_budget() {
    struct NearlyFull;
    impl Network for NearlyFull {
        fn try_send(&self, _: &str, _: Vec<u8>) -> bool {
            panic!("blocks must go through reply admission");
        }
        fn try_reply(
            &self,
            _: &str,
            height: i64,
            build: &dyn Fn(usize) -> Option<Vec<u8>>,
        ) -> bool {
            assert_eq!(height, 1);
            assert!(build(1).is_none());
            build(usize::MAX).is_some()
        }
        fn broadcast(&self, _: Vec<u8>) {}
        fn stop_peer_for_error(&self, _: &str, _: &str) {}
    }
    let (_, server, _) = chain(1, 0);
    let reactor = reactor_for(&server, "server", &Arc::new(Net::default()));
    let channel = &p2p::Reactor::channels(&*reactor)[0];
    assert_eq!(channel.send_queue_capacity_bytes, 32 * 1024 * 1024);
    reactor.set_network(Arc::new(NearlyFull));
    assert!(reactor.respond_to_peer(1, "client"));
}

fn chain_with(n_blocks: i64, vote_ext_height: i64, app: TestApp) -> (GenesisDoc, Node, Vec<Key>) {
    let g = genesis(4, vote_ext_height);
    let keys: Vec<Key> = (0..4).map(key).collect();
    let mut node = open_node(&g, app);
    for _ in 0..n_blocks {
        node.produce(&keys);
    }
    (g, node, keys)
}

fn connect(net: &Arc<Net>, a: &str, b: &str) {
    let ra = net.reactors.read().unwrap().get(a).cloned().unwrap();
    let rb = net.reactors.read().unwrap().get(b).cloned().unwrap();
    ra.add_peer_id(b);
    rb.add_peer_id(a);
}

fn sync(client: &mut Node, reactor: &Reactor) -> blocksync::SyncOutcome {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let state = client.state.clone();
    reactor
        .run_sync(state, &mut client.exec, false, true, &mut |_| {
            std::time::Instant::now() > deadline
        })
        .unwrap()
}

#[test]
fn restart_from_snapshot_requires_its_signed_commit() {
    let (_, source, _) = chain(3, 0);
    let state = &source.state;
    let height = state.last_block_height;
    let store = BlockStore::new(Arc::new(MemBackend::new())).unwrap();
    let ss = StateStore::new(Arc::new(MemBackend::new()));
    ss.bootstrap(state).unwrap();
    let open = |state: &State| {
        Reactor::new(
            state,
            store.clone(),
            ss.clone(),
            0,
            ReactorOptions::default(),
        )
    };

    assert!(open(state).is_err());
    let commit = source.bs.load_seen_commit(height).unwrap().unwrap();
    let mut invalid = commit.clone();
    invalid.signatures[0].signature[0] ^= 1;
    store.save_seen_commit(height, &invalid).unwrap();
    assert!(open(state).is_err());

    store.save_seen_commit(height, &commit).unwrap();
    let mut different_block = state.clone();
    different_block.last_block_id.hash[0] ^= 1;
    assert!(open(&different_block).is_err());
    assert_eq!(open(state).unwrap().pool().height(), height + 1);
    assert_eq!(store.height(), 0);
}

#[test]
fn syncs_chain_and_switches_to_consensus() {
    let (g, server, _) = chain(30, 0);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let rc = reactor_for(&client, "client", &net);
    connect(&net, "server", "client");
    let out = sync(&mut client, &rc);
    assert_eq!(out.reason, SwitchToConsensus::CaughtUp);
    // block 30 cannot be verified without 31's commit
    assert_eq!(out.state.last_block_height, 29);
    assert_eq!(out.blocks_synced, 29);
    assert!(out.skip_wal);
    for h in 1..=29 {
        let a = server.bs.load_block_meta(h).unwrap().unwrap();
        let b = client.bs.load_block_meta(h).unwrap().unwrap();
        assert_eq!(a.block_id, b.block_id, "height {h}");
        assert_eq!(
            server
                .ss
                .load_finalize_block_response(h)
                .unwrap()
                .unwrap()
                .app_hash,
            client
                .ss
                .load_finalize_block_response(h)
                .unwrap()
                .unwrap()
                .app_hash
        );
    }
    assert_eq!(
        out.state.app_hash,
        server.bs.load_block(30).unwrap().unwrap().header.app_hash
    );
    assert!(net.stopped.lock().unwrap().is_empty());
}

/// Block sync tells peer discovery what each peer holds and which height it
/// needs, so that the address book can prefer peers that hold old blocks
/// (also after a restart); and that it needs nothing once it stops.
#[test]
fn reports_peer_ranges_and_the_wanted_height_to_discovery() {
    let (g, server, _) = chain(30, 0);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let rc = reactor_for(&client, "client", &net);
    connect(&net, "server", "client");
    let out = sync(&mut client, &rc);
    assert_eq!(out.state.last_block_height, 29);
    let ranges = net.ranges.lock().unwrap().clone();
    assert!(
        ranges.contains(&("client".into(), "server".into(), 1, 30)),
        "{ranges:?}"
    );
    let wanted: Vec<i64> = net
        .wanted
        .lock()
        .unwrap()
        .iter()
        .filter(|(n, _)| n == "client")
        .map(|(_, h)| *h)
        .collect();
    assert_eq!(wanted.first(), Some(&1), "{wanted:?}");
    assert_eq!(wanted.last(), Some(&0), "{wanted:?}");
}

/// A node that will block-sync can tell discovery its height before the
/// switch starts, so that the first dials after a restart already go to
/// the peers it found holding those blocks.
#[test]
fn announces_the_start_height_before_sync() {
    let (g, _, _) = chain(3, 0);
    let client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    let rc = reactor_for(&client, "client", &net);
    rc.announce_wanted_height();
    assert_eq!(*net.wanted.lock().unwrap(), [("client".to_owned(), 1)]);
}

#[test]
fn syncs_with_vote_extensions() {
    // TestCheckExtendedCommitMissing / Extra: with vote extensions enabled
    // from height 5 the server sends extended commits, which are verified
    // and stored.
    let (g, server, _) = chain(20, 5);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let rc = reactor_for(&client, "client", &net);
    connect(&net, "server", "client");
    let out = sync(&mut client, &rc);
    assert_eq!(out.state.last_block_height, 19);
    assert!(client.bs.load_block_extended_commit(4).unwrap().is_none());
    let ec = client.bs.load_block_extended_commit(19).unwrap().unwrap();
    assert_eq!(
        ec,
        server.bs.load_block_extended_commit(19).unwrap().unwrap()
    );
}

#[test]
fn bad_block_stops_peer() {
    // TestBadBlockStopsPeer: a peer serving a block with a tampered commit
    // is disconnected; the honest peer completes the sync.
    let (g, server, _) = chain(25, 0);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    // "evil" serves the same store, but corrupts headers in transit.
    // Go also removes and bans the peer that served the *second* block
    // (whose commit failed to verify the first), so keep three honest peers.
    for h in ["honest1", "honest2", "honest3"] {
        reactor_for(&server, h, &net);
    }
    let evil = Arc::new(
        Reactor::new(
            &server.state,
            server.bs.clone(),
            server.ss.clone(),
            0,
            ReactorOptions::default(),
        )
        .unwrap(),
    );
    evil.set_network(Arc::new(Endpoint {
        me: "evil".into(),
        net: Arc::clone(&net),
    }));
    net.reactors.write().unwrap().insert("evil".into(), evil);
    let rc = reactor_for(&client, "client", &net);
    *net.tamper.lock().unwrap() = Some(Box::new(|from: &str, msg: Vec<u8>| {
        use celestia_core_proto::tendermint::blocksync as bc;
        use prost::Message as _;
        if from != "evil" {
            return msg;
        }
        let mut m = bc::Message::decode(msg.as_slice()).unwrap();
        if let Some(bc::message::Sum::BlockResponse(br)) = &mut m.sum {
            // a different app hash keeps the block well-formed but changes
            // its hash, so the next block's commit does not sign it
            if let Some(h) = br.block.as_mut().and_then(|b| b.header.as_mut())
                && let Some(x) = h.app_hash.first_mut()
            {
                *x ^= 1;
            }
        }
        m.encode_to_vec()
    }));
    for h in ["honest1", "honest2", "honest3"] {
        connect(&net, h, "client");
    }
    // the newest peer is tried first
    connect(&net, "evil", "client");
    let out = sync(&mut client, &rc);
    assert_eq!(out.state.last_block_height, 24);
    let stopped = net.stopped.lock().unwrap().clone();
    assert!(
        stopped
            .iter()
            .any(|(p, r)| p == "evil" && r.contains("reactor validation error")),
        "{stopped:?}"
    );
    assert!(rc.pool().is_peer_banned("evil", std::time::Instant::now()));
}

#[test]
fn app_rejecting_block_stops_peer() {
    // TestVerifyData: ProcessProposal rejecting a synced block disconnects
    // the peer that served it.
    let (g, server, _) = chain(10, 0);
    let mut client = open_node(
        &g,
        TestApp {
            reject_height: Some(5),
            ..TestApp::default()
        },
    );
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let rc = reactor_for(&client, "client", &net);
    connect(&net, "server", "client");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    let state = client.state.clone();
    let out = rc
        .run_sync(state, &mut client.exec, false, true, &mut |_| {
            std::time::Instant::now() > deadline
        })
        .unwrap();
    assert_eq!(out.state.last_block_height, 4);
    let stopped = net.stopped.lock().unwrap().clone();
    assert!(
        stopped
            .iter()
            .any(|(p, r)| p == "server" && r.contains("application has rejected syncing block")),
        "{stopped:?}"
    );
}

#[test]
fn serves_no_block_response_and_status() {
    use celestia_core_proto::tendermint::blocksync as bc;
    use prost::Message as _;
    let (_g, server, _) = chain(3, 0);
    let net = Arc::new(Net::default());
    let rs = reactor_for(&server, "server", &net);
    // a probe that records what it receives
    #[derive(Default)]
    struct Probe(Mutex<Vec<bc::Message>>);
    let probe = Arc::new(Probe::default());
    struct ProbeNet(Arc<Probe>);
    impl Network for ProbeNet {
        fn try_send(&self, _: &str, msg: Vec<u8>) -> bool {
            self.0
                .0
                .lock()
                .unwrap()
                .push(bc::Message::decode(msg.as_slice()).unwrap());
            true
        }
        fn broadcast(&self, _: Vec<u8>) {}
        fn stop_peer_for_error(&self, _: &str, _: &str) {}
    }
    rs.set_network(Arc::new(ProbeNet(Arc::clone(&probe))));
    rs.receive_bytes("p", &blocksync::msgs::status_request())
        .unwrap();
    rs.receive_bytes("p", &blocksync::msgs::block_request(2))
        .unwrap();
    rs.receive_bytes("p", &blocksync::msgs::block_request(7))
        .unwrap();
    let got = probe.0.lock().unwrap().clone();
    assert_eq!(
        got[0].sum,
        Some(bc::message::Sum::StatusResponse(bc::StatusResponse {
            height: 3,
            base: 1
        }))
    );
    match &got[1].sum {
        Some(bc::message::Sum::BlockResponse(br)) => {
            assert_eq!(
                br.block.as_ref().unwrap().header.as_ref().unwrap().height,
                2
            );
            assert!(br.ext_commit.is_none());
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        got[2].sum,
        Some(bc::message::Sum::NoBlockResponse(bc::NoBlockResponse {
            height: 7
        }))
    );
    // invalid messages disconnect
    assert!(
        rs.receive_bytes("p", &blocksync::msgs::block_request(-1))
            .is_err()
    );
    assert!(rs.receive_bytes("p", &[0xff, 0xff]).is_err());
}

#[test]
fn local_validator_with_a_third_switches_immediately() {
    // localNodeBlocksTheChain: no peers, but we hold >= 1/3 of the power.
    let g = genesis(2, 0);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    let addr = client.state.validators.validators[0].address.clone();
    let rc = Arc::new(
        Reactor::new(
            &client.state,
            client.bs.clone(),
            client.ss.clone(),
            0,
            ReactorOptions {
                local_addr: Some(addr),
                ..ReactorOptions::default()
            },
        )
        .unwrap(),
    );
    rc.set_network(Arc::new(Endpoint {
        me: "client".into(),
        net,
    }));
    let out = sync(&mut client, &rc);
    assert_eq!(out.reason, SwitchToConsensus::CaughtUp);
    assert_eq!(out.blocks_synced, 0);
    assert!(!out.skip_wal);
}

#[test]
fn store_state_mismatch_is_rejected() {
    let (_g, server, _) = chain(3, 0);
    let mut st = server.state.clone();
    st.last_block_height = 2;
    assert!(
        Reactor::new(
            &st,
            server.bs.clone(),
            server.ss.clone(),
            0,
            ReactorOptions::default()
        )
        .is_err()
    );
    let _ = Commit::default();
}

/// A committed data check that records the heights it saw and fails at
/// `fail_height` (or defers to ProcessProposal when `defer`).
#[derive(Debug, Default)]
struct RecordingCheck {
    seen: Mutex<Vec<i64>>,
    versions: Mutex<Vec<(i64, u64)>>,
    fail_height: Option<i64>,
    defer: bool,
}

impl CommittedDataCheck for RecordingCheck {
    fn check(&self, block: &ctypes::Block) -> Option<Result<(), String>> {
        if self.defer {
            return None;
        }
        self.seen.lock().unwrap().push(block.header.height);
        self.versions
            .lock()
            .unwrap()
            .push((block.header.height, block.header.version.app));
        if self.fail_height == Some(block.header.height) {
            return Some(Err("data root mismatch".into()));
        }
        Some(Ok(()))
    }
}

fn opts_with_check(check: &Arc<RecordingCheck>) -> ReactorOptions {
    ReactorOptions {
        committed_data_check: Some(Arc::clone(check) as Arc<dyn CommittedDataCheck>),
        ..ReactorOptions::default()
    }
}

fn sync_for(client: &mut Node, reactor: &Reactor, secs: u64) -> blocksync::SyncOutcome {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let state = client.state.clone();
    reactor
        .run_sync(state, &mut client.exec, false, true, &mut |_| {
            std::time::Instant::now() > deadline
        })
        .unwrap()
}

#[test]
fn committed_data_check_replaces_process_proposal() {
    // An app without ProcessProposal (app version 1 to 3 legacy driver):
    // a data check that vouches for committed blocks lets block sync go on.
    let (g, server, _) = chain(30, 0);
    let mut client = open_node(
        &g,
        TestApp {
            pp_unsupported: true,
            ..TestApp::default()
        },
    );
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let check = Arc::new(RecordingCheck::default());
    let rc = reactor_with(&client, "client", &net, opts_with_check(&check));
    connect(&net, "server", "client");
    let out = sync(&mut client, &rc);
    assert_eq!(out.reason, SwitchToConsensus::CaughtUp);
    assert_eq!(out.state.last_block_height, 29);
    // every block exactly once; the look-ahead thread may check a block
    // while the executor checks the one before it
    let mut seen = check.seen.lock().unwrap().clone();
    seen.sort_unstable();
    assert_eq!(seen, (1..=29).collect::<Vec<_>>());
    assert!(net.stopped.lock().unwrap().is_empty());
}

#[test]
fn process_proposal_error_without_data_check_stops_peer() {
    // Without a committed data check, the legacy app's ProcessProposal
    // error rejects block 1 (the old behaviour that stalled mainnet sync).
    let (g, server, _) = chain(10, 0);
    let mut client = open_node(
        &g,
        TestApp {
            pp_unsupported: true,
            ..TestApp::default()
        },
    );
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let rc = reactor_for(&client, "client", &net);
    connect(&net, "server", "client");
    let out = sync_for(&mut client, &rc, 4);
    assert_eq!(out.state.last_block_height, 0);
    let stopped = net.stopped.lock().unwrap().clone();
    assert!(
        stopped
            .iter()
            .any(|(p, r)| p == "server" && r.contains("ProcessProposal is not supported")),
        "{stopped:?}"
    );
}

#[test]
fn failed_committed_data_check_stops_peer() {
    let (g, server, _) = chain(10, 0);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let check = Arc::new(RecordingCheck {
        fail_height: Some(5),
        ..RecordingCheck::default()
    });
    let rc = reactor_with(&client, "client", &net, opts_with_check(&check));
    connect(&net, "server", "client");
    let out = sync_for(&mut client, &rc, 8);
    assert_eq!(out.state.last_block_height, 4);
    let stopped = net.stopped.lock().unwrap().clone();
    assert!(
        stopped.iter().any(|(p, r)| p == "server"
            && r.contains("committed data of syncing block")
            && r.contains("data root mismatch")),
        "{stopped:?}"
    );
}

#[test]
fn deferring_data_check_runs_process_proposal() {
    let (g, server, _) = chain(10, 0);
    let mut client = open_node(
        &g,
        TestApp {
            reject_height: Some(5),
            ..TestApp::default()
        },
    );
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let check = Arc::new(RecordingCheck {
        defer: true,
        ..RecordingCheck::default()
    });
    let rc = reactor_with(&client, "client", &net, opts_with_check(&check));
    connect(&net, "server", "client");
    let out = sync_for(&mut client, &rc, 8);
    assert_eq!(out.state.last_block_height, 4);
    let stopped = net.stopped.lock().unwrap().clone();
    assert!(
        stopped
            .iter()
            .any(|(p, r)| p == "server" && r.contains("application has rejected syncing block")),
        "{stopped:?}"
    );
}

#[test]
fn no_data_check_when_verify_data_is_off() {
    let (g, server, _) = chain(10, 0);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let check = Arc::new(RecordingCheck {
        fail_height: Some(1),
        ..RecordingCheck::default()
    });
    let rc = reactor_with(
        &client,
        "client",
        &net,
        ReactorOptions {
            verify_data: false,
            ..opts_with_check(&check)
        },
    );
    connect(&net, "server", "client");
    let out = sync(&mut client, &rc);
    assert_eq!(out.state.last_block_height, 9);
    assert!(check.seen.lock().unwrap().is_empty());
}

#[test]
fn app_version_switch_flows_through_block_sync() {
    // FinalizeBlock of block 10 returns version.app = 2 (an upgrade
    // height): block 11 and later carry app version 2 in their headers, and
    // the synced state switches with them.
    let upgrade = TestApp {
        upgrade: Some((10, 2)),
        ..TestApp::default()
    };
    let (g, server, _) = chain_with(20, 0, upgrade);
    assert_eq!(server.state.version.app, 2);
    let mut client = open_node(
        &g,
        TestApp {
            upgrade: Some((10, 2)),
            ..TestApp::default()
        },
    );
    assert_eq!(client.state.version.app, 1);
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let check = Arc::new(RecordingCheck::default());
    let rc = reactor_with(&client, "client", &net, opts_with_check(&check));
    connect(&net, "server", "client");
    let out = sync(&mut client, &rc);
    assert_eq!(out.state.last_block_height, 19);
    assert_eq!(out.state.version.app, 2);
    assert_eq!(out.state.consensus_params.version.app, 2);
    assert_eq!(out.state.last_height_consensus_params_changed, 11);
    let versions = check.versions.lock().unwrap().clone();
    for (h, v) in versions {
        assert_eq!(v, if h <= 10 { 1 } else { 2 }, "height {h}");
    }
    assert_eq!(client.ss.load_consensus_params(11).unwrap().version.app, 2);
    assert!(net.stopped.lock().unwrap().is_empty());
}

#[test]
fn header_app_version_is_enforced_after_switch() {
    // The network upgraded at height 10, but this node's app did not
    // switch: block 11 (app version 2, validly committed) does not match
    // the synced state, so block sync rejects it instead of executing it.
    let (g, server, _) = chain_with(
        20,
        0,
        TestApp {
            upgrade: Some((10, 2)),
            ..TestApp::default()
        },
    );
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let rc = reactor_for(&client, "client", &net);
    connect(&net, "server", "client");
    let out = sync_for(&mut client, &rc, 6);
    assert_eq!(out.state.last_block_height, 10);
    assert_eq!(out.state.version.app, 1);
    let stopped = net.stopped.lock().unwrap().clone();
    assert!(
        stopped
            .iter()
            .any(|(p, r)| p == "server" && r.contains("wrong Block.Header.Version")),
        "{stopped:?}"
    );
}

#[test]
fn phase_timings_cover_every_synced_block() {
    let (g, server, _) = chain(15, 0);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let rc = reactor_for(&client, "client", &net);
    connect(&net, "server", "client");
    let out = sync(&mut client, &rc);
    let t = rc.timings();
    assert_eq!(t.blocks, out.blocks_synced);
    assert_eq!(t.blocks, 14);
    assert!(t.apply > std::time::Duration::ZERO);
    assert!(t.verify_commit > std::time::Duration::ZERO);
    assert!(t.total() >= t.apply);
}

/// Block sync tells peer discovery that it lacks serving peers (here it
/// has one, below `SERVING_PEERS_MIN`), and that it needs none once it
/// stops.
#[test]
fn reports_a_lack_of_serving_peers_to_discovery() {
    let (g, server, _) = chain(30, 0);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let rc = reactor_for(&client, "client", &net);
    connect(&net, "server", "client");
    let out = sync(&mut client, &rc);
    assert_eq!(out.state.last_block_height, 29);
    let starved: Vec<bool> = net
        .starved
        .lock()
        .unwrap()
        .iter()
        .filter(|(n, _)| n == "client")
        .map(|(_, s)| *s)
        .collect();
    assert_eq!(starved.first(), Some(&true), "{starved:?}");
    assert_eq!(starved.last(), Some(&false), "{starved:?}");
}

/// Runs block sync until a peer is disconnected (or 20 s pass).
fn sync_until_a_peer_is_stopped(
    client: &mut Node,
    reactor: &Reactor,
    net: &Arc<Net>,
) -> blocksync::SyncOutcome {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let state = client.state.clone();
    reactor
        .run_sync(state, &mut client.exec, false, true, &mut |_| {
            !net.stopped.lock().unwrap().is_empty() || std::time::Instant::now() > deadline
        })
        .unwrap()
}

/// Changes every `BlockResponse` the server sends.
fn tamper_block_responses(
    net: &Arc<Net>,
    f: impl Fn(&mut celestia_core_proto::tendermint::blocksync::BlockResponse) + Send + 'static,
) {
    *net.tamper.lock().unwrap() = Some(Box::new(move |from: &str, msg: Vec<u8>| {
        use celestia_core_proto::tendermint::blocksync as bc;
        use prost::Message as _;
        if from != "server" {
            return msg;
        }
        let mut m = bc::Message::decode(msg.as_slice()).unwrap();
        if let Some(bc::message::Sum::BlockResponse(br)) = &mut m.sum {
            f(br);
        }
        m.encode_to_vec()
    }));
}

#[test]
fn block_without_its_extended_commit_stops_the_peer() {
    // TestCheckExtendedCommitMissing: vote extensions are enabled from
    // height 5. A peer that leaves the extended commit out is
    // disconnected and banned, and no block from height 5 on is applied
    // or saved.
    let (g, server, _) = chain(10, 5);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let rc = reactor_for(&client, "client", &net);
    tamper_block_responses(&net, |br| br.ext_commit = None);
    connect(&net, "server", "client");
    let out = sync_until_a_peer_is_stopped(&mut client, &rc, &net);
    assert_eq!(out.state.last_block_height, 4);
    assert_eq!(client.bs.height(), 4);
    assert!(client.bs.load_block(5).unwrap().is_none());
    let stopped = net.stopped.lock().unwrap().clone();
    assert!(
        stopped.iter().any(|(p, r)| p == "server"
            && r.contains(
                "non-nil extended commit must be received iff vote extensions are enabled for its height (height 5, non-nil extended commit false, extensions enabled true)"
            )),
        "{stopped:?}"
    );
    assert!(
        rc.pool()
            .is_peer_banned("server", std::time::Instant::now())
    );
}

#[test]
fn block_with_an_unexpected_extended_commit_stops_the_peer() {
    // TestCheckExtendedCommitExtra: vote extensions are disabled. A peer
    // that adds a (correctly signed) extended commit is disconnected and
    // nothing is applied.
    let (g, server, _) = chain(6, 0);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let rc = reactor_for(&client, "client", &net);
    let bs = server.bs.clone();
    tamper_block_responses(&net, move |br| {
        let height = br.block.as_ref().unwrap().header.as_ref().unwrap().height;
        let seen = bs.load_seen_commit(height).unwrap().unwrap();
        br.ext_commit = Some(seen.wrapped_extended_commit().to_proto());
    });
    connect(&net, "server", "client");
    let out = sync_until_a_peer_is_stopped(&mut client, &rc, &net);
    assert_eq!(out.state.last_block_height, 0);
    assert_eq!(out.blocks_synced, 0);
    assert_eq!(client.bs.height(), 0);
    let stopped = net.stopped.lock().unwrap().clone();
    assert!(
        stopped.iter().any(|(p, r)| p == "server"
            && r.contains("(height 1, non-nil extended commit true, extensions enabled false)")),
        "{stopped:?}"
    );
}

#[test]
fn extended_commit_without_extension_signatures_stops_the_peer() {
    // The extended commit is present where it must be, but one of its
    // signatures has no extension signature: the block is not applied.
    let (g, server, _) = chain(10, 5);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let rc = reactor_for(&client, "client", &net);
    tamper_block_responses(&net, |br| {
        if let Some(sig) = br
            .ext_commit
            .as_mut()
            .and_then(|ec| ec.extended_signatures.first_mut())
        {
            sig.extension_signature.clear();
        }
    });
    connect(&net, "server", "client");
    let out = sync_until_a_peer_is_stopped(&mut client, &rc, &net);
    assert_eq!(out.state.last_block_height, 4);
    assert_eq!(client.bs.height(), 4);
    let stopped = net.stopped.lock().unwrap().clone();
    assert!(
        stopped
            .iter()
            .any(|(p, r)| p == "server" && r.contains("reactor validation error")),
        "{stopped:?}"
    );
}

#[test]
fn extended_commit_signed_for_another_block_stops_the_peer() {
    // The extended commit of height 6 is sent with block 5: the pool
    // refuses the response (heights differ) and reports the peer.
    let (g, server, _) = chain(10, 5);
    let mut client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    reactor_for(&server, "server", &net);
    let rc = reactor_for(&client, "client", &net);
    let bs = server.bs.clone();
    tamper_block_responses(&net, move |br| {
        let height = br.block.as_ref().unwrap().header.as_ref().unwrap().height;
        if height == 5 {
            let other = bs.load_block_extended_commit(6).unwrap().unwrap();
            br.ext_commit = Some(other.to_proto());
        }
    });
    connect(&net, "server", "client");
    let out = sync_until_a_peer_is_stopped(&mut client, &rc, &net);
    assert!(out.state.last_block_height <= 4);
    assert!(client.bs.load_block(5).unwrap().is_none());
    let stopped = net.stopped.lock().unwrap().clone();
    assert!(
        stopped
            .iter()
            .any(|(p, r)| p == "server" && r.contains("block height 5 != extCommit height 6")),
        "{stopped:?}"
    );
}

#[test]
fn malformed_block_responses_are_errors_and_unsolicited_blocks_change_nothing() {
    use celestia_core_proto::tendermint::blocksync as bc;
    let (g, server, _) = chain(6, 5);
    let client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    let rc = reactor_for(&client, "client", &net);
    let response = |block: Option<ctypes::proto::types::Block>,
                    ext_commit: Option<ctypes::proto::types::ExtendedCommit>| {
        blocksync::msgs::encode(bc::message::Sum::BlockResponse(bc::BlockResponse {
            block,
            ext_commit,
        }))
    };
    let block = |h: i64| {
        server
            .bs
            .load_block(h)
            .unwrap()
            .unwrap()
            .to_proto()
            .unwrap()
    };

    // No block at all.
    assert!(rc.receive_bytes("p", &response(None, None)).is_err());

    // A block that fails its basic checks.
    let mut bad = block(2);
    bad.header.as_mut().unwrap().validators_hash = vec![1, 2, 3];
    let err = rc
        .receive_bytes("p", &response(Some(bad), None))
        .unwrap_err();
    assert!(err.contains("ValidatorsHash"), "{err}");

    // A good block with an extended commit that fails its basic checks.
    let mut ec = server
        .bs
        .load_block_extended_commit(5)
        .unwrap()
        .unwrap()
        .to_proto();
    ec.extended_signatures.clear();
    let err = rc
        .receive_bytes("p", &response(Some(block(5)), Some(ec)))
        .unwrap_err();
    assert!(err.contains("no signatures"), "{err}");

    // A good block that nobody asked for: the message is accepted, but
    // the pool does not keep the block.
    rc.receive_bytes("p", &response(Some(block(1)), None))
        .unwrap();
    rc.receive_bytes("p", &response(Some(block(2)), None))
        .unwrap();
    let (first, second, ext) = rc.pool().peek_two_blocks();
    assert!(first.is_none());
    assert!(second.is_none());
    assert!(ext.is_none());
    assert!(!rc.pool().has_two_blocks());
    assert_eq!(rc.pool().height(), 1);
    assert_eq!(client.bs.height(), 0);
}

#[test]
fn peer_that_lowers_its_reported_range_is_dropped_and_banned() {
    let (g, _server, _) = chain(1, 0);
    let client = open_node(&g, TestApp::default());
    let net = Arc::new(Net::default());
    let rc = reactor_for(&client, "client", &net);
    rc.receive_bytes("p", &blocksync::msgs::status_response(1, 10))
        .unwrap();
    assert_eq!(rc.pool().num_peers(), 1);
    assert_eq!(rc.pool().max_peer_height(), 10);
    // A status with base above height is refused before it reaches the
    // pool: the peer is disconnected by the caller.
    assert!(
        rc.receive_bytes("p", &blocksync::msgs::status_response(11, 10))
            .is_err()
    );
    assert_eq!(rc.pool().num_peers(), 1);
    // A lower height than before: the peer lied at least once.
    rc.receive_bytes("p", &blocksync::msgs::status_response(1, 9))
        .unwrap();
    assert_eq!(rc.pool().num_peers(), 0);
    assert_eq!(rc.pool().max_peer_height(), 0);
    assert!(rc.pool().is_peer_banned("p", std::time::Instant::now()));
    // A banned peer cannot rejoin with a new status.
    rc.receive_bytes("p", &blocksync::msgs::status_response(1, 20))
        .unwrap();
    assert_eq!(rc.pool().num_peers(), 0);
    // Discovery was told every range the peer claimed.
    let ranges = net.ranges.lock().unwrap().clone();
    assert_eq!(
        ranges,
        vec![
            ("client".to_owned(), "p".to_owned(), 1, 10),
            ("client".to_owned(), "p".to_owned(), 1, 9),
            ("client".to_owned(), "p".to_owned(), 1, 20),
        ]
    );
}

// ---------------------------------------------------------------------
// Block sync over real p2p connections.

use p2p::{NodeInfo, NodeKey, ProtocolVersion, Switch, SwitchConfig};

fn p2p_switch(seed: u8) -> Switch {
    let info = NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        network: "test-chain".into(),
        version: "0.38.17".into(),
        moniker: format!("node{seed}"),
        ..NodeInfo::default()
    };
    let cfg = SwitchConfig {
        listen_address: Some("tcp://127.0.0.1:0".into()),
        allow_duplicate_ip: true,
        mconn: p2p::MConnConfig {
            flush_throttle: std::time::Duration::from_millis(5),
            ..p2p::MConnConfig::default()
        },
        ..SwitchConfig::default()
    };
    Switch::new(cfg, NodeKey::from_seed(&[seed; 32]), info).unwrap()
}

/// A peer that claims the whole chain and serves every block with a
/// changed app hash.
struct Forger {
    bs: BlockStore,
    served: Mutex<Vec<i64>>,
}

impl p2p::Reactor for Forger {
    fn name(&self) -> String {
        "FORGER".into()
    }
    fn channels(&self) -> Vec<p2p::ChannelDescriptor> {
        vec![p2p::ChannelDescriptor {
            send_queue_capacity: 100,
            recv_message_capacity: blocksync::msgs::MAX_MSG_SIZE,
            ..p2p::ChannelDescriptor::new(blocksync::msgs::BLOCKSYNC_CHANNEL, 5)
        }]
    }
    fn add_peer(&self, peer: &Arc<p2p::Peer>) {
        let _ = peer.try_send(
            blocksync::msgs::BLOCKSYNC_CHANNEL,
            blocksync::msgs::status_response(self.bs.base(), self.bs.height()),
        );
    }
    fn receive(&self, env: p2p::Envelope) -> Result<(), String> {
        use celestia_core_proto::tendermint::blocksync as bc;
        use prost::Message as _;
        let msg = bc::Message::decode(env.message.as_slice()).map_err(|e| e.to_string())?;
        let reply = match msg.sum {
            Some(bc::message::Sum::StatusRequest(_)) => {
                blocksync::msgs::status_response(self.bs.base(), self.bs.height())
            }
            Some(bc::message::Sum::BlockRequest(r)) => {
                let mut block = self
                    .bs
                    .load_block(r.height)
                    .unwrap()
                    .unwrap()
                    .to_proto()
                    .unwrap();
                block.header.as_mut().unwrap().app_hash[0] ^= 1;
                self.served.lock().unwrap().push(r.height);
                blocksync::msgs::encode(bc::message::Sum::BlockResponse(bc::BlockResponse {
                    block: Some(block),
                    ext_commit: None,
                }))
            }
            _ => return Ok(()),
        };
        let _ = env.src.try_send(blocksync::msgs::BLOCKSYNC_CHANNEL, reply);
        Ok(())
    }
}

async fn eventually(mut f: impl FnMut() -> bool) {
    for _ in 0..400 {
        if f() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("condition not reached");
}

/// The reactor on real connections: the node asks the one peer it has,
/// gets blocks that the next block's commit does not sign, and the
/// switch disconnects that peer. With honest peers it then syncs the
/// chain, and peer discovery learns which blocks they hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_connections_drop_a_peer_that_serves_forged_blocks() {
    let (g, server, _) = chain(12, 0);
    let client = open_node(&g, TestApp::default());

    let forger_sw = p2p_switch(90);
    let forger = Arc::new(Forger {
        bs: server.bs.clone(),
        served: Mutex::new(Vec::new()),
    });
    forger_sw.add_reactor(forger.clone()).unwrap();
    forger_sw.start().await.unwrap();

    let mut honest = Vec::new();
    for seed in 91..94 {
        let sw = p2p_switch(seed);
        let r = Arc::new(
            Reactor::new(
                &server.state,
                server.bs.clone(),
                server.ss.clone(),
                0,
                ReactorOptions::default(),
            )
            .unwrap(),
        );
        sw.add_reactor(r).unwrap();
        sw.start().await.unwrap();
        honest.push(sw);
    }

    let client_sw = p2p_switch(95);
    let book = Arc::new(p2p::pex::AddrBook::new(None, false));
    client_sw.set_addr_book(book.clone());
    let rc = Arc::new(
        Reactor::new(
            &client.state,
            client.bs.clone(),
            client.ss.clone(),
            0,
            ReactorOptions::default(),
        )
        .unwrap(),
    );
    client_sw.add_reactor(rc.clone()).unwrap();
    client_sw.start().await.unwrap();

    // Only the forger at first.
    let forger_addr = forger_sw.net_address().unwrap();
    book.add_address(&forger_addr, &forger_addr).unwrap();
    client_sw
        .dial_peer_with_address(&forger_addr)
        .await
        .unwrap();
    let sync = {
        let rc = rc.clone();
        tokio::task::spawn_blocking(move || {
            let mut client = client;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            let state = client.state.clone();
            let out = rc
                .run_sync(state, &mut client.exec, false, true, &mut |_| {
                    std::time::Instant::now() > deadline
                })
                .unwrap();
            (out, client)
        })
    };
    eventually(|| client_sw.peers().is_empty()).await;
    let forger_id = forger_sw.node_id();
    assert!(
        rc.pool()
            .is_peer_banned(&forger_id.to_string(), std::time::Instant::now())
    );
    assert!(!forger.served.lock().unwrap().is_empty());
    assert_eq!(rc.pool().height(), 1, "no forged block was applied");
    assert_eq!(book.block_range(&forger_id), Some((1, 12)));
    assert_eq!(book.wanted_height(), 1);

    // Honest peers.
    for sw in &honest {
        let addr = sw.net_address().unwrap();
        book.add_address(&addr, &addr).unwrap();
        client_sw.dial_peer_with_address(&addr).await.unwrap();
    }
    let (out, client) = sync.await.unwrap();
    assert_eq!(out.reason, SwitchToConsensus::CaughtUp);
    assert_eq!(out.state.last_block_height, 11);
    assert_eq!(client.bs.height(), 11);
    assert_eq!(
        client.bs.load_block(11).unwrap().unwrap().header.app_hash,
        server.bs.load_block(11).unwrap().unwrap().header.app_hash
    );
    for sw in &honest {
        assert_eq!(book.block_range(&sw.node_id()), Some((1, 12)));
    }
    assert_eq!(book.wanted_height(), 0, "block sync needs no height now");

    client_sw.stop();
    forger_sw.stop();
    for sw in honest {
        sw.stop();
    }
}
