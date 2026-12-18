//! The block writer: saves a verified block on its own thread while the
//! executor runs FinalizeBlock of the same block.
//!
//! Crash safety rests on one rule, enforced by the reactor: the executor
//! waits for the save of block `H` in `apply_verified_block_with`'s hook,
//! which runs after FinalizeBlock and before anything of height `H` is
//! persisted (tx info, FinalizeBlock response, app Commit, state). So the
//! stores only ever pass through the states the serial order passes
//! through (`state <= store <= state + 1`, `app <= store`), which are the
//! ones the handshake recovers from.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use ctypes::{Block, Commit, ExtendedCommit, PartSet};
use nodestore::BlockStore;

/// The commit saved with a block as its seen commit.
pub(crate) enum Seen {
    /// The successor's `LastCommit`.
    Commit(Commit),
    /// The extended commit (vote extensions enabled).
    Extended(ExtendedCommit),
}

/// `SaveBlock` / `SaveBlockWithExtendedCommit`.
pub(crate) fn save(
    store: &BlockStore,
    block: &mut Block,
    parts: &PartSet,
    seen: &Seen,
) -> Result<(), String> {
    match seen {
        Seen::Commit(c) => store.save_block(block, parts, c),
        Seen::Extended(ec) => store.save_block_with_extended_commit(block, parts, ec),
    }
    .map_err(|e| e.to_string())
}

/// One block to save.
pub(crate) struct Job {
    /// A copy of the verified block.
    pub(crate) block: Block,
    /// Its parts.
    pub(crate) parts: PartSet,
    /// Its seen commit.
    pub(crate) seen: Seen,
}

type Outcome = (Result<(), String>, Duration);
/// A job and where its outcome goes.
pub(crate) type Request = (Job, SyncSender<Outcome>);

/// Jobs queued for the writer at once. The executor waits for the save of
/// block `H` before it submits `H + 1` (see the module docs), so one job
/// is queued or in flight at a time; a second slot keeps `submit` from
/// waiting while the writer reports the previous outcome.
const JOB_QUEUE_MAX_COUNT: usize = 2;

/// A save in progress.
pub(crate) struct Pending(Receiver<Outcome>);

impl Pending {
    /// Waits for the save: its result and the time it took.
    pub(crate) fn wait(self) -> Outcome {
        self.0
            .recv()
            .unwrap_or_else(|_| (Err("the block writer stopped".to_owned()), Duration::ZERO))
    }
}

/// Handle to the writer thread (absent outside a running sync).
#[derive(Default)]
pub(crate) struct Saver {
    jobs: Mutex<Option<SyncSender<Request>>>,
}

impl Saver {
    /// Opens the queue; the returned receiver is for [`run`].
    pub(crate) fn open(&self) -> Receiver<Request> {
        let (tx, rx) = sync_channel(JOB_QUEUE_MAX_COUNT);
        *self.jobs.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
        rx
    }

    /// Closes the queue: [`run`] returns after the save it is on.
    pub(crate) fn close(&self) {
        *self.jobs.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Whether a writer takes jobs.
    pub(crate) fn is_open(&self) -> bool {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Hands a block to the writer. Without a writer the job comes back.
    pub(crate) fn submit(&self, job: Job) -> Result<Pending, Box<Job>> {
        // One outcome per job.
        let (done, result) = sync_channel(1);
        let g = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        match g.as_ref() {
            Some(tx) => tx
                .send((job, done))
                .map(|()| Pending(result))
                .map_err(|e| Box::new(e.0.0)),
            None => Err(Box::new(job)),
        }
    }
}

/// The writer loop: saves each job and reports its result.
pub(crate) fn run(store: &BlockStore, jobs: &Receiver<Request>) {
    for (mut job, done) in jobs {
        let start = Instant::now();
        let res = catch_unwind(AssertUnwindSafe(|| {
            save(store, &mut job.block, &job.parts, &job.seen)
        }))
        .unwrap_or_else(|_| Err("the block save panicked".to_owned()));
        let _ = done.send((res, start.elapsed()));
    }
}
