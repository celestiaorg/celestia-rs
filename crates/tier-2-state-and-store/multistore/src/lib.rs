//! Cosmos SDK commit multi-store primitives for celestia-rs.
//!
//! See `docs/specs/m2/multistore.md` for the API contract.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use encoding::varint;
use iavl::{NodeCache, NodeDb};
use ics23::commitment_proof::Proof as RawCommitmentProof;
use ics23::{ExistenceProof, HashOp, InnerOp, LeafOp, LengthOp};
use kvdb::{KvBackend, WriteBatch};
use prost::Message;

pub use iavl::{Hash, Version, node_lookups, set_count_node_lookups};
pub use kvdb;
pub use kvstore::ValueCache;

/// IAVL-backed key/value store mounted in a multi-store.
pub type KvStore = kvstore::Store;

/// Commitment information for one committed store version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitId {
    /// Committed store version.
    pub version: Version,
    /// Committed root hash.
    pub hash: Hash,
}

impl CommitId {
    /// Return the Cosmos SDK zero commit ID.
    #[must_use]
    pub fn zero() -> Self {
        Self {
            version: 0,
            hash: hash::sha256(&[]),
        }
    }

    /// Return true when this is the zero commit ID.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        *self == Self::zero()
    }
}

/// Store-specific commit information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreInfo {
    /// Mounted store name.
    pub name: String,
    /// Commit ID for this store. `None` is the empty commit ID (version 0,
    /// no hash) that a cosmos-sdk v0.46 memory store commits: it hashes as
    /// an empty root.
    pub commit_id: Option<CommitId>,
}

impl StoreInfo {
    /// The root hash this entry contributes to the app hash (empty for a
    /// memory store).
    #[must_use]
    pub fn hash(&self) -> &[u8] {
        self.commit_id.as_ref().map_or(&[], |id| &id.hash)
    }
}

/// Multi-store commit information for one app height.
#[derive(Debug, Clone, PartialEq)]
pub struct CommitInfo {
    /// Multi-store commit version.
    pub version: Version,
    /// Store commit infos sorted by store name.
    pub store_infos: Vec<StoreInfo>,
    /// Optional commit timestamp from the Cosmos SDK protobuf shape.
    pub timestamp: Option<prost_types::Timestamp>,
}

impl CommitInfo {
    /// Construct validated commit info and sort stores by name.
    pub fn new(version: Version, store_infos: Vec<StoreInfo>) -> Result<Self> {
        if version <= 0 {
            return Err(Error::InvalidVersion { version });
        }
        let store_infos = sorted_committed_store_infos(store_infos)?;
        Ok(Self {
            version,
            store_infos,
            timestamp: Some(go_zero_timestamp()),
        })
    }

    /// Return the Cosmos SDK app hash for this commit info.
    pub fn hash(&self) -> Result<Hash> {
        commit_info_hash(&self.store_infos)
    }

    /// Return this commit info as a commit ID.
    pub fn commit_id(&self) -> Result<CommitId> {
        Ok(CommitId {
            version: self.version,
            hash: self.hash()?,
        })
    }

    /// Return the SDK simple Merkle proof op for `store_name`.
    pub fn proof_op(&self, store_name: &str) -> Result<ics23_proofs::ProofOp> {
        proof_op_from_store_infos(&self.store_infos, store_name)
    }

    /// Return store info by name.
    #[must_use]
    pub fn store_info(&self, store_name: &str) -> Option<&StoreInfo> {
        self.store_infos
            .iter()
            .find(|store_info| store_info.name == store_name)
    }

    /// Encode this value as Cosmos SDK `CommitInfo` protobuf bytes.
    pub fn to_proto_bytes(&self) -> Result<Vec<u8>> {
        if self.version <= 0 {
            return Err(Error::InvalidVersion {
                version: self.version,
            });
        }
        let store_infos = sorted_committed_store_infos(self.store_infos.clone())?;
        Ok(RawCommitInfo {
            version: self.version,
            store_infos: store_infos.into_iter().map(RawStoreInfo::from).collect(),
            timestamp: self.timestamp,
        }
        .encode_to_vec())
    }

    /// Decode Cosmos SDK `CommitInfo` protobuf bytes.
    pub fn from_proto_bytes(bytes: &[u8]) -> Result<Self> {
        let raw = RawCommitInfo::decode(bytes)
            .map_err(|_| Error::MalformedProto("commit info decode failed"))?;
        if raw.version <= 0 {
            return Err(Error::InvalidVersion {
                version: raw.version,
            });
        }
        let mut store_infos = Vec::with_capacity(raw.store_infos.len());
        for raw_store_info in raw.store_infos {
            store_infos.push(StoreInfo::try_from(raw_store_info)?);
        }
        let mut commit_info = Self::new(raw.version, store_infos)?;
        commit_info.timestamp = raw.timestamp;
        Ok(commit_info)
    }
}

/// Mounted store kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    /// IAVL-backed persistent key/value store.
    Iavl,
    /// A cosmos-sdk v0.46 memory store (celestia-app v1 to v3): listed in
    /// every commit info with the empty commit ID. Its data is not kept
    /// here.
    Memory,
}

/// When committed versions are deleted (Cosmos SDK pruning semantics).
///
/// After the commit of every `interval`-th version, all versions except the
/// latest, the `keep_recent` before it and multiples of `keep_every` are
/// deleted. `interval == 0` disables pruning (archive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruningOptions {
    /// Versions kept below the latest one.
    pub keep_recent: u64,
    /// Additionally keep every version divisible by this (0 = none).
    pub keep_every: u64,
    /// Prune after every `interval` commits (0 = never prune).
    pub interval: u64,
}

impl PruningOptions {
    /// Keep every version.
    #[must_use]
    pub const fn nothing() -> Self {
        Self {
            keep_recent: 0,
            keep_every: 0,
            interval: 0,
        }
    }

    /// Keep only the latest version (in-memory default).
    #[must_use]
    pub const fn latest_only() -> Self {
        Self {
            keep_recent: 0,
            keep_every: 0,
            interval: 1,
        }
    }

    /// Go cosmos-sdk's `default` pruning strategy (`pruning = "default"` in
    /// `app.toml`; store `pruning/types/options.go`): the latest 362,880
    /// versions (about 3.5 weeks at 6 s blocks), pruned after every tenth
    /// commit.
    #[must_use]
    pub const fn sdk_default() -> Self {
        Self {
            keep_recent: 362_880,
            keep_every: 0,
            interval: 10,
        }
    }

    /// Validator-minimal policy (ADR 0002): the latest 100 versions, pruned
    /// after every commit. Pruning every commit spreads the deletes evenly; with
    /// the SDK's `interval = 10` each tenth commit deletes ten versions at
    /// once (2–4 s commit spikes at heavy load in the ADR 0002
    /// measurements).
    #[must_use]
    pub const fn validator() -> Self {
        Self {
            keep_recent: 100,
            keep_every: 0,
            interval: 1,
        }
    }

    /// True when `version` survives pruning at `latest`.
    #[must_use]
    pub fn retains(&self, version: Version, latest: Version) -> bool {
        if self.interval == 0 || version >= latest {
            return true;
        }
        let keep_recent = Version::try_from(self.keep_recent).unwrap_or(Version::MAX);
        let keep_every = Version::try_from(self.keep_every).unwrap_or(0);
        version >= latest.saturating_sub(keep_recent)
            || (keep_every > 0 && version % keep_every == 0)
    }

    /// The oldest version that [`Self::retains`] keeps for certain at
    /// `latest`: every version from it to `latest` survives, so a pruner
    /// need only look at older ones.
    #[must_use]
    pub fn retain_floor(&self, latest: Version) -> Version {
        if self.interval == 0 {
            return 1;
        }
        let keep_recent = Version::try_from(self.keep_recent).unwrap_or(Version::MAX);
        latest.saturating_sub(keep_recent).clamp(1, latest.max(1))
    }

    /// True when pruning runs after committing `version`.
    #[must_use]
    pub fn due(&self, version: Version) -> bool {
        self.interval > 0 && u64::try_from(version).is_ok_and(|v| v % self.interval == 0)
    }

    /// Whether a commit evicts the nodes it replaced from the node cache
    /// right away (#1082). It does when pruning keeps them for more than
    /// [`EVICT_AT_COMMIT_AFTER`] versions, or never deletes some of them.
    /// Otherwise pruning deletes them soon, and evicting them first only
    /// adds cache work while the next block runs: with `keep_recent` 100
    /// that cost 1 ms/block (5%) on mainnet blocks 2-50,001.
    #[must_use]
    pub const fn evicts_at_commit(&self) -> bool {
        self.interval == 0
            || self.keep_every > 0
            || self.keep_recent.saturating_add(self.interval) > EVICT_AT_COMMIT_AFTER
    }
}

/// Replaced nodes that pruning deletes within this many versions stay in
/// the node cache until it does ([`PruningOptions::evicts_at_commit`]).
/// At mainnet's rate of about 1,300 replaced nodes per version that is
/// about 330,000 nodes, a small part of the default cache.
pub const EVICT_AT_COMMIT_AFTER: u64 = 256;

/// Default IAVL node cache size (decoded nodes, shared by all stores):
/// at mainnet height ~560k, 4,000,000 nodes ran 6% faster than 781,250
/// (celestia-app's default) and as fast as 8,000,000.
pub const DEFAULT_NODE_CACHE_SIZE: usize = 4_000_000;

/// Default [`StoreOptions::value_cache_size`]: latest values cached across
/// the IAVL stores, about 300 B each for mainnet's records.
///
/// A block reads the same few thousand records every time (each
/// validator's staking, distribution and slashing records, the module
/// parameters, the accounts that pay fees), and each read walked its tree
/// from the root. At mainnet height 16.6M those walks were about 11% of
/// the block executor's CPU time; 200,000 entries served them as well as
/// 1,000,000 did.
pub const DEFAULT_VALUE_CACHE_SIZE: usize = 200_000;

/// Options of a storage-backed multi-store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreOptions {
    /// Pruning policy.
    pub pruning: PruningOptions,
    /// Decoded IAVL nodes cached across all stores (about 510 B of memory
    /// each, measured at mainnet height ~560k).
    pub node_cache_size: usize,
    /// Run the storage part of pruning (orphan scans and deletes) on a
    /// worker thread instead of inside [`Store::commit`] (see
    /// [`Store::wait_for_pruning`]). The pruned versions leave the trees at
    /// commit either way.
    pub background_pruning: bool,
    /// Latest values cached across all IAVL stores (0: off), below gas
    /// metering ([`kvstore::ValueCache`]).
    pub value_cache_size: usize,
    /// Check every value-cache hit against the tree; a difference panics.
    /// On by default in debug builds, so every test that reads state
    /// through a storage-backed multi-store compares the cache with the
    /// tree.
    pub value_cache_verify: bool,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            pruning: PruningOptions::validator(),
            node_cache_size: DEFAULT_NODE_CACHE_SIZE,
            background_pruning: false,
            value_cache_size: DEFAULT_VALUE_CACHE_SIZE,
            value_cache_verify: cfg!(debug_assertions),
        }
    }
}

