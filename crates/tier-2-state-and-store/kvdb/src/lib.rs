//! Ordered key/value backends for persistent state (ADR 0002).
//!
//! [`KvBackend`] is the small storage contract the IAVL node store and the
//! multistore build on: point reads, ordered (forward/reverse) range scans and
//! atomic write batches. Implementations:
//!
//! - [`MemBackend`]: a `BTreeMap` behind a lock, for tests and for nodes that
//!   do not need durability;
//! - `RocksBackend` (`rocksdb` feature, the node default): a RocksDB LSM
//!   tree; every [`KvBackend::write`] is one atomic RocksDB `WriteBatch`;
//! - [`RedbBackend`]: a single-table [`redb`] database (pure Rust, ACID,
//!   copy-on-write B-tree). Every [`KvBackend::write`] is one redb write
//!   transaction, so a batch is either fully visible after a crash or not at
//!   all.
//!
//! [`open_backend`] opens the one selected by [`DbOptions`]; ADR 0002 has
//! the measurements behind the default.
//!
//! [`FaultyBackend`] wraps another backend and can be told to fail writes; the
//! crash-consistency tests use it to simulate a commit interrupted before its
//! transaction became durable.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use redb::TableDefinition;

#[cfg(feature = "rocksdb")]
mod rocks;
#[cfg(feature = "rocksdb")]
pub use rocks::{MIN_BLOB_SIZE, RocksBackend, RocksOptions, direct_io_supported};

/// Flushes every RocksDB still open and waits for its background work to stop
/// before process exit (see `rocks::close_all`); 0 without the `rocksdb` feature.
#[must_use]
pub fn close_all_rocksdb() -> usize {
    #[cfg(feature = "rocksdb")]
    return rocks::close_all();
    #[cfg(not(feature = "rocksdb"))]
    0
}

/// Directories of the RocksDB databases still open in this process; empty
/// without the `rocksdb` feature.
#[must_use]
pub fn open_rocksdb_paths() -> Vec<PathBuf> {
    #[cfg(feature = "rocksdb")]
    return rocks::open_paths();
    #[cfg(not(feature = "rocksdb"))]
    Vec::new()
}

/// Result alias for backend operations.
pub type Result<T> = core::result::Result<T, Error>;

/// Backend error (I/O, corruption or injected failure).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl Error {
    /// Creates an error from any displayable value.
    pub fn new(message: impl fmt::Display) -> Self {
        Self(message.to_string())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "kvdb: {}", self.0)
    }
}

impl std::error::Error for Error {}

/// One write operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Insert or overwrite `key` with `value`.
    Put(Vec<u8>, Vec<u8>),
    /// Remove `key` (no-op when absent).
    Delete(Vec<u8>),
}

impl Op {
    /// The key the operation writes or removes.
    #[must_use]
    pub fn key(&self) -> &[u8] {
        match self {
            Self::Put(key, _) | Self::Delete(key) => key,
        }
    }
}

/// An ordered list of writes applied atomically by [`KvBackend::write`].
/// Later operations on the same key win.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteBatch {
    ops: Vec<Op>,
}

impl WriteBatch {
    /// Creates an empty batch.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues a put.
    pub fn put(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) {
        self.ops.push(Op::Put(key.into(), value.into()));
    }

    /// Queues a delete.
    pub fn delete(&mut self, key: impl Into<Vec<u8>>) {
        self.ops.push(Op::Delete(key.into()));
    }

    /// Appends all operations of `other`.
    pub fn extend(&mut self, other: Self) {
        self.ops.extend(other.ops);
    }

    /// Orders the operations by key, keeping the order of operations on
    /// the same key (a stable sort), so the batch writes the same result:
    /// operations on different keys commute. A backend that inserts in
    /// key order (RocksDB's memtable skip list) takes such a batch faster.
    pub fn sort_by_key(&mut self) {
        self.ops.sort_by(|a, b| a.key().cmp(b.key()));
    }

    /// Number of queued operations.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    /// True when nothing is queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Queued operations in application order.
    #[must_use]
    pub fn ops(&self) -> &[Op] {
        &self.ops
    }

    /// Total key + value bytes queued (diagnostics).
    #[must_use]
    pub fn byte_size(&self) -> usize {
        self.ops
            .iter()
            .map(|op| match op {
                Op::Put(k, v) => k.len() + v.len(),
                Op::Delete(k) => k.len(),
            })
            .sum()
    }
}

/// An owned key/value pair.
pub type KvPair = (Vec<u8>, Vec<u8>);

/// A range iterator. It does not borrow the backend.
pub type KvIter = Box<dyn Iterator<Item = Result<KvPair>> + Send>;

/// Ordered key/value storage with atomic batches.
pub trait KvBackend: Send + Sync + fmt::Debug {
    /// Reads one key.
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;

    /// Iterates `[start, end)` in ascending order, or descending when
    /// `reverse` is set. `None` bounds are open.
    fn range(&self, start: Option<&[u8]>, end: Option<&[u8]>, reverse: bool) -> Result<KvIter>;

    /// Applies `batch` atomically: after a crash either every operation is
    /// visible or none is.
    fn write(&self, batch: WriteBatch) -> Result<()>;

    /// Applies `batch` atomically and in order like [`Self::write`], but
    /// may return before it is durable: a crash of the machine can lose it
    /// together with every later write. It is durable once a later
    /// [`Self::write`] or [`Self::sync`] on this backend returns. For
    /// writes a restart repeats, such as pruning: they then cost no fsync
    /// of their own. Defaults to [`Self::write`].
    fn write_deferred(&self, batch: WriteBatch) -> Result<()> {
        self.write(batch)
    }

    /// Makes every completed write durable.
    fn sync(&self) -> Result<()>;

    /// Persists in-memory write buffers to the backend's files, so that
    /// reopening does not replay a write-ahead log (clean shutdown).
    /// Defaults to [`Self::sync`].
    fn flush(&self) -> Result<()> {
        self.sync()
    }

    /// Iterates all keys starting with `prefix`.
    fn prefix_range(&self, prefix: &[u8], reverse: bool) -> Result<KvIter> {
        let end = prefix_end(prefix);
        self.range(Some(prefix), end.as_deref(), reverse)
    }

    /// Bytes used on disk, when the backend is file based.
    fn disk_size(&self) -> Option<u64> {
        None
    }

    /// Space accounting, when the backend is file based (diagnostics).
    fn stats(&self) -> Option<StorageStats> {
        None
    }
}

/// Space accounting of a file-based backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StorageStats {
    /// Bytes of the database file(s) on disk.
    pub file_bytes: u64,
    /// Bytes holding data: redb allocated pages; RocksDB SST files, live
    /// blob files and memtables.
    pub allocated_bytes: u64,
    /// Bytes of backend caches in memory (RocksDB block cache and memtables;
    /// redb reports 0, its cache is bounded by `RedbOptions::cache_size`).
    pub cache_bytes: u64,
}

/// Smallest key greater than every key starting with `prefix`, or `None`
/// when no such key exists (empty or all-`0xff` prefix).
#[must_use]
pub fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < u8::MAX {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

fn bounds<'a>(
    start: Option<&'a [u8]>,
    end: Option<&'a [u8]>,
) -> (Bound<&'a [u8]>, Bound<&'a [u8]>) {
    (
        start.map_or(Bound::Unbounded, Bound::Included),
        end.map_or(Bound::Unbounded, Bound::Excluded),
    )
}

