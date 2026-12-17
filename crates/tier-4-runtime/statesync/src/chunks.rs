//! The chunk queue (`statesync/chunks.go`): chunks are stored in a
//! temporary directory, handed out to fetchers, returned in order to the
//! applier and can be retried, discarded or rejected by sender.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::snapshots::Snapshot;

/// A chunk received from a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// Snapshot height.
    pub height: u64,
    /// Snapshot format.
    pub format: u32,
    /// Chunk index.
    pub index: u32,
    /// Contents.
    pub chunk: Vec<u8>,
    /// Sender node ID.
    pub sender: String,
}

/// Chunk queue errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkError {
    /// `errDone`: every chunk was returned, or the queue is closed.
    Done,
    /// `errTimeout`.
    Timeout,
    /// The snapshot exceeded the cumulative compressed byte budget.
    BudgetExceeded,
    /// Any other error (Go message).
    Msg(String),
}

impl std::fmt::Display for ChunkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Done => f.write_str("chunk queue has completed"),
            Self::Timeout => f.write_str("timed out waiting for chunk"),
            Self::BudgetExceeded => f.write_str("snapshot exceeds the compressed byte budget"),
            Self::Msg(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for ChunkError {}

/// Outcome of [`ChunkQueue::wait_for`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// The chunk is in the queue.
    Arrived,
    /// The queue was closed or the index is invalid.
    Closed,
    /// The timeout elapsed.
    TimedOut,
    /// The cancel flag was set.
    Canceled,
}

#[derive(Debug)]
struct Inner {
    snapshot: Option<Snapshot>,
    dir: PathBuf,
    files: HashMap<u32, PathBuf>,
    bytes: u64,
    over_budget: bool,
    senders: HashMap<u32, String>,
    to_allocate: BTreeSet<u32>,
    to_return: BTreeSet<u32>,
}

/// `chunkQueue`.
#[derive(Debug)]
pub struct ChunkQueue {
    inner: Mutex<Inner>,
    cond: Condvar,
    chunk_timeout: Duration,
}

/// `chunkTimeout`.
pub const CHUNK_TIMEOUT: Duration = Duration::from_secs(120);