/// Backend key of the latest committed version (Go: `s/latest`).
pub const LATEST_KEY: &[u8] = b"s/latest";
const METADATA_PREFIX: &[u8] = b"m/";

fn commit_info_key(version: Version) -> Vec<u8> {
    format!("s/{version}").into_bytes()
}

fn store_prefix(name: &str) -> Vec<u8> {
    format!("s/k:{name}/").into_bytes()
}

fn metadata_key(key: &[u8]) -> Vec<u8> {
    [METADATA_PREFIX, key].concat()
}

fn db_err(e: kvdb::Error) -> Error {
    Error::Db(e.0)
}

/// Cosmos SDK commit multi-store, in memory ([`Store::new`]) or backed by a
/// [`KvBackend`] ([`Store::open`]).
///
/// A storage-backed store writes all IAVL stores of a height, the commit
/// info, the latest-version pointer and staged metadata in **one** backend
/// batch, so a crash leaves either the previous or the new height on disk.
#[derive(Debug, Clone)]
pub struct Store {
    initial_version: Version,
    version: Version,
    stores: BTreeMap<String, KvStore>,
    /// Mounted [`StoreKind::Memory`] stores.
    memory_stores: BTreeSet<String>,
    last_commit_info: Option<CommitInfo>,
    history: BTreeMap<Version, CommitInfo>,
    db: Option<Arc<dyn KvBackend>>,
    cache: Arc<NodeCache>,
    pruning: PruningOptions,
    /// Metadata staged for the next commit batch (storage) or kept (memory).
    metadata: BTreeMap<Vec<u8>, Vec<u8>>,
    pending_metadata: Vec<(Vec<u8>, Vec<u8>)>,
    /// Block time recorded in the next commit info (Go `SetCommitHeader`).
    commit_timestamp: Option<prost_types::Timestamp>,
    /// Versions pruning must keep (in-flight snapshots), with pin counts.
    pins: Pins,
    /// Whether commits prune storage on a worker thread.
    background_pruning: bool,
    /// The running background prune, if any.
    pruner: Pruner,
    timings: CommitTimings,
    /// Latest-value cache of the IAVL stores, when enabled.
    values: Option<Arc<ValueCache>>,
}

/// Wall time of the steps of [`Store::commit`] on the committing thread,
/// summed over the commits of one store (benchmarks).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CommitTimings {
    /// Commits.
    pub commits: u64,
    /// Encoding the new nodes of every store into the commit batch.
    pub persist: std::time::Duration,
    /// The backend write of the commit batch.
    pub write: std::time::Duration,
    /// Pruning: all of it when synchronous; with background pruning, the
    /// wait for the previous prune, the plan and the hand-off.
    pub prune: std::time::Duration,
}

type Pins = Arc<Mutex<BTreeMap<Version, usize>>>;
type Pruner = Arc<PrunerSlot>;

/// The running background prune; finished (its result dropped) when the
/// last store clone holding it goes away, so it never outlives the store.
#[derive(Debug, Default)]
struct PrunerSlot(Mutex<Option<std::thread::JoinHandle<Result<()>>>>);

impl Drop for PrunerSlot {
    fn drop(&mut self) {
        if let Some(h) = self
            .0
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = h.join();
        }
    }
}

/// Keeps a committed version from being pruned while it is alive (see
/// [`Store::pin_version`]).
#[derive(Debug)]
pub struct VersionPin {
    pins: Pins,
    version: Version,
}

impl VersionPin {
    /// The pinned version.
    #[must_use]
    pub fn version(&self) -> Version {
        self.version
    }
}

impl Drop for VersionPin {
    fn drop(&mut self) {
        let mut pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = pins.get_mut(&self.version) {
            *count -= 1;
            if *count == 0 {
                pins.remove(&self.version);
            }
        }
    }
}

