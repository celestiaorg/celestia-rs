//! `BitArray` against Go's `libs/bits`: where they agree, and where they
//! differ on purpose.
//!
//! Go keeps a bit array as 64-bit words and several operations work on
//! whole words. `ctypes::BitArray` keeps one `bool` per bit. The two give
//! the same bits inside the size when both operands have the same size,
//! which is what the consensus and propagation reactors use. They differ
//! for operands of two sizes and for bits past the size; the tests named
//! `differs_from_go_*` record those cases. See the module comment of
//! `ctypes::bits`.
//!
//! The reference is a word model written from the Go code, and
//! `tests/data/bitarray_go.jsonl` holds results recorded from the Go code
//! of celestia-core v0.42.8.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code: a failed unwrap or panic is a test failure"
)]

use ctypes::BitArray;
use ctypes::proto::libs::bits as pb;
use proptest::prelude::*;

/// Go's `BitArray`: the size and the words.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Model {
    bits: usize,
    elems: Vec<u64>,
}

fn words(bits: usize) -> usize {
    bits.div_ceil(64)
}

impl Model {
    fn is_nil(&self) -> bool {
        self.bits == 0
    }

    fn copy_bits(&self, bits: usize) -> Self {
        let mut elems = vec![0; words(bits)];
        for (to, from) in elems.iter_mut().zip(&self.elems) {
            *to = *from;
        }
        Self { bits, elems }
    }

    fn set(&mut self, index: usize, value: bool) {
        if index >= self.bits || index / 64 >= self.elems.len() {
            return;
        }
        if value {
            self.elems[index / 64] |= 1 << (index % 64);
        } else {
            self.elems[index / 64] &= !(1 << (index % 64));
        }
    }

    fn or(&self, other: &Self) -> Self {
        if self.is_nil() {
            return other.clone();
        }
        if other.is_nil() {
            return self.clone();
        }
        let mut out = self.copy_bits(self.bits.max(other.bits));
        let smaller = self.elems.len().min(other.elems.len());
        for index in 0..smaller {
            out.elems[index] |= other.elems[index];
        }
        out
    }

    fn and(&self, other: &Self) -> Self {
        if self.is_nil() || other.is_nil() {
            return Self::default();
        }
        let mut out = self.copy_bits(self.bits.min(other.bits));
        for index in 0..out.elems.len() {
            out.elems[index] &= other.elems[index];
        }
        out
    }

    fn not(&self) -> Self {
        Self {
            bits: self.bits,
            elems: self.elems.iter().map(|word| !word).collect(),
        }
    }

    fn sub(&self, other: &Self) -> Self {
        if self.is_nil() || other.is_nil() {
            return Self::default();
        }
        let mut out = self.clone();
        let smaller = self.elems.len().min(other.elems.len());
        for index in 0..smaller {
            out.elems[index] &= !other.elems[index];
        }
        out
    }

    fn update(&mut self, other: &Self) {
        if self.is_nil() || other.is_nil() {
            return;
        }
        for (to, from) in self.elems.iter_mut().zip(&other.elems) {
            *to = *from;
        }
    }

    fn add(&mut self, other: &Self) {
        if self.is_nil() || other.is_nil() {
            return;
        }
        self.bits = self.bits.max(other.bits);
        if other.elems.len() > self.elems.len() {
            self.elems.resize(other.elems.len(), 0);
        }
        for (to, from) in self.elems.iter_mut().zip(&other.elems) {
            *to |= *from;
        }
    }

    fn fill(&mut self) {
        for index in 0..self.bits {
            self.set(index, true);
        }
    }

    fn is_empty(&self) -> bool {
        self.elems.iter().all(|word| *word == 0)
    }

