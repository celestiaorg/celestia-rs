//! Property tests for `BitArray` against Go's `libs/bits`.
//!
//! Go keeps a bit array as 64-bit words and several operations work on
//! whole words, so bits past the size of an array (in its last word) and
//! arrays of different sizes have results that a set of bits does not
//! explain. The reference here is a word model written from the Go code,
//! and `tests/data/bitarray_go.jsonl` holds results recorded from the Go
//! code of celestia-core v0.42.8.

#![allow(clippy::expect_used, clippy::unwrap_used)]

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

fn from_model(model: &Model) -> BitArray {
    BitArray::from_proto(&pb::BitArray {
        bits: i64::try_from(model.bits).unwrap(),
        elems: model.elems.clone(),
    })
}

#[derive(Debug, Clone)]
enum Op {
    Or,
    And,
    Sub,
    Not,
    Update,
    Add,
    Copy,
    Fill,
    Set(usize, bool),
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        Just(Op::Or),
        Just(Op::And),
        Just(Op::Sub),
        Just(Op::Not),
        Just(Op::Update),
        Just(Op::Add),
        Just(Op::Copy),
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

/// An array of `bits` bits. With `stray`, bits past the size are set in
/// the last word, as a peer can send them.
fn array_of(bits: usize, stray: bool) -> impl Strategy<Value = Model> {
    (
        proptest::collection::vec(
            prop_oneof![Just(0u64), Just(u64::MAX), any::<u64>()],
            words(bits),
        ),
        any::<u64>(),
    )
        .prop_map(move |(mut elems, extra)| {
            if let Some(last) = elems.last_mut() {
                if bits % 64 != 0 {
                    *last &= (1 << (bits % 64)) - 1;
                    if stray {
                        *last |= extra << (bits % 64);
                    }
                }
            }
            Model { bits, elems }
        })
}

/// Two arrays: mostly of one size, sometimes of two.
fn pair(stray: bool) -> impl Strategy<Value = (Model, Model)> {
    (size(), size(), any::<bool>()).prop_flat_map(move |(first, second, same)| {
        (
            array_of(first, stray),
            array_of(if same { first } else { second }, stray),
        )
    })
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
        Op::Copy => *array = array.clone(),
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

fn check(array: &BitArray, model: &Model) -> Result<(), TestCaseError> {
    prop_assert_eq!(&to_model(array), model);
    prop_assert_eq!(array.size(), model.bits);
    prop_assert_eq!(array.is_empty(), model.is_empty());
    prop_assert_eq!(array.is_full(), model.is_full());
    prop_assert_eq!(array.true_indices(), model.true_indices());
    Ok(())
}

/// The results recorded from Go: each line has two arrays as they are on
/// the wire, a chain of operations on the first one, and the result.
#[test]
fn chains_of_operations_match_the_go_results() {
    let text = include_str!("data/bitarray_go.jsonl");
    let wire = |value: &serde_json::Value| {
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
    };
    for (number, line) in text.lines().enumerate() {
        let case: serde_json::Value = serde_json::from_str(line).unwrap();
        let other = from_model(&wire(&case["b"]));
        let mut array = from_model(&wire(&case["a"]));
        for op in case["ops"].as_array().unwrap() {
            let op = op.as_str().unwrap();
            match op.split_once(':') {
                Some(("set", index)) => drop(array.set(index.parse().unwrap(), true)),
                Some((_, index)) => drop(array.set(index.parse().unwrap(), false)),
                None => match op {
                    "or" => array = array.or(&other),
                    "and" => array = array.and(&other),
                    "sub" => array = array.sub(&other),
                    "not" => array = array.not(),
                    "update" => array.update(&other),
                    "add" => array.add(&other),
                    "fill" => array.fill(),
                    _ => array = array.clone(),
                },
            }
        }
        let expected = wire(&case["out"]);
        assert_eq!(
            to_model(&array),
            expected,
            "line {}: {}",
            number + 1,
            case["ops"]
        );
        assert_eq!(
            array.is_empty(),
            case["out"]["empty"].as_bool().unwrap(),
            "line {}: is_empty",
            number + 1
        );
        assert_eq!(
            array.is_full(),
            case["out"]["full"].as_bool().unwrap(),
            "line {}: is_full",
            number + 1
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Two arrays of one size without bits past the size are sets of
    /// bits: `or`, `and` and `sub` are union, intersection and difference,
    /// `update` copies, and `not` gives the bits that are not set.
    #[test]
    fn arrays_of_one_size_are_sets(bits in size(), seed in any::<[u64; 8]>()) {
        let make = |offset: usize| BitArray::from_fn(bits, |index| seed[(index / 64 + offset) % 8] & (1 << (index % 64)) != 0);
        let (first, second) = (make(0), make(3));
        for index in 0..bits {
            prop_assert_eq!(first.or(&second).get(index), first.get(index) || second.get(index));
            prop_assert_eq!(first.and(&second).get(index), first.get(index) && second.get(index));
            prop_assert_eq!(first.sub(&second).get(index), first.get(index) && !second.get(index));
            prop_assert_eq!(first.not().get(index), !first.get(index));
        }
        let mut updated = first.clone();
        updated.update(&second);
        prop_assert_eq!(updated.true_indices(), second.true_indices());
        prop_assert_eq!(first.not().true_indices().len() + first.true_indices().len(), bits);
        prop_assert_eq!(first.is_full(), bits == 0 || first.true_indices().len() == bits);
    }

    /// A chain of operations gives the words Go gives, for arrays of any
    /// two sizes: `or`, `sub` and `update` work on the words both arrays
    /// have, `and` has the smaller size, and `add` grows to the larger one.
    #[test]
    fn chains_match_the_word_model((first, second) in pair(false), ops in proptest::collection::vec(op(), 1..5)) {
        let other = from_model(&second);
        let mut array = from_model(&first);
        let mut model = first;
        check(&array, &model)?;
        for op in &ops {
            apply(&mut array, &mut model, &other, &second, op);
            check(&array, &model)?;
        }
    }

    /// Bits past the size stay in the last word, as in Go: `not` sets
    /// them, an array from the wire keeps them, they go back on the wire,
    /// `is_empty` sees them, and `or`, `add` and `update` can move them
    /// inside the size of a larger array. `true_indices` and `get` see
    /// only the bits inside the size.
    #[test]
    fn bits_past_the_size_are_kept((first, second) in pair(true), ops in proptest::collection::vec(op(), 0..5)) {
        let other = from_model(&second);
        let mut array = from_model(&first);
        let mut model = first;
        check(&array, &model)?;
        for op in &ops {
            apply(&mut array, &mut model, &other, &second, op);
            check(&array, &model)?;
        }
        for index in model.bits..model.bits + 70 {
            prop_assert!(!array.get(index));
        }
    }

    /// `pick_random` returns a set bit inside the size, each one for some
    /// choice, and nothing when no bit inside the size is set.
    #[test]
    fn pick_random_picks_a_bit_inside_the_size((first, _) in pair(true)) {
        let array = from_model(&first);
        let set = first.true_indices();
        if set.is_empty() {
            prop_assert_eq!(array.pick_random(|_| 0), None);
        }
        for (choice, index) in set.iter().enumerate() {
            prop_assert_eq!(array.pick_random(|count| { assert_eq!(count, set.len()); choice }), Some(*index));
        }
    }
}