impl Store {
    /// Create an empty in-memory multi-store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            initial_version: 1,
            version: 0,
            stores: BTreeMap::new(),
            memory_stores: BTreeSet::new(),
            last_commit_info: None,
            history: BTreeMap::new(),
            db: None,
            cache: NodeCache::new(1),
            pruning: PruningOptions::latest_only(),
            metadata: BTreeMap::new(),
            pending_metadata: Vec::new(),
            commit_timestamp: None,
            pins: Pins::default(),
            background_pruning: false,
            pruner: Pruner::default(),
            timings: CommitTimings::default(),
            values: None,
        }
    }

    /// Create an empty in-memory multi-store with a custom first commit version.
    pub fn with_initial_version(initial_version: Version) -> Result<Self> {
        if initial_version <= 0 {
            return Err(Error::InvalidVersion {
                version: initial_version,
            });
        }
        Ok(Self {
            initial_version,
            ..Self::new()
        })
    }

    /// Create a storage-backed multi-store over `db`. Mount the stores, then
    /// call [`Self::load_latest_version`].
    #[must_use]
    pub fn open(db: Arc<dyn KvBackend>, options: StoreOptions) -> Self {
        Self {
            db: Some(db),
            cache: NodeCache::new(options.node_cache_size),
            pruning: options.pruning,
            background_pruning: options.background_pruning,
            values: (options.value_cache_size > 0)
                .then(|| ValueCache::new(options.value_cache_size, options.value_cache_verify)),
            ..Self::new()
        }
    }

    /// The backend of a storage-backed store.
    #[must_use]
    pub fn backend(&self) -> Option<&Arc<dyn KvBackend>> {
        self.db.as_ref()
    }

    /// The shared node cache (diagnostics).
    #[must_use]
    pub fn node_cache(&self) -> &Arc<NodeCache> {
        &self.cache
    }

    /// The pruning policy.
    #[must_use]
    pub fn pruning(&self) -> PruningOptions {
        self.pruning
    }

    /// Replace the pruning policy.
    pub fn set_pruning(&mut self, pruning: PruningOptions) {
        self.pruning = pruning;
    }

    fn new_kv_store(&self, name: &str) -> Result<KvStore> {
        let mut store = match &self.db {
            None => KvStore::with_initial_version(self.initial_version)?,
            Some(db) => {
                let ndb = NodeDb::new(Arc::clone(db), store_prefix(name), Arc::clone(&self.cache));
                let mut tree = iavl::Tree::open(ndb)?;
                tree.set_initial_version(self.initial_version)?;
                KvStore::from_tree(tree)
            }
        };
        store.set_value_cache(self.values.clone());
        Ok(store)
    }

    /// The latest-value cache, when enabled.
    #[must_use]
    pub fn value_cache(&self) -> Option<&Arc<ValueCache>> {
        self.values.as_ref()
    }

    /// Mount a new store under `name`.
    pub fn mount_store(&mut self, name: impl Into<String>, kind: StoreKind) -> Result<()> {
        let name = name.into();
        validate_store_name(&name)?;
        if self.stores.contains_key(&name) || self.memory_stores.contains(&name) {
            return Err(Error::DuplicateStoreName(name));
        }
        match kind {
            StoreKind::Iavl => {
                let store = self.new_kv_store(&name)?;
                self.stores.insert(name, store);
            }
            StoreKind::Memory => {
                self.memory_stores.insert(name);
            }
        }
        Ok(())
    }

    /// Mount a new, empty store whose first commit is `initial_version`:
    /// a store added mid-chain by a store upgrade (Go `StoreUpgrades.Added`,
    /// which loads the new IAVL store with `InitialVersion = version + 1`).
    pub fn mount_store_at(
        &mut self,
        name: impl Into<String>,
        kind: StoreKind,
        initial_version: Version,
    ) -> Result<()> {
        let name = name.into();
        self.mount_store(name.clone(), kind)?;
        if let Some(store) = self.stores.get_mut(&name) {
            store.tree_mut().set_initial_version(initial_version)?;
        }
        Ok(())
    }

    /// [`Self::mount_store_at`] for a store that cosmos-sdk v0.46 adds
    /// (iavl v0.19): the nodes of its first commit carry version 1
    /// ([`iavl::Tree::set_initial_version_v019`]).
    pub fn mount_iavl_store_at_v019(
        &mut self,
        name: impl Into<String>,
        initial_version: Version,
    ) -> Result<()> {
        let name = name.into();
        self.mount_store(name.clone(), StoreKind::Iavl)?;
        if let Some(store) = self.stores.get_mut(&name) {
            store.tree_mut().set_initial_version_v019(initial_version)?;
        }
        Ok(())
    }

    /// Remove a store from the commit set, as a store upgrade's deleted
    /// store (Go `StoreUpgrades.Deleted`): no later commit info lists it.
    /// Its committed versions stay in storage, readable through the
    /// commit infos that list it.
    pub fn remove_store(&mut self, name: &str) -> Result<()> {
        if self.stores.remove(name).is_none() {
            return Err(Error::UnknownStore(name.to_owned()));
        }
        Ok(())
    }

    /// Unmount a store that holds no committed version (e.g. one the
    /// state's app version does not have yet).
    pub fn unmount_store(&mut self, name: &str) -> Result<()> {
        if self.memory_stores.remove(name) {
            return Ok(());
        }
        let Some(store) = self.stores.get(name) else {
            return Err(Error::UnknownStore(name.to_owned()));
        };
        if !store.tree().available_versions().is_empty() {
            return Err(Error::Corrupted(format!(
                "cannot unmount store {name} with committed versions"
            )));
        }
        self.stores.remove(name);
        Ok(())
    }

    /// Load the latest committed version from storage (Go
    /// `LoadLatestVersion`) and return its commit ID. Every mounted store is
    /// positioned at that version and checked against the stored commit
    /// info; stores missing from it (added later) start empty at the next
    /// version. A no-op returning the zero commit ID for in-memory stores
    /// and fresh databases.
    pub fn load_latest_version(&mut self) -> Result<CommitId> {
        let Some(db) = &self.db else {
            return self.last_commit_id();
        };
        let latest = match db.get(LATEST_KEY).map_err(db_err)? {
            None => 0,
            Some(raw) => Version::from_be_bytes(
                raw.as_slice()
                    .try_into()
                    .map_err(|_| Error::InvalidCommitInfo("latest version encoding"))?,
            ),
        };
        if latest == 0 {
            for (name, store) in &self.stores {
                if !store.tree().available_versions().is_empty() {
                    return Err(Error::Corrupted(format!(
                        "store {name} has versions but no commit info"
                    )));
                }
            }
            return self.last_commit_id();
        }
        let info = self.read_commit_info(latest)?;
        for (name, store) in &mut self.stores {
            let tree = store.tree_mut();
            if let Some(store_info) = info.store_info(name) {
                tree.load_version(latest)?;
                if store_info.commit_id.map(|id| id.hash) != Some(tree.root_hash()) {
                    return Err(Error::Corrupted(format!(
                        "store {name} root does not match commit info at {latest}"
                    )));
                }
            } else {
                if !tree.available_versions().is_empty() {
                    return Err(Error::Corrupted(format!(
                        "store {name} has versions but is not in commit info"
                    )));
                }
                tree.set_initial_version(latest + 1)?;
            }
        }
        for store_info in &info.store_infos {
            let mounted = match store_info.commit_id {
                Some(_) => self.stores.contains_key(&store_info.name),
                None => self.memory_stores.contains(&store_info.name),
            };
            if !mounted {
                return Err(Error::UnknownStore(store_info.name.clone()));
            }
        }
        self.version = latest;
        self.last_commit_info = Some(info);
        self.last_commit_id()
    }

    /// The commit info of the latest version in the database, read without
    /// any mounted store (to choose which stores to mount before
    /// [`Self::load_latest_version`]). `None` for in-memory stores and
    /// fresh databases.
    pub fn stored_latest_commit_info(&self) -> Result<Option<CommitInfo>> {
        let Some(db) = &self.db else {
            return Ok(None);
        };
        let latest = match db.get(LATEST_KEY).map_err(db_err)? {
            None => return Ok(None),
            Some(raw) => Version::from_be_bytes(
                raw.as_slice()
                    .try_into()
                    .map_err(|_| Error::InvalidCommitInfo("latest version encoding"))?,
            ),
        };
        if latest == 0 {
            return Ok(None);
        }
        self.read_commit_info(latest).map(Some)
    }

    fn read_commit_info(&self, version: Version) -> Result<CommitInfo> {
        let Some(db) = &self.db else {
            return self
                .history
                .get(&version)
                .cloned()
                .ok_or(Error::VersionNotFound { version });
        };
        let raw = db
            .get(&commit_info_key(version))
            .map_err(db_err)?
            .ok_or(Error::VersionNotFound { version })?;
        CommitInfo::from_proto_bytes(&raw)
    }

    /// Return true when a store is mounted under `name`, as an IAVL store
    /// or as a memory store.
    #[must_use]
    pub fn has_store(&self, name: &str) -> bool {
        self.stores.contains_key(name) || self.memory_stores.contains(name)
    }

    /// Return mounted IAVL store names in lexicographic order.
    #[must_use]
    pub fn store_names(&self) -> Vec<&str> {
        self.stores.keys().map(String::as_str).collect()
    }

    /// Return an immutable mounted store by name.
    pub fn get_store(&self, name: &str) -> Result<&KvStore> {
        self.stores
            .get(name)
            .ok_or_else(|| Error::UnknownStore(name.to_owned()))
    }

    /// Return a mutable mounted store by name.
    pub fn get_store_mut(&mut self, name: &str) -> Result<&mut KvStore> {
        self.stores
            .get_mut(name)
            .ok_or_else(|| Error::UnknownStore(name.to_owned()))
    }

    /// Return the latest committed multi-store version.
    #[must_use]
    pub fn version(&self) -> Version {
        self.version
    }

    /// Return the latest multi-store commit ID.
    pub fn last_commit_id(&self) -> Result<CommitId> {
        self.last_commit_info
            .as_ref()
            .map_or_else(|| Ok(CommitId::zero()), CommitInfo::commit_id)
    }

    /// Return the latest multi-store commit info.
    #[must_use]
    pub fn last_commit_info(&self) -> Option<&CommitInfo> {
        self.last_commit_info.as_ref()
    }

    /// Return the app hash for current mounted store working roots.
    pub fn working_hash(&self) -> Result<Hash> {
        commit_info_hash(&self.working_store_infos())
    }

    /// Stage `value` under application metadata `key`; it is written in the
    /// next commit's batch (storage) and readable immediately.
    pub fn set_metadata(&mut self, key: &[u8], value: Vec<u8>) {
        self.metadata.insert(key.to_vec(), value.clone());
        self.pending_metadata.push((key.to_vec(), value));
    }

    /// Application metadata written by [`Self::set_metadata`].
    pub fn get_metadata(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(value) = self.metadata.get(key) {
            return Ok(Some(value.clone()));
        }
        match &self.db {
            Some(db) => db.get(&metadata_key(key)).map_err(db_err),
            None => Ok(None),
        }
    }

    /// Commit every mounted store and return the multi-store commit ID.
    pub fn commit(&mut self) -> Result<CommitId> {
        let next_version = if self.version == 0 && self.initial_version > 1 {
            self.initial_version
        } else {
            self.version.checked_add(1).ok_or(Error::InvalidVersion {
                version: self.version,
            })?
        };
        if next_version <= 0 {
            return Err(Error::InvalidVersion {
                version: next_version,
            });
        }

        let started = std::time::Instant::now();
        let mut batch = WriteBatch::new();
        let mut store_infos = self.memory_store_infos();
        for (name, store) in &mut self.stores {
            let commit = store.save_version_to(&mut batch)?;
            store_infos.push(StoreInfo {
                name: name.clone(),
                commit_id: Some(CommitId {
                    version: next_version,
                    hash: commit.root_hash,
                }),
            });
        }

        let mut commit_info = CommitInfo::new(next_version, store_infos)?;
        if let Some(ts) = self.commit_timestamp.take() {
            commit_info.timestamp = Some(ts);
        }
        let commit_id = commit_info.commit_id()?;
        let persisted = std::time::Instant::now();
        if let Some(db) = &self.db {
            batch.put(commit_info_key(next_version), commit_info.to_proto_bytes()?);
            batch.put(LATEST_KEY, next_version.to_be_bytes().to_vec());
            for (key, value) in self.pending_metadata.drain(..) {
                batch.put(metadata_key(&key), value);
            }
            db.write(batch).map_err(db_err)?;
        } else {
            self.pending_metadata.clear();
            self.history.insert(next_version, commit_info.clone());
        }
        let written = std::time::Instant::now();
        self.version = next_version;
        self.last_commit_info = Some(commit_info);
        self.evict_and_prune(next_version)?;
        self.timings.commits += 1;
        self.timings.persist += persisted.duration_since(started);
        self.timings.write += written.duration_since(persisted);
        self.timings.prune += written.elapsed();
        Ok(commit_id)
    }

    /// After `commit` writes version `next_version`: drop replaced nodes
    /// from the node cache and prune when due.
    fn evict_and_prune(&mut self, next_version: i64) -> Result<()> {
        // The nodes this commit replaced leave the node cache now that the
        // batch holding their successors is written (#1082): retained
        // versions still reach them, but only through storage. With short
        // retention pruning removes them soon, so they stay until then.
        let evict = self.pruning.evicts_at_commit();
        let evictions: Vec<iavl::CacheEviction> = self
            .stores
            .values_mut()
            .map(KvStore::take_cache_evictions)
            .filter(|e| evict && !e.is_empty())
            .collect();
        let due = self.pruning.due(next_version);
        if self.background_pruning && self.db.is_some() {
            if due || !evictions.is_empty() {
                self.prune_in_background(due, evictions)?;
            }
        } else {
            for eviction in evictions {
                eviction.run();
            }
            if due {
                self.prune()?;
            }
        }
        Ok(())
    }

    /// Step timings of every commit so far.
    #[must_use]
    pub fn commit_timings(&self) -> CommitTimings {
        self.timings
    }

    /// Keeps committed `version` from being pruned until the returned pin
    /// is dropped. Go's pruning manager does the same for a state-sync
    /// snapshot height (`HandleSnapshotHeight` is called once the snapshot
    /// is done; until then `GetPruningHeight` stops below it), so a
    /// snapshot written in the background never loses its version.
    #[must_use]
    pub fn pin_version(&self, version: Version) -> VersionPin {
        *self
            .pins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(version)
            .or_default() += 1;
        VersionPin {
            pins: Arc::clone(&self.pins),
            version,
        }
    }

    /// Delete every version the pruning policy no longer retains, in one
    /// backend batch. Pinned versions ([`Self::pin_version`]) are kept.
    /// Returns the deleted versions.
    ///
    /// The batch is a deferred write ([`KvBackend::write_deferred`]): the
    /// next commit makes it durable. A crash that loses it leaves the
    /// versions on disk and the next pruning deletes them. Go's IAVL does
    /// not fsync its batches by default either (`Options.Sync` is false).
    pub fn prune(&mut self) -> Result<Vec<Version>> {
        self.wait_for_pruning()?;
        let (plans, deleted) = self.plan_prune();
        let mut batch = WriteBatch::new();
        for (name, plan) in &plans {
            plan.write_to(&mut batch)?;
            if let Some(store) = self.stores.get_mut(name) {
                store.forget_versions(plan);
            }
        }
        if let Some(db) = &self.db {
            for version in &deleted {
                batch.delete(commit_info_key(*version));
            }
            if !batch.is_empty() {
                batch.sort_by_key();
                db.write_deferred(batch).map_err(db_err)?;
            }
        }
        Ok(deleted.into_iter().collect())
    }

    /// The prune plan of every store and the union of their deleted
    /// versions.
    fn plan_prune(&self) -> (Vec<(String, iavl::PrunePlan)>, BTreeSet<Version>) {
        let latest = self.version;
        let pruning = self.pruning;
        let pinned: BTreeSet<Version> = self
            .pins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect();
        // Versions from the floor up are retained: planning looks only at
        // the older ones (a few per prune), not every retained version.
        let floor = pruning.retain_floor(latest);
        let mut deleted = BTreeSet::new();
        let plans: Vec<(String, iavl::PrunePlan)> = self
            .stores
            .iter()
            .map(|(name, store)| {
                let plan = store
                    .tree()
                    .plan_prune_below(floor, |v| pruning.retains(v, latest) || pinned.contains(&v));
                deleted.extend(plan.versions());
                (name.clone(), plan)
            })
            .collect();
        (plans, deleted)
    }

    /// [`Self::prune`] (when `due`) with the storage work on a worker
    /// thread: the versions leave the trees now; their roots, orphan
    /// records, nodes and commit infos are deleted by the worker in one
    /// batch. The worker first drops `evictions` from the node cache. A
    /// previous background prune is finished first (its error is returned
    /// here), so every path that waits for pruning (rollback, the next
    /// commit's prune) also waits for the evictions.
    fn prune_in_background(
        &mut self,
        due: bool,
        evictions: Vec<iavl::CacheEviction>,
    ) -> Result<()> {
        self.wait_for_pruning()?;
        let (plans, deleted) = if due {
            self.plan_prune()
        } else {
            (Vec::new(), BTreeSet::new())
        };
        if deleted.is_empty() && evictions.is_empty() {
            return Ok(());
        }
        for (name, plan) in &plans {
            if let Some(store) = self.stores.get_mut(name) {
                store.forget_versions(plan);
            }
        }
        let Some(db) = self.db.clone() else {
            return Ok(());
        };
        let handle = std::thread::Builder::new()
            .name("iavl-prune".into())
            .spawn(move || {
                for eviction in evictions {
                    eviction.run();
                }
                let mut batch = WriteBatch::new();
                for (_, plan) in &plans {
                    plan.write_to(&mut batch)?;
                }
                for version in &deleted {
                    batch.delete(commit_info_key(*version));
                }
                if batch.is_empty() {
                    return Ok(());
                }
                // In key order: the plans queue each orphan record next
                // to its node, and RocksDB's memtable takes keys that
                // jump between the two ranges several times slower.
                batch.sort_by_key();
                db.write_deferred(batch).map_err(db_err)
            })
            .map_err(|e| Error::Db(format!("start the pruning thread: {e}")))?;
        *self.pruner.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
        Ok(())
    }

    /// Waits for a background prune to finish and returns its result.
    pub fn wait_for_pruning(&self) -> Result<()> {
        let handle = self
            .pruner
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match handle {
            None => Ok(()),
            Some(h) => h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
        }
    }

    /// Go `rootmulti.Store.RollbackToVersion`: deletes every version above
    /// `target` in every store and makes `target` the latest commit, in one
    /// backend batch. Uncommitted changes are discarded.
    pub fn rollback_to_version(&mut self, target: Version) -> Result<CommitId> {
        self.wait_for_pruning()?;
        if target <= 0 {
            return Err(Error::InvalidVersion { version: target });
        }
        let info = self.read_commit_info(target)?;
        let mut batch = WriteBatch::new();
        for store in self.stores.values_mut() {
            let tree = store.tree_mut();
            if tree.available_versions().contains(&target) {
                tree.rollback_to(target, &mut batch)?;
            } else {
                // A store added after `target`: it did not exist yet.
                tree.rollback_to(0, &mut batch)?;
            }
        }
        if let Some(db) = &self.db {
            for v in target + 1..=self.version {
                batch.delete(commit_info_key(v));
            }
            batch.put(LATEST_KEY, target.to_be_bytes().to_vec());
            db.write(batch).map_err(db_err)?;
        } else {
            self.history.retain(|v, _| *v <= target);
        }
        self.version = target;
        self.last_commit_info = Some(info);
        self.last_commit_id()
    }

    /// Committed versions available in every store, ascending.
    #[must_use]
    pub fn available_versions(&self) -> Vec<Version> {
        let mut stores = self.stores.values();
        let Some(first) = stores.next() else {
            return Vec::new();
        };
        let mut versions: BTreeSet<Version> =
            first.tree().available_versions().into_iter().collect();
        for store in stores {
            let other: BTreeSet<Version> = store.tree().available_versions().into_iter().collect();
            versions.retain(|v| other.contains(v));
        }
        versions.into_iter().collect()
    }

    /// Sets the block time recorded in the next commit's commit info (Go
    /// `rootmulti.Store.SetCommitHeader`). Not part of the app hash; read
    /// back by historical queries as the block time.
    pub fn set_commit_timestamp(&mut self, timestamp: prost_types::Timestamp) {
        self.commit_timestamp = Some(timestamp);
    }

    /// A read-only view of committed `version` (Go
    /// `CacheMultiStoreWithVersion`): every store positioned at `version`;
    /// stores that did not exist yet at `version` are empty. Fails when the
    /// version is unknown or pruned. The view must never be committed.
    pub fn view_at(&self, version: Version) -> Result<Store> {
        let info = self.read_commit_info(version)?;
        let mut stores = BTreeMap::new();
        for (name, store) in &self.stores {
            let tree = store.tree();
            let view = if tree.version_exists(version) {
                tree.snapshot_at(version)?
            } else if info.store_info(name).is_some() {
                return Err(Error::VersionNotFound { version });
            } else {
                iavl::Tree::new()
            };
            stores.insert(name.clone(), KvStore::from_tree(view));
        }
        let mut history = BTreeMap::new();
        if self.db.is_none() {
            history.insert(version, info.clone());
        }
        Ok(Store {
            initial_version: self.initial_version,
            version,
            stores,
            memory_stores: self.memory_stores.clone(),
            last_commit_info: Some(info),
            history,
            db: self.db.clone(),
            cache: Arc::clone(&self.cache),
            pruning: PruningOptions::nothing(),
            metadata: BTreeMap::new(),
            pending_metadata: Vec::new(),
            commit_timestamp: None,
            pins: Pins::default(),
            background_pruning: false,
            pruner: Pruner::default(),
            timings: CommitTimings::default(),
            values: None,
        })
    }

    /// The stores [`Self::view_at`] leaves empty because they did not exist
    /// at `version` (no tree version and absent from its commit info: a
    /// store added by a later upgrade). Go's `CacheMultiStoreWithVersion`
    /// swallows their load error and keeps a nil store there.
    pub fn absent_at(&self, version: Version) -> Result<Vec<String>> {
        let info = self.read_commit_info(version)?;
        Ok(self
            .stores
            .iter()
            .filter(|(name, store)| {
                !store.tree().version_exists(version) && info.store_info(name).is_none()
            })
            .map(|(name, _)| name.clone())
            .collect())
    }

    /// Return historical commit info by version.
    pub fn get_commit_info(&self, version: Version) -> Result<CommitInfo> {
        self.read_commit_info(version)
    }

    /// Export every IAVL store that the commit info of `version` lists,
    /// sorted by store name (the SDK snapshot order). A store mounted for
    /// a store upgrade at the next height (its first version is
    /// `version + 1`) is not part of that state: Go snapshots the height
    /// before the upgrading binary mounts it.
    pub fn export(&self, version: Version) -> Result<Vec<(String, iavl::Exporter)>> {
        if version <= 0 || version > self.version {
            return Err(Error::InvalidVersion { version });
        }
        let info = self.read_commit_info(version)?;
        self.stores
            .iter()
            .filter(|(name, _)| {
                info.store_info(name)
                    .is_some_and(|store_info| store_info.commit_id.is_some())
            })
            .map(|(name, store)| Ok((name.clone(), store.tree().export(version)?)))
            .collect()
    }

    /// Start restoring a snapshot taken at `version` into this (empty)
    /// store. See [`Restorer`].
    pub fn restore(&mut self, version: Version) -> Result<Restorer<'_>> {
        if version <= 0 {
            return Err(Error::InvalidVersion { version });
        }
        if self.version != 0 {
            return Err(Error::InvalidVersion {
                version: self.version,
            });
        }
        if let Some(db) = &self.db {
            // Remove leftovers of an interrupted restore.
            let mut batch = WriteBatch::new();
            for name in self.stores.keys() {
                for item in db
                    .prefix_range(&store_prefix(name), false)
                    .map_err(db_err)?
                {
                    batch.delete(item.map_err(db_err)?.0);
                }
            }
            if !batch.is_empty() {
                db.write(batch).map_err(db_err)?;
            }
        }
        Ok(Restorer {
            store: self,
            version,
            current: None,
            imported: BTreeMap::new(),
            batch: WriteBatch::new(),
        })
    }

    /// Create a clone-backed cache multi-store.
    #[must_use]
    pub fn cache_multi_store(&self) -> CacheMultiStore {
        CacheMultiStore {
            stores: self.stores.clone(),
        }
    }

    /// Apply a cache multi-store to this parent store.
    pub fn apply_cache(&mut self, cache: CacheMultiStore) -> Result<()> {
        cache.write(self)
    }

    fn working_store_infos(&self) -> Vec<StoreInfo> {
        let mut infos = self.memory_store_infos();
        infos.extend(self.stores.iter().map(|(name, store)| StoreInfo {
            name: name.clone(),
            commit_id: Some(CommitId {
                version: store.version(),
                hash: store.root_hash(),
            }),
        }));
        infos
    }

    fn memory_store_infos(&self) -> Vec<StoreInfo> {
        self.memory_stores
            .iter()
            .map(|name| StoreInfo {
                name: name.clone(),
                commit_id: None,
            })
            .collect()
    }
}

