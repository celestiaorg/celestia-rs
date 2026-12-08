//! `libs/bits.BitArray`.
//!
//! As in Go, an array is its size and 64-bit words, and the operations
//! work on the words. Two things follow that a set of bits does not
//! explain, and that this port keeps:
//!
//! - Bits past the size can be set in the last word: `not` sets them, and
//!   an array from the wire keeps the ones a peer sent. `is_empty` sees
//!   them, `to_proto` writes them, and `or`, `add` and `update` can move
//!   them inside the size of a larger array. `get`, `true_indices` and
//!   `pick_random` see only the bits inside the size.
//! - For arrays of two sizes, `or`, `sub` and `update` work on the words
//!   both arrays have and leave the other words of the result alone.
//!
//! Go's `*BitArray` may be nil (`NewBitArray(0)` returns nil); here a
//! zero-size array plays that role: every operation treats it the way Go
//! treats nil (e.g. `Sub`/`And` with a nil operand give nil, `IsEmpty` of
//! nil is true). The wire form is Go's (`bits` + little-endian `u64`
//! words).

use crate::proto::libs::bits as pbbits;

/// `bits.BitArray`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Hash)]
pub struct BitArray {
    /// Go's `Bits`: the size.
    bits: usize,
    /// Go's `Elems`: `bits` rounded up to whole 64-bit words.
    elems: Vec<u64>,
}

/// `numElements`.
const fn num_elements(bits: usize) -> usize {
    bits.div_ceil(64)
}

const fn mask(i: usize) -> u64 {
    1 << (i % 64)
}

impl From<Vec<bool>> for BitArray {
    fn from(bits: Vec<bool>) -> Self {
        Self::from_bools(&bits)
    }
}

impl BitArray {
    /// `NewBitArray(n)` (size 0 is Go's nil).
    #[must_use]
    pub fn new(n: usize) -> Self {
        Self {
            bits: n,
            elems: vec![0; num_elements(n)],
        }
    }

    /// `NewBitArrayFromFn`.
    #[must_use]
    pub fn from_fn(n: usize, mut f: impl FnMut(usize) -> bool) -> Self {
        let mut out = Self::new(n);
        for i in 0..n {
            if f(i) {
                out.elems[i / 64] |= mask(i);
            }
        }
        out
    }

    /// An array with one bit per `bool`.
    #[must_use]
    pub fn from_bools(bits: &[bool]) -> Self {
        Self::from_fn(bits.len(), |i| bits[i])
    }

    /// The bits inside the size, one `bool` per bit.
    #[must_use]
    pub fn to_bools(&self) -> Vec<bool> {
        (0..self.bits).map(|i| self.get(i)).collect()
    }

    /// Whether this is Go's nil array.
    #[must_use]
    pub fn is_nil(&self) -> bool {
        self.bits == 0
    }

    /// `Size`.
    #[must_use]
    pub fn size(&self) -> usize {
        self.bits
    }

    /// `GetIndex`.
    #[must_use]
    pub fn get(&self, i: usize) -> bool {
        i < self.bits && self.elems.get(i / 64).is_some_and(|e| e & mask(i) != 0)
    }

    /// `SetIndex`.
    pub fn set(&mut self, i: usize, v: bool) -> bool {
        if i >= self.bits {
            return false;
        }
        let Some(e) = self.elems.get_mut(i / 64) else {
            return false;
        };
        if v {
            *e |= mask(i);
        } else {
            *e &= !mask(i);
        }
        true
    }

    /// `Fill`: sets the bits inside the size.
    pub fn fill(&mut self) {
        for i in 0..self.bits {
            self.set(i, true);
        }
    }

    /// `GetTrueIndices`: the set bits inside the size.
    #[must_use]
    pub fn true_indices(&self) -> Vec<usize> {
        (0..self.bits).filter(|i| self.get(*i)).collect()
    }

    /// `getNumTrueIndices`: the number of set bits inside the size.
    #[must_use]
    pub fn count(&self) -> usize {
        if self.elems.len() != num_elements(self.bits) {
            return 0;
        }
        (0..self.bits).filter(|i| self.get(*i)).count()
    }

