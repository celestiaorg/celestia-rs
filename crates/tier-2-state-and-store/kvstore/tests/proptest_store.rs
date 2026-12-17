//! Property tests for the gas meter and the store wrappers.
//!
//! The gas meter is compared with the rules of the Cosmos SDK
//! `basicGasMeter`, written here as plain sums. The cache, prefix and gas
//! stores are compared with a `BTreeMap` model.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use std::collections::BTreeMap;

use kvstore::unwind::{self, Unwind};
use kvstore::{
    Entry, Error, Gas, GasConfig, GasMeter, Store, inclusive_end_bytes, prefix_end_bytes,
    u64_from_big_endian, u64_to_big_endian,
};
use proptest::prelude::*;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// Keys from a small space that includes `0xff`, the byte that matters for
/// prefix ends.
fn key() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(prop_oneof![3 => 0u8..3, 1 => Just(0xffu8)], 1..=3)
}

fn value() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..5)
}

fn bound() -> impl Strategy<Value = Option<Vec<u8>>> {
    proptest::option::of(proptest::collection::vec(
        prop_oneof![3 => 0u8..3, 1 => Just(0xffu8)],
        0..=3,
    ))
}

fn store_with(model: &Model) -> Store {
    let mut store = Store::new();
    for (k, v) in model {
        store.set(k.clone(), v.clone()).expect("set");
    }
    store
}

fn pairs(entries: impl Iterator<Item = Entry>) -> Vec<(Vec<u8>, Vec<u8>)> {
    entries.map(|entry| (entry.key, entry.value)).collect()
}