fn empty_range(start: Option<&[u8]>, end: Option<&[u8]>) -> bool {
    matches!((start, end), (Some(s), Some(e)) if s >= e)
}

// ---------------------------------------------------------------------------
// In-memory backend
// ---------------------------------------------------------------------------

/// In-memory backend. Cloning shares the underlying map.
#[derive(Debug, Clone, Default)]
pub struct MemBackend {
    map: Arc<RwLock<BTreeMap<Vec<u8>, Vec<u8>>>>,
}

impl MemBackend {
    /// Creates an empty backend.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of stored keys.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.read().map_or(0, |m| m.len())
    }

    /// True when no key is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Total key + value bytes stored.
    #[must_use]
    pub fn byte_size(&self) -> usize {
        self.map
            .read()
            .map_or(0, |m| m.iter().map(|(k, v)| k.len() + v.len()).sum())
    }
}

fn poisoned<T>(_: T) -> Error {
    Error::new("lock poisoned")
}

impl KvBackend for MemBackend {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.map.read().map_err(poisoned)?.get(key).cloned())
    }

    fn range(&self, start: Option<&[u8]>, end: Option<&[u8]>, reverse: bool) -> Result<KvIter> {
        if empty_range(start, end) {
            return Ok(Box::new(std::iter::empty()));
        }
        let map = self.map.read().map_err(poisoned)?;
        let iter = map
            .range::<[u8], _>(bounds(start, end))
            .map(|(k, v)| Ok((k.clone(), v.clone())));
        let items: Vec<Result<KvPair>> = if reverse {
            iter.rev().collect()
        } else {
            iter.collect()
        };
        Ok(Box::new(items.into_iter()))
    }

    fn write(&self, batch: WriteBatch) -> Result<()> {
        let mut map = self.map.write().map_err(poisoned)?;
        for op in batch.ops {
            match op {
                Op::Put(k, v) => {
                    map.insert(k, v);
                }
                Op::Delete(k) => {
                    map.remove(&k);
                }
            }
        }
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// redb backend
// ---------------------------------------------------------------------------

const TABLE: TableDefinition<'static, &'static [u8], &'static [u8]> = TableDefinition::new("kv");

type RedbItem = core::result::Result<
    (
        redb::AccessGuard<'static, &'static [u8]>,
        redb::AccessGuard<'static, &'static [u8]>,
    ),
    redb::StorageError,
>;

type ReadTable = redb::ReadOnlyTable<&'static [u8], &'static [u8]>;

/// Options for [`RedbBackend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedbOptions {
    /// redb page-cache size in bytes.
    pub cache_size: usize,
    /// Run `Database::compact()` when opening: relocates pages to the start
    /// of the file and truncates the free tail (slow on large files).
    pub compact_on_open: bool,
    /// When true every write is fsynced before it returns
    /// (`Durability::Immediate`). When false writes are atomic but only
    /// become durable at the next [`KvBackend::sync`] (tests, benchmarks).
    pub sync_writes: bool,
}

impl Default for RedbOptions {
    fn default() -> Self {
        Self {
            cache_size: 256 << 20,
            sync_writes: true,
            compact_on_open: false,
        }
    }
}

/// [`redb`]-backed persistent backend: one database file, one table.
pub struct RedbBackend {
    db: redb::Database,
    path: PathBuf,
    options: RedbOptions,
    /// Read handle reused across reads; dropped after every write so that
    /// readers see the new state and redb can reclaim freed pages.
    reader: Mutex<Option<ReadTable>>,
    writes: AtomicU64,
    /// Tracks deferred commits and serializes updates with commit order.
    unsynced: Mutex<bool>,
}

impl fmt::Debug for RedbBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedbBackend")
            .field("path", &self.path)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl RedbBackend {
    /// Opens (or creates) the database file at `path`.
    pub fn open(path: impl AsRef<Path>, options: RedbOptions) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(Error::new)?;
        }
        let mut db = redb::Builder::new()
            .set_cache_size(options.cache_size)
            .create(&path)
            .map_err(Error::new)?;
        if options.compact_on_open {
            while db.compact().map_err(Error::new)? {}
        }
        // Make sure the table exists so read transactions can open it.
        let txn = db.begin_write().map_err(Error::new)?;
        txn.open_table(TABLE).map_err(Error::new)?;
        txn.commit().map_err(Error::new)?;
        Ok(Self {
            db,
            path,
            options,
            reader: Mutex::new(None),
            writes: AtomicU64::new(0),
            unsynced: Mutex::new(false),
        })
    }

    /// Database file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Number of write transactions committed through this handle.
    #[must_use]
    pub fn write_count(&self) -> u64 {
        self.writes.load(Ordering::Relaxed)
    }

    fn with_table<T>(&self, f: impl FnOnce(&ReadTable) -> Result<T>) -> Result<T> {
        let mut guard = self.reader.lock().map_err(poisoned)?;
        if guard.is_none() {
            let txn = self.db.begin_read().map_err(Error::new)?;
            *guard = Some(txn.open_table(TABLE).map_err(Error::new)?);
        }
        match guard.as_ref() {
            Some(table) => f(table),
            None => Err(Error::new("read table unavailable")),
        }
    }

    /// Begins a write transaction, applies `apply`, and **drops it without
    /// committing**: what a crash in the middle of a commit leaves behind.
    /// Test hook for crash-consistency tests.
    pub fn abort_write(&self, batch: &WriteBatch) -> Result<()> {
        let txn = self.db.begin_write().map_err(Error::new)?;
        {
            let mut table = txn.open_table(TABLE).map_err(Error::new)?;
            for op in &batch.ops {
                match op {
                    Op::Put(k, v) => {
                        table
                            .insert(k.as_slice(), v.as_slice())
                            .map_err(Error::new)?;
                    }
                    Op::Delete(k) => {
                        table.remove(k.as_slice()).map_err(Error::new)?;
                    }
                }
            }
        }
        txn.abort().map_err(Error::new)
    }
}