/// Imports a snapshot stream store by store (Go `rootmulti.Store.Restore`).
///
/// Nodes are written while importing; the commit info and the
/// latest-version pointer are written by [`Restorer::finish`] in the same
/// batch as the store roots, so an interrupted restore leaves the store
/// empty (the leftovers are wiped by the next [`Store::restore`]).
#[derive(Debug)]
pub struct Restorer<'a> {
    store: &'a mut Store,
    version: Version,
    current: Option<(String, iavl::Importer)>,
    imported: BTreeMap<String, iavl::Tree>,
    batch: WriteBatch,
}

impl Restorer<'_> {
    fn finish_current(&mut self) -> Result<()> {
        if let Some((name, importer)) = self.current.take() {
            let tree = importer.commit(&mut self.batch)?;
            self.imported.insert(name, tree);
        }
        Ok(())
    }

    /// Begin the nodes of store `name`.
    pub fn start_store(&mut self, name: &str) -> Result<()> {
        self.finish_current()?;
        if !self.store.stores.contains_key(name) {
            return Err(Error::UnknownStore(name.to_owned()));
        }
        if self.imported.contains_key(name) {
            return Err(Error::DuplicateStoreName(name.to_owned()));
        }
        let ndb = self
            .store
            .stores
            .get(name)
            .and_then(|s| s.tree().node_db().cloned());
        self.current = Some((name.to_owned(), iavl::Importer::new(ndb, self.version)?));
        Ok(())
    }

    /// Add the next node of the current store.
    pub fn add_node(&mut self, node: iavl::ExportNode) -> Result<()> {
        match &mut self.current {
            Some((_, importer)) => Ok(importer.add(node)?),
            None => Err(Error::InvalidCommitInfo("snapshot node before store item")),
        }
    }

    /// Finish the restore: every mounted store must have been imported.
    /// Writes roots + commit info atomically and loads the restored version.
    pub fn finish(mut self) -> Result<CommitId> {
        self.finish_current()?;
        let mut store_infos = self.store.memory_store_infos();
        for name in self.store.stores.keys() {
            let tree = self
                .imported
                .get(name)
                .ok_or_else(|| Error::UnknownStore(name.clone()))?;
            store_infos.push(StoreInfo {
                name: name.clone(),
                commit_id: Some(CommitId {
                    version: self.version,
                    hash: tree.root_hash(),
                }),
            });
        }
        let info = CommitInfo::new(self.version, store_infos)?;
        if let Some(db) = &self.store.db {
            let mut batch = std::mem::take(&mut self.batch);
            batch.put(commit_info_key(self.version), info.to_proto_bytes()?);
            batch.put(LATEST_KEY, self.version.to_be_bytes().to_vec());
            for (key, value) in self.store.pending_metadata.drain(..) {
                batch.put(metadata_key(&key), value);
            }
            db.write(batch).map_err(db_err)?;
        } else {
            self.store.history.insert(self.version, info.clone());
        }
        for (name, tree) in std::mem::take(&mut self.imported) {
            if let Some(store) = self.store.stores.get_mut(&name) {
                *store = KvStore::from_tree(tree);
                store.set_value_cache(self.store.values.clone());
            }
        }
        self.store.version = self.version;
        self.store.last_commit_info = Some(info);
        self.store.last_commit_id()
    }
}

impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}

/// Clone-backed write-back cache multi-store.
#[derive(Debug, Clone)]
pub struct CacheMultiStore {
    stores: BTreeMap<String, KvStore>,
}

impl CacheMultiStore {
    /// Return true when a store is mounted under `name`.
    #[must_use]
    pub fn has_store(&self, name: &str) -> bool {
        self.stores.contains_key(name)
    }

    /// Return cached store names in lexicographic order.
    #[must_use]
    pub fn store_names(&self) -> Vec<&str> {
        self.stores.keys().map(String::as_str).collect()
    }

    /// Return an immutable cached store by name.
    pub fn get_store(&self, name: &str) -> Result<&KvStore> {
        self.stores
            .get(name)
            .ok_or_else(|| Error::UnknownStore(name.to_owned()))
    }

    /// Return a mutable cached store by name.
    pub fn get_store_mut(&mut self, name: &str) -> Result<&mut KvStore> {
        self.stores
            .get_mut(name)
            .ok_or_else(|| Error::UnknownStore(name.to_owned()))
    }

    /// Flush cached store states into `parent`.
    pub fn write(self, parent: &mut Store) -> Result<()> {
        for (name, store) in self.stores {
            let parent_store = parent
                .stores
                .get_mut(&name)
                .ok_or_else(|| Error::UnknownStore(name.clone()))?;
            *parent_store = store;
        }
        Ok(())
    }

    /// Drop this cache without mutating the parent.
    pub fn discard(self) {}
}

/// Errors returned by multi-store helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A store name was empty.
    EmptyStoreName,
    /// A store name was mounted or decoded more than once.
    DuplicateStoreName(String),
    /// A store name is not mounted or not present in commit info.
    UnknownStore(String),
    /// A version was not positive where a committed version was required.
    InvalidVersion {
        /// Invalid version.
        version: Version,
    },
    /// Historical commit info was not found.
    VersionNotFound {
        /// Requested version.
        version: Version,
    },
    /// Commit info was structurally invalid.
    InvalidCommitInfo(&'static str),
    /// Protobuf bytes could not be decoded.
    MalformedProto(&'static str),
    /// Underlying key/value store error.
    Kv(kvstore::Error),
    /// Underlying IAVL error.
    Iavl(iavl::Error),
    /// Underlying simple Merkle error.
    Merkle(merkle::Error),
    /// Underlying ICS-23 proof error.
    Proof(ics23_proofs::Error),
    /// Storage backend error.
    Db(String),
    /// Persisted state is inconsistent.
    Corrupted(String),
}

impl From<kvstore::Error> for Error {
    fn from(value: kvstore::Error) -> Self {
        Self::Kv(value)
    }
}

impl From<iavl::Error> for Error {
    fn from(value: iavl::Error) -> Self {
        Self::Iavl(value)
    }
}

impl From<merkle::Error> for Error {
    fn from(value: merkle::Error) -> Self {
        Self::Merkle(value)
    }
}

impl From<ics23_proofs::Error> for Error {
    fn from(value: ics23_proofs::Error) -> Self {
        Self::Proof(value)
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::EmptyStoreName => f.write_str("empty store name"),
            Self::DuplicateStoreName(name) => write!(f, "duplicate store name: {name}"),
            Self::UnknownStore(name) => write!(f, "unknown store: {name}"),
            Self::InvalidVersion { version } => write!(f, "invalid version: {version}"),
            Self::VersionNotFound { version } => write!(f, "version not found: {version}"),
            Self::InvalidCommitInfo(message) => write!(f, "invalid commit info: {message}"),
            Self::MalformedProto(message) => write!(f, "malformed protobuf: {message}"),
            Self::Kv(err) => write!(f, "kvstore: {err}"),
            Self::Iavl(err) => write!(f, "iavl: {err}"),
            Self::Merkle(err) => write!(f, "merkle: {err}"),
            Self::Proof(err) => write!(f, "proof: {err}"),
            Self::Db(err) => write!(f, "storage: {err}"),
            Self::Corrupted(err) => write!(f, "corrupted state: {err}"),
        }
    }
}

impl std::error::Error for Error {}

/// Result alias for multi-store helpers.
pub type Result<T> = core::result::Result<T, Error>;

/// Return the Cosmos SDK app hash for store commit infos.
pub fn commit_info_hash(store_infos: &[StoreInfo]) -> Result<Hash> {
    let store_infos = sorted_store_infos(store_infos.to_vec())?;
    if store_infos.is_empty() {
        return Ok(hash::sha256(&[]));
    }
    let leaves = simple_map_leaves(&store_infos);
    Ok(merkle::root_from_byte_slices(&leaves))
}

/// Return the SDK simple Merkle proof op for `store_name`.
pub fn proof_op_from_store_infos(
    store_infos: &[StoreInfo],
    store_name: &str,
) -> Result<ics23_proofs::ProofOp> {
    validate_store_name(store_name)?;
    let store_infos = sorted_store_infos(store_infos.to_vec())?;
    let leaves = simple_map_leaves(&store_infos);
    let (_, proofs) = merkle::proofs_from_byte_slices(&leaves);
    let Some((index, store_info)) = store_infos
        .iter()
        .enumerate()
        .find(|(_, store_info)| store_info.name == store_name)
    else {
        return Err(Error::UnknownStore(store_name.to_owned()));
    };
    let proof = proofs
        .get(index)
        .ok_or(Error::InvalidCommitInfo("missing simple Merkle proof"))?;
    let commitment_proof = ics23::CommitmentProof {
        proof: Some(RawCommitmentProof::Exist(ExistenceProof {
            key: store_info.name.as_bytes().to_vec(),
            value: store_info.hash().to_vec(),
            leaf: Some(LeafOp {
                hash: HashOp::Sha256.into(),
                prehash_key: HashOp::NoHash.into(),
                prehash_value: HashOp::Sha256.into(),
                length: LengthOp::VarProto.into(),
                prefix: vec![0],
            }),
            path: inner_ops_from_simple_proof(proof)?,
        })),
    };
    Ok(ics23_proofs::ProofOp {
        field_type: ics23_proofs::PROOF_OP_SIMPLE_MERKLE_COMMITMENT.to_owned(),
        key: store_info.name.as_bytes().to_vec(),
        data: commitment_proof.encode_to_vec(),
    })
}

fn sorted_store_infos(mut store_infos: Vec<StoreInfo>) -> Result<Vec<StoreInfo>> {
    let mut names = BTreeSet::new();
    for store_info in &store_infos {
        validate_store_name(&store_info.name)?;
        if !names.insert(store_info.name.clone()) {
            return Err(Error::DuplicateStoreName(store_info.name.clone()));
        }
    }
    store_infos.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(store_infos)
}

fn sorted_committed_store_infos(store_infos: Vec<StoreInfo>) -> Result<Vec<StoreInfo>> {
    let store_infos = sorted_store_infos(store_infos)?;
    for store_info in &store_infos {
        if let Some(id) = store_info.commit_id
            && id.version <= 0
        {
            return Err(Error::InvalidVersion {
                version: id.version,
            });
        }
    }
    Ok(store_infos)
}

fn validate_store_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::EmptyStoreName);
    }
    Ok(())
}

fn go_zero_timestamp() -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: -62_135_596_800,
        nanos: 0,
    }
}

fn simple_map_leaves(store_infos: &[StoreInfo]) -> Vec<Vec<u8>> {
    store_infos
        .iter()
        .map(|store_info| {
            kv_pair_bytes(store_info.name.as_bytes(), &hash::sha256(store_info.hash()))
        })
        .collect()
}

fn kv_pair_bytes(key: &[u8], value: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(
        varint::encoded_uvarint_len(key.len() as u64)
            + key.len()
            + varint::encoded_uvarint_len(value.len() as u64)
            + value.len(),
    );
    bytes.extend(varint::encode_uvarint(key.len() as u64));
    bytes.extend(key);
    bytes.extend(varint::encode_uvarint(value.len() as u64));
    bytes.extend(value);
    bytes
}

fn inner_ops_from_simple_proof(proof: &merkle::Proof) -> Result<Vec<InnerOp>> {
    proof.validate_basic()?;
    let path = simple_proof_path(proof.index, proof.total);
    if path.len() != proof.aunts.len() {
        return Err(Error::Merkle(merkle::Error::UnexpectedAuntCount));
    }
    Ok(proof
        .aunts
        .iter()
        .zip(path)
        .map(|(aunt, aunt_is_right)| {
            if aunt_is_right {
                InnerOp {
                    hash: HashOp::Sha256.into(),
                    prefix: vec![1],
                    suffix: aunt.to_vec(),
                }
            } else {
                let mut prefix = Vec::with_capacity(1 + aunt.len());
                prefix.push(1);
                prefix.extend(aunt);
                InnerOp {
                    hash: HashOp::Sha256.into(),
                    prefix,
                    suffix: Vec::new(),
                }
            }
        })
        .collect())
}

fn simple_proof_path(index: u64, total: u64) -> Vec<bool> {
    if total < 2 {
        return Vec::new();
    }
    let left_count = split_point(total);
    if index < left_count {
        let mut path = simple_proof_path(index, left_count);
        path.push(true);
        path
    } else {
        let mut path = simple_proof_path(index - left_count, total - left_count);
        path.push(false);
        path
    }
}

fn split_point(length: u64) -> u64 {
    debug_assert!(length > 1);
    let bit_len = u64::BITS - (length - 1).leading_zeros();
    1u64 << (bit_len - 1)
}

#[derive(Clone, PartialEq, Message)]
struct RawCommitInfo {
    #[prost(int64, tag = "1")]
    version: Version,
    #[prost(message, repeated, tag = "2")]
    store_infos: Vec<RawStoreInfo>,
    #[prost(message, optional, tag = "3")]
    timestamp: Option<prost_types::Timestamp>,
}

#[derive(Clone, PartialEq, Message)]
struct RawStoreInfo {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(message, optional, tag = "2")]
    commit_id: Option<RawCommitId>,
}

impl From<StoreInfo> for RawStoreInfo {
    fn from(value: StoreInfo) -> Self {
        Self {
            name: value.name,
            // Go encodes the empty commit ID as an empty message.
            commit_id: Some(
                value
                    .commit_id
                    .map_or_else(RawCommitId::default, RawCommitId::from),
            ),
        }
    }
}

impl TryFrom<RawStoreInfo> for StoreInfo {
    type Error = Error;

    fn try_from(value: RawStoreInfo) -> Result<Self> {
        let raw = value
            .commit_id
            .ok_or(Error::InvalidCommitInfo("missing store commit ID"))?;
        let commit_id = if raw == RawCommitId::default() {
            None
        } else {
            Some(CommitId::try_from(raw)?)
        };
        Ok(Self {
            name: value.name,
            commit_id,
        })
    }
}

