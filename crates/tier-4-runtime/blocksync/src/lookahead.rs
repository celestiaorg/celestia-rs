//! Look-ahead verification: while the executor applies block `h`, a worker
//! thread does the work on block `h + 1` that needs no application state.
//!
//! That work is the part set and `BlockID`, `VerifyCommit` with the
//! validator set the executor is expected to use, and the committed data
//! check. The data check runs on a thread of its own beside the other two,
//! and its result is kept only for a block whose commit verified. The executor then takes the
//! results instead of computing them, under these rules:
//!
//! - A [`Prepared`] is bound to the pool's block by identity (the `Arc`
//!   it was computed from, which it keeps alive). The executor only gets
//!   it for exactly that `Arc`; a block the pool dropped and received
//!   again, from any peer, is a new `Arc` and is verified from scratch.
//! - The commit result is additionally bound to the block that carried the
//!   commit (again by `Arc`) and to the validator set it was checked with.
//!   The executor uses it only if its own state holds a set that makes
//!   `VerifyCommit` compute the same thing ([`same_for_verify_commit`]);
//!   otherwise it verifies the commit itself.
//! - Nothing here decides anything: the executor still runs the checks in
//!   the serial order and takes a precomputed result only at the point
//!   where it would have computed it.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ctypes::{Block, BlockId, PartSet, ValidatorSet};

use crate::reactor::CommittedDataCheck;

/// The part set of `block` and, when that worked, its `BlockID` (which
/// fills the block's header hashes like Go's `Block.Hash`).
pub(crate) fn part_set_and_id(block: &mut Block) -> (Result<PartSet, String>, Option<BlockId>) {
    match block.make_part_set(ctypes::BLOCK_PART_SIZE_BYTES) {
        Ok(parts) => {
            let id = BlockId {
                hash: block.hash().unwrap_or_default(),
                part_set_header: parts.header(),
            };
            (Ok(parts), Some(id))
        }
        Err(e) => (Err(e.to_string()), None),
    }
}

/// Whether `VerifyCommit` computes the same result (and error) with `a`
/// as with `b`: it reads the validators, the total power, the proposer's
/// key type and whether all keys have one type.
pub(crate) fn same_for_verify_commit(a: &ValidatorSet, b: &ValidatorSet) -> bool {
    a.validators == b.validators
        && a.total_voting_power() == b.total_voting_power()
        && a.all_keys_have_same_type() == b.all_keys_have_same_type()
        && a.peek_proposer() == b.peek_proposer()
}

/// One block to prepare.
pub(crate) struct Job {
    /// The block.
    pub(crate) first: Arc<Block>,
    /// Its successor, whose `LastCommit` commits `first` (when the pool
    /// has it).
    pub(crate) second: Option<Arc<Block>>,
    /// Chain ID of the commit's sign bytes.
    pub(crate) chain_id: String,
    /// The validator set expected to verify `first`.
    pub(crate) vals: ValidatorSet,
    /// The committed data check to run (`None`: data is not verified).
    pub(crate) data_check: Option<Arc<dyn CommittedDataCheck>>,
}

/// A `VerifyCommit` result and what it was computed from.
pub(crate) struct CommitCheck {
    second: Arc<Block>,
    vals: ValidatorSet,
    result: Result<(), String>,
}

impl CommitCheck {
    /// The result, if it is the one `VerifyCommit` gives for the commit in
    /// `second` and the validator set `vals`.
    pub(crate) fn result_for(
        self,
        second: &Arc<Block>,
        vals: &ValidatorSet,
    ) -> Option<Result<(), String>> {
        (Arc::ptr_eq(&self.second, second) && same_for_verify_commit(&self.vals, vals))
            .then_some(self.result)
    }
}

/// What [`CommittedDataCheck::check`] returned (`None`: ask the app).
pub(crate) struct DataVerdict(pub(crate) Option<Result<(), String>>);

/// What the look-ahead stage computed for one block.
pub(crate) struct Prepared {
    /// The pool's block this was computed from.
    source: Arc<Block>,
    /// The working copy: `source` after the part set, the hash and (when
    /// the data check ran) `ValidateBasic`, which is where the serial code
    /// has its copy at the same point.
    pub(crate) block: Block,
    /// `MakePartSet` (the error text on failure).
    pub(crate) parts: Result<PartSet, String>,
    /// The `BlockID` (`Some` when `parts` is `Ok`).
    pub(crate) id: Option<BlockId>,
    /// `VerifyCommit`, when the successor was there.
    pub(crate) commit: Option<CommitCheck>,
    /// The committed data check, when it ran.
    pub(crate) data: Option<DataVerdict>,
    /// Time the preparation took.
    pub(crate) spent: Duration,
}