impl RedbBackend {
    /// One write transaction; `sync` picks its durability.
    fn write_with(&self, batch: WriteBatch, sync: bool) -> Result<()> {
        let mut unsynced = self.unsynced.lock().map_err(poisoned)?;
        let mut txn = self.db.begin_write().map_err(Error::new)?;
        txn.set_durability(if sync {
            redb::Durability::Immediate
        } else {
            redb::Durability::None
        });
        {
            let mut table = txn.open_table(TABLE).map_err(Error::new)?;
            for op in &batch.ops {
                match op {
                    Op::Put(k, v) => {
                        table
                            .insert(k.as_slice(), v.as_slice())
                            .map_err(Error::new)?;
                    }
                    Op::Delete(k) => {
                        table.remove(k.as_slice()).map_err(Error::new)?;
                    }
                }
            }
        }
        txn.commit().map_err(Error::new)?;
        // A durable commit covers every earlier commit.
        *unsynced = !sync;
        // A reader can open a snapshot while the write transaction is in flight.
        // Invalidate it after publication so subsequent reads see the committed batch.
        *self.reader.lock().map_err(poisoned)? = None;
        self.writes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

impl KvBackend for RedbBackend {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.with_table(|table| {
            Ok(table
                .get(key)
                .map_err(Error::new)?
                .map(|v| v.value().to_vec()))
        })
    }

    fn range(&self, start: Option<&[u8]>, end: Option<&[u8]>, reverse: bool) -> Result<KvIter> {
        if empty_range(start, end) {
            return Ok(Box::new(std::iter::empty()));
        }
        let range =
            self.with_table(|table| table.range::<&[u8]>(bounds(start, end)).map_err(Error::new))?;
        let map = |item: RedbItem| {
            item.map(|(k, v)| (k.value().to_vec(), v.value().to_vec()))
                .map_err(Error::new)
        };
        Ok(if reverse {
            Box::new(range.rev().map(map))
        } else {
            Box::new(range.map(map))
        })
    }

    fn write(&self, batch: WriteBatch) -> Result<()> {
        self.write_with(batch, self.options.sync_writes)
    }

    fn write_deferred(&self, batch: WriteBatch) -> Result<()> {
        self.write_with(batch, false)
    }

    fn sync(&self) -> Result<()> {
        // Nothing to do when every commit so far was durable; a deferred
        // write needs the durable commit even with `sync_writes`.
        let mut unsynced = self.unsynced.lock().map_err(poisoned)?;
        if !*unsynced {
            return Ok(());
        }
        *self.reader.lock().map_err(poisoned)? = None;
        let mut txn = self.db.begin_write().map_err(Error::new)?;
        txn.set_durability(redb::Durability::Immediate);
        txn.commit().map_err(Error::new)?;
        *unsynced = false;
        Ok(())
    }

    fn disk_size(&self) -> Option<u64> {
        std::fs::metadata(&self.path).ok().map(|m| m.len())
    }

    fn stats(&self) -> Option<StorageStats> {
        let txn = self.db.begin_write().ok()?;
        let stats = txn.stats().ok()?;
        txn.abort().ok()?;
        Some(StorageStats {
            file_bytes: self.disk_size()?,
            allocated_bytes: stats.allocated_pages() * stats.page_size() as u64,
            cache_bytes: 0,
        })
    }
}

// ---------------------------------------------------------------------------
// Backend selection
// ---------------------------------------------------------------------------

/// Persistent backend implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// `RocksBackend` (`rocksdb` feature): LSM tree, disk tracks live data.
    #[cfg(feature = "rocksdb")]
    RocksDb,
    /// [`RedbBackend`]: pure-Rust copy-on-write B-tree.
    Redb,
}

impl BackendKind {
    /// Every backend compiled in, default first.
    pub const ALL: &'static [Self] = &[
        #[cfg(feature = "rocksdb")]
        Self::RocksDb,
        Self::Redb,
    ];

    /// Name used in flags and file names (`rocksdb`, `redb`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            #[cfg(feature = "rocksdb")]
            Self::RocksDb => "rocksdb",
            Self::Redb => "redb",
        }
    }

    /// Path of database `name` of this backend inside `dir`:
    /// `<name>.rocksdb/` (a directory) or `<name>.redb` (a file). The
    /// extensions keep clear of Go's goleveldb `<name>.db` directories in a
    /// shared node home.
    #[must_use]
    pub fn db_path(self, dir: &Path, name: &str) -> PathBuf {
        dir.join(format!("{name}.{}", self.name()))
    }
}

impl Default for BackendKind {
    /// RocksDB when compiled in (ADR 0002 measurements), else redb.
    fn default() -> Self {
        Self::ALL[0]
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for BackendKind {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|k| k.name() == s)
            .ok_or_else(|| {
                let names: Vec<_> = Self::ALL.iter().map(|k| k.name()).collect();
                Error::new(format!(
                    "unknown db backend {s:?} (built with: {})",
                    names.join(", ")
                ))
            })
    }
}

/// Backend-neutral options of a node's state database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbOptions {
    /// Implementation.
    pub backend: BackendKind,
    /// Backend cache in bytes (RocksDB block cache / redb page cache).
    pub cache_size: usize,
    /// Fsync every committed batch (see [`RedbOptions::sync_writes`]).
    pub sync_writes: bool,
}

impl Default for DbOptions {
    /// Validator defaults: default backend, 512 MiB cache, synced commits.
    fn default() -> Self {
        Self {
            backend: BackendKind::default(),
            cache_size: 512 << 20,
            sync_writes: true,
        }
    }
}

/// RocksDB options of database `name`.
///
/// The application database (IAVL state) gets a 128 MiB write buffer and
/// no compact-on-deletion collector. Pruning deletes IAVL nodes some 100
/// versions after they were written, so most tombstones meet their puts
/// in the memtable or in the first levels, where ordinary compaction drops
/// both. The collector instead compacted files again as soon as half of a
/// window was tombstones, and with a 16 MiB buffer that cost about 16x
/// write amplification at mainnet height 559k. See ADR 0002.
#[cfg(feature = "rocksdb")]
fn rocks_options(name: &str, options: &DbOptions) -> RocksOptions {
    let rocks = RocksOptions {
        block_cache_size: options.cache_size,
        sync_writes: options.sync_writes,
        ..RocksOptions::default()
    };
    if name == "application" {
        RocksOptions {
            write_buffer_size: 128 << 20,
            compact_on_deletion: false,
            ..rocks
        }
    } else if name == "blockstore" {
        // Block parts (64 KiB) are most of the bytes, and every block is
        // deleted by pruning some `min-retain-blocks` later. In the LSM
        // tree each part was rewritten at every level on its way down:
        // a write/prune soak of 3.8 MiB blocks with 3,000 kept wrote
        // 6.5 bytes per byte saved. In blob files it is written once.
        //
        // Through the page cache, flushing and compacting these files left
        // dirty pages that each small fsync on the same file system (tx
        // info, ABCI responses, state) then waited for: at mainnet height
        // 4.15M (3.8 MiB blocks) those writes took 2.5-3.5 ms instead of
        // under 1 ms. Direct I/O writes the files without dirtying the
        // page cache. Reads stay buffered.
        RocksOptions {
            blob_files: true,
            direct_io_for_flush_and_compaction: true,
            ..rocks
        }
    } else {
        rocks
    }
}

/// Opens (or creates) database `name` in directory `dir`
/// ([`BackendKind::db_path`]).
///
/// Refuses to create a fresh database when `dir` already holds database
/// `name` written by another backend, so a misconfigured node does not
/// silently restart from an empty state.
pub fn open_backend(dir: &Path, name: &str, options: &DbOptions) -> Result<Arc<dyn KvBackend>> {
    let path = options.backend.db_path(dir, name);
    if !path.exists() {
        for other in BackendKind::ALL {
            let existing = other.db_path(dir, name);
            if *other != options.backend && existing.exists() {
                return Err(Error::new(format!(
                    "{} is a {other} database; select the {other} backend to open it",
                    existing.display()
                )));
            }
        }
    }
    Ok(match options.backend {
        #[cfg(feature = "rocksdb")]
        BackendKind::RocksDb => Arc::new(RocksBackend::open(path, rocks_options(name, options))?),
        BackendKind::Redb => Arc::new(RedbBackend::open(
            path,
            RedbOptions {
                cache_size: options.cache_size,
                sync_writes: options.sync_writes,
                ..RedbOptions::default()
            },
        )?),
    })
}

// ---------------------------------------------------------------------------
// Fault injection
// ---------------------------------------------------------------------------

/// Wraps a backend and fails writes on demand (crash simulation).
#[derive(Debug)]
pub struct FaultyBackend {
    inner: Arc<dyn KvBackend>,
    fail_writes: AtomicBool,
}

