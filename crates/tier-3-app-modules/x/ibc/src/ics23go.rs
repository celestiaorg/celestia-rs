//! Go ics23 (`github.com/cosmos/ics23/go` v0.11.0) proof verification, as
//! 23-commitment `merkle.go` reaches it (`VerifyMembership`,
//! `VerifyNonMembership` with an exist / nonexist proof).
//!
//! The Rust `ics23` crate verifies differently (depth bounds, `i32` / `usize`
//! arithmetic that panics on overflow, neighbor padding by branch value
//! instead of `ChildOrder` position) and the proof specs come from client
//! states anyone can create, so the verification is ported here. Go `int` is
//! 64-bit: arithmetic is on `i64`. Where Go panics (recovered by baseapp as
//! `ErrPanic`) this returns [`Fail::Panic`]; nothing here panics.

use ics23::commitment_proof::Proof;
use ics23::{
    CommitmentProof, ExistenceProof, HostFunctionsManager, InnerOp, InnerSpec, LeafOp,
    NonExistenceProof, ProofSpec,
};
use txdecode::wire_fields;

/// How a Go call ended other than normally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fail {
    /// A returned `error`.
    Err(String),
    /// A Go panic (unwinds to baseapp's `recover`).
    Panic(String),
}

type R<T> = core::result::Result<T, Fail>;

const NIL_DEREF: &str = "runtime error: invalid memory address or nil pointer dereference";

fn nil_deref<T>() -> R<T> {
    Err(Fail::Panic(NIL_DEREF.into()))
}

/// `len(x)` as a Go `int`.
fn ilen<T>(x: &[T]) -> i64 {
    i64::try_from(x.len()).unwrap_or(i64::MAX)
}

/// `int32(x)` (Go truncates).
#[expect(
    clippy::cast_possible_truncation,
    reason = "mirrors Go's int32(x), which truncates"
)]
fn go_i32(x: i64) -> i32 {
    x as i32
}

// ---------------------------------------------------------------------------
// Hashing (`ops.go`)
// ---------------------------------------------------------------------------

/// `doHash`: no `NO_HASH`, `KECCAK256` or `BLAKE3`.
pub(crate) fn do_hash(op: i32, pre: &[u8]) -> core::result::Result<Vec<u8>, String> {
    use ics23::HostFunctionsProvider as H;
    type M = HostFunctionsManager;
    Ok(match op {
        1 => M::sha2_256(pre).to_vec(),
        2 => M::sha2_512(pre).to_vec(),
        4 => M::ripemd160(pre).to_vec(),
        5 => M::ripemd160(&M::sha2_256(pre)).to_vec(),
        6 => M::sha2_512_truncated(pre).to_vec(),
        7 => M::blake2b_512(pre).to_vec(),
        8 => M::blake2s_256(pre).to_vec(),
        _ => return Err(format!("unsupported hashop: {op}")),
    })
}

/// `doHashOrNoop`.
fn do_hash_or_noop(op: i32, pre: &[u8]) -> core::result::Result<Vec<u8>, String> {
    if op == 0 {
        Ok(pre.to_vec())
    } else {
        do_hash(op, pre)
    }
}

/// `doLengthOp`.
fn do_length_op(op: i32, data: Vec<u8>) -> core::result::Result<Vec<u8>, String> {
    let n = data.len();
    let prefixed = |p: Vec<u8>| {
        let mut p = p;
        p.extend_from_slice(&data);
        p
    };
    #[expect(
        clippy::cast_possible_truncation,
        reason = "mirrors ics23's uint32 and uint64 length prefixes of len(data)"
    )]
    Ok(match op {
        7 if n != 32 => return Err(format!("data was {n} bytes, not 32")),
        8 if n != 64 => return Err(format!("data was {n} bytes, not 64")),
        0 | 7 | 8 => data,
        1 => {
            let mut v = Vec::new();
            prost::encoding::encode_varint(n as u64, &mut v);
            prefixed(v)
        }
        3 => prefixed((n as u32).to_be_bytes().to_vec()),
        4 => prefixed((n as u32).to_le_bytes().to_vec()),
        5 => prefixed((n as u64).to_be_bytes().to_vec()),
        6 => prefixed((n as u64).to_le_bytes().to_vec()),
        _ => return Err(format!("unsupported lengthop: {op}")),
    })
}

/// `prepareLeafData`.
fn prepare_leaf_data(hash: i32, length: i32, data: &[u8]) -> core::result::Result<Vec<u8>, String> {
    do_length_op(length, do_hash_or_noop(hash, data)?)
}