/// Prepares one block (runs on the worker thread).
pub(crate) fn prepare(job: Job) -> Prepared {
    let start = Instant::now();
    // The data check is the longest step and depends on the block alone
    // (see `CommittedDataCheck`), so it runs on its own thread beside the
    // part set and `VerifyCommit`. Its result is used only where the
    // serial order runs it: for a block whose commit verified.
    let (block, parts, id, commit, data) = std::thread::scope(|scope| {
        let mut early = match (&job.second, job.data_check.as_deref()) {
            (Some(_), Some(check)) => {
                let first = &*job.first;
                std::thread::Builder::new()
                    .name("blocksync-data".into())
                    .spawn_scoped(scope, move || check.check(first))
                    .ok()
            }
            _ => None,
        };
        let mut block = (*job.first).clone();
        let (parts, id) = part_set_and_id(&mut block);
        let mut commit = None;
        let mut data = None;
        if let (Some(id), Some(second)) = (&id, job.second.clone()) {
            let seen = second.last_commit.clone().unwrap_or_default();
            let result =
                ctypes::verify_commit(&job.chain_id, &job.vals, id, block.header.height, &seen)
                    .map_err(|e| e.to_string());
            // `ValidateBasic` is the part of `ValidateBlock` that touches
            // the block (it memoizes the data hash); the executor runs it
            // again with the same outcome.
            if result.is_ok()
                && let Some(check) = &job.data_check
                && block.validate_basic().is_ok()
            {
                data = Some(DataVerdict(match early.take() {
                    // A panic in the check surfaces here, where the serial
                    // order would have run it.
                    Some(h) => h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
                    None => check.check(&block),
                }));
            }
            commit = Some(CommitCheck {
                second,
                vals: job.vals.clone(),
                result,
            });
        }
        // A check whose result is not used is waited for and dropped, a
        // panic included (the scope would raise it otherwise).
        if let Some(h) = early {
            let _ = h.join();
        }
        (block, parts, id, commit, data)
    });
    Prepared {
        source: job.first,
        block,
        parts,
        id,
        commit,
        data,
        spent: start.elapsed(),
    }
}

enum Stage {
    Idle,
    Queued(Job),
    /// The worker is preparing this block.
    Running(Arc<Block>),
    Done(Box<Prepared>),
}

struct Inner {
    stage: Stage,
    /// A worker is serving the slot.
    active: bool,
}

/// A one-block slot between the executor (offers the next block, takes
/// the result) and the worker thread.
pub(crate) struct Lookahead {
    inner: Mutex<Inner>,
    changed: Condvar,
}

impl Default for Lookahead {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                stage: Stage::Idle,
                active: false,
            }),
            changed: Condvar::new(),
        }
    }
}

impl Lookahead {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks the worker to prepare `first` (with the commit in `second`),
    /// unless that is already queued, running or done. Anything held for
    /// another block is dropped. Without a worker this does nothing.
    pub(crate) fn offer(
        &self,
        first: &Arc<Block>,
        second: Option<&Arc<Block>>,
        job: impl FnOnce() -> Job,
    ) {
        let mut g = self.lock();
        if !g.active {
            return;
        }
        let held = match &g.stage {
            Stage::Idle => false,
            // a queued job is replaced when the successor arrived since
            Stage::Queued(j) => {
                Arc::ptr_eq(&j.first, first)
                    && match (&j.second, second) {
                        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                        (None, None) => true,
                        _ => false,
                    }
            }
            Stage::Running(src) => Arc::ptr_eq(src, first),
            Stage::Done(p) => Arc::ptr_eq(&p.source, first),
        };
        if !held {
            g.stage = Stage::Queued(job());
            drop(g);
            self.changed.notify_all();
        }
    }

