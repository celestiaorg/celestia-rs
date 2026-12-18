//! Property tests for the key/value backends.
//!
//! Every backend runs the same writes and reads next to a `BTreeMap`
//! model. The fault and power-loss backends are checked against what they
//! say a failed write or a crash leaves behind.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use kvdb::{
    BackendKind, DbOptions, FaultyBackend, KvBackend, MemBackend, Op, PowerLossBackend,
    RedbBackend, RedbOptions, WriteBatch, open_backend, prefix_end,
};
use proptest::prelude::*;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// Short keys over a few bytes, so that keys, prefixes and bounds meet;
/// 0x00 and 0xff are among them, and the empty key.
fn key() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(
        prop_oneof![Just(0u8), Just(1), Just(2), Just(0xfe), Just(0xff)],
        0..=3,
    )
}

fn value() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..6)
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (key(), value()).prop_map(|(k, v)| Op::Put(k, v)),
        1 => key().prop_map(Op::Delete),
    ]
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    proptest::collection::vec(op(), 0..8)
}

fn batch(ops: &[Op]) -> WriteBatch {
    let mut batch = WriteBatch::new();
    for op in ops {
        match op {
            Op::Put(key, value) => batch.put(key.clone(), value.clone()),
            Op::Delete(key) => batch.delete(key.clone()),
        }
    }
    batch
}

fn apply(model: &mut Model, ops: &[Op]) {
    for op in ops {
        match op {
            Op::Put(key, value) => {
                model.insert(key.clone(), value.clone());
            }
            Op::Delete(key) => {
                model.remove(key);
            }
        }
    }
}