#[derive(Clone, PartialEq, Message)]
struct RawCommitId {
    #[prost(int64, tag = "1")]
    version: Version,
    #[prost(bytes = "vec", tag = "2")]
    hash: Vec<u8>,
}

impl From<CommitId> for RawCommitId {
    fn from(value: CommitId) -> Self {
        Self {
            version: value.version,
            hash: value.hash.to_vec(),
        }
    }
}

impl TryFrom<RawCommitId> for CommitId {
    type Error = Error;

    fn try_from(value: RawCommitId) -> Result<Self> {
        if value.version <= 0 {
            return Err(Error::InvalidVersion {
                version: value.version,
            });
        }
        let hash = value
            .hash
            .try_into()
            .map_err(|_| Error::InvalidCommitInfo("commit hash must be 32 bytes"))?;
        Ok(Self {
            version: value.version,
            hash,
        })
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    /// Every version at or above `retain_floor` is retained, so the
    /// planner need not look at them.
    #[test]
    fn retain_floor_bounds_the_retained_window() {
        let opts = [
            PruningOptions::sdk_default(),
            PruningOptions::validator(),
            PruningOptions {
                keep_recent: 3,
                keep_every: 5,
                interval: 1,
            },
            PruningOptions::latest_only(),
            PruningOptions::nothing(),
        ];
        for o in opts {
            for latest in [1, 50, 400_000] {
                let floor = o.retain_floor(latest);
                assert!(floor <= latest + 1);
                for v in floor..=latest {
                    assert!(o.retains(v, latest), "{o:?} at {latest} drops {v}");
                }
            }
        }
        assert_eq!(
            PruningOptions::sdk_default().retain_floor(400_000),
            400_000 - 362_880
        );
        assert_eq!(PruningOptions::nothing().retain_floor(50), 1);
    }

    #[test]
    fn sdk_default_is_go_default() {
        let p = PruningOptions::sdk_default();
        assert_eq!((p.keep_recent, p.keep_every, p.interval), (362_880, 0, 10));
        assert!(p.due(1_000_000));
        assert!(!p.due(1_000_001));
        assert!(p.retains(1_000_000 - 362_880, 1_000_000));
        assert!(!p.retains(1_000_000 - 362_881, 1_000_000));
    }

    #[test]
    fn store_info_lookup_cache_helpers_and_defaults_work() {
        let store_info = StoreInfo {
            name: "auth".to_owned(),
            commit_id: Some(CommitId {
                version: 1,
                hash: hash::sha256(b"auth"),
            }),
        };
        let info = CommitInfo::new(1, vec![store_info]).expect("commit info");
        assert!(info.store_info("auth").is_some());
        assert!(info.store_info("bank").is_none());

        let mut store = Store::default();
        assert!(!store.has_store("bank"));
        store
            .mount_store("bank", StoreKind::Iavl)
            .expect("mount bank");
        assert!(store.has_store("bank"));

        let cache = store.cache_multi_store();
        assert!(cache.has_store("bank"));
        assert_eq!(cache.store_names(), vec!["bank"]);
        assert!(cache.get_store("bank").is_ok());
        assert!(matches!(
            cache.get_store("missing"),
            Err(Error::UnknownStore(name)) if name == "missing"
        ));

        let parent_without_bank = &mut Store::new();
        assert_eq!(
            cache.write(parent_without_bank),
            Err(Error::UnknownStore("bank".to_owned()))
        );
    }

    /// A store upgrade at version 2: `old` deleted, `new` added at
    /// version 2. The commit info of version 2 lists `kept` and `new` only,
    /// and the deleted store's version 1 stays in the history.
    #[test]
    fn store_upgrade_removes_and_adds_stores() {
        let mut s = Store::new();
        for name in ["kept", "old"] {
            s.mount_store(name, StoreKind::Iavl).expect("mount");
            s.get_store_mut(name)
                .expect("store")
                .set(b"k".to_vec(), b"v".to_vec())
                .expect("set");
        }
        s.commit().expect("commit 1");
        s.remove_store("old").expect("remove");
        assert!(matches!(s.remove_store("old"), Err(Error::UnknownStore(_))));
        s.mount_store_at("new", StoreKind::Iavl, s.version() + 1)
            .expect("mount new");
        s.get_store_mut("new")
            .expect("new store")
            .set(b"n".to_vec(), b"1".to_vec())
            .expect("set new");
        let id = s.commit().expect("commit 2");
        assert_eq!(id.version, 2);
        let info = s.last_commit_info().expect("info");
        let names: Vec<&str> = info.store_infos.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["kept", "new"]);
        assert_eq!(
            info.store_info("new")
                .and_then(|i| i.commit_id)
                .map(|c| c.version),
            Some(2)
        );
    }

    #[test]
    fn custom_initial_version_reaches_mounted_iavl_stores() {
        let mut custom = Store::with_initial_version(7).expect("custom store");
        custom
            .mount_store("bank", StoreKind::Iavl)
            .expect("mount bank");
        custom
            .get_store_mut("bank")
            .expect("bank store")
            .set(b"k".to_vec(), b"v".to_vec())
            .expect("set bank key");
        let custom_commit = custom.commit().expect("custom commit");
        assert_eq!(custom_commit.version, 7);

        let custom_info = custom.last_commit_info().expect("custom commit info");
        assert_eq!(
            custom_info.store_infos[0].commit_id.map(|id| id.version),
            Some(7)
        );

        let mut default = Store::new();
        default
            .mount_store("bank", StoreKind::Iavl)
            .expect("mount bank");
        default
            .get_store_mut("bank")
            .expect("bank store")
            .set(b"k".to_vec(), b"v".to_vec())
            .expect("set bank key");
        let default_commit = default.commit().expect("default commit");
        assert_eq!(default_commit.version, 1);
        let default_info = default.last_commit_info().expect("default commit info");
        assert_ne!(
            custom_info.store_infos[0].hash(),
            default_info.store_infos[0].hash()
        );
    }

    #[test]
    fn proto_error_paths_are_typed() {
        let invalid = CommitInfo {
            version: 0,
            store_infos: Vec::new(),
            timestamp: None,
        };
        assert_eq!(
            invalid.to_proto_bytes(),
            Err(Error::InvalidVersion { version: 0 })
        );

        let invalid_version = RawCommitInfo {
            version: 0,
            store_infos: Vec::new(),
            timestamp: None,
        }
        .encode_to_vec();
        assert_eq!(
            CommitInfo::from_proto_bytes(&invalid_version),
            Err(Error::InvalidVersion { version: 0 })
        );

        let missing_commit_id = RawCommitInfo {
            version: 1,
            store_infos: vec![RawStoreInfo {
                name: "bank".to_owned(),
                commit_id: None,
            }],
            timestamp: None,
        }
        .encode_to_vec();
        assert_eq!(
            CommitInfo::from_proto_bytes(&missing_commit_id),
            Err(Error::InvalidCommitInfo("missing store commit ID"))
        );

        let invalid_commit_id_version = RawCommitInfo {
            version: 1,
            store_infos: vec![RawStoreInfo {
                name: "bank".to_owned(),
                commit_id: Some(RawCommitId {
                    version: 0,
                    hash: hash::sha256(b"bank").to_vec(),
                }),
            }],
            timestamp: None,
        }
        .encode_to_vec();
        assert_eq!(
            CommitInfo::from_proto_bytes(&invalid_commit_id_version),
            Err(Error::InvalidVersion { version: 0 })
        );
    }

    #[test]
    fn commit_rejects_impossible_next_versions() {
        let mut overflow = Store {
            version: Version::MAX,
            ..Store::new()
        };
        assert_eq!(
            overflow.commit(),
            Err(Error::InvalidVersion {
                version: Version::MAX
            })
        );

        let mut negative = Store {
            version: -2,
            ..Store::new()
        };
        assert_eq!(
            negative.commit(),
            Err(Error::InvalidVersion { version: -1 })
        );
    }

    #[test]
    fn simple_proof_generation_covers_left_and_malformed_paths() {
        let auth_hash = hash::sha256(b"auth");
        let bank_hash = hash::sha256(b"bank");
        let store_infos = vec![
            StoreInfo {
                name: "bank".to_owned(),
                commit_id: Some(CommitId {
                    version: 1,
                    hash: bank_hash,
                }),
            },
            StoreInfo {
                name: "auth".to_owned(),
                commit_id: Some(CommitId {
                    version: 1,
                    hash: auth_hash,
                }),
            },
        ];
        let root = commit_info_hash(&store_infos).expect("commit info hash");
        let op = proof_op_from_store_infos(&store_infos, "auth").expect("auth proof op");
        let commitment = ics23_proofs::CommitmentOp::from_proof_op(op).expect("commitment op");
        assert_eq!(
            commitment.run(&[&auth_hash]).expect("run proof op"),
            vec![root]
        );

        let malformed = merkle::Proof {
            total: 2,
            index: 0,
            leaf_hash: hash::sha256(b"leaf"),
            aunts: Vec::new(),
        };
        assert_eq!(
            inner_ops_from_simple_proof(&malformed),
            Err(Error::Merkle(merkle::Error::UnexpectedAuntCount))
        );
    }

    #[test]
    fn error_display_and_from_impls_are_covered() {
        let errors = [
            Error::EmptyStoreName,
            Error::DuplicateStoreName("bank".to_owned()),
            Error::UnknownStore("bank".to_owned()),
            Error::InvalidVersion { version: 0 },
            Error::VersionNotFound { version: 9 },
            Error::InvalidCommitInfo("bad info"),
            Error::MalformedProto("bad proto"),
            Error::from(kvstore::Error::EmptyKey),
            Error::from(iavl::Error::EmptyKey),
            Error::from(merkle::Error::InvalidTotal),
            Error::from(ics23_proofs::Error::EmptyKey),
        ];

        for error in errors {
            assert!(!error.to_string().is_empty());
        }
    }

    #[test]
    fn detached_in_memory_view_can_export_its_version() -> Result<()> {
        let mut store = Store::new();
        store.mount_store("acc", StoreKind::Iavl)?;
        store.get_store_mut("acc")?.set(vec![1], vec![2])?;
        let committed = store.commit()?;
        let view = store.view_at(committed.version)?;
        let mut stores = view.export(committed.version)?;
        let (name, mut nodes) = stores.pop().expect("one exported store");
        assert_eq!(name, "acc");
        assert_eq!(nodes.next().transpose()?.expect("one node").value, vec![2]);
        Ok(())
    }

