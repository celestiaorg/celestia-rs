//! Replays changeset blocks into a storage-backed [`multistore::Store`] and
//! accepts a height only when its app hash equals a trusted one.
//!
//! Store-set semantics follow the two Go appliers
//! (`celestiaorg/cosmos-sdk` `store/changeset/applier`, v0.46 and v0.50):
//!
//! - **cosmos-sdk v0.46 blocks** (app versions 1 to 3): memory stores are
//!   in the commit info with an empty hash. A store upgrade ran inside the
//!   block's Commit, after the block's ops: the ops of existing stores go
//!   first (the deleted stores' deletes included), then added stores are
//!   mounted as iavl v0.19 creates them mid-chain
//!   ([`multistore::Store::mount_iavl_store_at_v019`]) and get their ops,
//!   and deleted stores leave the commit info.
//! - **cosmos-sdk v0.50 blocks** (`store_v1`, app version 4 and later):
//!   memory stores are not in the commit info. A store upgrade ran when
//!   the binary loaded the stores (`upgrade_at_load`): added stores are
//!   mounted with initial version `height` before the ops, deleted stores
//!   leave the commit info after them.
//! - A manifest that lacks a committed store drops it from the next commit
//!   (celestia-app v4.1.0 unmounted `crisis` and `blobstream` this way).
//! - Renames are refused: no celestia-app upgrade renames a store.
//!
//! The app hash is checked on the working trees, before anything is
//! written: a height that fails never reaches the database. Each verified
//! height is written in one batch (see [`multistore::Store::commit`]).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use multistore::kvdb::KvBackend;
use multistore::{CommitId, StoreKind, StoreOptions};

use crate::format::{Block, Op, StoreDecl, StoreType, valid_store_name};

/// Applier options.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// DANGEROUS: accept heights without a trusted app hash, checked only
    /// against the recorded hash (synthetic input). The result is not
    /// verified.
    pub allow_unverified: bool,
}

/// Counters of an applier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Time spent applying ops to the working trees.
    pub ops_time: std::time::Duration,
    /// Time spent hashing the working trees.
    pub hash_time: std::time::Duration,
    /// Time spent committing (writing and pruning).
    pub commit_time: std::time::Duration,
    /// Heights applied.
    pub applied: u64,
    /// Heights verified against a trusted hash.
    pub verified: u64,
    /// Heights checked against the recorded hash only.
    pub recorded_only: u64,
    /// Ops applied.
    pub ops: u64,
    /// Store upgrades applied.
    pub upgrades: u64,
}

/// Applying a block failed. Nothing of the block was written.
#[derive(Debug)]
pub enum ApplyError {
    /// No trusted app hash is known for the height.
    NoTrustedHash(i64),
    /// The computed app hash differs from the trusted (or recorded) one.
    Mismatch {
        /// Height.
        height: i64,
        /// App hash the replayed trees give.
        computed: Vec<u8>,
        /// The hash it was checked against.
        want: Vec<u8>,
        /// `"trusted header"` or `"recorded"`.
        source: &'static str,
        /// Per-store differences, when the block recorded store infos.
        detail: String,
    },
    /// The block does not fit the database or is malformed.
    Invalid(String),
    /// The multi-store failed.
    Store(multistore::Error),
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoTrustedHash(h) => write!(f, "height {h}: no trusted app hash for this height"),
            Self::Mismatch {
                height,
                computed,
                want,
                source,
                detail,
            } => write!(
                f,
                "APP HASH MISMATCH at height {height}: computed {}, {source} {}{detail}",
                hex::encode_upper(computed),
                hex::encode_upper(want)
            ),
            Self::Invalid(m) => write!(f, "applier: {m}"),
            Self::Store(e) => write!(f, "applier: store: {e}"),
        }
    }
}

impl std::error::Error for ApplyError {}

impl From<multistore::Error> for ApplyError {
    fn from(e: multistore::Error) -> Self {
        Self::Store(e)
    }
}

fn invalid<T>(m: impl Into<String>) -> Result<T, ApplyError> {
    Err(ApplyError::Invalid(m.into()))
}

/// How a store enters the commit info.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mount {
    Iavl,
    /// A cosmos-sdk v0.46 memory store: listed with an empty hash.
    Memory,
}