    /// The preparation of exactly this block, waiting for it when the
    /// worker is on it. `None` when the worker did not get to it (the
    /// queued job is then withdrawn) or holds another block (left as it
    /// is): the caller does the work itself.
    pub(crate) fn take(&self, first: &Arc<Block>) -> Option<Prepared> {
        let mut g = self.lock();
        loop {
            let (mine, running) = match &g.stage {
                Stage::Idle => return None,
                Stage::Queued(j) => (Arc::ptr_eq(&j.first, first), false),
                Stage::Running(src) => (Arc::ptr_eq(src, first), true),
                Stage::Done(p) => (Arc::ptr_eq(&p.source, first), false),
            };
            if !mine {
                return None;
            }
            if !running {
                return match std::mem::replace(&mut g.stage, Stage::Idle) {
                    Stage::Done(p) => Some(*p),
                    _ => None,
                };
            }
            g = self.changed.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The worker loop of a slot that was [`Self::open`]ed; returns after
    /// [`Self::stop`].
    pub(crate) fn run(&self) {
        self.run_with(prepare);
    }

    fn run_with(&self, prepare: impl Fn(Job) -> Prepared) {
        let mut g = self.lock();
        loop {
            while g.active && !matches!(g.stage, Stage::Queued(_)) {
                g = self.changed.wait(g).unwrap_or_else(PoisonError::into_inner);
            }
            if !g.active {
                return;
            }
            let Stage::Queued(job) = std::mem::replace(&mut g.stage, Stage::Idle) else {
                continue;
            };
            let src = Arc::clone(&job.first);
            g.stage = Stage::Running(Arc::clone(&src));
            drop(g);
            // A panic on a peer's block must not take the node down from
            // here: without a result the executor does the work itself.
            let res = catch_unwind(AssertUnwindSafe(|| prepare(job)));
            g = self.lock();
            // the executor may have moved on to another block meanwhile
            if matches!(&g.stage, Stage::Running(s) if Arc::ptr_eq(s, &src)) {
                g.stage = if !g.active {
                    // stopped: nobody takes the result any more
                    Stage::Idle
                } else if let Ok(p) = res {
                    Stage::Done(Box::new(p))
                } else {
                    tracing::error!(
                        height = src.header.height,
                        "look-ahead verification panicked; the executor verifies this block"
                    );
                    Stage::Idle
                };
            }
            self.changed.notify_all();
        }
    }

    /// Ends [`Self::run`] and drops what the slot holds.
    pub(crate) fn stop(&self) {
        let mut g = self.lock();
        g.active = false;
        if !matches!(g.stage, Stage::Running(_)) {
            g.stage = Stage::Idle;
        }
        drop(g);
        self.changed.notify_all();
    }

    /// Opens the slot for a worker. Called before the worker thread is
    /// spawned, so that a [`Self::stop`] that comes before the thread runs
    /// still ends it.
    pub(crate) fn open(&self) {
        self.lock().active = true;
    }

    /// Whether the slot holds no block and no worker serves it.
    pub(crate) fn is_idle(&self) -> bool {
        let g = self.lock();
        !g.active && matches!(g.stage, Stage::Idle)
    }
}

#[cfg(test)]
mod tests {
    use ctypes::{PubKey, Validator};

    use super::*;

    fn block(height: i64, tx: &[u8]) -> Arc<Block> {
        let mut b = Block::default();
        b.header.height = height;
        b.data.txs.push(ctypes::Tx(tx.to_vec()));
        b.last_commit = Some(ctypes::Commit::default());
        Arc::new(b)
    }

    fn vals(powers: &[i64]) -> ValidatorSet {
        let vs: Vec<Validator> = powers
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let seed = [u8::try_from(i).unwrap() + 1; 32];
                let sk = crypto::ed25519::private_key_from_seed(&seed);
                let pk = crypto::ed25519::public_key_from_private_key(&sk).unwrap();
                Validator::new(PubKey::Ed25519(pk), *p)
            })
            .collect();
        ValidatorSet::new(&vs).unwrap()
    }

    fn job(first: &Arc<Block>, second: Option<&Arc<Block>>) -> Job {
        Job {
            first: Arc::clone(first),
            second: second.cloned(),
            chain_id: "c".into(),
            vals: vals(&[10, 10]),
            data_check: None,
        }
    }