    fn is_full(&self) -> bool {
        let Some((last, rest)) = self.elems.split_last() else {
            return true;
        };
        if rest.iter().any(|word| !word != 0) {
            return false;
        }
        let last_bits = (self.bits + 63) % 64 + 1;
        let mask = if last_bits == 64 {
            u64::MAX
        } else {
            (1 << last_bits) - 1
        };
        last.wrapping_add(1) & mask == 0
    }

    /// The set bits inside the size.
    fn true_indices(&self) -> Vec<usize> {
        (0..self.bits)
            .filter(|index| self.elems[index / 64] & (1 << (index % 64)) != 0)
            .collect()
    }
}

fn to_model(array: &BitArray) -> Model {
    let proto = array.to_proto();
    Model {
        bits: usize::try_from(proto.bits).unwrap(),
        elems: proto.elems,
    }
}

/// The array with the bits of `model` that are inside its size.
fn from_model(model: &Model) -> BitArray {
    BitArray::from_proto(&pb::BitArray {
        bits: i64::try_from(model.bits).unwrap(),
        elems: model.elems.clone(),
    })
}

/// Whether `model` has a set bit past its size in its last word.
fn has_bits_past_the_size(model: &Model) -> bool {
    !model.bits.is_multiple_of(64)
        && model
            .elems
            .last()
            .is_some_and(|last| last >> (model.bits % 64) != 0)
}

/// What both implementations must agree on: the size, the set bits inside
/// the size and `is_full`. `is_empty` is compared only while Go has no bit
/// past the size (Go's `IsEmpty` sees those bits).
fn assert_same_visible_bits(array: &BitArray, model: &Model, what: &str) {
    assert_eq!(array.size(), model.bits, "{what}: size");
    assert_eq!(array.true_indices(), model.true_indices(), "{what}: bits");
    assert_eq!(array.is_full(), model.is_full(), "{what}: is_full");
    assert_eq!(
        array.is_empty(),
        model.true_indices().is_empty(),
        "{what}: is_empty"
    );
    if !has_bits_past_the_size(model) {
        assert_eq!(array.is_empty(), model.is_empty(), "{what}: Go IsEmpty");
    }
}

#[derive(Debug, Clone)]
enum Op {
    Or,
    And,
    Sub,
    Not,
    Update,
    Add,
    Fill,
    Set(usize, bool),
}

fn apply(array: &mut BitArray, model: &mut Model, other: &BitArray, other_model: &Model, op: &Op) {
    match op {
        Op::Or => {
            *array = array.or(other);
            *model = model.or(other_model);
        }
        Op::And => {
            *array = array.and(other);
            *model = model.and(other_model);
        }
        Op::Sub => {
            *array = array.sub(other);
            *model = model.sub(other_model);
        }
        Op::Not => {
            *array = array.not();
            *model = model.not();
        }
        Op::Update => {
            array.update(other);
            model.update(other_model);
        }
        Op::Add => {
            array.add(other);
            model.add(other_model);
        }
        Op::Fill => {
            array.fill();
            model.fill();
        }
        Op::Set(index, value) => {
            array.set(*index, *value);
            model.set(*index, *value);
        }
    }
}

fn wire(value: &serde_json::Value) -> Model {
    let elems = value["elems"].as_array().map_or_else(Vec::new, |words| {
        words
            .iter()
            .map(|word| word.as_str().unwrap().parse::<u64>().unwrap())
            .collect()
    });
    Model {
        bits: usize::try_from(value["bits"].as_u64().unwrap()).unwrap(),
        elems,
    }
}

fn recorded_op(op: &str) -> Op {
    match op.split_once(':') {
        Some(("set", index)) => Op::Set(index.parse().unwrap(), true),
        Some((_, index)) => Op::Set(index.parse().unwrap(), false),
        None => match op {
            "or" => Op::Or,
            "and" => Op::And,
            "sub" => Op::Sub,
            "not" => Op::Not,
            "update" => Op::Update,
            "add" => Op::Add,
            "fill" => Op::Fill,
            other => panic!("unknown recorded operation {other}"),
        },
    }
}