/// Replays changesets into a multi-store opened on an application
/// database.
#[derive(Debug)]
pub struct Applier {
    store: multistore::Store,
    /// Stores that enter the commit info, by name.
    mounted: BTreeMap<String, Mount>,
    options: Options,
    stats: Stats,
}

impl Applier {
    /// Opens the multi-store on `db` at its latest version, mounting the
    /// stores its latest commit info lists.
    pub fn open(
        db: Arc<dyn KvBackend>,
        store_options: StoreOptions,
        options: Options,
    ) -> Result<Self, ApplyError> {
        let mut store = multistore::Store::open(db, store_options);
        let mut mounted = BTreeMap::new();
        if let Some(info) = store.stored_latest_commit_info()? {
            for si in &info.store_infos {
                let m = if si.commit_id.is_some() {
                    Mount::Iavl
                } else {
                    Mount::Memory
                };
                store.mount_store(
                    si.name.clone(),
                    if m == Mount::Iavl {
                        StoreKind::Iavl
                    } else {
                        StoreKind::Memory
                    },
                )?;
                mounted.insert(si.name.clone(), m);
            }
        }
        store.load_latest_version()?;
        Ok(Self {
            store,
            mounted,
            options,
            stats: Stats::default(),
        })
    }

    /// The latest committed height (0 for an empty database).
    #[must_use]
    pub fn latest(&self) -> i64 {
        self.store.version()
    }

    /// Counters so far.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// The multi-store.
    #[must_use]
    pub fn store(&self) -> &multistore::Store {
        &self.store
    }

    /// Releases the multi-store (waits for background pruning).
    pub fn into_store(self) -> Result<multistore::Store, ApplyError> {
        self.store.wait_for_pruning()?;
        Ok(self.store)
    }

    /// The commit info hash of the latest height (to check a resumed
    /// database against its trusted row before building on it).
    pub fn latest_app_hash(&self) -> Result<Option<Vec<u8>>, ApplyError> {
        if self.latest() == 0 {
            return Ok(None);
        }
        Ok(Some(self.store.last_commit_id()?.hash.to_vec()))
    }