    struct Stop<'a>(&'a Lookahead);

    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.stop();
        }
    }

    /// A slot with a running worker thread.
    fn with_worker(test: impl FnOnce(&Lookahead)) {
        let slot = Lookahead::default();
        slot.open();
        std::thread::scope(|s| {
            // preparing a block at height 13 panics
            s.spawn(|| {
                slot.run_with(|job| {
                    assert_ne!(job.first.header.height, 13, "unlucky block");
                    prepare(job)
                });
            });
            // also when the test fails, or the scope never ends
            let _stop = Stop(&slot);
            test(&slot);
        });
    }

    /// Waits until the worker finished the offered block.
    fn wait_done(slot: &Lookahead) {
        while !matches!(slot.lock().stage, Stage::Done(_)) {
            std::thread::yield_now();
        }
    }

    #[test]
    fn prepared_block_is_handed_out_for_the_same_block_only() {
        with_worker(|slot| {
            let a = block(5, b"tx");
            let next = block(6, b"tx");
            slot.offer(&a, Some(&next), || job(&a, Some(&next)));
            wait_done(slot);
            let p = slot.take(&a).expect("prepared");
            assert_eq!(p.block.header.height, 5);
            assert!(p.parts.is_ok());
            assert_eq!(
                p.id.unwrap().part_set_header,
                a.make_part_set(ctypes::BLOCK_PART_SIZE_BYTES)
                    .unwrap()
                    .header()
            );
            assert!(p.commit.is_some());
            // taken once
            assert!(slot.take(&a).is_none());
        });
    }

    #[test]
    fn block_received_again_is_not_served_from_the_cache() {
        // The pool dropped block 5 (its peer was removed) and got it again:
        // another `Arc`, here even with the same bytes. The result computed
        // for the first one must not be used for it.
        with_worker(|slot| {
            let a = block(5, b"tx");
            let again = block(5, b"tx");
            let other = block(5, b"other tx");
            assert_eq!(*a, *again);
            slot.offer(&a, None, || job(&a, None));
            wait_done(slot);
            assert!(slot.take(&again).is_none());
            assert!(slot.take(&other).is_none());
            // offering the new block drops the result for the old one
            slot.offer(&again, None, || job(&again, None));
            assert!(slot.take(&a).is_none());
            wait_done(slot);
            assert!(slot.take(&a).is_none());
            assert!(slot.take(&again).is_some());
        });
    }

    #[test]
    fn offering_another_block_replaces_what_the_slot_holds() {
        with_worker(|slot| {
            let a = block(5, b"a");
            let b = block(5, b"b");
            slot.offer(&a, None, || job(&a, None));
            wait_done(slot);
            slot.offer(&b, None, || job(&b, None));
            wait_done(slot);
            // offering the block again changes nothing
            slot.offer(&b, None, || unreachable!("already prepared"));
            let p = slot.take(&b).expect("prepared");
            assert_eq!(p.block, {
                let mut x = (*b).clone();
                x.hash();
                x
            });
            // asking for another block leaves what the slot holds
            slot.offer(&a, None, || job(&a, None));
            wait_done(slot);
            assert!(slot.take(&b).is_none());
            assert!(slot.take(&a).is_some());
        });
    }

    #[test]
    fn worker_that_starts_after_the_stop_returns() {
        // `run_sync` can end before its look-ahead thread ran at all.
        let slot = Lookahead::default();
        slot.open();
        slot.stop();
        std::thread::scope(|s| {
            let worker = s.spawn(|| slot.run());
            let deadline = Instant::now() + Duration::from_secs(10);
            while !worker.is_finished() {
                if Instant::now() > deadline {
                    // let the scope end, then fail
                    slot.lock().active = false;
                    slot.changed.notify_all();
                    panic!("the worker waits although the slot was stopped");
                }
                std::thread::yield_now();
            }
        });
    }

    #[test]
    fn nothing_is_kept_when_the_slot_is_stopped_during_a_preparation() {
        let slot = Lookahead::default();
        slot.open();
        let (started, release) = (std::sync::Barrier::new(2), std::sync::Barrier::new(2));
        let a = block(5, b"a");
        std::thread::scope(|s| {
            s.spawn(|| {
                slot.run_with(|job| {
                    started.wait();
                    release.wait();
                    prepare(job)
                });
            });
            slot.offer(&a, None, || job(&a, None));
            started.wait();
            slot.stop();
            release.wait();
        });
        assert!(slot.is_idle());
        // the block is not kept alive by the slot
        assert_eq!(Arc::strong_count(&a), 1);
    }

    #[test]
    fn offers_are_ignored_without_a_worker() {
        let slot = Lookahead::default();
        let a = block(5, b"a");
        slot.offer(&a, None, || unreachable!("no worker"));
        assert!(slot.take(&a).is_none());
    }

    #[test]
    fn commit_result_is_bound_to_the_successor_and_the_validator_set() {
        let a = block(5, b"tx");
        let next = block(6, b"tx");
        let prepared = |set: ValidatorSet| {
            prepare(Job {
                vals: set,
                ..job(&a, Some(&next))
            })
        };
        let set = vals(&[10, 10]);
        // the same set, and the copy the next state holds
        for same in [set.clone(), set.copy()] {
            let c = prepared(set.clone()).commit.unwrap();
            assert!(c.result_for(&next, &same).is_some());
        }
        // another successor (even with equal bytes) carried another commit
        let c = prepared(set.clone()).commit.unwrap();
        assert!(c.result_for(&block(6, b"tx"), &set).is_none());
        // another validator set
        for other in [vals(&[10, 11]), vals(&[10]), vals(&[10, 10, 10])] {
            let c = prepared(set.clone()).commit.unwrap();
            assert!(c.result_for(&next, &other).is_none());
        }
        let mut moved = set.clone();
        moved.increment_proposer_priority(1).unwrap();
        let c = prepared(set.clone()).commit.unwrap();
        assert_eq!(
            c.result_for(&next, &moved).is_some(),
            same_for_verify_commit(&set, &moved)
        );
    }

    #[test]
    fn no_commit_result_without_the_successor() {
        let a = block(5, b"tx");
        let p = prepare(job(&a, None));
        assert!(p.commit.is_none());
        assert!(p.data.is_none());
        assert!(p.parts.is_ok());
    }

    #[derive(Debug)]
    struct Panics;

    impl CommittedDataCheck for Panics {
        fn check(&self, _: &Block) -> Option<Result<(), String>> {
            panic!("data check panicked")
        }
    }

    #[test]
    fn data_check_runs_only_after_the_commit_verified() {
        // The commit of this block does not verify (it is empty), so the
        // data check, which would panic, is not reached.
        let a = block(5, b"tx");
        let next = block(6, b"tx");
        let p = prepare(Job {
            data_check: Some(Arc::new(Panics)),
            ..job(&a, Some(&next))
        });
        assert!(p.commit.unwrap().result.is_err());
        assert!(p.data.is_none());
    }

    /// Records the thread each check ran on.
    #[derive(Debug, Default)]
    struct Records(std::sync::Mutex<Vec<Option<String>>>);

    impl CommittedDataCheck for Records {
        fn check(&self, _: &Block) -> Option<Result<(), String>> {
            let name = std::thread::current().name().map(str::to_owned);
            self.0.lock().unwrap().push(name);
            Some(Ok(()))
        }
    }

    #[test]
    fn data_check_runs_beside_the_part_set_and_commit_check() {
        // The check starts on its own thread before the commit is checked;
        // the commit here does not verify, so its result is dropped.
        let a = block(5, b"tx");
        let next = block(6, b"tx");
        let check = Arc::new(Records::default());
        let p = prepare(Job {
            data_check: Some(Arc::clone(&check) as Arc<dyn CommittedDataCheck>),
            ..job(&a, Some(&next))
        });
        assert!(p.commit.unwrap().result.is_err());
        assert!(p.data.is_none());
        assert_eq!(
            *check.0.lock().unwrap(),
            vec![Some("blocksync-data".to_owned())]
        );
        // without a successor there is no commit to check: no data check
        let p = prepare(Job {
            data_check: Some(Arc::clone(&check) as Arc<dyn CommittedDataCheck>),
            ..job(&a, None)
        });
        assert!(p.data.is_none());
        assert_eq!(check.0.lock().unwrap().len(), 1);
    }

    #[test]
    fn worker_survives_a_panicking_preparation() {
        with_worker(|slot| {
            let a = block(13, b"a");
            slot.offer(&a, None, || job(&a, None));
            // nothing was prepared: the executor verifies the block itself
            while !matches!(slot.lock().stage, Stage::Idle) {
                std::thread::yield_now();
            }
            assert!(slot.take(&a).is_none());
            // the worker still serves the slot afterwards
            let b = block(6, b"b");
            slot.offer(&b, None, || job(&b, None));
            wait_done(slot);
            assert!(slot.take(&b).is_some());
        });
    }
}