    /// Go `pruning.Manager.HandleSnapshotHeight`: a height being
    /// snapshotted is not pruned until the snapshot is done. Here the
    /// snapshot holds a [`VersionPin`]; pruning skips pinned versions and
    /// deletes them once the pin is dropped.
    #[test]
    fn pinned_version_survives_pruning_until_unpinned() -> Result<()> {
        let db: Arc<dyn KvBackend> = Arc::new(kvdb::MemBackend::new());
        let mut store = Store::open(
            db,
            StoreOptions {
                pruning: PruningOptions::latest_only(),
                node_cache_size: 16,
                ..StoreOptions::default()
            },
        );
        store.mount_store("acc", StoreKind::Iavl)?;
        store.load_latest_version()?;
        let commit = |store: &mut Store, i: u8| -> Result<CommitId> {
            store.get_store_mut("acc")?.set(vec![i % 3], vec![i; 8])?;
            store.commit()
        };
        commit(&mut store, 1)?;
        let pinned = commit(&mut store, 2)?;
        let pin = store.pin_version(2);
        // The snapshot reads a detached view of version 2 while commits go on.
        let view = store.view_at(2)?;
        assert_eq!(view.available_versions(), vec![2]);
        for i in 3..8 {
            commit(&mut store, i)?;
        }
        assert_eq!(store.available_versions(), vec![2, 7]);
        let exported: usize = view
            .export(2)?
            .into_iter()
            .map(|(_, nodes)| nodes.map(|n| n.map(|_| 1)).sum::<iavl::Result<usize>>())
            .sum::<iavl::Result<usize>>()?;
        assert!(exported > 0);
        assert_eq!(store.get_commit_info(2)?.commit_id()?, pinned);
        drop(pin);
        commit(&mut store, 8)?;
        assert_eq!(store.available_versions(), vec![8]);
        Ok(())
    }

    /// A full database dump.
    /// Pruning costs no fsync of its own: each commit makes one durable
    /// write, and the pruning batch is deferred. A crash that loses it
    /// leaves the pruned versions on disk, as a crash before the pruning
    /// does (`crash_during_background_pruning_reopens_to_a_superset`).
    #[test]
    fn pruning_writes_are_deferred() -> Result<()> {
        for background in [false, true] {
            let db = Arc::new(kvdb::PowerLossBackend::new());
            let mut store = Store::open(
                db.clone(),
                StoreOptions {
                    pruning: PruningOptions {
                        keep_recent: 2,
                        keep_every: 0,
                        interval: 1,
                    },
                    node_cache_size: 64,
                    background_pruning: background,
                    ..StoreOptions::default()
                },
            );
            store.mount_store("acc", StoreKind::Iavl)?;
            store.load_latest_version()?;
            for i in 0u32..10 {
                store
                    .get_store_mut("acc")?
                    .set((i % 3).to_be_bytes().to_vec(), i.to_be_bytes().to_vec())?;
                store.commit()?;
            }
            store.wait_for_pruning()?;
            assert_eq!(store.available_versions(), vec![8, 9, 10]);
            assert_eq!(
                (db.synced_writes(), db.deferred_writes()),
                (10, 7),
                "background {background}"
            );
            // A crash now loses at most the prunings no commit covered: the
            // last one, and in the background the one before it when it was
            // written after the last commit.
            let disk: Arc<dyn KvBackend> = Arc::new(db.crash());
            let mut reopened = Store::open(disk, StoreOptions::default());
            reopened.mount_store("acc", StoreKind::Iavl)?;
            reopened.load_latest_version()?;
            assert_eq!(reopened.version(), 10);
            assert_eq!(reopened.last_commit_id()?, store.last_commit_id()?);
            let left = reopened.available_versions();
            assert!(left.len() <= 5, "{left:?}");
            assert!(left.ends_with(&[8, 9, 10]), "{left:?}");
        }
        Ok(())
    }

    /// Commit timings count every commit and charge the backend write to
    /// its own step.
    #[test]
    fn commit_timings_split_persist_write_and_prune() -> Result<()> {
        #[derive(Debug, Default)]
        struct Slow(kvdb::MemBackend);
        impl KvBackend for Slow {
            fn get(&self, key: &[u8]) -> kvdb::Result<Option<Vec<u8>>> {
                self.0.get(key)
            }
            fn range(
                &self,
                start: Option<&[u8]>,
                end: Option<&[u8]>,
                reverse: bool,
            ) -> kvdb::Result<kvdb::KvIter> {
                self.0.range(start, end, reverse)
            }
            fn write(&self, batch: WriteBatch) -> kvdb::Result<()> {
                std::thread::sleep(std::time::Duration::from_millis(5));
                self.0.write(batch)
            }
            fn sync(&self) -> kvdb::Result<()> {
                Ok(())
            }
        }
        let mut store = Store::open(
            Arc::new(Slow::default()),
            StoreOptions {
                pruning: PruningOptions::nothing(),
                node_cache_size: 64,
                background_pruning: false,
                ..StoreOptions::default()
            },
        );
        store.mount_store("acc", StoreKind::Iavl)?;
        store.load_latest_version()?;
        assert_eq!(store.commit_timings(), CommitTimings::default());
        let started = std::time::Instant::now();
        for i in 0u32..3 {
            store
                .get_store_mut("acc")?
                .set(i.to_be_bytes().to_vec(), vec![1; 8])?;
            store.commit()?;
        }
        let wall = started.elapsed();
        let t = store.commit_timings();
        assert_eq!(t.commits, 3);
        assert!(t.write >= std::time::Duration::from_millis(15), "{t:?}");
        assert!(t.persist < t.write, "{t:?}");
        assert!(t.prune < t.write, "{t:?}");
        assert!(t.persist + t.write + t.prune <= wall, "{t:?}");
        Ok(())
    }

    type Dump = Vec<(Vec<u8>, Vec<u8>)>;

    /// Background pruning leaves the database byte for byte as synchronous
    /// pruning does, and the trees drop the pruned versions at commit.
    #[test]
    fn background_pruning_writes_what_synchronous_pruning_writes() -> Result<()> {
        let run = |background: bool| -> Result<(Vec<Version>, Dump)> {
            let db: Arc<dyn KvBackend> = Arc::new(kvdb::MemBackend::new());
            let mut store = Store::open(
                Arc::clone(&db),
                StoreOptions {
                    pruning: PruningOptions {
                        keep_recent: 3,
                        keep_every: 0,
                        interval: 4,
                    },
                    node_cache_size: 64,
                    background_pruning: background,
                    ..StoreOptions::default()
                },
            );
            store.mount_store("acc", StoreKind::Iavl)?;
            store.mount_store("bank", StoreKind::Iavl)?;
            store.load_latest_version()?;
            for i in 0u32..60 {
                let k = (i * 7 % 23).to_be_bytes().to_vec();
                store
                    .get_store_mut("acc")?
                    .set(k.clone(), i.to_be_bytes().to_vec())?;
                if i.is_multiple_of(3) {
                    store.get_store_mut("bank")?.set(k, vec![1; 40])?;
                }
                store.commit()?;
            }
            let versions = store.available_versions();
            store.wait_for_pruning()?;
            let dump = db
                .range(None, None, false)
                .map_err(db_err)?
                .collect::<core::result::Result<Vec<_>, _>>()
                .map_err(db_err)?;
            Ok((versions, dump))
        };
        let (sync_versions, sync_db) = run(false)?;
        let (bg_versions, bg_db) = run(true)?;
        assert_eq!(bg_versions, sync_versions);
        assert!(sync_versions.len() < 10);
        assert_eq!(sync_versions.last(), Some(&60));
        assert_eq!(bg_db, sync_db);
        Ok(())
    }
    /// A backend that records the keys of every deferred batch, in batch
    /// order.
    #[derive(Debug, Default)]
    struct RecordsDeferred {
        disk: kvdb::MemBackend,
        deferred: Mutex<Vec<Vec<Vec<u8>>>>,
    }

    impl KvBackend for RecordsDeferred {
        fn get(&self, key: &[u8]) -> kvdb::Result<Option<Vec<u8>>> {
            self.disk.get(key)
        }
        fn range(
            &self,
            start: Option<&[u8]>,
            end: Option<&[u8]>,
            reverse: bool,
        ) -> kvdb::Result<kvdb::KvIter> {
            self.disk.range(start, end, reverse)
        }
        fn write(&self, batch: WriteBatch) -> kvdb::Result<()> {
            self.disk.write(batch)
        }
        fn write_deferred(&self, batch: WriteBatch) -> kvdb::Result<()> {
            let keys = batch
                .ops()
                .iter()
                .map(|op| match op {
                    kvdb::Op::Put(k, _) | kvdb::Op::Delete(k) => k.clone(),
                })
                .collect();
            self.deferred
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(keys);
            self.disk.write(batch)
        }
        fn sync(&self) -> kvdb::Result<()> {
            self.disk.sync()
        }
    }

    /// The pruning batch deletes its keys in ascending order. RocksDB
    /// inserts each entry into the memtable's skip list starting from
    /// where the previous one went, so keys in order cost a fraction of
    /// keys that jump between a store's orphan records and its nodes
    /// (measured at mainnet height 16.6M: the pruning thread spent 99% of
    /// its time in those inserts).
    #[test]
    fn pruning_deletes_keys_in_ascending_order() -> Result<()> {
        for background in [false, true] {
            let db = Arc::new(RecordsDeferred::default());
            let mut store = Store::open(
                db.clone(),
                StoreOptions {
                    pruning: PruningOptions {
                        keep_recent: 2,
                        keep_every: 5,
                        interval: 3,
                    },
                    node_cache_size: 64,
                    background_pruning: background,
                    ..StoreOptions::default()
                },
            );
            store.mount_store("acc", StoreKind::Iavl)?;
            store.mount_store("bank", StoreKind::Iavl)?;
            store.load_latest_version()?;
            for i in 0u32..40 {
                for j in 0..6 {
                    let k = ((i * 7 + j * 5) % 23).to_be_bytes().to_vec();
                    store
                        .get_store_mut("acc")?
                        .set(k.clone(), i.to_be_bytes().to_vec())?;
                    if (i + j).is_multiple_of(3) {
                        store.get_store_mut("bank")?.set(k, vec![1; 40])?;
                    }
                }
                store.commit()?;
            }
            store.wait_for_pruning()?;
            let batches = db
                .deferred
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            assert!(batches.len() > 5, "background {background}");
            let mut deleted = 0;
            for keys in &batches {
                assert!(
                    keys.windows(2).all(|w| w[0] < w[1]),
                    "background {background}: {keys:02x?}"
                );
                deleted += keys.len();
            }
            // Several versions, stores, orphan records and nodes per batch.
            assert!(deleted > 20 * batches.len(), "{deleted}");
        }
        Ok(())
    }

    /// Disk of a process that dies during its `crash_at`-th background
    /// prune: that prune's batch and every later write are lost.
    #[derive(Debug)]
    struct CrashingBackend {
        disk: kvdb::MemBackend,
        crash_at: usize,
        prunes: std::sync::atomic::AtomicUsize,
        crashed: std::sync::atomic::AtomicBool,
    }