/// `LeafOp.Apply`.
fn leaf_apply(op: &LeafOp, key: &[u8], value: &[u8]) -> core::result::Result<Vec<u8>, String> {
    if key.is_empty() {
        return Err("leaf op needs key".into());
    }
    if value.is_empty() {
        return Err("leaf op needs value".into());
    }
    let pkey = prepare_leaf_data(op.prehash_key, op.length, key)
        .map_err(|e| format!("prehash key, {e}"))?;
    let pvalue = prepare_leaf_data(op.prehash_value, op.length, value)
        .map_err(|e| format!("prehash value, {e}"))?;
    let mut data = op.prefix.clone();
    data.extend_from_slice(&pkey);
    data.extend_from_slice(&pvalue);
    do_hash(op.hash, &data)
}

/// `InnerOp.Apply`.
fn inner_apply(op: &InnerOp, child: &[u8]) -> core::result::Result<Vec<u8>, String> {
    if child.is_empty() {
        return Err("inner op needs child value".into());
    }
    let mut pre = op.prefix.clone();
    pre.extend_from_slice(child);
    pre.extend_from_slice(&op.suffix);
    do_hash(op.hash, &pre)
}

/// `ExistenceProof.calculate(spec)` (`Calculate()` is `spec = None`).
pub(crate) fn calculate_existence(
    p: &ExistenceProof,
    spec: Option<&ProofSpec>,
) -> core::result::Result<Vec<u8>, String> {
    let leaf = p
        .leaf
        .as_ref()
        .ok_or("existence Proof needs defined LeafOp")?;
    let mut res = leaf_apply(leaf, &p.key, &p.value).map_err(|e| format!("leaf, {e}"))?;
    for step in &p.path {
        res = inner_apply(step, &res).map_err(|e| format!("inner, {e}"))?;
        // A non-empty path passed `CheckAgainstSpec`, so `InnerSpec` is set.
        if let Some(inner) = spec.and_then(|s| s.inner_spec.as_ref()) {
            let cs = i64::from(inner.child_size);
            if ilen(&res) > cs && cs >= 32 {
                // Go wraps the (nil) `err` of the step.
                return Err("inner, %!w(<nil>)".into());
            }
        }
    }
    Ok(res)
}

// ---------------------------------------------------------------------------
// Spec checks
// ---------------------------------------------------------------------------

/// `binary.ReadUvarint` on a byte reader.
fn read_uvarint(r: &mut &[u8]) -> core::result::Result<u64, String> {
    let mut x = 0u64;
    let mut s = 0u32;
    for i in 0..10 {
        let Some((&b, rest)) = r.split_first() else {
            return Err(if i > 0 { "unexpected EOF" } else { "EOF" }.into());
        };
        *r = rest;
        if b < 0x80 {
            if i == 9 && b > 1 {
                return Err("binary: varint overflows a 64-bit integer".into());
            }
            return Ok(x | (u64::from(b) << s));
        }
        x |= u64::from(b & 0x7f) << s;
        s += 7;
    }
    Err("binary: varint overflows a 64-bit integer".into())
}

/// `binary.ReadVarint` (zig-zag).
fn read_varint(r: &mut &[u8]) -> core::result::Result<i64, String> {
    let ux = read_uvarint(r)?;
    let x = i64::try_from(ux >> 1).unwrap_or_default();
    Ok(if ux & 1 == 0 { x } else { !x })
}

/// `validateIavlOps`.
fn validate_iavl_ops(prefix: &[u8], hash: i32, b: i64) -> core::result::Result<(), String> {
    let mut r = prefix;
    let mut first = 0;
    for i in 0..3 {
        let v = read_varint(&mut r)?;
        if i == 0 {
            first = v;
        }
        if v < 0 {
            return Err("wrong value in IAVL leaf op".into());
        }
    }
    if first < b {
        return Err("wrong value in IAVL leaf op".into());
    }
    let r2 = r.len();
    if b == 0 {
        if r2 != 0 {
            return Err("invalid op".into());
        }
    } else {
        // `r2^(0xff&0x01) == 0 || r2 == (0xde+int('v'))/10`.
        if !(r2 == 1 || r2 == 34) {
            return Err("invalid op".into());
        }
        if hash != 1 {
            return Err("invalid op".into());
        }
    }
    Ok(())
}