impl FaultyBackend {
    /// Wraps `inner`; writes succeed until [`Self::fail_writes`] is set.
    #[must_use]
    pub fn new(inner: Arc<dyn KvBackend>) -> Self {
        Self {
            inner,
            fail_writes: AtomicBool::new(false),
        }
    }

    /// Makes every subsequent write fail without applying anything.
    pub fn fail_writes(&self, fail: bool) {
        self.fail_writes.store(fail, Ordering::SeqCst);
    }
}

impl KvBackend for FaultyBackend {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.inner.get(key)
    }

    fn range(&self, start: Option<&[u8]>, end: Option<&[u8]>, reverse: bool) -> Result<KvIter> {
        self.inner.range(start, end, reverse)
    }

    fn write(&self, batch: WriteBatch) -> Result<()> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(Error::new("injected write failure (simulated crash)"));
        }
        self.inner.write(batch)
    }

    fn write_deferred(&self, batch: WriteBatch) -> Result<()> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(Error::new("injected write failure (simulated crash)"));
        }
        self.inner.write_deferred(batch)
    }

    fn sync(&self) -> Result<()> {
        self.inner.sync()
    }

    fn disk_size(&self) -> Option<u64> {
        self.inner.disk_size()
    }

    fn stats(&self) -> Option<StorageStats> {
        self.inner.stats()
    }
}

/// Models losing power: a [`KvBackend::write_deferred`] batch is lost in a
/// crash unless a later [`KvBackend::write`] or [`KvBackend::sync`] made it
/// durable (crash-consistency tests).
#[derive(Debug, Default)]
pub struct PowerLossBackend {
    live: MemBackend,
    durable: MemBackend,
    pending: Mutex<Vec<WriteBatch>>,
    synced: AtomicU64,
    deferred: AtomicU64,
}

impl PowerLossBackend {
    /// An empty backend.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A backend whose durable content is that of `disk` (a reopen).
    pub fn reopen(disk: &MemBackend) -> Result<Self> {
        let db = Self::default();
        let mut batch = WriteBatch::new();
        for item in disk.range(None, None, false)? {
            let (k, v) = item?;
            batch.put(k, v);
        }
        db.write(batch)?;
        db.synced.store(0, Ordering::SeqCst);
        Ok(db)
    }

    /// What a crash now leaves on disk.
    #[must_use]
    pub fn crash(&self) -> MemBackend {
        let disk = MemBackend::new();
        if let (Ok(from), Ok(mut to)) = (self.durable.map.read(), disk.map.write()) {
            to.clone_from(&from);
        }
        disk
    }

    /// Number of [`KvBackend::write`] calls.
    #[must_use]
    pub fn synced_writes(&self) -> u64 {
        self.synced.load(Ordering::SeqCst)
    }

    /// Number of [`KvBackend::write_deferred`] calls.
    #[must_use]
    pub fn deferred_writes(&self) -> u64 {
        self.deferred.load(Ordering::SeqCst)
    }

    fn make_durable(&self) -> Result<()> {
        let pending = std::mem::take(&mut *self.pending.lock().map_err(poisoned)?);
        for batch in pending {
            self.durable.write(batch)?;
        }
        Ok(())
    }
}