/// The word model gives what Go recorded, for every recorded chain. This
/// keeps the model honest: the other tests compare with the model.
#[test]
fn the_word_model_gives_the_recorded_go_results() {
    let text = include_str!("data/bitarray_go.jsonl");
    assert_eq!(text.lines().count(), 300);
    for (number, line) in text.lines().enumerate() {
        let case: serde_json::Value = serde_json::from_str(line).unwrap();
        let other = wire(&case["b"]);
        let mut model = wire(&case["a"]);
        // A chain without operations is recorded as `null`.
        for op in case["ops"].as_array().into_iter().flatten() {
            let op = op.as_str().unwrap();
            if op == "copy" {
                continue;
            }
            // The model's operations do not read the `BitArray` arguments.
            let mut unused = BitArray::default();
            apply(
                &mut unused,
                &mut model,
                &BitArray::default(),
                &other,
                &recorded_op(op),
            );
        }
        let line_number = number + 1;
        assert_eq!(model, wire(&case["out"]), "line {line_number}");
        assert_eq!(
            model.is_empty(),
            case["out"]["empty"].as_bool().unwrap(),
            "line {line_number}: IsEmpty"
        );
        assert_eq!(
            model.is_full(),
            case["out"]["full"].as_bool().unwrap(),
            "line {line_number}: IsFull"
        );
    }
}

/// For two arrays of one size without bits past the size, every recorded
/// chain of operations gives the bits Go gives.
#[test]
fn arrays_of_one_size_match_the_recorded_go_results() {
    let text = include_str!("data/bitarray_go.jsonl");
    let mut compared = 0;
    for (number, line) in text.lines().enumerate() {
        let case: serde_json::Value = serde_json::from_str(line).unwrap();
        let (first, second) = (wire(&case["a"]), wire(&case["b"]));
        if first.bits != second.bits
            || has_bits_past_the_size(&first)
            || has_bits_past_the_size(&second)
        {
            continue;
        }
        let other = from_model(&second);
        let mut array = from_model(&first);
        let mut model = first;
        // A chain without operations is recorded as `null`.
        for op in case["ops"].as_array().into_iter().flatten() {
            let op = op.as_str().unwrap();
            if op == "copy" {
                array = array.clone();
                continue;
            }
            apply(&mut array, &mut model, &other, &second, &recorded_op(op));
        }
        let expected = wire(&case["out"]);
        assert_same_visible_bits(&array, &expected, &format!("line {}", number + 1));
        compared += 1;
    }
    assert_eq!(compared, 160, "recorded chains with arrays of one size");
}

/// Go: `Or` copies the words of the receiver and ORs only the words both
/// arrays have, so a bit of the longer argument in a word the receiver
/// lacks is lost. Here `or` is the union at the larger size.
#[test]
fn differs_from_go_or_of_two_sizes_is_the_union() {
    let first = BitArray::from_fn(64, |index| index == 1);
    let second = BitArray::from_fn(65, |index| index == 2 || index == 64);
    assert_eq!(first.or(&second).true_indices(), [1, 2, 64]);
    let go = to_model(&first).or(&to_model(&second));
    assert_eq!((go.bits, go.true_indices()), (65, vec![1, 2]));
}

/// Go: `Update` copies whole words, so a shorter argument clears the bits
/// of the receiver that share a word with it. Here `update` changes only
/// the bits the argument has: a peer cannot clear what its array does not
/// cover (`consensus` `PeerState::apply_vote_set_bits`).
#[test]
fn differs_from_go_update_from_a_shorter_array_keeps_the_other_bits() {
    let mut array = BitArray::from_fn(10, |_| true);
    array.update(&BitArray::from_fn(5, |index| index == 0));
    assert_eq!(array.true_indices(), [0, 5, 6, 7, 8, 9]);
    let mut go = to_model(&BitArray::from_fn(10, |_| true));
    go.update(&to_model(&BitArray::from_fn(5, |index| index == 0)));
    assert_eq!((go.bits, go.true_indices()), (10, vec![0]));
}