/// `validateSpec`: `spec.SpecEquals(IavlSpec)`.
fn is_iavl_spec(spec: &ProofSpec) -> bool {
    let Some(l) = &spec.leaf_spec else {
        return false;
    };
    if !(l.hash == 1 && l.prehash_key == 0 && l.prehash_value == 1 && l.length == 1) {
        return false;
    }
    let Some(i) = &spec.inner_spec else {
        return false;
    };
    i.hash == 1
        && i.min_prefix_length == 4
        && i.max_prefix_length == 12
        && i.child_size == 33
        && i.child_order.len() == 2
}

/// `LeafOp.CheckAgainstSpec`.
fn leaf_check(op: &LeafOp, spec: &ProofSpec) -> core::result::Result<(), String> {
    let Some(lspec) = &spec.leaf_spec else {
        return Err("spec.LeafSpec must be non-nil".into());
    };
    if is_iavl_spec(spec) {
        validate_iavl_ops(&op.prefix, op.hash, 0)?;
    }
    if op.hash != lspec.hash {
        return Err(format!("unexpected HashOp: {}", op.hash));
    }
    if op.prehash_key != lspec.prehash_key {
        return Err(format!("unexpected PrehashKey: {}", op.prehash_key));
    }
    if op.prehash_value != lspec.prehash_value {
        return Err(format!("unexpected PrehashValue: {}", op.prehash_value));
    }
    if op.length != lspec.length {
        return Err(format!("unexpected LengthOp: {}", op.length));
    }
    if !op.prefix.starts_with(&lspec.prefix) {
        return Err(format!(
            "leaf Prefix doesn't start with {}",
            hex::encode_upper(&lspec.prefix)
        ));
    }
    Ok(())
}

/// `InnerOp.CheckAgainstSpec`.
fn inner_check(op: &InnerOp, spec: &ProofSpec, b: i64) -> core::result::Result<(), String> {
    let Some(ins) = &spec.inner_spec else {
        return Err("spec.InnerSpec must be non-nil".into());
    };
    let Some(leaf) = &spec.leaf_spec else {
        return Err("spec.LeafSpec must be non-nil".into());
    };
    if op.hash != ins.hash {
        return Err(format!("unexpected HashOp: {}", op.hash));
    }
    if is_iavl_spec(spec) {
        validate_iavl_ops(&op.prefix, op.hash, b)?;
    }
    if op.prefix.starts_with(&leaf.prefix) {
        return Err(format!(
            "inner Prefix starts with {}",
            hex::encode_upper(&leaf.prefix)
        ));
    }
    let plen = ilen(&op.prefix);
    if plen < i64::from(ins.min_prefix_length) {
        return Err(format!("innerOp prefix too short ({plen})"));
    }
    let cs = i64::from(ins.child_size);
    let max_left_child_bytes = (ilen(&ins.child_order) - 1).wrapping_mul(cs);
    if plen > i64::from(ins.max_prefix_length).wrapping_add(max_left_child_bytes) {
        return Err(format!("innerOp prefix too long ({plen})"));
    }
    if cs <= 0 {
        return Err("spec.InnerSpec.ChildSize must be >= 1".into());
    }
    if ilen(&op.suffix) % cs != 0 {
        return Err("InnerOp suffix malformed".into());
    }
    Ok(())
}

/// `ExistenceProof.CheckAgainstSpec`.
fn existence_check(p: &ExistenceProof, spec: &ProofSpec) -> core::result::Result<(), String> {
    let leaf = p
        .leaf
        .as_ref()
        .ok_or("existence Proof needs defined LeafOp")?;
    leaf_check(leaf, spec).map_err(|e| format!("leaf, {e}"))?;
    let depth = ilen(&p.path);
    if spec.min_depth > 0 && depth < i64::from(spec.min_depth) {
        return Err(format!("innerOps depth too short: {depth}"));
    }
    let max_depth = if spec.max_depth == 0 {
        128
    } else {
        spec.max_depth
    };
    if depth > i64::from(max_depth) {
        return Err(format!("innerOps depth too long: {depth}"));
    }
    for (layer, inner) in (1i64..).zip(&p.path) {
        inner_check(inner, spec, layer).map_err(|e| format!("inner, {e}"))?;
    }
    Ok(())
}