/// The entries of `model` in `[start, end)`.
fn range(model: &Model, start: Option<&[u8]>, end: Option<&[u8]>) -> Vec<(Vec<u8>, Vec<u8>)> {
    model
        .iter()
        .filter(|(k, _)| start.is_none_or(|s| k.as_slice() >= s))
        .filter(|(k, _)| end.is_none_or(|e| k.as_slice() < e))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[derive(Debug, Clone)]
enum Op {
    Get(Vec<u8>),
    Has(Vec<u8>),
    Set(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    Iter(Option<Vec<u8>>, Option<Vec<u8>>, bool),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        2 => key().prop_map(Op::Get),
        1 => key().prop_map(Op::Has),
        4 => (key(), value()).prop_map(|(k, v)| Op::Set(k, v)),
        2 => key().prop_map(Op::Delete),
        2 => (bound(), bound(), any::<bool>()).prop_map(|(s, e, r)| Op::Iter(s, e, r)),
    ]
}

/// One step of a gas meter test.
#[derive(Debug, Clone)]
enum Charge {
    Consume(Gas),
    /// A Go panic in the innermost scope.
    Panic,
}

fn amount() -> impl Strategy<Value = Gas> {
    prop_oneof![
        4 => 0u64..2000,
        1 => Just(0u64),
        // Large enough to overflow in a few steps.
        1 => (u64::MAX / 3)..=u64::MAX,
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// The meter adds every amount. A consumption fails exactly when the
    /// total passes the limit (reaching it is fine) or overflows `u64`.
    /// It keeps counting after a failure, remembers the first one, and
    /// reports the limit queries the way the SDK meter does.
    #[test]
    fn gas_meter_follows_the_sdk_rules(
        limit in proptest::option::of(prop_oneof![0u64..5000, Just(u64::MAX), any::<u64>()]),
        amounts in proptest::collection::vec(amount(), 0..12),
    ) {
        let mut meter = limit.map_or_else(GasMeter::infinite, GasMeter::new);
        meter.record_charges();
        prop_assert_eq!(meter.limit(), limit);

        // The exact total, without the meter's 64 bits.
        let mut total: u128 = 0;
        let mut overflowed = false;
        let mut first_past: Option<(&'static str, Gas)> = None;
        for (i, amount) in amounts.iter().enumerate() {
            let descriptor = ["ReadFlat", "WriteFlat", "Has"][i % 3];
            let before = meter.clone();
            let result = meter.consume(*amount, descriptor);
            if !overflowed {
                total += u128::from(*amount);
            }
            if total > u128::from(u64::MAX) {
                // An overflow saturates the meter for good.
                overflowed = true;
                total = u128::from(u64::MAX);
            }
            let consumed = u64::try_from(total).unwrap();
            prop_assert_eq!(meter.consumed(), consumed);

            let adds_past_u64 = u128::from(before.consumed()) + u128::from(*amount) > u128::from(u64::MAX);
            let expected = if adds_past_u64 {
                Err(Error::GasOverflow)
            } else if let Some(limit) = limit.filter(|limit| consumed > *limit) {
                first_past.get_or_insert((descriptor, consumed));
                Err(Error::OutOfGas { descriptor, limit, consumed })
            } else {
                Ok(())
            };
            prop_assert_eq!(result, expected);

            // The queries.
            prop_assert_eq!(meter.first_out_of_gas(), first_past);
            prop_assert_eq!(meter.is_past_limit(), limit.is_some_and(|limit| consumed > limit));
            prop_assert_eq!(meter.is_out_of_gas(), limit.is_some_and(|limit| consumed >= limit));
            prop_assert_eq!(meter.consumed_to_limit(), limit.map_or(consumed, |limit| consumed.min(limit)));
            prop_assert_eq!(meter.remaining(), limit.map(|limit| limit.saturating_sub(consumed)));
        }

        // Every consumption was recorded, in order, also the failed ones.
        prop_assert_eq!(meter.recorded_charges(), amounts.len());
        let charges: Vec<Gas> = meter.take_charges().into_iter().map(|(amount, _)| amount).collect();
        prop_assert_eq!(&charges, &amounts);
        prop_assert_eq!(meter.recorded_charges(), 0);

        // Rewinding goes back to the consumption that first passed the
        // limit: what Go's meter holds after its panic.
        let consumed = meter.consumed();
        meter.rewind_to_first_out_of_gas();
        prop_assert_eq!(meter.consumed(), first_past.map_or(consumed, |(_, at)| at));
    }

    /// Inside a scope, the first consumption past the limit is the scope's
    /// event. After a Go panic in a scope nothing consumes gas there any
    /// more. A scope's events stay in that scope.
    #[test]
    fn unwind_scope_records_the_first_event(
        limit in 0u64..3000,
        steps in proptest::collection::vec(
            prop_oneof![4 => (0u64..1500).prop_map(Charge::Consume), 1 => Just(Charge::Panic)],
            0..8,
        ),
        inner_steps in proptest::collection::vec(
            prop_oneof![4 => (0u64..1500).prop_map(Charge::Consume), 1 => Just(Charge::Panic)],
            0..5,
        ),
    ) {
        // The model of one scope: its first event, and the gas consumed.
        fn model(steps: &[Charge], limit: Gas, consumed: &mut Gas) -> Option<Unwind> {
            let mut event = None;
            for step in steps {
                match step {
                    Charge::Panic => {
                        event.get_or_insert(Unwind::Panic("boom".to_owned()));
                    }
                    Charge::Consume(_) if matches!(event, Some(Unwind::Panic(_))) => {}
                    Charge::Consume(amount) => {
                        let was_past = *consumed > limit;
                        *consumed += amount;
                        // Only the meter's first time past the limit is an event.
                        if *consumed > limit && !was_past {
                            event.get_or_insert(Unwind::OutOfGas);
                        }
                    }
                }
            }
            event
        }
        fn run(steps: &[Charge], meter: &mut GasMeter) {
            for step in steps {
                match step {
                    Charge::Consume(amount) => {
                        let _ = meter.consume(*amount, "step");
                    }
                    Charge::Panic => unwind::raise_panic("boom"),
                }
            }
        }

        let mut meter = GasMeter::new(limit);
        let (inner_event, outer_event) = {
            let ((inner_event, ()), outer_event) = unwind::scope(|| {
                run(&steps, &mut meter);
                let ((), inner_event) = unwind::scope(|| run(&inner_steps, &mut meter));
                // The inner scope is over: its panic does not stop this one.
                (inner_event, ())
            });
            (inner_event, outer_event)
        };

        let mut consumed = 0;
        let expected_outer = model(&steps, limit, &mut consumed);
        let expected_inner = model(&inner_steps, limit, &mut consumed);
        prop_assert_eq!(outer_event, expected_outer);
        prop_assert_eq!(inner_event, expected_inner);
        prop_assert_eq!(meter.consumed(), consumed);

        // Outside every scope nothing is recorded and nothing stops.
        unwind::raise_panic("outside");
        prop_assert!(!unwind::panicking());
        let before = meter.consumed();
        let _ = meter.consume(7, "outside");
        prop_assert_eq!(meter.consumed(), before + 7);
    }

    /// A cache store reads through to its parent, shows its own writes,
    /// and iterates the merged view. Dropping it changes nothing. Writing
    /// it applies exactly its sets and deletes to the parent, in key
    /// order: the parent then has the same root hash as a store that got
    /// those writes directly.
    #[test]
    fn cache_store_matches_model(
        base in proptest::collection::btree_map(key(), value(), 0..8),
        ops in proptest::collection::vec(op(), 0..24),
        write in any::<bool>(),
    ) {
        let mut store = store_with(&base);
        store.save_version().unwrap();
        let committed_root = store.root_hash();

        let mut model = base.clone();
        // The final write of each key the cache changed.
        let mut dirty: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        let mut cache = store.cache();
        for op in &ops {
            match op {
                Op::Get(k) => prop_assert_eq!(cache.get(k).unwrap(), model.get(k).cloned()),
                Op::Has(k) => prop_assert_eq!(cache.has(k).unwrap(), model.contains_key(k)),
                Op::Set(k, v) => {
                    prop_assert_eq!(cache.set(k.clone(), v.clone()).unwrap(), model.insert(k.clone(), v.clone()));
                    dirty.insert(k.clone(), Some(v.clone()));
                }
                Op::Delete(k) => {
                    prop_assert_eq!(cache.delete(k).unwrap(), model.remove(k));
                    dirty.insert(k.clone(), None);
                }
                Op::Iter(start, end, reverse) => {
                    let (start, end) = (start.as_deref(), end.as_deref());
                    let result = if *reverse { cache.reverse_iter(start, end) } else { cache.iter(start, end) };
                    if start.zip(end).is_some_and(|(s, e)| s > e) {
                        prop_assert_eq!(result.err(), Some(Error::InvalidRange));
                    } else {
                        let mut expected = range(&model, start, end);
                        if *reverse {
                            expected.reverse();
                        }
                        prop_assert_eq!(pairs(result.unwrap()), expected);
                    }
                }
            }
        }
        prop_assert_eq!(cache.get(b""), Err(Error::EmptyKey));

        if write {
            cache.write().unwrap();
            prop_assert_eq!(pairs(store.iter(None, None).unwrap()), range(&model, None, None));
            // The same writes, made directly in key order.
            let mut direct = store_with(&base);
            direct.save_version().unwrap();
            for (k, v) in &dirty {
                match v {
                    Some(v) => drop(direct.set(k.clone(), v.clone()).unwrap()),
                    None => drop(direct.delete(k).unwrap()),
                }
            }
            prop_assert_eq!(store.root_hash(), direct.root_hash());
            prop_assert_eq!(store.save_version().unwrap(), direct.save_version().unwrap());
        } else {
            drop(cache);
            prop_assert_eq!(pairs(store.iter(None, None).unwrap()), range(&base, None, None));
            prop_assert_eq!(store.root_hash(), committed_root);
        }
    }

    /// A prefix store is the part of its parent whose keys start with the
    /// prefix, with the prefix removed: reads, writes and iteration over
    /// any range see exactly those keys, and writes touch no other key.
    #[test]
    fn prefix_store_matches_model(
        base in proptest::collection::btree_map(key(), value(), 0..10),
        prefix in proptest::collection::vec(prop_oneof![3 => 0u8..3, 1 => Just(0xffu8)], 0..=2),
        ops in proptest::collection::vec(op(), 0..16),
    ) {
        let mut store = store_with(&base);
        let mut model = base.clone();
        let full = |k: &[u8]| [prefix.as_slice(), k].concat();
        let mut prefixed = store.prefix(prefix.clone());
        prop_assert_eq!(prefixed.prefix(), prefix.as_slice());
        for op in &ops {
            match op {
                Op::Get(k) => prop_assert_eq!(prefixed.get(k).unwrap(), model.get(&full(k)).cloned()),
                Op::Has(k) => prop_assert_eq!(prefixed.has(k).unwrap(), model.contains_key(&full(k))),
                Op::Set(k, v) => {
                    prop_assert_eq!(prefixed.set(k.clone(), v.clone()).unwrap(), model.insert(full(k), v.clone()));
                }
                Op::Delete(k) => prop_assert_eq!(prefixed.delete(k).unwrap(), model.remove(&full(k))),
                Op::Iter(start, end, reverse) => {
                    let (start, end) = (start.as_deref(), end.as_deref());
                    // An empty end bound is not a key.
                    if end == Some(&[][..]) || start.zip(end).is_some_and(|(s, e)| s > e) {
                        continue;
                    }
                    let mut expected: Vec<(Vec<u8>, Vec<u8>)> = model
                        .iter()
                        .filter_map(|(k, v)| k.strip_prefix(prefix.as_slice()).map(|rest| (rest.to_vec(), v.clone())))
                        .filter(|(k, _)| start.is_none_or(|s| k.as_slice() >= s))
                        .filter(|(k, _)| end.is_none_or(|e| k.as_slice() < e))
                        .collect();
                    if *reverse {
                        expected.reverse();
                    }
                    let result = if *reverse { prefixed.reverse_iter(start, end) } else { prefixed.iter(start, end) };
                    prop_assert_eq!(pairs(result.unwrap()), expected);
                }
            }
        }
        prop_assert_eq!(pairs(store.iter(None, None).unwrap()), range(&model, None, None));
    }

    /// `prefix_end_bytes` is the exclusive upper bound of the keys with a
    /// prefix, `inclusive_end_bytes` the exclusive bound just after a key,
    /// and the big-endian helpers keep the order of the numbers.
    #[test]
    fn range_helpers_bound_what_they_say(
        prefix in proptest::collection::vec(prop_oneof![2 => any::<u8>(), 2 => Just(0xffu8)], 0..4),
        probe in proptest::collection::vec(prop_oneof![2 => any::<u8>(), 2 => Just(0xffu8)], 0..6),
        suffix in proptest::collection::vec(any::<u8>(), 0..3),
        a in any::<u64>(),
        b in any::<u64>(),
    ) {
        let inside = [prefix.as_slice(), &suffix].concat();
        match prefix_end_bytes(&prefix) {
            Some(end) => {
                prop_assert!(inside < end);
                prop_assert_eq!(probe.starts_with(&prefix), probe >= prefix && probe < end);
                // The bound is tight: it has no trailing 0xff to round up.
                prop_assert!(end.len() <= prefix.len() && end.last() != Some(&0));
            }
            // No bound: the prefix is empty or all 0xff.
            None => prop_assert!(prefix.iter().all(|b| *b == 0xff)),
        }

        let after = inclusive_end_bytes(&prefix);
        prop_assert_eq!(probe <= prefix, probe < after);

        prop_assert_eq!(u64_from_big_endian(&u64_to_big_endian(a)), Ok(a));
        prop_assert_eq!(a.cmp(&b), u64_to_big_endian(a).cmp(&u64_to_big_endian(b)));
        prop_assert_eq!(u64_from_big_endian(&[]), Ok(0));
        if probe.len() != 8 && !probe.is_empty() {
            prop_assert!(u64_from_big_endian(&probe).is_err());
        }
    }

    /// The gas store charges what the SDK `gaskv` store charges: a flat
    /// cost per operation, a cost per byte of key and value for reads and
    /// writes, and for an iterator the flat cost once more than the
    /// entries it walks, with the bytes of the first entry counted twice.
    #[test]
    fn gas_store_charges_the_sdk_costs(
        base in proptest::collection::btree_map(key(), value(), 0..8),
        ops in proptest::collection::vec(op(), 0..12),
        transient in any::<bool>(),
        take in 0usize..12,
    ) {
        let config = if transient { GasConfig::transient() } else { GasConfig::kv() };
        let mut store = store_with(&base);
        let mut model = base.clone();
        let mut meter = GasMeter::infinite();
        let mut expected: Gas = 0;
        let bytes = |n: usize| Gas::try_from(n).unwrap();
        for op in &ops {
            let mut gas = store.with_gas(&mut meter, config);
            match op {
                Op::Get(k) => {
                    let value = gas.get(k).unwrap();
                    prop_assert_eq!(&value, &model.get(k).cloned());
                    expected += config.read_cost_flat
                        + config.read_cost_per_byte * bytes(k.len() + value.map_or(0, |v| v.len()));
                }
                Op::Has(k) => {
                    prop_assert_eq!(gas.has(k).unwrap(), model.contains_key(k));
                    expected += config.has_cost;
                }
                Op::Set(k, v) => {
                    prop_assert_eq!(gas.set(k.clone(), v.clone()).unwrap(), model.insert(k.clone(), v.clone()));
                    expected += config.write_cost_flat + config.write_cost_per_byte * bytes(k.len() + v.len());
                }
                Op::Delete(k) => {
                    prop_assert_eq!(gas.delete(k).unwrap(), model.remove(k));
                    expected += config.delete_cost;
                }
                Op::Iter(start, end, reverse) => {
                    let (start, end) = (start.as_deref(), end.as_deref());
                    if start.zip(end).is_some_and(|(s, e)| s > e) {
                        continue;
                    }
                    let mut entries = range(&model, start, end);
                    if *reverse {
                        entries.reverse();
                    }
                    let iter = if *reverse { gas.reverse_iter(start, end) } else { gas.iter(start, end) }.unwrap();
                    // Walk only a part of it.
                    let walked: Vec<(Vec<u8>, Vec<u8>)> = iter
                        .take(take)
                        .map(|entry| entry.map(|e| (e.key, e.value)).unwrap())
                        .collect();
                    prop_assert_eq!(&walked, &entries[..take.min(entries.len())]);
                    // Opening the iterator loads the first entry; each
                    // step loads the entry it is on before it moves.
                    let entry_cost = |(k, v): &(Vec<u8>, Vec<u8>)| config.read_cost_per_byte * bytes(k.len() + v.len());
                    expected += config.iter_next_cost_flat + entries.first().map_or(0, entry_cost);
                    for entry in &walked {
                        expected += config.iter_next_cost_flat + entry_cost(entry);
                    }
                }
            }
            prop_assert_eq!(meter.consumed(), expected);
        }
    }

    /// With a limit, the operation that passes it fails with the out of
    /// gas error and the meter remembers it. An operation that reaches the
    /// limit exactly succeeds.
    #[test]
    fn gas_store_stops_at_the_limit(k in key(), v in value(), short in 0u64..3) {
        let config = GasConfig::kv();
        let cost = config.write_cost_flat
            + config.write_cost_per_byte * Gas::try_from(k.len() + v.len()).unwrap();
        let limit = cost - short;
        let mut store = Store::new();
        let mut meter = GasMeter::new(limit);
        let result = store.with_gas(&mut meter, config).set(k.clone(), v.clone());
        if short == 0 {
            prop_assert_eq!(result, Ok(None));
            prop_assert_eq!(store.get(&k), Ok(Some(v)));
            prop_assert!(meter.is_out_of_gas() && !meter.is_past_limit());
        } else {
            let failed = matches!(result, Err(Error::OutOfGas { limit: l, .. }) if l == limit);
            prop_assert!(failed);
            // The write did not happen.
            prop_assert_eq!(store.get(&k), Ok(None));
            prop_assert!(meter.is_past_limit());
            prop_assert!(meter.first_out_of_gas().is_some());
        }
    }
}