    /// `IsEmpty` (nil is empty): no word has a set bit. A bit past the
    /// size counts, as in Go.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.elems.iter().all(|e| *e == 0)
    }

    /// `IsFull` (nil is full): every bit inside the size is set.
    #[must_use]
    pub fn is_full(&self) -> bool {
        let Some((last, rest)) = self.elems.split_last() else {
            return true;
        };
        if rest.iter().any(|e| !e != 0) {
            return false;
        }
        let last_bits = (self.bits + 63) % 64 + 1;
        let low = if last_bits == 64 {
            u64::MAX
        } else {
            (1 << last_bits) - 1
        };
        last.wrapping_add(1) & low == 0
    }

    /// `copyBits`: the first words, as an array of `bits` bits.
    fn copy_bits(&self, bits: usize) -> Self {
        let mut elems = vec![0; num_elements(bits)];
        for (to, from) in elems.iter_mut().zip(&self.elems) {
            *to = *from;
        }
        Self { bits, elems }
    }

    /// `AddBitArray`: in-place OR of the words, growing to the larger size
    /// (no-op when either side is nil).
    pub fn add(&mut self, o: &Self) {
        if self.is_nil() || o.is_nil() {
            return;
        }
        self.bits = self.bits.max(o.bits);
        if o.elems.len() > self.elems.len() {
            self.elems.resize(o.elems.len(), 0);
        }
        for (to, from) in self.elems.iter_mut().zip(&o.elems) {
            *to |= *from;
        }
    }

    /// `Or`: size of the larger operand. Only the words both operands have
    /// are OR-ed, so the words `o` has past the end of `self` are lost,
    /// as in Go.
    #[must_use]
    pub fn or(&self, o: &Self) -> Self {
        if self.is_nil() {
            return o.clone();
        }
        if o.is_nil() {
            return self.clone();
        }
        let mut c = self.copy_bits(self.bits.max(o.bits));
        let smaller = self.elems.len().min(o.elems.len());
        for i in 0..smaller {
            c.elems[i] |= o.elems[i];
        }
        c
    }

    /// `And`: size of the smaller operand (nil if either is nil).
    #[must_use]
    pub fn and(&self, o: &Self) -> Self {
        if self.is_nil() || o.is_nil() {
            return Self::default();
        }
        let mut c = self.copy_bits(self.bits.min(o.bits));
        for (i, e) in c.elems.iter_mut().enumerate() {
            *e &= o.elems.get(i).copied().unwrap_or(0);
        }
        c
    }

    /// `Not`: every word inverted, also the bits past the size.
    #[must_use]
    pub fn not(&self) -> Self {
        Self {
            bits: self.bits,
            elems: self.elems.iter().map(|e| !e).collect(),
        }
    }

    /// `Sub`: bits of `self` not in `o`, over the words both have; size of
    /// `self` (nil if either is nil).
    #[must_use]
    pub fn sub(&self, o: &Self) -> Self {
        if self.is_nil() || o.is_nil() {
            return Self::default();
        }
        let mut c = self.clone();
        let smaller = self.elems.len().min(o.elems.len());
        for i in 0..smaller {
            c.elems[i] &= !o.elems[i];
        }
        c
    }

    /// `Update`: copies the words of `o` over the first words of `self`
    /// (the size of `self` is kept; no-op when either is nil).
    pub fn update(&mut self, o: &Self) {
        if self.is_nil() || o.is_nil() {
            return;
        }
        for (to, from) in self.elems.iter_mut().zip(&o.elems) {
            *to = *from;
        }
    }

    /// `getNthTrueIndex`: the `n`th set bit (from 0), by Go's word scan.
    fn nth_true_index(&self, n: usize) -> Option<usize> {
        let mut count = 0usize;
        for (i, e) in self.elems.iter().enumerate() {
            let set_bits = e.count_ones() as usize;
            if count + set_bits >= n {
                for j in 0..64 {
                    if e & (1 << j) != 0 {
                        if count == n {
                            return Some(i * 64 + j);
                        }
                        count += 1;
                    }
                }
            } else {
                count += set_bits;
            }
        }
        None
    }

    /// `PickRandom`: a uniformly random set bit inside the size. `rand`
    /// gets the number of such bits and returns the choice.
    #[must_use]
    pub fn pick_random(&self, rand: impl FnOnce(usize) -> usize) -> Option<usize> {
        let n = self.count();
        if n == 0 {
            return None;
        }
        self.nth_true_index(rand(n) % n)
    }

    /// `ToProto` (nil gives the zero message). The words go on the wire as
    /// they are, with any bits past the size.
    #[must_use]
    pub fn to_proto(&self) -> pbbits::BitArray {
        if self.is_nil() || self.elems.is_empty() {
            return pbbits::BitArray::default();
        }
        pbbits::BitArray {
            bits: i64::try_from(self.bits).unwrap_or(0),
            elems: self.elems.clone(),
        }
    }

    /// `FromProto`: the size and the words as they are on the wire, with
    /// any bits past the size. A message that `ValidateBasic` refuses
    /// (the words do not match the size) gives nil; Go keeps such an
    /// array and its methods can then panic.
    #[must_use]
    pub fn from_proto(p: &pbbits::BitArray) -> Self {
        let Ok(n) = usize::try_from(p.bits) else {
            return Self::default();
        };
        if p.elems.len() != num_elements(n) {
            return Self::default();
        }
        Self {
            bits: n,
            elems: p.elems.clone(),
        }
    }

    /// `BitArray.ValidateBasic` of a wire array: `elems` must match `bits`.
    pub fn validate_proto(p: &pbbits::BitArray) -> Result<(), String> {
        let n = usize::try_from(p.bits).map_err(|_| "negative bits".to_string())?;
        if p.elems.len() != n.div_ceil(64) {
            return Err(format!(
                "mismatch between specified number of bits {}, and number of elements {}, expected {} elements",
                p.bits,
                p.elems.len(),
                n.div_ceil(64)
            ));
        }
        Ok(())
    }
}

impl core::fmt::Display for BitArray {
    /// `BitArray.String`.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.is_nil() {
            return f.write_str("nil-BitArray");
        }
        let s: String = (0..self.bits)
            .map(|i| if self.get(i) { 'x' } else { '_' })
            .collect();
        write!(f, "BA{{{}:{s}}}", self.bits)
    }
}

#[cfg(test)]
mod tests {
    use super::BitArray;

    #[test]
    fn ops_follow_go_nil_semantics() {
        let a = BitArray::from_bools(&[true, false, true, true]);
        let b = BitArray::from_bools(&[false, false, true]);
        assert_eq!(a.sub(&b).to_bools(), vec![true, false, false, true]);
        assert_eq!(a.and(&b).to_bools(), vec![false, false, true]);
        assert_eq!(b.or(&a).to_bools(), vec![true, false, true, true]);
        assert!(a.sub(&BitArray::default()).is_nil());
        assert!(BitArray::default().is_empty());
        let mut c = b.clone();
        c.add(&a);
        assert_eq!(c.to_bools(), vec![true, false, true, true]);
        let p = a.to_proto();
        assert_eq!(BitArray::from_proto(&p), a);
        assert_eq!(a.pick_random(|n| n - 1), Some(3));
    }
}