/// `ExistenceProof.Verify`.
fn existence_verify(
    p: &ExistenceProof,
    spec: &ProofSpec,
    root: &[u8],
    key: &[u8],
    value: &[u8],
) -> core::result::Result<(), String> {
    existence_check(p, spec)?;
    if key != p.key.as_slice() {
        return Err("provided key doesn't match proof".into());
    }
    if value != p.value.as_slice() {
        return Err("provided value doesn't match proof".into());
    }
    let calc =
        calculate_existence(p, Some(spec)).map_err(|e| format!("error calculating root, {e}"))?;
    if root != calc.as_slice() {
        return Err("calculated root doesn't match provided root".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Non-existence (`proof.go`)
// ---------------------------------------------------------------------------

/// `keyForComparison` (a hashing error gives a nil key, as in Go).
fn key_for_comparison(spec: &ProofSpec, key: &[u8]) -> R<Vec<u8>> {
    if !spec.prehash_key_before_comparison {
        return Ok(key.to_vec());
    }
    let Some(leaf) = &spec.leaf_spec else {
        return nil_deref();
    };
    Ok(do_hash_or_noop(leaf.prehash_key, key).unwrap_or_default())
}

// Go uses the first position of each branch. Keep malformed entries
// inert until the matching lookup so early success and errors stay ordered.
struct Branches<'a> {
    spec: &'a InnerSpec,
    positions: Vec<usize>,
}

impl<'a> Branches<'a> {
    fn new(spec: &'a InnerSpec) -> Self {
        let mut positions = vec![usize::MAX; spec.child_order.len()];
        for (index, &value) in spec.child_order.iter().enumerate().rev() {
            if let Ok(branch) = usize::try_from(value)
                && let Some(slot) = positions.get_mut(branch)
            {
                *slot = index;
            }
        }
        Self { spec, positions }
    }
}

/// `getPosition`.
fn get_position(branches: &Branches<'_>, branch: i32) -> R<i64> {
    let order = &branches.spec.child_order;
    if branch < 0 || i64::from(branch) >= ilen(order) {
        return Err(Fail::Panic(format!("invalid branch: {branch}")));
    }
    match usize::try_from(branch)
        .ok()
        .and_then(|i| branches.positions.get(i))
        .copied()
        .filter(|&i| i != usize::MAX)
    {
        Some(i) => Ok(i64::try_from(i).unwrap_or(i64::MAX)),
        None => Err(Fail::Panic(format!(
            "branch {branch} not found in order [{}]",
            order
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        ))),
    }
}

/// `getPadding`: `(minPrefix, maxPrefix, suffix)`.
fn get_padding(branches: &Branches<'_>, branch: i32) -> R<(i64, i64, i64)> {
    let spec = branches.spec;
    let idx = get_position(branches, branch)?;
    let cs = i64::from(spec.child_size);
    let prefix = idx.wrapping_mul(cs);
    let min_prefix = prefix.wrapping_add(i64::from(spec.min_prefix_length));
    let max_prefix = prefix.wrapping_add(i64::from(spec.max_prefix_length));
    let suffix = (ilen(&spec.child_order) - 1 - idx).wrapping_mul(cs);
    Ok((min_prefix, max_prefix, suffix))
}

/// `hasPadding`.
fn has_padding(op: &InnerOp, min_prefix: i64, max_prefix: i64, suffix: i64) -> bool {
    let plen = ilen(&op.prefix);
    plen >= min_prefix && plen <= max_prefix && ilen(&op.suffix) == suffix
}

/// `orderFromPadding` (`None` is its error).
fn order_from_padding(branches: &Branches<'_>, op: &InnerOp) -> R<Option<i32>> {
    let max_branch = go_i32(ilen(&branches.spec.child_order));
    for branch in 0..max_branch {
        let (minp, maxp, suffix) = get_padding(branches, branch)?;
        if has_padding(op, minp, maxp, suffix) {
            return Ok(Some(branch));
        }
    }
    Ok(None)
}

/// The capacity Go gives a `[]byte` that gogoproto decoded fresh
/// (`append(nil[:0], data...)`: `growslice` rounds up to the allocator's
/// size class, Go 1.26, and zeroes the tail).
fn go_decoded_cap(len: usize) -> usize {
    const CLASSES: [usize; 67] = [
        8, 16, 24, 32, 48, 64, 80, 96, 112, 128, 144, 160, 176, 192, 208, 224, 240, 256, 288, 320,
        352, 384, 416, 448, 480, 512, 576, 640, 704, 768, 896, 1024, 1152, 1280, 1408, 1536, 1792,
        2048, 2304, 2688, 3072, 3200, 3456, 4096, 4864, 5376, 6144, 6528, 6784, 6912, 8192, 9472,
        9728, 10240, 10880, 12288, 13568, 14336, 16384, 18432, 19072, 20480, 21760, 24576, 27264,
        28672, 32768,
    ];
    if len == 0 {
        return 0;
    }
    match CLASSES.iter().find(|&&c| c >= len) {
        Some(&c) => c,
        None => len.div_ceil(8192).saturating_mul(8192),
    }
}

/// The backing array (length = capacity) Go gives a `[]byte` gogoproto
/// decoded fresh: `bytes` then zeros.
fn fresh_backing(bytes: &[u8]) -> Vec<u8> {
    let mut b = bytes.to_vec();
    b.resize(go_decoded_cap(bytes.len()), 0);
    b
}

/// `s[from:to]` of a slice with backing array `backing`: Go checks against
/// the capacity, not the length.
fn go_slice(backing: &[u8], from: i64, to: i64) -> R<Vec<u8>> {
    let cap = ilen(backing);
    if from < 0 || to < from || to > cap {
        return Err(Fail::Panic(format!(
            "runtime error: slice bounds out of range {}",
            slice_bounds(from, to, cap)
        )));
    }
    let (from, to) = (
        usize::try_from(from).unwrap_or_default(),
        usize::try_from(to).unwrap_or_default(),
    );
    Ok(backing.get(from..to).unwrap_or_default().to_vec())
}

/// Go's `boundsError` text for `s[from:to]`: the high bound is checked
/// first and named alone when it passes the capacity (`panicSliceAcap`);
/// reversed bounds name both (`panicSliceB`). The callers never pass a
/// negative bound.
fn slice_bounds(from: i64, to: i64, cap: i64) -> String {
    if to > cap {
        format!("[:{to}] with capacity {cap}")
    } else {
        format!("[{from}:{to}]")
    }
}

/// An `InnerOp` of a nonexistence path with the backing arrays of its
/// `Prefix` and `Suffix`.
struct Step<'a> {
    op: &'a InnerOp,
    prefix: Vec<u8>,
    suffix: Vec<u8>,
}

/// `path` with the backing arrays `raw` gives (see [`nonexist_backing`]),
/// or fresh ones where it does not match.
fn steps<'a>(path: &'a [InnerOp], raw: &[OpBacking]) -> Vec<Step<'a>> {
    let fits = |op: &InnerOp, b: &OpBacking| {
        b.prefix.get(..op.prefix.len()) == Some(op.prefix.as_slice())
            && b.suffix.get(..op.suffix.len()) == Some(op.suffix.as_slice())
    };
    let ok = raw.len() == path.len() && path.iter().zip(raw).all(|(o, b)| fits(o, b));
    path.iter()
        .enumerate()
        .map(|(i, op)| match raw.get(i).filter(|_| ok) {
            Some(b) => Step {
                op,
                prefix: b.prefix.clone(),
                suffix: b.suffix.clone(),
            },
            None => Step {
                op,
                prefix: fresh_backing(&op.prefix),
                suffix: fresh_backing(&op.suffix),
            },
        })
        .collect()
}