fn content(backend: &dyn KvBackend) -> Model {
    backend
        .range(None, None, false)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Deletes every key.
fn wipe(backend: &dyn KvBackend) {
    let mut batch = WriteBatch::new();
    for key in content(backend).into_keys() {
        batch.delete(key);
    }
    backend.write(batch).unwrap();
}

#[derive(Debug, Clone)]
enum Step {
    /// Two lists of ops written as one batch; deferred or not.
    Write(Vec<Op>, Vec<Op>, bool),
    Get(Vec<u8>),
    Range(Option<Vec<u8>>, Option<Vec<u8>>, bool),
    Prefix(Vec<u8>, bool),
    Sync,
    /// Close a persistent backend and open it again.
    Reopen,
}

fn step() -> impl Strategy<Value = Step> {
    let bound = || proptest::option::weighted(0.7, key());
    prop_oneof![
        16 => (ops(), ops(), any::<bool>()).prop_map(|(a, b, deferred)| Step::Write(a, b, deferred)),
        8 => key().prop_map(Step::Get),
        16 => (bound(), bound(), any::<bool>()).prop_map(|(start, end, reverse)| Step::Range(start, end, reverse)),
        8 => (key(), any::<bool>()).prop_map(|(prefix, reverse)| Step::Prefix(prefix, reverse)),
        2 => Just(Step::Sync),
        1 => Just(Step::Reopen),
    ]
}

/// One database name for each kind: a directory holds database `name` of
/// one backend only.
fn db_name(backend: BackendKind) -> String {
    format!("db-{backend}")
}

fn db_options(backend: BackendKind) -> DbOptions {
    DbOptions {
        backend,
        cache_size: 1 << 20,
        sync_writes: false,
    }
}

/// Runs `step` on one backend and compares what it reads with `model`
/// (the content after the step).
fn check(
    name: &str,
    backend: &dyn KvBackend,
    step: &Step,
    model: &Model,
) -> Result<(), TestCaseError> {
    match step {
        Step::Write(first, second, deferred) => {
            let mut both = batch(first);
            both.extend(batch(second));
            prop_assert_eq!(both.len(), first.len() + second.len());
            prop_assert_eq!(both.ops(), [first.clone(), second.clone()].concat());
            if *deferred {
                backend.write_deferred(both).unwrap();
            } else {
                backend.write(both).unwrap();
            }
        }
        Step::Get(key) => {
            prop_assert_eq!(
                backend.get(key).unwrap(),
                model.get(key).cloned(),
                "{}",
                name
            );
        }
        Step::Range(start, end, reverse) => {
            let mut expected: Vec<(Vec<u8>, Vec<u8>)> = model
                .iter()
                .filter(|(key, _)| start.as_ref().is_none_or(|s| *key >= s))
                .filter(|(key, _)| end.as_ref().is_none_or(|e| *key < e))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if *reverse {
                expected.reverse();
            }
            let got: Vec<(Vec<u8>, Vec<u8>)> = backend
                .range(start.as_deref(), end.as_deref(), *reverse)
                .unwrap()
                .map(Result::unwrap)
                .collect();
            prop_assert_eq!(got, expected, "{}: {:?}..{:?}", name, start, end);
        }
        Step::Prefix(prefix, reverse) => {
            let mut expected: Vec<(Vec<u8>, Vec<u8>)> = model
                .iter()
                .filter(|(key, _)| key.starts_with(prefix))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            if *reverse {
                expected.reverse();
            }
            let got: Vec<(Vec<u8>, Vec<u8>)> = backend
                .prefix_range(prefix, *reverse)
                .unwrap()
                .map(Result::unwrap)
                .collect();
            prop_assert_eq!(got, expected, "{}: prefix {:?}", name, prefix);
        }
        Step::Sync => {
            backend.sync().unwrap();
            backend.flush().unwrap();
        }
        Step::Reopen => {
            prop_assert_eq!(&content(backend), model, "{} after reopen", name);
        }
    }
    Ok(())
}

/// Every backend is an ordered map: a batch applies its operations in
/// order (a later operation on a key wins), a read gives the last
/// value, and a range gives the keys from `start` (included) to `end`
/// (excluded) in key order or in reverse, nothing when `start >= end`.
/// A prefix scan gives the keys that start with the prefix. A
/// persistent backend holds the same content after it is opened again.
///
/// The databases are opened once and emptied before each case: opening
/// and closing a database file costs about 0.1 s.
#[test]
fn every_backend_is_an_ordered_map() {
    let dir = tempfile::tempdir().unwrap();
    let mut all: Vec<(String, Option<BackendKind>, Arc<dyn KvBackend>)> = vec![
        ("memory".to_owned(), None, Arc::new(MemBackend::new())),
        (
            "faulty".to_owned(),
            None,
            Arc::new(FaultyBackend::new(Arc::new(MemBackend::new()))),
        ),
        (
            "power loss".to_owned(),
            None,
            Arc::new(PowerLossBackend::new()),
        ),
    ];
    for kind in BackendKind::ALL {
        let backend = open_backend(dir.path(), &db_name(*kind), &db_options(*kind)).unwrap();
        all.push((kind.to_string(), Some(*kind), backend));
    }
    let backends = RefCell::new(all);
    proptest!(ProptestConfig::with_cases(32), |(steps in proptest::collection::vec(step(), 1..40))| {
        for (_, _, backend) in backends.borrow().iter() {
            wipe(backend.as_ref());
        }
        let mut model = Model::new();
        for step in &steps {
            match step {
                Step::Write(first, second, _) => {
                    apply(&mut model, first);
                    apply(&mut model, second);
                }
                Step::Reopen => {
                    for (_, kind, backend) in backends.borrow_mut().iter_mut() {
                        if let Some(kind) = kind {
                            // Close the database before it is opened again.
                            *backend = Arc::new(MemBackend::new());
                            *backend = open_backend(dir.path(), &db_name(*kind), &db_options(*kind)).unwrap();
                        }
                    }
                }
                _ => {}
            }
            for (name, _, backend) in backends.borrow().iter() {
                check(name, backend.as_ref(), step, &model)?;
            }
        }
        for (name, _, backend) in backends.borrow().iter() {
            prop_assert_eq!(&content(backend.as_ref()), &model, "{}", name);
        }
    });
}

/// A redb write transaction that is dropped before its commit leaves
/// no trace, in this handle and after a reopen; committed batches
/// stay, and each is counted once.
#[test]
fn an_aborted_redb_write_leaves_no_trace() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.redb");
    let options = RedbOptions {
        cache_size: 1 << 20,
        sync_writes: false,
        compact_on_open: false,
    };
    let db = RefCell::new(Some(RedbBackend::open(&path, options).unwrap()));
    proptest!(ProptestConfig::with_cases(64), |(writes in proptest::collection::vec((ops(), 0u8..40), 1..24))| {
        wipe(db.borrow().as_ref().unwrap());
        let mut model = Model::new();
        let mut commits = db.borrow().as_ref().unwrap().write_count();
        for (ops, how) in &writes {
            match how {
                0..=3 => db.borrow().as_ref().unwrap().abort_write(&batch(ops)).unwrap(),
                4 => {
                    // Close the database before it is opened again.
                    drop(db.borrow_mut().take());
                    *db.borrow_mut() = Some(RedbBackend::open(&path, options).unwrap());
                    commits = 0;
                }
                _ => {
                    db.borrow().as_ref().unwrap().write(batch(ops)).unwrap();
                    apply(&mut model, ops);
                    commits += 1;
                }
            }
            prop_assert_eq!(&content(db.borrow().as_ref().unwrap()), &model);
            prop_assert_eq!(db.borrow().as_ref().unwrap().write_count(), commits);
        }
    });
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// `prefix_end(p)` is the least upper bound of the keys that start
    /// with `p`: a key starts with `p` exactly when `p <= key < end`, and
    /// there is no end exactly when no key is above all of them (`p` is
    /// empty or all 0xff).
    #[test]
    fn prefix_end_bounds_exactly_the_keys_with_the_prefix(
        prefix in prop_oneof![key(), proptest::collection::vec(any::<u8>(), 0..4)],
        key in prop_oneof![key(), proptest::collection::vec(any::<u8>(), 0..5)],
        suffix in proptest::collection::vec(any::<u8>(), 0..3),
    ) {
        let end = prefix_end(&prefix);
        prop_assert_eq!(end.is_none(), prefix.iter().all(|byte| *byte == 0xff));
        for key in [key, [prefix.clone(), suffix].concat()] {
            let in_range = key >= prefix && end.as_ref().is_none_or(|end| key < *end);
            prop_assert_eq!(key.starts_with(&prefix), in_range, "{:?} with prefix {:?}", key, prefix);
        }
        if let Some(end) = &end {
            // No shorter or smaller bound works: the bound is the prefix
            // with its last byte that is not 0xff increased.
            prop_assert!(end > &prefix && end.len() <= prefix.len());
            prop_assert!(!end.starts_with(&prefix));
        }
    }

    /// A failing write changes nothing, deferred or not, and reads go on;
    /// writes work again when the fault is cleared.
    #[test]
    fn a_failed_write_changes_nothing(
        writes in proptest::collection::vec((ops(), any::<bool>(), any::<bool>()), 1..10),
    ) {
        let inner = Arc::new(MemBackend::new());
        let faulty = FaultyBackend::new(Arc::clone(&inner) as Arc<dyn KvBackend>);
        let mut model = Model::new();
        for (ops, fail, deferred) in &writes {
            faulty.fail_writes(*fail);
            let result = if *deferred {
                faulty.write_deferred(batch(ops))
            } else {
                faulty.write(batch(ops))
            };
            prop_assert_eq!(result.is_err(), *fail);
            if !fail {
                apply(&mut model, ops);
            }
            prop_assert_eq!(&content(&faulty), &model);
            prop_assert_eq!(&content(inner.as_ref()), &model);
            prop_assert_eq!(inner.len(), model.len());
            let bytes: usize = model.iter().map(|(key, value)| key.len() + value.len()).sum();
            prop_assert_eq!(inner.byte_size(), bytes);
        }
    }

    /// Reads see every write at once. A crash keeps the writes up to the
    /// last synced write or `sync`, and loses the deferred writes after
    /// it. A backend reopened from the crash content holds that content.
    #[test]
    fn a_crash_keeps_what_was_synced(
        writes in proptest::collection::vec((ops(), 0u8..4), 1..12),
    ) {
        let backend = PowerLossBackend::new();
        let (mut live, mut durable) = (Model::new(), Model::new());
        let (mut synced, mut deferred) = (0u64, 0u64);
        for (ops, how) in &writes {
            let batch = batch(ops);
            let bytes: usize = ops
                .iter()
                .map(|op| match op {
                    Op::Put(key, value) => key.len() + value.len(),
                    Op::Delete(key) => key.len(),
                })
                .sum();
            prop_assert_eq!(batch.byte_size(), bytes);
            prop_assert_eq!(batch.is_empty(), ops.is_empty());
            apply(&mut live, ops);
            match how {
                0 => {
                    backend.write(batch).unwrap();
                    synced += 1;
                    durable.clone_from(&live);
                }
                1 => {
                    backend.write_deferred(batch).unwrap();
                    backend.sync().unwrap();
                    deferred += 1;
                    durable.clone_from(&live);
                }
                _ => {
                    backend.write_deferred(batch).unwrap();
                    deferred += 1;
                }
            }
            prop_assert_eq!(&content(&backend), &live);
            let disk = backend.crash();
            prop_assert_eq!(&content(&disk), &durable);
            prop_assert_eq!((backend.synced_writes(), backend.deferred_writes()), (synced, deferred));
            let reopened = PowerLossBackend::reopen(&disk).unwrap();
            prop_assert_eq!(&content(&reopened), &durable);
            prop_assert_eq!(&content(&reopened.crash()), &durable);
        }
    }

    /// A backend name parses to its kind and back; another string is an
    /// error that lists the names.
    #[test]
    fn backend_names_round_trip(other in "[a-zA-Z ]{0,8}") {
        for kind in BackendKind::ALL {
            prop_assert_eq!(kind.name().parse::<BackendKind>().unwrap(), *kind);
            prop_assert_eq!(kind.to_string(), kind.name());
            let path = kind.db_path(std::path::Path::new("/home"), "application");
            prop_assert_eq!(path.to_str().unwrap(), format!("/home/application.{}", kind.name()));
        }
        if BackendKind::ALL.iter().all(|kind| kind.name() != other) {
            let error = other.parse::<BackendKind>().unwrap_err();
            prop_assert!(BackendKind::ALL.iter().all(|kind| error.0.contains(kind.name())));
        }
        prop_assert_eq!(BackendKind::default(), BackendKind::ALL[0]);
    }
}