    impl KvBackend for CrashingBackend {
        fn get(&self, key: &[u8]) -> kvdb::Result<Option<Vec<u8>>> {
            self.disk.get(key)
        }
        fn range(
            &self,
            start: Option<&[u8]>,
            end: Option<&[u8]>,
            reverse: bool,
        ) -> kvdb::Result<kvdb::KvIter> {
            self.disk.range(start, end, reverse)
        }
        fn write(&self, batch: WriteBatch) -> kvdb::Result<()> {
            use std::sync::atomic::Ordering::SeqCst;
            if std::thread::current().name() == Some("iavl-prune")
                && self.prunes.fetch_add(1, SeqCst) + 1 == self.crash_at
            {
                self.crashed.store(true, SeqCst);
            }
            if self.crashed.load(SeqCst) {
                return Ok(());
            }
            self.disk.write(batch)
        }
        fn sync(&self) -> kvdb::Result<()> {
            Ok(())
        }
    }

    /// A crash before a background prune's batch lands leaves the pruned
    /// versions on disk: reopening gives the latest commit and a superset of
    /// what synchronous pruning keeps, and the next prune converges to the
    /// synchronous database.
    #[test]
    fn crash_during_background_pruning_reopens_to_a_superset() -> Result<()> {
        let pruning = PruningOptions {
            keep_recent: 3,
            keep_every: 0,
            interval: 4,
        };
        let options = |background_pruning| StoreOptions {
            pruning,
            node_cache_size: 64,
            background_pruning,
            ..StoreOptions::default()
        };
        let open = |db: Arc<dyn KvBackend>, background| -> Result<Store> {
            let mut store = Store::open(db, options(background));
            store.mount_store("acc", StoreKind::Iavl)?;
            store.mount_store("bank", StoreKind::Iavl)?;
            store.load_latest_version()?;
            Ok(store)
        };
        let block = |store: &mut Store, i: u32| -> Result<CommitId> {
            let k = (i * 7 % 23).to_be_bytes().to_vec();
            store
                .get_store_mut("acc")?
                .set(k.clone(), i.to_be_bytes().to_vec())?;
            if i.is_multiple_of(3) {
                store.get_store_mut("bank")?.set(k, vec![1; 40])?;
            }
            store.commit()
        };
        let dump = |db: &dyn KvBackend| -> Result<Dump> {
            db.range(None, None, false)
                .map_err(db_err)?
                .collect::<core::result::Result<Vec<_>, _>>()
                .map_err(db_err)
        };
        for crash_at in 1..=4 {
            let sync_db: Arc<dyn KvBackend> = Arc::new(kvdb::MemBackend::new());
            let mut sync = open(Arc::clone(&sync_db), false)?;
            let disk = kvdb::MemBackend::new();
            let crashing = Arc::new(CrashingBackend {
                disk: disk.clone(),
                crash_at,
                prunes: 0.into(),
                crashed: false.into(),
            });
            let mut bg = open(crashing.clone(), true)?;
            let mut i = 0;
            while !crashing.crashed.load(std::sync::atomic::Ordering::SeqCst) {
                assert_eq!(block(&mut bg, i)?, block(&mut sync, i)?, "commit {i}");
                bg.wait_for_pruning()?;
                i += 1;
            }
            drop(bg);
            let mut reopened = open(Arc::new(disk.clone()), true)?;
            assert_eq!(reopened.last_commit_id()?, sync.last_commit_id()?);
            let kept = sync.available_versions();
            let on_disk = reopened.available_versions();
            assert!(
                kept.iter().all(|v| on_disk.contains(v)),
                "crash {crash_at}: {on_disk:?} is not a strict superset of {kept:?}"
            );
            assert!(
                on_disk.len() > kept.len(),
                "crash {crash_at}: {on_disk:?} is not a strict superset of {kept:?}"
            );
            // Commit through the next two prunes on both.
            for j in i..i + 2 * 4 {
                assert_eq!(block(&mut reopened, j)?, block(&mut sync, j)?, "commit {j}");
            }
            reopened.wait_for_pruning()?;
            assert_eq!(reopened.available_versions(), sync.available_versions());
            assert_eq!(dump(&disk)?, dump(sync_db.as_ref())?, "crash {crash_at}");
        }
        Ok(())
    }

    /// A rollback issued while a background prune runs waits for it, and
    /// leaves what a synchronous store leaves.
    #[test]
    fn rollback_waits_for_background_pruning() -> Result<()> {
        let run = |background_pruning: bool| -> Result<_> {
            let db: Arc<dyn KvBackend> = Arc::new(kvdb::MemBackend::new());
            let mut store = Store::open(
                Arc::clone(&db),
                StoreOptions {
                    pruning: PruningOptions {
                        keep_recent: 3,
                        keep_every: 0,
                        interval: 4,
                    },
                    node_cache_size: 64,
                    background_pruning,
                    ..StoreOptions::default()
                },
            );
            store.mount_store("acc", StoreKind::Iavl)?;
            store.load_latest_version()?;
            for i in 0u32..20 {
                store
                    .get_store_mut("acc")?
                    .set(i.to_be_bytes().to_vec(), vec![1; 40])?;
                store.commit()?;
            }
            // Version 20 started a prune; roll back over it at once.
            let id = store.rollback_to_version(18)?;
            let versions = store.available_versions();
            let dump = db
                .range(None, None, false)
                .map_err(db_err)?
                .collect::<core::result::Result<Vec<_>, _>>()
                .map_err(db_err)?;
            Ok((id, versions, dump))
        };
        assert_eq!(run(true)?, run(false)?);
        Ok(())
    }

    /// #1082: with many retained versions the node cache holds about the
    /// latest tree, not every version's replaced nodes; a rollback right
    /// after a commit still leaves every value readable.
    #[test]
    fn retained_versions_do_not_fill_the_node_cache() -> Result<()> {
        for background_pruning in [false, true] {
            let db: Arc<dyn KvBackend> = Arc::new(kvdb::MemBackend::new());
            let mut store = Store::open(
                Arc::clone(&db),
                StoreOptions {
                    pruning: PruningOptions {
                        keep_recent: 1_000_000,
                        keep_every: 0,
                        interval: 10,
                    },
                    node_cache_size: 100_000,
                    background_pruning,
                    ..StoreOptions::default()
                },
            );
            store.mount_store("acc", StoreKind::Iavl)?;
            store.load_latest_version()?;
            for v in 0u32..50 {
                for i in 0u32..100 {
                    store
                        .get_store_mut("acc")?
                        .set(i.to_be_bytes().to_vec(), v.to_be_bytes().to_vec())?;
                }
                store.commit()?;
            }
            store.wait_for_pruning()?;
            // 100 leaves and 99 inner nodes are live; without eviction
            // every version's 199 replaced nodes stay cached (about 10,000).
            let cached = store.node_cache().stats().len;
            assert!(
                cached < 400,
                "background {background_pruning}: {cached} cached"
            );

            store.rollback_to_version(45)?;
            for v in 100u32..103 {
                for i in (0u32..100).step_by(2) {
                    store
                        .get_store_mut("acc")?
                        .set(i.to_be_bytes().to_vec(), v.to_be_bytes().to_vec())?;
                }
                store.commit()?;
            }
            store.wait_for_pruning()?;
            for i in 0u32..100 {
                let want = if i % 2 == 0 { 102u32 } else { 44 };
                assert_eq!(
                    store.get_store_mut("acc")?.get(&i.to_be_bytes())?,
                    Some(want.to_be_bytes().to_vec()),
                    "background {background_pruning}, key {i}"
                );
            }
        }
        Ok(())
    }

    /// Taking a commit's cache evictions keeps the latest-value cache:
    /// a value read in one block is a hit in the next.
    #[test]
    fn commit_keeps_the_value_cache() -> Result<()> {
        for background_pruning in [false, true] {
            let db: Arc<dyn KvBackend> = Arc::new(kvdb::MemBackend::new());
            let mut store = Store::open(
                Arc::clone(&db),
                StoreOptions {
                    background_pruning,
                    ..StoreOptions::default()
                },
            );
            store.mount_store("acc", StoreKind::Iavl)?;
            store.load_latest_version()?;
            for i in 0u32..10 {
                store
                    .get_store_mut("acc")?
                    .set(i.to_be_bytes().to_vec(), vec![1])?;
            }
            store.commit()?;
            store.get_store_mut("acc")?.set(b"k".to_vec(), vec![2])?;
            store.commit()?;
            store.get_store("acc")?.get(&3u32.to_be_bytes())?;
            store.get_store_mut("acc")?.set(b"k".to_vec(), vec![3])?;
            store.commit()?;
            let cache = Arc::clone(store.value_cache().expect("value cache on"));
            let (hits, _) = cache.stats();
            store.get_store("acc")?.get(&3u32.to_be_bytes())?;
            assert_eq!(
                cache.stats().0,
                hits + 1,
                "background {background_pruning}: a hit after the commit"
            );
        }
        Ok(())
    }

    /// Orphans that pruning deletes within a few hundred versions are left
    /// for pruning: evicting them at commit only adds cache work while the
    /// next block runs (#1085, keep 100 was 1 ms/block slower).
    #[test]
    fn short_retention_leaves_orphans_to_pruning() -> Result<()> {
        for background_pruning in [false, true] {
            let db: Arc<dyn KvBackend> = Arc::new(kvdb::MemBackend::new());
            let mut store = Store::open(
                Arc::clone(&db),
                StoreOptions {
                    pruning: PruningOptions {
                        keep_recent: 100,
                        keep_every: 0,
                        interval: 1,
                    },
                    node_cache_size: 100_000,
                    background_pruning,
                    ..StoreOptions::default()
                },
            );
            store.mount_store("acc", StoreKind::Iavl)?;
            store.load_latest_version()?;
            for v in 0u32..50 {
                for i in 0u32..100 {
                    store
                        .get_store_mut("acc")?
                        .set(i.to_be_bytes().to_vec(), v.to_be_bytes().to_vec())?;
                }
                store.commit()?;
            }
            store.wait_for_pruning()?;
            // No version is old enough to prune, so every version's
            // replaced nodes are still cached (about 10,000).
            let cached = store.node_cache().stats().len;
            assert!(
                cached > 5_000,
                "background {background_pruning}: {cached} cached"
            );
        }
        Ok(())
    }

    /// Commit evicts replaced nodes only when pruning keeps them long.
    #[test]
    fn evicts_at_commit_only_for_long_retention() {
        let opts = |keep_recent, keep_every, interval| PruningOptions {
            keep_recent,
            keep_every,
            interval,
        };
        assert!(PruningOptions::nothing().evicts_at_commit());
        assert!(PruningOptions::sdk_default().evicts_at_commit());
        assert!(opts(100, 1_000, 1).evicts_at_commit());
        assert!(opts(1_000, 0, 1).evicts_at_commit());
        assert!(!PruningOptions::latest_only().evicts_at_commit());
        assert!(!opts(100, 0, 1).evicts_at_commit());
        assert!(!opts(100, 0, 10).evicts_at_commit());
    }
}