/// The backing array of a step's prefix after Go `InnerOp.Apply`.
fn record_apply(step: &mut Step<'_>, child: &[u8]) {
    let prefix_end = step.op.prefix.len();
    let child_end = prefix_end.saturating_add(child.len());
    let Some(spare) = step.prefix.get_mut(prefix_end..child_end) else {
        return;
    };
    spare.copy_from_slice(child);
    let suffix_end = child_end.saturating_add(step.op.suffix.len());
    if let Some(spare) = step.prefix.get_mut(child_end..suffix_end) {
        spare.copy_from_slice(&step.op.suffix);
    }
}

/// The [`steps`] of `p` after Go calculated its root.
fn calculated_steps<'a>(
    p: &'a ExistenceProof,
    raw: &[OpBacking],
) -> core::result::Result<Vec<Step<'a>>, String> {
    let leaf = p
        .leaf
        .as_ref()
        .ok_or("existence Proof needs defined LeafOp")?;
    let mut path = steps(&p.path, raw);
    let mut child = leaf_apply(leaf, &p.key, &p.value)?;
    for step in &mut path {
        record_apply(step, &child);
        child = inner_apply(step.op, &child)?;
    }
    Ok(path)
}

/// `leftBranchesAreEmpty`.
fn left_branches_are_empty(branches: &Branches<'_>, step: &Step<'_>) -> R<bool> {
    let spec = branches.spec;
    let op = step.op;
    let Some(idx) = order_from_padding(branches, op)? else {
        return Ok(false);
    };
    let left = i64::from(idx);
    if left == 0 {
        return Ok(false);
    }
    let cs = i64::from(spec.child_size);
    let actual = ilen(&op.prefix).wrapping_sub(left.wrapping_mul(cs));
    if actual < 0 {
        return Ok(false);
    }
    for i in 0..left {
        let pos = get_position(branches, go_i32(i))?;
        let from = actual.wrapping_add(pos.wrapping_mul(cs));
        if spec.empty_child != go_slice(&step.prefix, from, from.wrapping_add(cs))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `rightBranchesAreEmpty`.
fn right_branches_are_empty(branches: &Branches<'_>, step: &Step<'_>) -> R<bool> {
    let spec = branches.spec;
    let op = step.op;
    let Some(idx) = order_from_padding(branches, op)? else {
        return Ok(false);
    };
    let right = ilen(&spec.child_order) - 1 - i64::from(idx);
    if right == 0 {
        return Ok(false);
    }
    let cs = i64::from(spec.child_size);
    if ilen(&op.suffix) != right.wrapping_mul(cs) {
        return Ok(false);
    }
    for i in 0..right {
        let pos = get_position(branches, go_i32(i))?;
        let from = pos.wrapping_mul(cs);
        if spec.empty_child != go_slice(&step.suffix, from, from.wrapping_add(cs))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `IsLeftMost`.
fn is_left_most(branches: &Branches<'_>, path: &[Step<'_>]) -> R<bool> {
    let (minp, maxp, suffix) = get_padding(branches, 0)?;
    for step in path {
        if !has_padding(step.op, minp, maxp, suffix) && !left_branches_are_empty(branches, step)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `IsRightMost`.
fn is_right_most(branches: &Branches<'_>, path: &[Step<'_>]) -> R<bool> {
    let last = go_i32(ilen(&branches.spec.child_order) - 1);
    let (minp, maxp, suffix) = get_padding(branches, last)?;
    for step in path {
        if !has_padding(step.op, minp, maxp, suffix) && !right_branches_are_empty(branches, step)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `left[:len(left)-1], left[len(left)-1]`.
fn pop<'s, 'a>(path: &'s [Step<'a>]) -> R<(&'s [Step<'a>], &'s Step<'a>)> {
    match path.split_last() {
        Some((top, rest)) => Ok((rest, top)),
        None => Err(Fail::Panic(
            "runtime error: slice bounds out of range [:-1]".into(),
        )),
    }
}

/// `isLeftStep`.
fn is_left_step(branches: &Branches<'_>, left: &InnerOp, right: &InnerOp) -> R<bool> {
    let no_spacing = || Fail::Panic("cannot find any valid spacing for this node".into());
    let l = order_from_padding(branches, left)?.ok_or_else(no_spacing)?;
    let r = order_from_padding(branches, right)?.ok_or_else(no_spacing)?;
    Ok(r == l.wrapping_add(1))
}

/// `IsLeftNeighbor`.
fn is_left_neighbor(branches: &Branches<'_>, left: &[Step<'_>], right: &[Step<'_>]) -> R<bool> {
    let (mut left, mut top_left) = pop(left)?;
    let (mut right, mut top_right) = pop(right)?;
    while top_left.op.prefix == top_right.op.prefix && top_left.op.suffix == top_right.op.suffix {
        (left, top_left) = pop(left)?;
        (right, top_right) = pop(right)?;
    }
    if !is_left_step(branches, top_left.op, top_right.op)? {
        return Ok(false);
    }
    Ok(is_right_most(branches, left)? && is_left_most(branches, right)?)
}

/// `NonExistenceProof.Verify`.
fn non_existence_verify(
    p: &NonExistenceProof,
    spec: &ProofSpec,
    root: &[u8],
    key: &[u8],
    raw: &NonexistBacking,
) -> R<()> {
    let fail = |s: &str| Err(Fail::Err(s.to_owned()));
    if let Some(l) = &p.left {
        existence_verify(l, spec, root, &l.key, &l.value)
            .map_err(|e| Fail::Err(format!("left proof, {e}")))?;
    }
    if let Some(r) = &p.right {
        existence_verify(r, spec, root, &r.key, &r.value)
            .map_err(|e| Fail::Err(format!("right proof, {e}")))?;
    }
    // A verified proof has a non-empty key, so `Key != nil` is `Some`.
    if p.left.is_none() && p.right.is_none() {
        return fail("both left and right proofs missing");
    }
    if let Some(r) = &p.right
        && key_for_comparison(spec, key)? >= key_for_comparison(spec, &r.key)?
    {
        return fail("key is not left of right proof");
    }
    if let Some(l) = &p.left
        && key_for_comparison(spec, key)? <= key_for_comparison(spec, &l.key)?
    {
        return fail("key is not right of left proof");
    }
    // `spec.InnerSpec` is dereferenced on every branch below.
    let Some(inner) = &spec.inner_spec else {
        return nil_deref();
    };
    let branches = Branches::new(inner);
    match (&p.left, &p.right) {
        (None, Some(r)) => {
            let right = calculated_steps(r, &raw.right).map_err(Fail::Err)?;
            if !is_left_most(&branches, &right)? {
                return fail("left proof missing, right proof must be left-most");
            }
        }
        (Some(l), None) => {
            if !is_right_most(&branches, &steps(&l.path, &raw.left))? {
                return fail("right proof missing, left proof must be right-most");
            }
        }
        (Some(l), Some(r)) => {
            let right = calculated_steps(r, &raw.right).map_err(Fail::Err)?;
            if !is_left_neighbor(&branches, &steps(&l.path, &raw.left), &right)? {
                return fail("right proof missing, left proof must be right-most");
            }
        }
        (None, None) => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Entry points (`ics23.go`)
// ---------------------------------------------------------------------------

/// `VerifyMembership`. `Err` only for a Go panic. merkle.go passes only
/// exist proofs (`Decompress` leaves them as they are).
pub(crate) fn verify_membership(
    spec: &ProofSpec,
    root: &[u8],
    proof: &CommitmentProof,
    key: &[u8],
    value: &[u8],
) -> R<bool> {
    let ep = match &proof.proof {
        Some(Proof::Exist(ep)) if ep.key == key => ep,
        _ => return Ok(false),
    };
    Ok(existence_verify(ep, spec, root, key, value).is_ok())
}

/// `VerifyNonMembership`. `Err` only for a Go panic. merkle.go passes only
/// nonexist proofs. `raw` holds the backing arrays of the path steps.
pub(crate) fn verify_non_membership(
    spec: &ProofSpec,
    root: &[u8],
    proof: &CommitmentProof,
    key: &[u8],
    raw: &NonexistBacking,
) -> R<bool> {
    let Some(Proof::Nonexist(np)) = &proof.proof else {
        return Ok(false);
    };
    // `isLeft(spec, np.Left, key) && isRight(spec, np.Right, key)`.
    if let Some(l) = &np.left
        && key_for_comparison(spec, &l.key)? >= key_for_comparison(spec, key)?
    {
        return Ok(false);
    }
    if let Some(r) = &np.right
        && key_for_comparison(spec, &r.key)? <= key_for_comparison(spec, key)?
    {
        return Ok(false);
    }
    match non_existence_verify(np, spec, root, key, raw) {
        Ok(()) => Ok(true),
        Err(Fail::Err(_)) => Ok(false),
        Err(p @ Fail::Panic(_)) => Err(p),
    }
}

// ---------------------------------------------------------------------------
// Backing arrays of decoded `[]byte` fields (`proofs.pb.go`)
// ---------------------------------------------------------------------------

/// The backing arrays (length = capacity) of an `InnerOp`'s `Prefix` and
/// `Suffix` after gogoproto decoded it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OpBacking {
    prefix: Vec<u8>,
    suffix: Vec<u8>,
}

/// The [`OpBacking`] of each step of `Proofs[0].Nonexist.Left.Path` and
/// `.Right.Path`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NonexistBacking {
    left: Vec<OpBacking>,
    right: Vec<OpBacking>,
}

/// Go `roundupsize` for a no-pointer allocation of `n` bytes.
fn round_up_size(n: usize) -> usize {
    go_decoded_cap(n)
}

/// Go 1.26 `nextslicecap`.
fn next_slice_cap(new_len: usize, old_cap: usize) -> usize {
    let double = old_cap.saturating_add(old_cap);
    if new_len > double {
        return new_len;
    }
    if old_cap < 256 {
        return double;
    }
    let mut cap = old_cap;
    while cap < new_len {
        cap = cap.saturating_add((cap + 3 * 256) >> 2);
    }
    cap
}

/// `b = append(b[:0], data...)` on the backing array `b`.
fn go_append_reset(b: &mut Vec<u8>, data: &[u8]) {
    if data.len() <= b.len() {
        b[..data.len()].copy_from_slice(data);
    } else {
        let mut n = data.to_vec();
        n.resize(round_up_size(next_slice_cap(data.len(), b.len())), 0);
        *b = n;
    }
}

/// `InnerOp.Unmarshal` into a fresh `InnerOp`.
fn inner_op_backing(data: &[u8]) -> Option<OpBacking> {
    let mut b = OpBacking::default();
    for (n, p) in wire_fields(data)? {
        match (n, p) {
            (2, Some(p)) => go_append_reset(&mut b.prefix, p),
            (3, Some(p)) => go_append_reset(&mut b.suffix, p),
            _ => {}
        }
    }
    Some(b)
}

/// `ExistenceProof.Unmarshal` merging into the existing one: each `Path`
/// entry is appended fresh.
fn existence_backing(data: &[u8], path: &mut Vec<OpBacking>) -> Option<()> {
    for (n, p) in wire_fields(data)? {
        if let (4, Some(p)) = (n, p) {
            path.push(inner_op_backing(p)?);
        }
    }
    Some(())
}

/// The [`NonexistBacking`] of an encoded `MerkleProof`: gogoproto decodes a
/// repeated `bytes` field with `append(m.X[:0], …)`, so an earlier, longer
/// value stays past the length; `Left` and `Right` merge when repeated.
/// Default (fresh arrays) when `Proofs[0]` is not a nonexist proof. The
/// fields are split as the decoder of the proof splits them, so a proof that
/// decoded also parses here.
pub(crate) fn nonexist_backing(merkle_proof: &[u8]) -> NonexistBacking {
    let run = || -> Option<NonexistBacking> {
        let first = wire_fields(merkle_proof)?
            .into_iter()
            .find_map(|(n, p)| (n == 1).then_some(p).flatten())?;
        // The last oneof field wins, decoded fresh.
        let mut nonexist = None;
        for (n, p) in wire_fields(first)? {
            match n {
                2 => nonexist = p,
                1 | 3 | 4 => nonexist = None,
                _ => {}
            }
        }
        let mut out = NonexistBacking::default();
        for (n, p) in wire_fields(nonexist?)? {
            match (n, p) {
                (2, Some(p)) => existence_backing(p, &mut out.left)?,
                (3, Some(p)) => existence_backing(p, &mut out.right)?,
                _ => {}
            }
        }
        Some(out)
    };
    run().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The inverse lookup preserves Go's first match and missing-branch errors.
    #[test]
    fn order_uses_first_position() {
        let spec = InnerSpec {
            child_order: vec![2, 0, 2],
            ..Default::default()
        };
        let branches = Branches::new(&spec);
        assert_eq!(get_position(&branches, 2).unwrap(), 0);
        assert_eq!(get_position(&branches, 0).unwrap(), 1);
        assert!(matches!(get_position(&branches, 1), Err(Fail::Panic(_))));
        assert!(matches!(get_position(&branches, 3), Err(Fail::Panic(_))));
    }

    /// `append(b[:0], data...)`: a shorter value keeps the old tail; a longer
    /// one grows the array (`nextslicecap`, `roundupsize`) with a zero tail.
    #[test]
    fn append_reset_follows_go() {
        let mut b = Vec::new();
        go_append_reset(&mut b, &[1, 9]);
        assert_eq!(b, [1, 9, 0, 0, 0, 0, 0, 0]);
        go_append_reset(&mut b, &[1]);
        assert_eq!(b, [1, 9, 0, 0, 0, 0, 0, 0]);
        go_append_reset(&mut b, &[2; 9]);
        assert_eq!(b, [vec![2; 9], vec![0; 7]].concat());
        assert_eq!(next_slice_cap(300, 256), 512);
    }

    /// Go's runtime names only the high bound when it passes the capacity
    /// (`panicSliceAcap`), and both bounds when they are reversed
    /// (`panicSliceB`), as Go v10.6.0 logged for a crafted spec.
    #[test]
    fn slice_panics_use_go_runtime_text() {
        let text = |r: R<Vec<u8>>| match r {
            Err(Fail::Panic(s)) => s,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            text(go_slice(&[0; 48], 33, 65)),
            "runtime error: slice bounds out of range [:65] with capacity 48"
        );
        assert_eq!(
            text(go_slice(&[0; 48], 40, 33)),
            "runtime error: slice bounds out of range [40:33]"
        );
        assert_eq!(go_slice(&[1, 2, 3], 1, 3).ok(), Some(vec![2, 3]));
    }
}