/// Go: `Not` inverts whole words, so the result has bits past the size.
/// They go on the wire and `IsEmpty` sees them. Here an array has no bits
/// past its size: `not` of a full array is empty and encodes as zero.
#[test]
fn differs_from_go_not_sets_no_bits_past_the_size() {
    let full = BitArray::from_fn(5, |_| true);
    let inverted = full.not();
    assert!(inverted.is_empty());
    assert_eq!(inverted.to_proto().elems, [0]);
    let go = to_model(&full).not();
    assert!(go.true_indices().is_empty());
    assert!(!go.is_empty());
    assert_eq!(go.elems, [!0b1_1111]);
}

/// Go keeps the bits past the size that a peer sends and encodes them
/// again. Here `from_proto` drops them.
#[test]
fn differs_from_go_bits_past_the_size_from_the_wire_are_dropped() {
    let from_wire = pb::BitArray {
        bits: 3,
        elems: vec![0b1010_1010],
    };
    let array = BitArray::from_proto(&from_wire);
    assert_eq!(array.true_indices(), [1]);
    assert_eq!(array.to_proto().elems, [0b010]);
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        Just(Op::Or),
        Just(Op::And),
        Just(Op::Sub),
        Just(Op::Not),
        Just(Op::Update),
        Just(Op::Add),
        Just(Op::Fill),
        (0usize..210, any::<bool>()).prop_map(|(index, value)| Op::Set(index, value)),
    ]
}

fn size() -> impl Strategy<Value = usize> {
    prop_oneof![
        proptest::sample::select(&[0usize, 1, 5, 63, 64, 65, 100, 128, 129, 200][..]),
        0usize..140
    ]
}

/// An array of `bits` bits without bits past the size.
fn array_of(bits: usize) -> impl Strategy<Value = Model> {
    proptest::collection::vec(
        prop_oneof![Just(0u64), Just(u64::MAX), any::<u64>()],
        words(bits),
    )
    .prop_map(move |mut elems| {
        if let Some(last) = elems.last_mut()
            && !bits.is_multiple_of(64)
        {
            *last &= (1 << (bits % 64)) - 1;
        }
        Model { bits, elems }
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// For two arrays of one size, a chain of operations gives the size,
    /// the bits inside the size and `is_full` that Go's word model gives,
    /// also after `not` has set bits past the size in the model.
    #[test]
    fn arrays_of_one_size_match_the_word_model(
        (first, second) in size().prop_flat_map(|bits| (array_of(bits), array_of(bits))),
        ops in proptest::collection::vec(op(), 1..6),
    ) {
        let other = from_model(&second);
        let mut array = from_model(&first);
        let mut model = first;
        for op in &ops {
            apply(&mut array, &mut model, &other, &second, op);
            prop_assert_eq!(array.size(), model.bits);
            prop_assert_eq!(array.true_indices(), model.true_indices());
            prop_assert_eq!(array.is_full(), model.is_full());
            prop_assert_eq!(array.is_empty(), model.true_indices().is_empty());
            // No bit past the size goes on the wire.
            prop_assert!(!has_bits_past_the_size(&to_model(&array)));
        }
    }

    /// `pick_random` returns a set bit, each one for some choice, and
    /// nothing when no bit is set.
    #[test]
    fn pick_random_picks_a_set_bit(model in size().prop_flat_map(array_of)) {
        let array = from_model(&model);
        let set = model.true_indices();
        if set.is_empty() {
            prop_assert_eq!(array.pick_random(|_| 0), None);
        }
        for (choice, index) in set.iter().enumerate() {
            prop_assert_eq!(array.pick_random(|count| { assert_eq!(count, set.len()); choice }), Some(*index));
        }
    }
}