    /// Applies block `b`, checks its app hash against `trusted` (the app
    /// hash of verified header `b.height + 1`) and the recorded hash, and
    /// only then commits it. Unless [`Options::allow_unverified`], a block
    /// without a trusted hash is refused before anything is applied.
    ///
    /// After an error the applier must be discarded: the working trees may
    /// hold the failed block's writes (the database does not).
    #[expect(
        clippy::too_many_lines,
        reason = "mirrors Go's block apply: initial version, upgrades, writes, commit, checks"
    )]
    pub fn apply(&mut self, b: &Block, trusted: Option<&[u8]>) -> Result<CommitId, ApplyError> {
        let h = b.height;
        let latest = self.latest();
        if latest == 0 {
            let first = b.initial_version.max(1);
            if first != 1 {
                return invalid(format!(
                    "height {h}: an initial height above 1 ({first}) is not supported"
                ));
            }
            if h != first {
                return invalid(format!(
                    "empty database: first block must be height {first}, got {h}"
                ));
            }
        } else if h != latest + 1 {
            return invalid(format!("next height must be {}, got {h}", latest + 1));
        }
        let want = match trusted {
            Some(w) if !w.is_empty() => {
                if b.app_hash.is_empty() {
                    return invalid(format!(
                        "height {h}: the changeset has no recorded app hash"
                    ));
                }
                Some(w)
            }
            _ if self.options.allow_unverified => None,
            _ => return Err(ApplyError::NoTrustedHash(h)),
        };
        if b.initial_version > 1 {
            return invalid(format!(
                "height {h}: SetInitialVersion mid-chain is not supported"
            ));
        }
        Self::check_names(b)?;

        // The store set before the block.
        if let Some(m) = &b.manifest {
            self.sync_mounts(m, b.store_v1)?;
        } else if b.store_v1 {
            // cosmos-sdk v0.50 commits no memory store.
            let memory: Vec<String> = self
                .mounted
                .iter()
                .filter(|(_, m)| **m == Mount::Memory)
                .map(|(n, _)| n.clone())
                .collect();
            for n in memory {
                self.store.unmount_store(&n)?;
                self.mounted.remove(&n);
            }
        }

        let mut post = Vec::new();
        if let Some(u) = &b.upgrade {
            if !u.renamed.is_empty() {
                return invalid(format!(
                    "height {h}: the upgrade renames stores, which no supported upgrade does"
                ));
            }
            if b.store_v1 != b.upgrade_at_load {
                return invalid(format!(
                    "height {h}: a {} upgrade {} load",
                    if b.store_v1 {
                        "cosmos-sdk v0.50"
                    } else {
                        "cosmos-sdk v0.46"
                    },
                    if b.upgrade_at_load { "at" } else { "not at" }
                ));
            }
            for n in &u.added {
                if self.mounted.contains_key(n) {
                    return invalid(format!(
                        "height {h}: upgrade adds store {n:?}, which is mounted"
                    ));
                }
            }
            for n in &u.deleted {
                if self.mounted.get(n) != Some(&Mount::Iavl) {
                    return invalid(format!(
                        "height {h}: upgrade deletes store {n:?}, which is not a mounted IAVL store"
                    ));
                }
            }
            if b.store_v1 {
                for n in &u.added {
                    self.store.mount_store_at(n.clone(), StoreKind::Iavl, h)?;
                    self.mounted.insert(n.clone(), Mount::Iavl);
                }
            } else {
                post.clone_from(&u.added);
            }
        }

        let t0 = std::time::Instant::now();
        // Ops: existing stores first; for a v0.46 upgrade, then the added
        // stores (mounted by the reload inside Commit).
        for s in &b.stores {
            if !post.contains(&s.name) {
                self.apply_ops(h, &s.name, &s.ops)?;
            }
        }
        for n in &post {
            self.store.mount_iavl_store_at_v019(n.clone(), h)?;
            self.mounted.insert(n.clone(), Mount::Iavl);
        }
        for s in &b.stores {
            if post.contains(&s.name) {
                self.apply_ops(h, &s.name, &s.ops)?;
            }
        }
        if let Some(u) = &b.upgrade {
            for n in &u.deleted {
                self.store.remove_store(n)?;
                self.mounted.remove(n);
            }
            self.stats.upgrades += 1;
        }

        let t1 = std::time::Instant::now();
        let computed = self.store.working_hash()?.to_vec();
        self.verify(b, &computed, want)?;
        let t2 = std::time::Instant::now();
        let id = self.store.commit()?;
        self.stats.ops_time += t1 - t0;
        self.stats.hash_time += t2 - t1;
        self.stats.commit_time += t2.elapsed();
        if id.version != h || id.hash.as_slice() != computed.as_slice() {
            return invalid(format!(
                "height {h}: committed version {} hash {} after verifying {}",
                id.version,
                hex::encode_upper(id.hash),
                hex::encode_upper(&computed)
            ));
        }
        self.stats.applied += 1;
        self.stats.ops += b.num_ops() as u64;
        Ok(id)
    }

    fn check_names(b: &Block) -> Result<(), ApplyError> {
        let mut names: Vec<&str> = b.stores.iter().map(|s| s.name.as_str()).collect();
        if let Some(m) = &b.manifest {
            names.extend(m.iter().map(|d| d.name.as_str()));
        }
        if let Some(u) = &b.upgrade {
            names.extend(u.added.iter().map(String::as_str));
            names.extend(u.deleted.iter().map(String::as_str));
        }
        match names.into_iter().find(|n| !valid_store_name(n)) {
            Some(n) => invalid(format!("height {}: invalid store name {n:?}", b.height)),
            None => Ok(()),
        }
    }

    /// Makes the committed store set the one `manifest` declares (the
    /// stores a new process mounted).
    fn sync_mounts(&mut self, manifest: &[StoreDecl], store_v1: bool) -> Result<(), ApplyError> {
        let mut want: BTreeMap<String, Mount> = BTreeMap::new();
        for d in manifest {
            let m = match d.kind {
                StoreType::Iavl => Mount::Iavl,
                StoreType::Memory if !store_v1 => Mount::Memory,
                StoreType::Memory | StoreType::Transient => continue,
                StoreType::Db => {
                    return invalid(format!("store {:?}: DB stores are not supported", d.name));
                }
            };
            want.insert(d.name.clone(), m);
        }
        let latest = self.latest();
        for (name, m) in &want {
            match self.mounted.get(name) {
                Some(have) if have == m => {}
                Some(_) => return invalid(format!("store {name:?} changes type")),
                None if latest > 0 && *m == Mount::Iavl => {
                    return invalid(format!(
                        "manifest store {name:?} does not exist (commit info at {latest})"
                    ));
                }
                None => {
                    let kind = if *m == Mount::Iavl {
                        StoreKind::Iavl
                    } else {
                        StoreKind::Memory
                    };
                    self.store.mount_store(name.clone(), kind)?;
                    self.mounted.insert(name.clone(), *m);
                }
            }
        }
        let gone: Vec<(String, Mount)> = self
            .mounted
            .iter()
            .filter(|(n, _)| !want.contains_key(*n))
            .map(|(n, m)| (n.clone(), *m))
            .collect();
        for (name, m) in gone {
            match m {
                Mount::Iavl => self.store.remove_store(&name)?,
                Mount::Memory => self.store.unmount_store(&name)?,
            }
            self.mounted.remove(&name);
        }
        Ok(())
    }

    fn apply_ops(&mut self, h: i64, name: &str, ops: &[Op]) -> Result<(), ApplyError> {
        if self.mounted.get(name) != Some(&Mount::Iavl) {
            return invalid(format!(
                "height {h}: ops for store {name:?}, which is not a mounted IAVL store"
            ));
        }
        let store = self.store.get_store_mut(name)?;
        for op in ops {
            match op {
                Op::Set(k, v) => store.set(k.clone(), v.clone()),
                Op::Delete(k) => store.delete(k),
            }
            .map_err(|e| ApplyError::Invalid(format!("height {h}: store {name}: {e}")))?;
        }
        Ok(())
    }

    fn verify(
        &mut self,
        b: &Block,
        computed: &[u8],
        want: Option<&[u8]>,
    ) -> Result<(), ApplyError> {
        let mismatch = |want: &[u8], source, detail| ApplyError::Mismatch {
            height: b.height,
            computed: computed.to_vec(),
            want: want.to_vec(),
            source,
            detail,
        };
        if let Some(w) = want {
            if w != computed {
                return Err(mismatch(w, "trusted header", self.store_diff(b)));
            }
            // the recorded hash must agree (else the changeset is mislabelled)
            if b.app_hash != computed {
                return Err(mismatch(
                    &b.app_hash,
                    "recorded (the header matched)",
                    String::new(),
                ));
            }
            self.stats.verified += 1;
            return Ok(());
        }
        if b.app_hash.is_empty() {
            return invalid(format!(
                "height {}: neither a trusted nor a recorded app hash",
                b.height
            ));
        }
        if b.app_hash != computed {
            return Err(mismatch(&b.app_hash, "recorded", self.store_diff(b)));
        }
        self.stats.recorded_only += 1;
        Ok(())
    }

    /// Per-store differences against the recorded store infos.
    fn store_diff(&self, b: &Block) -> String {
        let Some(infos) = &b.store_infos else {
            return " (no store infos recorded)".to_owned();
        };
        let mut diffs = Vec::new();
        for si in infos {
            match self.store.get_store(&si.name) {
                Ok(s) => {
                    let root = s.root_hash();
                    if root.as_slice() != si.hash.as_slice() {
                        diffs.push(format!(
                            "{}: computed {} recorded {}",
                            si.name,
                            hex::encode_upper(root),
                            hex::encode_upper(&si.hash)
                        ));
                    }
                }
                Err(_) if self.mounted.get(&si.name) == Some(&Mount::Memory) => {}
                Err(_) => diffs.push(format!("{}: missing locally", si.name)),
            }
        }
        for (n, m) in &self.mounted {
            if *m == Mount::Iavl && !infos.iter().any(|si| &si.name == n) {
                diffs.push(format!("{n}: not in the recorded commit info"));
            }
        }
        if diffs.is_empty() {
            " (every per-store hash equals the recorded one)".to_owned()
        } else {
            format!("\n  differing stores:\n    {}", diffs.join("\n    "))
        }
    }
}