fn make_temp_dir(parent: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(parent)?;
    for _ in 0..100 {
        let p = parent.join(format!("tm-statesync{}", rand::random::<u32>()));
        match std::fs::create_dir(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("could not create a unique temp dir"))
}

impl ChunkQueue {
    /// `newChunkQueue`: `temp_dir` is the parent (Go `os.MkdirTemp`, empty =
    /// the system temp directory).
    pub fn new(snapshot: &Snapshot, temp_dir: &Path) -> Result<Self, ChunkError> {
        let parent = if temp_dir.as_os_str().is_empty() {
            std::env::temp_dir()
        } else {
            temp_dir.to_path_buf()
        };
        let dir = make_temp_dir(&parent).map_err(|e| {
            ChunkError::Msg(format!(
                "unable to create temp dir for state sync chunks: {e}"
            ))
        })?;
        if snapshot.chunks == 0 {
            return Err(ChunkError::Msg("snapshot has no chunks".into()));
        }
        Ok(Self {
            inner: Mutex::new(Inner {
                snapshot: Some(snapshot.clone()),
                dir,
                files: HashMap::new(),
                bytes: 0,
                over_budget: false,
                senders: HashMap::new(),
                to_allocate: (0..snapshot.chunks).collect(),
                to_return: (0..snapshot.chunks).collect(),
            }),
            cond: Condvar::new(),
            chunk_timeout: CHUNK_TIMEOUT,
        })
    }

    /// Overrides `chunkTimeout` (tests).
    #[must_use]
    pub fn with_chunk_timeout(mut self, t: Duration) -> Self {
        self.chunk_timeout = t;
        self
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn budget_exceeded(&self) -> bool {
        self.lock().over_budget
    }

    /// `Add`: false if the chunk is already queued or the queue is closed.
    pub fn add(&self, chunk: &Chunk) -> Result<bool, ChunkError> {
        // A decoded proto3 `bytes` field is empty exactly when Go's is nil
        // (missing chunks carry no contents).
        if chunk.chunk.is_empty() {
            return Err(ChunkError::Msg("cannot add nil chunk".into()));
        }
        let mut q = self.lock();
        let Some(s) = &q.snapshot else {
            return Ok(false);
        };
        if chunk.height != s.height {
            return Err(ChunkError::Msg(format!(
                "invalid chunk height {}, expected {}",
                chunk.height, s.height
            )));
        }
        if chunk.format != s.format {
            return Err(ChunkError::Msg(format!(
                "invalid chunk format {}, expected {}",
                chunk.format, s.format
            )));
        }
        if chunk.index >= s.chunks {
            return Err(ChunkError::Msg(format!(
                "received unexpected chunk {}",
                chunk.index
            )));
        }
        if q.files.contains_key(&chunk.index) {
            return Ok(false);
        }
        let bytes = q.bytes.saturating_add(chunk.chunk.len() as u64);
        if q.over_budget || bytes > ::snapshots::MAX_NETWORK_SNAPSHOT_BYTES {
            q.over_budget = true;
            drop(q);
            self.cond.notify_all();
            return Err(ChunkError::BudgetExceeded);
        }
        let path = q.dir.join(chunk.index.to_string());
        std::fs::write(&path, &chunk.chunk).map_err(|e| {
            ChunkError::Msg(format!(
                "failed to save chunk {} to file {}: {e}",
                chunk.index,
                path.display()
            ))
        })?;
        q.bytes = bytes;
        q.files.insert(chunk.index, path);
        q.senders.insert(chunk.index, chunk.sender.clone());
        drop(q);
        self.cond.notify_all();
        Ok(true)
    }

    /// `Allocate`: the next unallocated chunk index, or `Done`.
    pub fn allocate(&self) -> Result<u32, ChunkError> {
        let mut q = self.lock();
        if q.snapshot.is_none() {
            return Err(ChunkError::Done);
        }
        q.to_allocate.pop_first().ok_or(ChunkError::Done)
    }

    /// `Close`: wakes all waiters and removes the temporary files.
    pub fn close(&self) -> Result<(), ChunkError> {
        let mut q = self.lock();
        if q.snapshot.is_none() {
            return Ok(());
        }
        q.snapshot = None;
        let dir = q.dir.clone();
        drop(q);
        self.cond.notify_all();
        std::fs::remove_dir_all(&dir).map_err(|e| {
            ChunkError::Msg(format!(
                "failed to clean up state sync tempdir {}: {e}",
                dir.display()
            ))
        })
    }

    /// `Discard`: removes a chunk so it is fetched and returned again.
    pub fn discard(&self, index: u32) -> Result<(), ChunkError> {
        Self::discard_locked(&mut self.lock(), index)
    }

    fn discard_locked(q: &mut Inner, index: u32) -> Result<(), ChunkError> {
        if q.snapshot.is_none() {
            return Ok(());
        }
        let Some(path) = q.files.get(&index).cloned() else {
            return Ok(());
        };
        let bytes = std::fs::metadata(&path).map_or(0, |info| info.len());
        std::fs::remove_file(&path)
            .map_err(|e| ChunkError::Msg(format!("failed to remove chunk {index}: {e}")))?;
        q.bytes = q.bytes.saturating_sub(bytes);
        q.files.remove(&index);
        q.to_return.insert(index);
        q.to_allocate.insert(index);
        Ok(())
    }

    /// `DiscardSender`: discards every unreturned chunk from `peer_id`.
    pub fn discard_sender(&self, peer_id: &str) -> Result<(), ChunkError> {
        let mut q = self.lock();
        let indexes: Vec<u32> = q
            .senders
            .iter()
            .filter(|(i, s)| s.as_str() == peer_id && q.to_return.contains(i))
            .map(|(i, _)| *i)
            .collect();
        for index in indexes {
            Self::discard_locked(&mut q, index)?;
            q.senders.remove(&index);
        }
        Ok(())
    }

    /// `GetSender`.
    #[must_use]
    pub fn get_sender(&self, index: u32) -> String {
        self.lock().senders.get(&index).cloned().unwrap_or_default()
    }

    /// `Has`.
    #[must_use]
    pub fn has(&self, index: u32) -> bool {
        self.lock().files.contains_key(&index)
    }

    fn load(q: &Inner, index: u32) -> Result<Option<Chunk>, ChunkError> {
        let Some(path) = q.files.get(&index) else {
            return Ok(None);
        };
        let body = std::fs::read(path)
            .map_err(|e| ChunkError::Msg(format!("failed to load chunk {index}: {e}")))?;
        let s = q.snapshot.as_ref();
        Ok(Some(Chunk {
            height: s.map_or(0, |s| s.height),
            format: s.map_or(0, |s| s.format),
            index,
            chunk: body,
            sender: q.senders.get(&index).cloned().unwrap_or_default(),
        }))
    }

    fn next_up(q: &Inner) -> Result<u32, ChunkError> {
        if q.snapshot.is_none() {
            return Err(ChunkError::Done);
        }
        q.to_return.first().copied().ok_or(ChunkError::Done)
    }

    /// `Next`: the next chunk in order, blocking until it arrives (up to
    /// the chunk timeout).
    pub fn next(&self) -> Result<Chunk, ChunkError> {
        self.next_until(None)
    }

    /// [`ChunkQueue::next`], ending early (`Done`) once `cancel` is set.
    pub fn next_until(&self, cancel: Option<&AtomicBool>) -> Result<Chunk, ChunkError> {
        let mut q = self.lock();
        if q.over_budget {
            return Err(ChunkError::BudgetExceeded);
        }
        let index = Self::next_up(&q)?;
        if let Some(c) = Self::load(&q, index)? {
            q.to_return.remove(&index);
            return Ok(c);
        }
        drop(q);
        match self.wait_for(index, self.chunk_timeout, cancel) {
            Wait::Arrived => {}
            Wait::Closed if self.lock().over_budget => return Err(ChunkError::BudgetExceeded),
            Wait::Closed | Wait::Canceled => return Err(ChunkError::Done),
            Wait::TimedOut => return Err(ChunkError::Timeout),
        }
        let mut q = self.lock();
        let c = Self::load(&q, index)?
            .ok_or_else(|| ChunkError::Msg(format!("chunk {index} disappeared")))?;
        q.to_return.remove(&index);
        Ok(c)
    }

    /// `Retry`: return the chunk again without refetching it.
    pub fn retry(&self, index: u32) {
        let mut queue = self.lock();
        if queue.snapshot.as_ref().is_some_and(|s| index < s.chunks) {
            queue.to_return.insert(index);
        }
    }

    /// `RetryAll`.
    pub fn retry_all(&self) {
        let mut queue = self.lock();
        if let Some(snapshot) = &queue.snapshot {
            queue.to_return = (0..snapshot.chunks).collect();
        }
    }

    /// `Size`: the chunk count, 0 when closed.
    #[must_use]
    pub fn size(&self) -> u32 {
        self.lock().snapshot.as_ref().map_or(0, |s| s.chunks)
    }

    /// `WaitFor`: blocks until chunk `index` is queued, the queue closes,
    /// `timeout` elapses or `cancel` is set.
    pub fn wait_for(&self, index: u32, timeout: Duration, cancel: Option<&AtomicBool>) -> Wait {
        let deadline = Instant::now() + timeout;
        let mut q = self.lock();
        loop {
            if q.over_budget {
                return Wait::Closed;
            }
            match &q.snapshot {
                None => return Wait::Closed,
                Some(s) if index >= s.chunks => return Wait::Closed,
                Some(_) if q.files.contains_key(&index) => return Wait::Arrived,
                Some(_) => {}
            }
            if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                return Wait::Canceled;
            }
            let now = Instant::now();
            if now >= deadline {
                return Wait::TimedOut;
            }
            // wake periodically to observe the cancel flag
            let step = (deadline - now).min(Duration::from_millis(200));
            q = self
                .cond
                .wait_timeout(q, step)
                .map_or_else(|e| e.into_inner().0, |(g, _)| g);
        }
    }

    /// Wakes all waiters (used when fetchers are canceled).
    pub fn notify(&self) {
        self.cond.notify_all();
    }
}

impl Drop for ChunkQueue {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, ChunkQueue) {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let s = Snapshot {
            height: 3,
            format: 1,
            chunks: 5,
            hash: vec![7],
            ..Snapshot::default()
        };
        let q = ChunkQueue::new(&s, dir.path()).unwrap_or_else(|e| panic!("{e}"));
        (dir, q)
    }

    fn chunk(index: u32, sender: &str) -> Chunk {
        Chunk {
            height: 3,
            format: 1,
            index,
            chunk: vec![3, 1, u8::try_from(index).unwrap_or(0)],
            sender: sender.into(),
        }
    }

    /// Ports of Go's `chunks_test.go` (`TestChunkQueue_*`).
    #[test]
    fn add_allocate_next() {
        let (_d, q) = setup();
        assert_eq!(q.add(&chunk(0, "a")), Ok(true));
        assert_eq!(q.add(&chunk(0, "b")), Ok(false));
        assert!(
            q.add(&Chunk {
                height: 9,
                ..chunk(1, "a")
            })
            .is_err()
        );
        assert!(
            q.add(&Chunk {
                format: 9,
                ..chunk(1, "a")
            })
            .is_err()
        );
        assert!(q.add(&chunk(5, "a")).is_err());
        for i in 0..5 {
            assert_eq!(q.allocate(), Ok(i));
        }
        assert_eq!(q.allocate(), Err(ChunkError::Done));
        for i in 1..5 {
            q.add(&chunk(i, "b")).unwrap_or_else(|e| panic!("{e}"));
        }
        for i in 0..5 {
            assert_eq!(q.next().map(|c| c.index), Ok(i));
        }
        assert_eq!(q.next(), Err(ChunkError::Done));
        q.retry(2);
        assert_eq!(q.next().map(|c| c.index), Ok(2));
        q.retry_all();
        assert_eq!(q.next().map(|c| (c.index, c.sender)), Ok((0, "a".into())));
        q.discard(1).unwrap_or_else(|e| panic!("{e}"));
        assert!(!q.has(1));
        assert_eq!(q.allocate(), Ok(1));
        assert_eq!(q.size(), 5);
        q.close().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(q.size(), 0);
        assert_eq!(q.next(), Err(ChunkError::Done));
        assert_eq!(q.add(&chunk(1, "a")), Ok(false));
    }

    #[test]
    fn discard_sender() {
        let (_d, q) = setup();
        for i in 0..5 {
            q.add(&chunk(i, if i % 2 == 0 { "a" } else { "b" }))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        assert_eq!(q.next().map(|c| c.index), Ok(0));
        q.discard_sender("a").unwrap_or_else(|e| panic!("{e}"));
        // chunk 0 was returned already and stays
        assert!(q.has(0));
        assert!(q.has(1));
        assert!(!q.has(2));
        assert!(q.has(3));
        assert!(!q.has(4));
        assert_eq!(q.get_sender(0), "a");
        assert_eq!(q.get_sender(2), "");
    }

    #[test]
    fn next_waits_and_times_out() {
        let (_d, q) = setup();
        let q = std::sync::Arc::new(q.with_chunk_timeout(Duration::from_millis(300)));
        let q2 = std::sync::Arc::clone(&q);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            q2.add(&chunk(0, "a"))
        });
        assert_eq!(q.next().map(|c| c.index), Ok(0));
        assert_eq!(t.join().ok(), Some(Ok(true)));
        assert_eq!(q.next(), Err(ChunkError::Timeout));
        assert_eq!(q.wait_for(9, Duration::from_secs(1), None), Wait::Closed);
        let cancel = AtomicBool::new(true);
        assert_eq!(
            q.wait_for(1, Duration::from_secs(1), Some(&cancel)),
            Wait::Canceled
        );
    }

    fn message(result: Result<bool, ChunkError>) -> String {
        result.unwrap_err().to_string()
    }

    /// A chunk that does not belong to the snapshot being restored is
    /// refused with Go's message and nothing is stored for it.
    #[test]
    fn chunks_that_do_not_belong_to_the_snapshot_are_refused() {
        let (_d, q) = setup();
        let dir = q.lock().dir.clone();
        let cases = [
            (
                Chunk {
                    chunk: Vec::new(),
                    ..chunk(1, "a")
                },
                "cannot add nil chunk",
            ),
            (
                Chunk {
                    height: 9,
                    ..chunk(1, "a")
                },
                "invalid chunk height 9, expected 3",
            ),
            (
                Chunk {
                    format: 9,
                    ..chunk(1, "a")
                },
                "invalid chunk format 9, expected 1",
            ),
            (chunk(5, "a"), "received unexpected chunk 5"),
            (
                Chunk {
                    index: u32::MAX,
                    ..chunk(1, "a")
                },
                "received unexpected chunk 4294967295",
            ),
        ];
        for (bad, want) in cases {
            assert_eq!(message(q.add(&bad)), want);
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        assert!((0..5).all(|i| !q.has(i)));
        assert_eq!(q.lock().bytes, 0);
        // The queue still takes the real chunk.
        assert_eq!(q.add(&chunk(1, "a")), Ok(true));
        assert_eq!(q.get_sender(1), "a");
    }

    /// The compressed byte budget bounds what peers can make the node
    /// store. Once it is exceeded the queue fails for good: the chunk is
    /// not stored, waiters are released, and later chunks are refused.
    #[test]
    fn byte_budget_is_enforced_and_sticky() {
        let (_d, q) = setup();
        let q = std::sync::Arc::new(q);
        assert_eq!(q.add(&chunk(0, "a")), Ok(true));
        assert_eq!(q.lock().bytes, 3);
        assert_eq!(q.next().map(|c| c.index), Ok(0));
        // Exactly at the budget is accepted (chunks are three bytes long).
        q.lock().bytes = ::snapshots::MAX_NETWORK_SNAPSHOT_BYTES - 3;
        assert_eq!(q.add(&chunk(1, "a")), Ok(true));
        assert!(!q.budget_exceeded());
        assert_eq!(q.next().map(|c| c.index), Ok(1));

        // A waiter for the next chunk is released by the failure.
        let waiter = {
            let q = std::sync::Arc::clone(&q);
            std::thread::spawn(move || q.next())
        };
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(q.add(&chunk(3, "b")), Err(ChunkError::BudgetExceeded));
        assert_eq!(waiter.join().unwrap(), Err(ChunkError::BudgetExceeded));
        assert!(q.budget_exceeded());
        assert!(!q.has(3));
        assert_eq!(
            ChunkError::BudgetExceeded.to_string(),
            "snapshot exceeds the compressed byte budget"
        );
        // Sticky: even a chunk that would fit is refused now.
        q.lock().bytes = 0;
        assert_eq!(q.add(&chunk(2, "a")), Err(ChunkError::BudgetExceeded));
        assert_eq!(q.next(), Err(ChunkError::BudgetExceeded));
        assert_eq!(q.wait_for(2, Duration::from_secs(5), None), Wait::Closed);
    }

    /// A discarded chunk gives its bytes back, so a refetch is not
    /// counted twice against the budget.
    #[test]
    fn discarded_chunks_return_their_bytes_to_the_budget() {
        let (_d, q) = setup();
        for i in 0..3 {
            q.add(&chunk(i, "a")).unwrap();
        }
        assert_eq!(q.lock().bytes, 9);
        q.discard(1).unwrap();
        assert_eq!(q.lock().bytes, 6);
        // Discarding a chunk that is not there changes nothing.
        q.discard(1).unwrap();
        q.discard(4).unwrap();
        assert_eq!(q.lock().bytes, 6);
        q.discard_sender("a").unwrap();
        assert_eq!(q.lock().bytes, 0);
        assert!((0..3).all(|i| !q.has(i)));
        // All three are allocated to fetchers again, in order.
        assert_eq!(
            [q.allocate(), q.allocate(), q.allocate()],
            [Ok(0), Ok(1), Ok(2)]
        );
        q.add(&chunk(1, "b")).unwrap();
        assert_eq!(q.lock().bytes, 3);
        assert_eq!(q.get_sender(1), "b");
    }

    /// A snapshot without chunks, or a chunk directory that cannot be
    /// created, fails the queue with the reason.
    #[test]
    fn queue_creation_failures() {
        let dir = tempfile::tempdir().unwrap();
        let empty = Snapshot {
            height: 3,
            format: 1,
            chunks: 0,
            hash: vec![7],
            ..Snapshot::default()
        };
        assert_eq!(
            ChunkQueue::new(&empty, dir.path()).unwrap_err().to_string(),
            "snapshot has no chunks"
        );
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        let one = Snapshot { chunks: 1, ..empty };
        let error = ChunkQueue::new(&one, &file).unwrap_err().to_string();
        assert!(
            error.starts_with("unable to create temp dir for state sync chunks: "),
            "{error}"
        );
    }

    /// Closing removes the chunk files and releases waiters. A closed queue
    /// accepts and returns nothing.
    #[test]
    fn close_removes_files_and_releases_waiters() {
        let (d, q) = setup();
        let q = std::sync::Arc::new(q);
        q.add(&chunk(1, "a")).unwrap();
        let dir = q.lock().dir.clone();
        assert!(dir.join("1").exists());
        let waiter = {
            let q = std::sync::Arc::clone(&q);
            std::thread::spawn(move || q.next())
        };
        std::thread::sleep(Duration::from_millis(50));
        q.close().unwrap();
        assert_eq!(waiter.join().unwrap(), Err(ChunkError::Done));
        assert!(!dir.exists());
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
        // Closing again is fine, and nothing works on the closed queue.
        q.close().unwrap();
        assert_eq!(q.allocate(), Err(ChunkError::Done));
        assert_eq!(q.add(&chunk(2, "a")), Ok(false));
        q.discard(1).unwrap();
        q.discard_sender("a").unwrap();
        q.retry(1);
        q.retry_all();
        assert_eq!(q.next(), Err(ChunkError::Done));
        assert_eq!(q.wait_for(1, Duration::from_secs(5), None), Wait::Closed);
        assert_eq!(ChunkError::Done.to_string(), "chunk queue has completed");
    }

    /// Chunk files that vanish or cannot be removed are errors, not panics
    /// and not silent success.
    #[test]
    fn lost_chunk_files_are_reported() {
        let (_d, q) = setup();
        q.add(&chunk(0, "a")).unwrap();
        q.add(&chunk(1, "a")).unwrap();
        let dir = q.lock().dir.clone();
        std::fs::remove_file(dir.join("0")).unwrap();
        let error = q.next().unwrap_err().to_string();
        assert!(error.starts_with("failed to load chunk 0: "), "{error}");
        let error = q.discard(0).unwrap_err().to_string();
        assert!(error.starts_with("failed to remove chunk 0: "), "{error}");
        let error = q.discard_sender("a").unwrap_err().to_string();
        assert!(error.starts_with("failed to remove chunk "), "{error}");
        // The directory is gone when the queue closes.
        std::fs::remove_dir_all(&dir).unwrap();
        let error = q.close().unwrap_err().to_string();
        assert!(
            error.starts_with("failed to clean up state sync tempdir "),
            "{error}"
        );
        assert_eq!(q.size(), 0);
    }

    /// A retry returns a chunk again without a refetch; an index outside
    /// the snapshot is ignored.
    #[test]
    fn retry_ignores_indexes_outside_the_snapshot() {
        let (_d, q) = setup();
        let q = q.with_chunk_timeout(Duration::from_millis(100));
        for i in 0..5 {
            q.add(&chunk(i, "a")).unwrap();
        }
        for i in 0..5 {
            assert_eq!(q.next().map(|c| c.index), Ok(i));
        }
        q.retry(5);
        q.retry(u32::MAX);
        assert!(q.lock().to_return.is_empty());
        assert_eq!(q.next(), Err(ChunkError::Done));
        q.retry(4);
        assert_eq!(q.next().map(|c| (c.index, c.chunk)), Ok((4, vec![3, 1, 4])));
        assert_eq!(
            ChunkError::Timeout.to_string(),
            "timed out waiting for chunk"
        );
    }
}