impl KvBackend for PowerLossBackend {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.live.get(key)
    }

    fn range(&self, start: Option<&[u8]>, end: Option<&[u8]>, reverse: bool) -> Result<KvIter> {
        self.live.range(start, end, reverse)
    }

    fn write(&self, batch: WriteBatch) -> Result<()> {
        self.write_deferred(batch)?;
        self.deferred.fetch_sub(1, Ordering::SeqCst);
        self.synced.fetch_add(1, Ordering::SeqCst);
        self.make_durable()
    }

    fn write_deferred(&self, batch: WriteBatch) -> Result<()> {
        self.pending.lock().map_err(poisoned)?.push(batch.clone());
        self.deferred.fetch_add(1, Ordering::SeqCst);
        self.live.write(batch)
    }

    fn sync(&self) -> Result<()> {
        self.make_durable()
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "test code: a failed unwrap is a test failure"
    )]

    use super::*;

    fn collect(iter: KvIter) -> Vec<KvPair> {
        iter.map(Result::unwrap).collect()
    }

    /// Writes and compacts enough data for flushes and compactions to run,
    /// then reads it back.
    #[cfg(feature = "rocksdb")]
    fn flush_and_compact(db: &RocksBackend) {
        for round in 0..4u8 {
            let mut batch = WriteBatch::new();
            for i in 0..64u32 {
                batch.put(format!("P:{round}:{i}").into_bytes(), vec![round; 64 << 10]);
            }
            db.write(batch).unwrap();
            db.compact().unwrap();
        }
        assert_eq!(db.get(b"P:3:63").unwrap(), Some(vec![3; 64 << 10]));
    }

    #[cfg(feature = "rocksdb")]
    #[test]
    fn block_store_writes_its_files_with_direct_io_where_supported() {
        let dir = tempfile::tempdir().unwrap();
        let opts = DbOptions::default();
        let bs = open_backend(dir.path(), "blockstore", &opts).unwrap();
        drop(bs);
        let path = BackendKind::RocksDb.db_path(dir.path(), "blockstore");
        let db = RocksBackend::open(&path, rocks_options("blockstore", &opts)).unwrap();
        assert_eq!(db.direct_io(), rocks::direct_io_supported(&path));
        flush_and_compact(&db);
        // the other databases keep buffered I/O (the app reads its
        // compaction output through the page cache)
        let app = RocksBackend::open(dir.path().join("app"), rocks_options("application", &opts))
            .unwrap();
        assert!(!app.direct_io());
    }

    #[cfg(all(feature = "rocksdb", target_os = "linux"))]
    #[test]
    fn direct_io_probe_reports_unusable_directories() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!rocks::direct_io_supported(&dir.path().join("missing")));
        // the probe leaves nothing behind
        let _ = rocks::direct_io_supported(dir.path());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        // and does not touch a file that was there
        let kept = dir.path().join(".direct-io-probe");
        std::fs::write(&kept, b"keep").unwrap();
        let _ = rocks::direct_io_supported(dir.path());
        assert_eq!(std::fs::read(&kept).unwrap(), b"keep");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(feature = "rocksdb")]
    #[test]
    fn database_works_where_direct_io_is_not_supported() {
        // Where O_DIRECT fails (tmpfs before Linux 6.6, some overlay and
        // network file systems) the database opens with buffered I/O.
        let dir = tempfile::tempdir().unwrap();
        let opts = RocksOptions {
            direct_io_for_flush_and_compaction: true,
            ..RocksOptions::default()
        };
        let db = RocksBackend::open_with_probe(dir.path().join("db"), opts, |_| false).unwrap();
        assert!(!db.direct_io());
        flush_and_compact(&db);
        // /dev/shm is tmpfs: whatever the probe finds there, the database
        // works
        let shm = std::path::Path::new("/dev/shm");
        if shm.is_dir()
            && let Ok(tmp) = tempfile::tempdir_in(shm)
        {
            let db = RocksBackend::open(tmp.path().join("db"), opts).unwrap();
            assert_eq!(
                db.direct_io(),
                rocks::direct_io_supported(&tmp.path().join("db"))
            );
            flush_and_compact(&db);
        }
    }

    fn blob_files(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|x| x == "blob")
            })
            .count()
    }

    /// Counts the blob files in `dir` once `done` holds for the count, or
    /// after 10 s. `compact` returns before RocksDB has always deleted the
    /// files it made obsolete: the purge can run on a background thread
    /// after the manual compaction ends (seen on macOS CI, #891). The
    /// files must still go: if they stay, the deadline passes and the
    /// caller's assertion fails.
    #[cfg(feature = "rocksdb")]
    fn blob_files_after_purge(dir: &std::path::Path, done: impl Fn(usize) -> bool) -> usize {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let n = blob_files(dir);
            if done(n) || std::time::Instant::now() >= deadline {
                return n;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[cfg(feature = "rocksdb")]
    #[test]
    fn block_store_keeps_large_values_in_blob_files() {
        let dir = tempfile::tempdir().unwrap();
        let opts = DbOptions::default();
        assert!(rocks_options("blockstore", &opts).blob_files);
        for name in ["application", "state", "evidence"] {
            assert!(!rocks_options(name, &opts).blob_files, "{name}");
        }
        let path = BackendKind::RocksDb.db_path(dir.path(), "blockstore");
        let db = RocksBackend::open(&path, rocks_options("blockstore", &opts)).unwrap();
        let mut batch = WriteBatch::new();
        batch.put(b"P:1:0".to_vec(), vec![7; 64 << 10]);
        batch.put(b"H:1".to_vec(), vec![1; 100]);
        db.write(batch).unwrap();
        db.compact().unwrap();
        assert!(blob_files(&path) > 0, "no blob file");
        assert_eq!(db.get(b"P:1:0").unwrap(), Some(vec![7; 64 << 10]));
        // the data-size accounting counts the blob files
        let stats = db.stats().unwrap();
        assert!(
            stats.allocated_bytes >= 64 << 10,
            "allocated {} bytes",
            stats.allocated_bytes
        );
        drop(db);
        // a binary without blob files configured reads them (downgrade)
        let db = RocksBackend::open(&path, RocksOptions::default()).unwrap();
        assert_eq!(db.get(b"P:1:0").unwrap(), Some(vec![7; 64 << 10]));
        assert_eq!(db.get(b"H:1").unwrap(), Some(vec![1; 100]));
    }

    #[cfg(feature = "rocksdb")]
    #[test]
    fn blob_files_of_deleted_values_are_removed() {
        // Pruning deletes the oldest heights; once compaction drops their
        // keys, blob files holding only deleted values go away.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bs");
        let db =
            RocksBackend::open(&path, rocks_options("blockstore", &DbOptions::default())).unwrap();
        for h in 0..8u32 {
            let mut batch = WriteBatch::new();
            for i in 0..16u32 {
                batch.put(
                    format!("P:{h}:{i}").into_bytes(),
                    vec![u8::try_from(h).unwrap(); 64 << 10],
                );
            }
            db.write(batch).unwrap();
            db.compact().unwrap();
        }
        let before = blob_files(&path);
        let mut batch = WriteBatch::new();
        for h in 0..7u32 {
            for i in 0..16u32 {
                batch.delete(format!("P:{h}:{i}").into_bytes());
            }
        }
        db.write(batch).unwrap();
        db.compact().unwrap();
        let left = blob_files_after_purge(&path, |n| n < before);
        assert!(left < before, "{left} of {before} blob files left");
        assert_eq!(db.get(b"P:7:15").unwrap(), Some(vec![7; 64 << 10]));
    }

    #[cfg(feature = "rocksdb")]
    #[test]
    fn blob_files_are_removed_when_pruning_keeps_commits() {
        // Pruning keeps the commits (about 11 KiB with 100 validators) of
        // the evidence window, and never deletes them later. If commits
        // went to blob files, every blob file would keep a few live values
        // and none could be removed.
        const PART: usize = (64 << 10) + 256; // a block part with its proof
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bs");
        let db =
            RocksBackend::open(&path, rocks_options("blockstore", &DbOptions::default())).unwrap();
        for h in 0..8u32 {
            let mut batch = WriteBatch::new();
            for i in 0..16u32 {
                batch.put(format!("P:{h}:{i}").into_bytes(), vec![1; PART]);
            }
            batch.put(format!("C:{h}").into_bytes(), vec![2; 11 << 10]);
            db.write(batch).unwrap();
            db.compact().unwrap();
        }
        let before = blob_files(&path);
        let mut batch = WriteBatch::new();
        for h in 0..7u32 {
            for i in 0..16u32 {
                batch.delete(format!("P:{h}:{i}").into_bytes());
            }
        }
        db.write(batch).unwrap();
        db.compact().unwrap();
        let left = blob_files_after_purge(&path, |n| n <= before / 2);
        assert!(left <= before / 2, "{left} of {before} blob files left");
        assert_eq!(db.get(b"C:0").unwrap(), Some(vec![2; 11 << 10]));
        assert_eq!(db.get(b"P:7:15").unwrap(), Some(vec![1; PART]));
    }

    fn exercise(backend: &dyn KvBackend) {
        let mut batch = WriteBatch::new();
        for k in [b"a1", b"a2", b"b1", b"b2", b"c1"] {
            batch.put(k.to_vec(), k.to_vec());
        }
        batch.delete(b"b2".to_vec());
        assert_eq!(batch.len(), 6);
        backend.write(batch).unwrap();
        assert_eq!(backend.get(b"a1").unwrap(), Some(b"a1".to_vec()));
        assert_eq!(backend.get(b"b2").unwrap(), None);
        let keys = |v: Vec<KvPair>| v.into_iter().map(|(k, _)| k).collect::<Vec<_>>();
        assert_eq!(
            keys(collect(
                backend.range(Some(b"a2"), Some(b"c1"), false).unwrap()
            )),
            vec![b"a2".to_vec(), b"b1".to_vec()]
        );
        assert_eq!(
            keys(collect(backend.range(None, None, true).unwrap())),
            vec![
                b"c1".to_vec(),
                b"b1".to_vec(),
                b"a2".to_vec(),
                b"a1".to_vec()
            ]
        );
        assert_eq!(
            keys(collect(backend.prefix_range(b"a", false).unwrap())),
            vec![b"a1".to_vec(), b"a2".to_vec()]
        );
        assert!(collect(backend.range(Some(b"z"), Some(b"a"), false).unwrap()).is_empty());
        // Later ops on the same key win.
        let mut batch = WriteBatch::new();
        batch.put(b"x".to_vec(), b"1".to_vec());
        batch.delete(b"x".to_vec());
        batch.put(b"y".to_vec(), b"1".to_vec());
        batch.put(b"y".to_vec(), b"2".to_vec());
        backend.write(batch).unwrap();
        assert_eq!(backend.get(b"x").unwrap(), None);
        assert_eq!(backend.get(b"y").unwrap(), Some(b"2".to_vec()));
        backend.sync().unwrap();
    }

    #[cfg(feature = "rocksdb")]
    #[test]
    fn application_db_trades_memtable_memory_for_less_compaction() {
        let options = DbOptions {
            cache_size: 64 << 20,
            ..DbOptions::default()
        };
        let app = super::rocks_options("application", &options);
        assert_eq!(app.write_buffer_size, 128 << 20);
        assert!(!app.compact_on_deletion);
        assert_eq!(app.block_cache_size, 64 << 20);
        assert!(app.sync_writes);
        // The other databases keep the defaults, but for the block
        // store's blob files.
        for name in ["state", "blockstore", "evidence"] {
            let rocks = super::rocks_options(name, &options);
            assert_eq!(
                rocks,
                RocksOptions {
                    block_cache_size: 64 << 20,
                    blob_files: name == "blockstore",
                    direct_io_for_flush_and_compaction: name == "blockstore",
                    ..RocksOptions::default()
                },
                "{name}"
            );
            assert!(rocks.compact_on_deletion, "{name}");
        }
    }

    /// Sorting a batch by key changes no result: operations on different
    /// keys commute, and operations on one key keep their order.
    #[test]
    fn a_batch_sorted_by_key_writes_the_same() {
        let mut batch = WriteBatch::new();
        batch.put(b"m".to_vec(), b"1".to_vec());
        batch.delete(b"z".to_vec());
        batch.put(b"a".to_vec(), b"1".to_vec());
        batch.put(b"m".to_vec(), b"2".to_vec());
        batch.delete(b"a".to_vec());
        batch.put(b"z".to_vec(), b"3".to_vec());
        batch.delete(b"m".to_vec());
        batch.put(b"b".to_vec(), b"4".to_vec());
        let mut sorted = batch.clone();
        sorted.sort_by_key();
        assert_eq!(
            sorted.ops(),
            [
                Op::Put(b"a".to_vec(), b"1".to_vec()),
                Op::Delete(b"a".to_vec()),
                Op::Put(b"b".to_vec(), b"4".to_vec()),
                Op::Put(b"m".to_vec(), b"1".to_vec()),
                Op::Put(b"m".to_vec(), b"2".to_vec()),
                Op::Delete(b"m".to_vec()),
                Op::Delete(b"z".to_vec()),
                Op::Put(b"z".to_vec(), b"3".to_vec()),
            ]
        );
        let dump = |batch: WriteBatch| {
            let mem = MemBackend::new();
            let mut seed = WriteBatch::new();
            for k in [b"a", b"m", b"q", b"z"] {
                seed.put(k.to_vec(), b"old".to_vec());
            }
            mem.write(seed).unwrap();
            mem.write(batch).unwrap();
            mem.range(None, None, false)
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap()
        };
        assert_eq!(dump(sorted), dump(batch));
    }

    #[test]
    fn mem_backend_contract() {
        let mem = MemBackend::new();
        exercise(&mem);
        assert_eq!(mem.len(), 5);
        assert!(!mem.is_empty());
        assert!(mem.byte_size() > 0);
    }

    #[test]
    fn redb_backend_contract_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.redb");
        {
            let db = RedbBackend::open(&path, RedbOptions::default()).unwrap();
            exercise(&db);
            assert!(db.disk_size().unwrap() > 0);
            assert_eq!(db.write_count(), 2);
        }
        let db = RedbBackend::open(&path, RedbOptions::default()).unwrap();
        assert_eq!(db.get(b"y").unwrap(), Some(b"2".to_vec()));
        assert_eq!(collect(db.range(None, None, false).unwrap()).len(), 5);
    }

    #[test]
    fn redb_readers_observe_the_new_snapshot_after_write_returns() {
        let dir = tempfile::tempdir().unwrap();
        let db = RedbBackend::open(dir.path().join("db.redb"), RedbOptions::default()).unwrap();
        let mut batch = WriteBatch::new();
        for i in 0u32..1024 {
            batch.put(i.to_be_bytes().to_vec(), vec![7; 1024]);
        }
        batch.put(b"head".to_vec(), vec![1]);
        let running = AtomicBool::new(true);
        let ready = std::sync::Barrier::new(2);
        let latest = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                assert!(db.get(b"head").unwrap().is_none());
                ready.wait();
                while running.load(Ordering::Acquire) {
                    let _ = db.get(b"head").unwrap();
                }
            });
            ready.wait();
            let written = db.write(batch);
            running.store(false, Ordering::Release);
            reader.join().unwrap();
            written.unwrap();
            db.get(b"head").unwrap()
        });
        assert_eq!(latest, Some(vec![1]));
    }

    #[test]
    fn redb_aborted_transaction_leaves_no_trace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.redb");
        {
            let db = RedbBackend::open(&path, RedbOptions::default()).unwrap();
            let mut committed = WriteBatch::new();
            committed.put(b"k".to_vec(), b"old".to_vec());
            db.write(committed).unwrap();
            let mut interrupted = WriteBatch::new();
            interrupted.put(b"k".to_vec(), b"new".to_vec());
            interrupted.put(b"other".to_vec(), b"v".to_vec());
            db.abort_write(&interrupted).unwrap();
            assert_eq!(db.get(b"k").unwrap(), Some(b"old".to_vec()));
        }
        let db = RedbBackend::open(&path, RedbOptions::default()).unwrap();
        assert_eq!(db.get(b"k").unwrap(), Some(b"old".to_vec()));
        assert_eq!(db.get(b"other").unwrap(), None);
    }

    #[test]
    fn redb_unsynced_writes_are_visible_and_sync_works() {
        let dir = tempfile::tempdir().unwrap();
        let db = RedbBackend::open(
            dir.path().join("db.redb"),
            RedbOptions {
                sync_writes: false,
                ..RedbOptions::default()
            },
        )
        .unwrap();
        exercise(&db);
        db.sync().unwrap();
    }

    #[test]
    fn redb_sync_makes_a_deferred_write_durable() {
        // A copy of the file is what a power loss would leave: a commit
        // that is not durable is not in it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.redb");
        let db = RedbBackend::open(&path, RedbOptions::default()).unwrap();
        let reopened_has = |key: &[u8], name: &str| {
            let copy = dir.path().join(name);
            std::fs::copy(&path, &copy).unwrap();
            let db = RedbBackend::open(&copy, RedbOptions::default()).unwrap();
            db.get(key).unwrap().is_some()
        };
        let put = |key: &[u8]| {
            let mut batch = WriteBatch::default();
            batch.put(key.to_vec(), b"v".to_vec());
            batch
        };
        db.write_deferred(put(b"deferred")).unwrap();
        assert!(db.get(b"deferred").unwrap().is_some());
        assert!(!reopened_has(b"deferred", "before-sync.redb"));
        db.sync().unwrap();
        assert!(reopened_has(b"deferred", "after-sync.redb"));
        // A later fsynced write covers a deferred one too.
        db.write_deferred(put(b"deferred2")).unwrap();
        db.write(put(b"synced")).unwrap();
        assert!(reopened_has(b"deferred2", "after-write.redb"));
    }

    #[test]
    fn redb_stats_and_compaction_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.redb");
        {
            let db = RedbBackend::open(&path, RedbOptions::default()).unwrap();
            let mut batch = WriteBatch::new();
            for i in 0u32..2_000 {
                batch.put(i.to_be_bytes().to_vec(), vec![7; 200]);
            }
            db.write(batch).unwrap();
            let mut batch = WriteBatch::new();
            for i in 0u32..1_900 {
                batch.delete(i.to_be_bytes().to_vec());
            }
            db.write(batch).unwrap();
            let stats = db.stats().unwrap();
            assert!(stats.file_bytes >= stats.allocated_bytes);
            assert!(stats.allocated_bytes > 0);
        }
        let db = RedbBackend::open(
            &path,
            RedbOptions {
                compact_on_open: true,
                ..RedbOptions::default()
            },
        )
        .unwrap();
        assert_eq!(collect(db.range(None, None, false).unwrap()).len(), 100);
    }

    #[test]
    fn backend_kind_names_and_mismatch_guard() {
        for kind in BackendKind::ALL {
            assert_eq!(kind.name().parse::<BackendKind>().unwrap(), *kind);
            assert_eq!(kind.to_string(), kind.name());
        }
        assert_eq!(BackendKind::default(), BackendKind::ALL[0]);
        assert!("leveldb".parse::<BackendKind>().is_err());
        let dir = tempfile::tempdir().unwrap();
        for kind in BackendKind::ALL {
            let options = DbOptions {
                backend: *kind,
                sync_writes: false,
                cache_size: 1 << 20,
            };
            let sub = dir.path().join(kind.name());
            let db = open_backend(&sub, "state", &options).unwrap();
            exercise(db.as_ref());
            assert!(db.stats().unwrap().file_bytes > 0);
            drop(db);
            assert!(kind.db_path(&sub, "state").exists());
            for other in BackendKind::ALL.iter().filter(|o| *o != kind) {
                let other = DbOptions {
                    backend: *other,
                    ..options
                };
                assert!(open_backend(&sub, "state", &other).is_err());
                drop(open_backend(&sub, "other", &other).unwrap());
            }
        }
        assert!(DbOptions::default().sync_writes);
    }

    #[cfg(feature = "rocksdb")]
    #[test]
    fn rocks_backend_contract_reopen_and_chunked_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rocks");
        {
            let db = RocksBackend::open(&path, RocksOptions::default()).unwrap();
            exercise(&db);
            assert_eq!(db.write_count(), 2);
            assert_eq!(db.path(), path.as_path());
            // More entries than one iterator chunk, in both directions.
            let mut batch = WriteBatch::new();
            for i in 0u32..2_500 {
                batch.put([b"p".as_slice(), &i.to_be_bytes()].concat(), vec![1; 10]);
            }
            db.write(batch).unwrap();
            let fwd = collect(db.prefix_range(b"p", false).unwrap());
            assert_eq!(fwd.len(), 2_500);
            assert!(fwd.windows(2).all(|w| w[0].0 < w[1].0));
            let rev = collect(db.prefix_range(b"p", true).unwrap());
            assert_eq!(rev.len(), 2_500);
            assert!(rev.windows(2).all(|w| w[0].0 > w[1].0));
            let mid = collect(
                db.range(
                    Some(&[b"p".as_slice(), &100u32.to_be_bytes()].concat()),
                    Some(&[b"p".as_slice(), &1_300u32.to_be_bytes()].concat()),
                    true,
                )
                .unwrap(),
            );
            assert_eq!(mid.len(), 1_200);
            db.compact().unwrap();
            assert!(db.stats().unwrap().allocated_bytes > 0);
            assert!(db.property("rocksdb.estimate-num-keys").is_some());
            db.sync().unwrap();
        }
        let db = RocksBackend::open(&path, RocksOptions::default()).unwrap();
        assert_eq!(db.get(b"y").unwrap(), Some(b"2".to_vec()));
        assert_eq!(collect(db.range(None, None, false).unwrap()).len(), 2_505);
    }

    #[cfg(feature = "rocksdb")]
    #[test]
    fn open_rocksdb_paths_lists_a_database_until_it_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("listed");
        let db = RocksBackend::open(&path, RocksOptions::default()).unwrap();
        assert!(open_rocksdb_paths().contains(&path));
        drop(db);
        assert!(!open_rocksdb_paths().contains(&path));
    }

    #[cfg(feature = "rocksdb")]
    #[test]
    fn rocks_shutdown_process_exit() {
        const CHILD_PATH: &str = "CELESTIA_RS_ROCKS_EXIT_TEST_PATH";
        const CHILD_RETAIN: &str = "CELESTIA_RS_ROCKS_EXIT_TEST_RETAIN";
        if let Some(path) = std::env::var_os(CHILD_PATH) {
            let db = RocksBackend::open(
                path,
                RocksOptions {
                    block_cache_size: 1 << 20,
                    write_buffer_size: 64 << 10,
                    ..RocksOptions::default()
                },
            )
            .unwrap();
            for i in 0u32..64 {
                let mut batch = WriteBatch::new();
                batch.put(
                    i.to_be_bytes().to_vec(),
                    vec![u8::try_from(i).unwrap(); 16 << 10],
                );
                db.write(batch).unwrap();
            }
            if std::env::var_os(CHILD_RETAIN).is_some() {
                // Model an owner surviving main: native process-exit cleanup
                // still has to join the shared Env's workers without aborting.
                std::mem::forget(db);
                assert_eq!(close_all_rocksdb(), 1);
            } else {
                drop(db);
                assert_eq!(close_all_rocksdb(), 0);
            }
            std::process::exit(0);
        }
        let dir = tempfile::tempdir().unwrap();
        for retain in [false, true] {
            for round in 0..3 {
                let path = dir.path().join(format!("{retain}-{round}"));
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child.args([
                    "--exact",
                    "tests::rocks_shutdown_process_exit",
                    "--nocapture",
                ]);
                child.env(CHILD_PATH, &path);
                child.env_remove(CHILD_RETAIN);
                if retain {
                    child.env(CHILD_RETAIN, "1");
                }
                child.stdout(std::process::Stdio::piped());
                child.stderr(std::process::Stdio::piped());
                let mut child = child.spawn().unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                let mut timed_out = false;
                while child.try_wait().unwrap().is_none() {
                    if std::time::Instant::now() >= deadline {
                        timed_out = true;
                        child.kill().unwrap();
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let output = child.wait_with_output().unwrap();
                assert!(
                    !timed_out,
                    "retain={retain} round={round} timed_out={timed_out}: {}\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(
                    output.status.success(),
                    "retain={retain} round={round} timed_out={timed_out}: {}\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                );
                let reopened = RocksBackend::open(path, RocksOptions::default()).unwrap();
                for i in 0u32..64 {
                    assert_eq!(
                        reopened.get(&i.to_be_bytes()).unwrap(),
                        Some(vec![u8::try_from(i).unwrap(); 16 << 10])
                    );
                }
            }
        }
    }

    #[test]
    fn faulty_backend_fails_without_applying() {
        let inner: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let faulty = FaultyBackend::new(inner.clone());
        let mut batch = WriteBatch::new();
        batch.put(b"a".to_vec(), b"1".to_vec());
        faulty.write(batch.clone()).unwrap();
        faulty.fail_writes(true);
        batch.put(b"b".to_vec(), b"2".to_vec());
        assert!(faulty.write(batch).is_err());
        assert_eq!(inner.get(b"b").unwrap(), None);
        assert_eq!(faulty.get(b"a").unwrap(), Some(b"1".to_vec()));
    }

    fn put(k: &[u8]) -> WriteBatch {
        let mut b = WriteBatch::new();
        b.put(k.to_vec(), b"1".to_vec());
        b
    }

    /// A deferred write is visible at once on every backend, and survives
    /// a reopen once a later write or sync made it durable.
    #[test]
    fn deferred_writes_are_visible_and_ordered() {
        let dir = tempfile::tempdir().unwrap();
        let mem = MemBackend::new();
        mem.write_deferred(put(b"a")).unwrap();
        assert_eq!(mem.get(b"a").unwrap(), Some(b"1".to_vec()));
        let path = dir.path().join("db.redb");
        {
            let db = RedbBackend::open(&path, RedbOptions::default()).unwrap();
            db.write_deferred(put(b"a")).unwrap();
            assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
            db.write(put(b"b")).unwrap();
            assert_eq!(db.write_count(), 2);
        }
        let db = RedbBackend::open(&path, RedbOptions::default()).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        #[cfg(feature = "rocksdb")]
        {
            let path = dir.path().join("rocks");
            {
                let db = RocksBackend::open(&path, RocksOptions::default()).unwrap();
                db.write_deferred(put(b"a")).unwrap();
                assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
                db.write(put(b"b")).unwrap();
                assert_eq!(db.write_count(), 2);
            }
            let db = RocksBackend::open(&path, RocksOptions::default()).unwrap();
            assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        }
    }

    /// The power-loss model: a deferred write is lost in a crash unless a
    /// later write or sync on the same backend made it durable; the order
    /// of writes is kept.
    #[test]
    fn power_loss_backend_keeps_what_was_made_durable() {
        let db = PowerLossBackend::new();
        db.write(put(b"a")).unwrap();
        db.write_deferred(put(b"b")).unwrap();
        assert_eq!(db.get(b"b").unwrap(), Some(b"1".to_vec()));
        let lost = db.crash();
        assert_eq!(lost.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(lost.get(b"b").unwrap(), None);
        let mut del = WriteBatch::new();
        del.delete(b"a".to_vec());
        db.write_deferred(del).unwrap();
        db.write(put(b"c")).unwrap();
        let kept = db.crash();
        assert_eq!(kept.get(b"a").unwrap(), None);
        assert_eq!(kept.get(b"b").unwrap(), Some(b"1".to_vec()));
        assert_eq!(kept.get(b"c").unwrap(), Some(b"1".to_vec()));
        db.write_deferred(put(b"d")).unwrap();
        db.sync().unwrap();
        assert_eq!(db.crash().get(b"d").unwrap(), Some(b"1".to_vec()));
        assert_eq!((db.synced_writes(), db.deferred_writes()), (2, 3));
    }

    /// WAL files are recycled (the option survives RocksDB's sanitizing,
    /// which drops it for some recovery modes).
    #[cfg(feature = "rocksdb")]
    #[test]
    fn rocks_recycles_wal_files() {
        assert_eq!(RocksOptions::default().recycle_wal_files, 4);
        let dir = tempfile::tempdir().unwrap();
        let db = RocksBackend::open(dir.path(), RocksOptions::default()).unwrap();
        db.write(put(b"a")).unwrap();
        let log = std::fs::read_to_string(dir.path().join("LOG")).unwrap();
        assert!(log.contains("Options.recycle_log_file_num: 4"), "{log}");
        assert!(
            log.contains("Options.wal_recovery_mode: 2"),
            "point-in-time recovery"
        );
    }

    const CRASH_DIR: &str = "KVDB_RECYCLED_WAL_CRASH_DIR";
    #[cfg(feature = "rocksdb")]
    const CRASH_ACK_PATH: &str = "KVDB_RECYCLED_WAL_CRASH_ACK_PATH";
    /// Keys alive at any time in the crash test.
    const CRASH_WINDOW: u64 = 50;

    #[cfg(feature = "rocksdb")]
    fn crash_options() -> RocksOptions {
        RocksOptions {
            // A new WAL file every few hundred batches.
            write_buffer_size: 256 << 10,
            ..RocksOptions::default()
        }
    }

    fn crash_key(i: u64) -> Vec<u8> {
        [b"k".as_slice(), &i.to_be_bytes()].concat()
    }

    /// The writer of `recycled_wal_recovers_what_was_written_after_a_kill`
    /// (does nothing in a normal test run). Batch `i` sets `cur = i`, adds
    /// key `i` and deletes key `i - CRASH_WINDOW`, then reports `i`.
    #[cfg(feature = "rocksdb")]
    #[test]
    fn recycled_wal_crash_writer() {
        use std::io::Write as _;
        let Some(dir) = std::env::var_os(CRASH_DIR) else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        let db = RocksBackend::open(dir.join("db"), crash_options()).unwrap();
        let mut i = db
            .get(b"cur")
            .unwrap()
            .map_or(0, |v| u64::from_be_bytes(v.try_into().unwrap()));
        let mut acked =
            std::fs::File::create_new(std::env::var_os(CRASH_ACK_PATH).unwrap()).unwrap();
        loop {
            i += 1;
            let mut batch = WriteBatch::new();
            batch.put(b"cur".to_vec(), i.to_be_bytes().to_vec());
            batch.put(crash_key(i), vec![u8::try_from(i % 251).unwrap(); 1024]);
            if i > CRASH_WINDOW {
                batch.delete(crash_key(i - CRASH_WINDOW));
            }
            if i.is_multiple_of(3) {
                db.write_deferred(batch).unwrap();
            } else {
                db.write(batch).unwrap();
                writeln!(acked, "{i}").unwrap();
            }
        }
    }

    /// A process killed while it writes leaves WAL files whose tails hold
    /// records of the files' earlier lives (recycling). Reopening recovers
    /// every acknowledged batch and nothing stale: `cur` is the last batch,
    /// and exactly the last `CRASH_WINDOW` keys exist, with their values.
    #[cfg(feature = "rocksdb")]
    #[test]
    fn recycled_wal_recovers_what_was_written_after_a_kill() {
        let dir = tempfile::tempdir().unwrap();
        let mut last = 0;
        for round in 0..4 {
            // A kill can interrupt writeln!. Keep the next writer from
            // appending to a partial record and count only complete lines.
            let acked_path = dir.path().join(format!("acked-{round}"));
            let acked = || -> u64 {
                std::fs::read_to_string(&acked_path)
                    .unwrap_or_default()
                    .split_inclusive('\n')
                    .filter_map(|line| line.strip_suffix('\n')?.parse().ok())
                    .max()
                    .unwrap_or(0)
            };
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::recycled_wal_crash_writer", "--nocapture"])
                .env(CRASH_DIR, dir.path())
                .env(CRASH_ACK_PATH, &acked_path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            // Enough batches for several WAL files per round.
            let target = last + 1_500;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            while acked() < target {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "writer exited in round {round}"
                );
                assert!(std::time::Instant::now() < deadline, "writer too slow");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            child.kill().unwrap();
            child.wait().unwrap();
            let acknowledged = acked();
            let db = RocksBackend::open(dir.path().join("db"), crash_options()).unwrap();
            let cur = u64::from_be_bytes(db.get(b"cur").unwrap().unwrap().try_into().unwrap());
            assert!(cur >= acknowledged, "round {round}: {cur} < {acknowledged}");
            let keys = collect(db.prefix_range(b"k", false).unwrap());
            let want: Vec<KvPair> = (cur - CRASH_WINDOW + 1..=cur)
                .map(|i| (crash_key(i), vec![u8::try_from(i % 251).unwrap(); 1024]))
                .collect();
            assert_eq!(keys.len(), want.len(), "round {round}, cur {cur}");
            assert!(
                keys == want,
                "round {round}, cur {cur}: stale or missing keys"
            );
            last = cur;
        }
        // The writers' messages are in the archived logs (every open starts
        // a new `LOG`). The option line alone would not show a reuse.
        let reused = std::fs::read_dir(dir.path().join("db"))
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("LOG"))
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .any(|log| log.contains("reusing log"));
        assert!(reused, "no WAL file was reused");
    }

    #[test]
    fn prefix_end_edges() {
        assert_eq!(prefix_end(b"ab"), Some(b"ac".to_vec()));
        assert_eq!(prefix_end(&[1, 0xff]), Some(vec![2]));
        assert_eq!(prefix_end(&[0xff, 0xff]), None);
        assert_eq!(prefix_end(b""), None);
        assert_eq!(Error::new("x").to_string(), "kvdb: x");
    }
}
