//! Content mutations of the mock counterparty's ICS-23 proofs
//! (`DELIVER_IBC_PROOF_MUTATIONS_REQUIRE`, [`crate::ibcmock`]).
//!
//! The proofs [`crate::ibcmock::Cp`] makes are real: an IAVL proof of the
//! `ibc` store (`proofs[0]`, IAVL spec) and a multistore proof of the store
//! hash (`proofs[1]`, Tendermint spec). The random relays only flip a byte of
//! the encoded proof, which mostly breaks the protobuf framing. The
//! mutations here change one field of a decoded proof, so the chain under
//! test runs the ICS-23 spec checks (leaf and inner ops against the spec,
//! IAVL varint prefixes, lengths and hashes), the non-existence neighbour
//! checks (one-sided and non-adjacent proofs, wrong neighbour keys) and the
//! gogoproto backing arrays of repeated `InnerOp` fields that Go's
//! non-existence verification reads past the slice length.

use celestia_proto::ibc::core::commitment::v1::MerkleProof;
use ics23::commitment_proof::Proof;
use ics23::{CommitmentProof, ExistenceProof, InnerOp, NonExistenceProof};
use prost::Message as _;

/// A mutation of a membership (existence) proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exist {
    /// IAVL leaf `hash` SHA512 (spec: SHA256).
    LeafHash,
    /// IAVL leaf `prehash_key` SHA256 (spec: no hash).
    LeafPrehashKey,
    /// IAVL leaf `prehash_value` no hash (spec: SHA256).
    LeafPrehashValue,
    /// IAVL leaf `length` FIXED32_BIG (spec: VAR_PROTO).
    LeafLengthFixed32,
    /// IAVL leaf `length` REQUIRE_32_BYTES with an unhashed key.
    LeafRequire32Short,
    /// IAVL leaf `length` REQUIRE_32_BYTES with a SHA256 key: 32 bytes.
    LeafRequire32,
    /// IAVL leaf `length` REQUIRE_64_BYTES with an unhashed key.
    LeafRequire64Short,
    /// IAVL leaf `length` REQUIRE_64_BYTES, key and value SHA512: 64 bytes.
    LeafRequire64,
    /// Empty `key` of the IAVL existence proof.
    KeyEmpty,
    /// Empty `value` of the IAVL existence proof.
    ValueEmpty,
    /// IAVL leaf prefix empty (`EOF` reading the first varint).
    LeafPrefixEmpty,
    /// IAVL leaf prefix cut to its first byte (`EOF` at the second varint).
    LeafPrefixOneByte,
    /// IAVL leaf prefix that ends inside a varint (`unexpected EOF`).
    LeafPrefixInVarint,
    /// IAVL leaf prefix whose first varint has ten bytes and fits.
    LeafPrefixTenByteVarint,
    /// IAVL leaf prefix whose ten-byte first varint overflows 64 bits.
    LeafPrefixVarintOverflow,
    /// IAVL leaf prefix with a byte after the three varints.
    LeafPrefixTrailing,
    /// IAVL inner op `hash` SHA512.
    InnerHash,
    /// IAVL inner op prefix with height 0 (below the layer).
    InnerHeightZero,
    /// IAVL inner op prefix with 2 bytes after the varints.
    InnerTrailing2,
    /// IAVL inner op prefix with 34 bytes after the varints.
    InnerTrailing34,
    /// Multistore (Tendermint spec) leaf prefix 0x01 (spec: 0x00).
    TmLeafPrefix,
    /// Multistore inner op `hash` SHA512.
    TmInnerHash,
    /// Multistore inner op prefix that starts with the leaf prefix 0x00.
    TmInnerPrefixLeaf,
    /// Multistore inner op with an empty prefix.
    TmInnerPrefixEmpty,
    /// Multistore inner op prefix of 34 bytes (spec maximum 33).
    TmInnerPrefixLong,
    /// Multistore inner op suffix of 31 bytes (child size 32).
    TmInnerSuffix31,
    /// Only the IAVL proof (one proof for two specs).
    OneProof,
    /// The multistore proof twice (three proofs for two specs).
    ThreeProofs,
}

impl Exist {
    /// Every mutation, in a fixed order.
    pub const ALL: [Self; 28] = [
        Self::LeafHash,
        Self::LeafPrehashKey,
        Self::LeafPrehashValue,
        Self::LeafLengthFixed32,
        Self::LeafRequire32Short,
        Self::LeafRequire32,
        Self::LeafRequire64Short,
        Self::LeafRequire64,
        Self::KeyEmpty,
        Self::ValueEmpty,
        Self::LeafPrefixEmpty,
        Self::LeafPrefixOneByte,
        Self::LeafPrefixInVarint,
        Self::LeafPrefixTenByteVarint,
        Self::LeafPrefixVarintOverflow,
        Self::LeafPrefixTrailing,
        Self::InnerHash,
        Self::InnerHeightZero,
        Self::InnerTrailing2,
        Self::InnerTrailing34,
        Self::TmLeafPrefix,
        Self::TmInnerHash,
        Self::TmInnerPrefixLeaf,
        Self::TmInnerPrefixEmpty,
        Self::TmInnerPrefixLong,
        Self::TmInnerSuffix31,
        Self::OneProof,
        Self::ThreeProofs,
    ];

    /// A stable name (relay statistics and requirement diagnostics).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::LeafHash => "leaf_hash",
            Self::LeafPrehashKey => "leaf_prehash_key",
            Self::LeafPrehashValue => "leaf_prehash_value",
            Self::LeafLengthFixed32 => "leaf_length_fixed32",
            Self::LeafRequire32Short => "leaf_require32_short",
            Self::LeafRequire32 => "leaf_require32",
            Self::LeafRequire64Short => "leaf_require64_short",
            Self::LeafRequire64 => "leaf_require64",
            Self::KeyEmpty => "key_empty",
            Self::ValueEmpty => "value_empty",
            Self::LeafPrefixEmpty => "leaf_prefix_empty",
            Self::LeafPrefixOneByte => "leaf_prefix_one_byte",
            Self::LeafPrefixInVarint => "leaf_prefix_in_varint",
            Self::LeafPrefixTenByteVarint => "leaf_prefix_ten_byte_varint",
            Self::LeafPrefixVarintOverflow => "leaf_prefix_varint_overflow",
            Self::LeafPrefixTrailing => "leaf_prefix_trailing",
            Self::InnerHash => "inner_hash",
            Self::InnerHeightZero => "inner_height_zero",
            Self::InnerTrailing2 => "inner_trailing2",
            Self::InnerTrailing34 => "inner_trailing34",
            Self::TmLeafPrefix => "tm_leaf_prefix",
            Self::TmInnerHash => "tm_inner_hash",
            Self::TmInnerPrefixLeaf => "tm_inner_prefix_leaf",
            Self::TmInnerPrefixEmpty => "tm_inner_prefix_empty",
            Self::TmInnerPrefixLong => "tm_inner_prefix_long",
            Self::TmInnerSuffix31 => "tm_inner_suffix31",
            Self::OneProof => "one_proof",
            Self::ThreeProofs => "three_proofs",
        }
    }
}

/// A mutation of a non-membership proof (`proofs[0]` a non-existence
/// proof).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nonexist {
    /// Left neighbour removed: a right-only proof for an interior key.
    DropLeft,
    /// Right neighbour removed: a left-only proof for an interior key.
    DropRight,
    /// A value byte of the right neighbour changed (its root differs from
    /// the subroot the left neighbour gives).
    RightValueByte,
    /// The left path's first `InnerOp` repeats its prefix field: a `first`
    /// byte garbage value, then a `second` byte one (`None`: the real
    /// prefix, so the proof stays valid). Go keeps the first value's tail
    /// in the backing array the neighbour checks read.
    RepeatPrefix {
        /// Length of the first (garbage) value.
        first: usize,
        /// Length of the second garbage value, or the real prefix.
        second: Option<usize>,
        /// Mutate the right neighbour's path instead of the left one.
        right: bool,
    },
    /// An unknown group-wire-type field in the left path's first `InnerOp`
    /// (gogoproto skips it; the backing arrays become fresh ones).
    GroupField,
}

impl Nonexist {
    /// A short report name, e.g. `repeat_prefix_left_300_400`.
    #[must_use]
    pub fn name(&self) -> String {
        match self {
            Self::DropLeft => "drop_left".into(),
            Self::DropRight => "drop_right".into(),
            Self::RightValueByte => "right_value_byte".into(),
            Self::RepeatPrefix {
                first,
                second,
                right,
            } => {
                let side = if *right { "right" } else { "left" };
                match second {
                    Some(s) => format!("repeat_prefix_{side}_{first}_{s}"),
                    None => format!("repeat_prefix_{side}_{first}_real"),
                }
            }
            Self::GroupField => "group_field".into(),
        }
    }
}

/// The `CommitmentProof`s of an encoded `MerkleProof`.
fn decode(merkle: &[u8]) -> Option<Vec<CommitmentProof>> {
    MerkleProof::decode(merkle).ok().map(|p| p.proofs)
}

fn encode(proofs: Vec<CommitmentProof>) -> Vec<u8> {
    MerkleProof { proofs }.encode_to_vec()
}

/// The existence proof of `proofs[i]`.
fn exist_mut(proofs: &mut [CommitmentProof], i: usize) -> Option<&mut ExistenceProof> {
    match proofs.get_mut(i)?.proof.as_mut()? {
        Proof::Exist(e) => Some(e),
        _ => None,
    }
}

/// The three varints of an IAVL prefix and what follows them.
fn split_varints(prefix: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut r = prefix;
    for _ in 0..3 {
        prost::encoding::decode_varint(&mut r).ok()?;
    }
    let n = prefix.len() - r.len();
    Some((prefix[..n].to_vec(), r.to_vec()))
}

/// `merkle` (an encoded membership `MerkleProof` of the counterparty) with
/// mutation `m`; `None` when the proof does not have the field to change.
#[must_use]
pub fn mutate_exist(merkle: &[u8], m: Exist) -> Option<Vec<u8>> {
    let mut proofs = decode(merkle)?;
    if proofs.len() != 2 {
        return None;
    }
    match m {
        Exist::OneProof => {
            proofs.truncate(1);
            return Some(encode(proofs));
        }
        Exist::ThreeProofs => {
            proofs.push(proofs[1].clone());
            return Some(encode(proofs));
        }
        _ => {}
    }
    let tm = matches!(
        m,
        Exist::TmLeafPrefix
            | Exist::TmInnerHash
            | Exist::TmInnerPrefixLeaf
            | Exist::TmInnerPrefixEmpty
            | Exist::TmInnerPrefixLong
            | Exist::TmInnerSuffix31
    );
    let e = exist_mut(&mut proofs, usize::from(tm))?;
    let leaf = e.leaf.as_mut()?;
    match m {
        Exist::LeafHash => leaf.hash = 2,
        Exist::LeafPrehashKey => leaf.prehash_key = 1,
        Exist::LeafPrehashValue => leaf.prehash_value = 0,
        Exist::LeafLengthFixed32 => leaf.length = 3,
        Exist::LeafRequire32Short => leaf.length = 7,
        Exist::LeafRequire32 => {
            leaf.prehash_key = 1;
            leaf.length = 7;
        }
        Exist::LeafRequire64Short => leaf.length = 8,
        Exist::LeafRequire64 => {
            leaf.prehash_key = 2;
            leaf.prehash_value = 2;
            leaf.length = 8;
        }
        Exist::KeyEmpty => e.key.clear(),
        Exist::ValueEmpty => e.value.clear(),
        Exist::LeafPrefixEmpty => leaf.prefix.clear(),
        Exist::LeafPrefixOneByte => leaf.prefix.truncate(1),
        Exist::LeafPrefixInVarint => leaf.prefix = vec![0, 0, 0x80],
        Exist::LeafPrefixTenByteVarint => {
            leaf.prefix = [vec![0x80; 9], vec![0x01, 0x02, 0x02]].concat();
        }
        Exist::LeafPrefixVarintOverflow => {
            leaf.prefix = [vec![0x80; 9], vec![0x02, 0x02, 0x02]].concat();
        }
        Exist::LeafPrefixTrailing => leaf.prefix.push(0),
        Exist::InnerHash | Exist::TmInnerHash => e.path.first_mut()?.hash = 2,
        Exist::InnerHeightZero => {
            let op = e.path.first_mut()?;
            let (varints, rest) = split_varints(&op.prefix)?;
            let mut r = varints.as_slice();
            prost::encoding::decode_varint(&mut r).ok()?;
            op.prefix = [vec![0], r.to_vec(), rest].concat();
        }
        Exist::InnerTrailing2 | Exist::InnerTrailing34 => {
            let op = e.path.first_mut()?;
            let (varints, _) = split_varints(&op.prefix)?;
            let n = if m == Exist::InnerTrailing2 { 2 } else { 34 };
            op.prefix = [varints, vec![0x20; n]].concat();
        }
        Exist::TmLeafPrefix => *leaf.prefix.first_mut()? = 1,
        Exist::TmInnerPrefixLeaf => *e.path.first_mut()?.prefix.first_mut()? = 0,
        Exist::TmInnerPrefixEmpty => e.path.first_mut()?.prefix.clear(),
        Exist::TmInnerPrefixLong => e.path.first_mut()?.prefix.resize(34, 0x11),
        Exist::TmInnerSuffix31 => e.path.first_mut()?.suffix = vec![0x22; 31],
        Exist::OneProof | Exist::ThreeProofs => {}
    }
    Some(encode(proofs))
}

/// `InnerOp` bytes with `prefixes` written as repeated field 2 and an
/// optional unknown group field.
fn raw_inner_op(op: &InnerOp, prefixes: &[Vec<u8>], group: bool) -> Vec<u8> {
    let mut b = Vec::new();
    if op.hash != 0 {
        prost::encoding::int32::encode(1, &op.hash, &mut b);
    }
    for p in prefixes {
        prost::encoding::bytes::encode(2, p, &mut b);
    }
    if group {
        // Field 15, start group; a varint field 1; end group.
        prost::encoding::encode_varint((15 << 3) | 3, &mut b);
        prost::encoding::encode_varint(1 << 3, &mut b);
        prost::encoding::encode_varint(5, &mut b);
        prost::encoding::encode_varint((15 << 3) | 4, &mut b);
    }
    if !op.suffix.is_empty() {
        prost::encoding::bytes::encode(3, &op.suffix, &mut b);
    }
    b
}

/// `ExistenceProof` bytes whose first path op is `first` (raw bytes).
fn raw_existence(e: &ExistenceProof, first: Option<Vec<u8>>) -> Vec<u8> {
    let mut b = Vec::new();
    prost::encoding::bytes::encode(1, &e.key, &mut b);
    prost::encoding::bytes::encode(2, &e.value, &mut b);
    if let Some(leaf) = &e.leaf {
        prost::encoding::message::encode(3, leaf, &mut b);
    }
    for (i, op) in e.path.iter().enumerate() {
        match (&first, i) {
            (Some(raw), 0) => prost::encoding::bytes::encode(4, raw, &mut b),
            _ => prost::encoding::message::encode(4, op, &mut b),
        }
    }
    b
}

/// `CommitmentProof` bytes of `np` with the first path op of one side
/// replaced by raw bytes.
fn raw_nonexist(np: &NonExistenceProof, left: Option<Vec<u8>>, right: Option<Vec<u8>>) -> Vec<u8> {
    let mut n = Vec::new();
    prost::encoding::bytes::encode(1, &np.key, &mut n);
    if let Some(l) = &np.left {
        prost::encoding::bytes::encode(2, &raw_existence(l, left), &mut n);
    }
    if let Some(r) = &np.right {
        prost::encoding::bytes::encode(3, &raw_existence(r, right), &mut n);
    }
    let mut c = Vec::new();
    prost::encoding::bytes::encode(2, &n, &mut c);
    c
}

/// `merkle` (an encoded non-membership `MerkleProof`) with mutation `m`;
/// `None` when the proof lacks the neighbour or path to change.
#[must_use]
pub fn mutate_nonexist(merkle: &[u8], m: Nonexist) -> Option<Vec<u8>> {
    let mut proofs = decode(merkle)?;
    let Some(Proof::Nonexist(np)) = proofs.first_mut()?.proof.as_mut() else {
        return None;
    };
    match m {
        Nonexist::DropLeft => {
            np.right.as_ref()?;
            np.left.take()?;
        }
        Nonexist::DropRight => {
            np.left.as_ref()?;
            np.right.take()?;
        }
        Nonexist::RightValueByte => {
            np.left.as_ref()?;
            *np.right.as_mut()?.value.first_mut()? ^= 1;
        }
        Nonexist::RepeatPrefix {
            first,
            second,
            right,
        } => {
            let side = if right {
                np.right.as_ref()?
            } else {
                np.left.as_ref()?
            };
            let op = side.path.first()?;
            let last = second.map_or_else(|| op.prefix.clone(), |n| vec![0xab; n]);
            let raw = raw_inner_op(op, &[vec![0xcd; first], last], false);
            let (l, r) = if right {
                (None, Some(raw))
            } else {
                (Some(raw), None)
            };
            let c = raw_nonexist(np, l, r);
            return Some(join_raw(&c, &proofs[1..]));
        }
        Nonexist::GroupField => {
            let op = np.left.as_ref()?.path.first()?;
            let raw = raw_inner_op(op, std::slice::from_ref(&op.prefix), true);
            let c = raw_nonexist(np, Some(raw), None);
            return Some(join_raw(&c, &proofs[1..]));
        }
    }
    Some(encode(proofs))
}

/// `MerkleProof` bytes of a raw first proof and encoded rest.
fn join_raw(first: &[u8], rest: &[CommitmentProof]) -> Vec<u8> {
    let mut out = Vec::new();
    prost::encoding::bytes::encode(1, &first.to_vec(), &mut out);
    for p in rest {
        prost::encoding::message::encode(1, p, &mut out);
    }
    out
}

/// `merkle` (a non-membership proof) whose left neighbour is the existence
/// proof `proofs[0]` of `other` (a membership proof of an earlier,
/// non-adjacent key of the same store and height).
#[must_use]
pub fn nonexist_with_left(merkle: &[u8], other: &[u8]) -> Option<Vec<u8>> {
    let mut proofs = decode(merkle)?;
    let Proof::Exist(left) = decode(other)?.into_iter().next()?.proof? else {
        return None;
    };
    let Some(Proof::Nonexist(np)) = proofs.first_mut()?.proof.as_mut() else {
        return None;
    };
    np.left = Some(left);
    Some(encode(proofs))
}

/// The outcome a case must finalize with on both apps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect {
    /// A non-zero code.
    Fail,
    /// Code 0.
    Ok,
    /// Either (the differential decides).
    Any,
    /// Code 0 and an event of this type.
    OkEvent(&'static str),
    /// A non-zero code whose log contains this text.
    FailWith(&'static str),
    /// Never in a block: Go's `CheckTx` of the exact signed tx fails with a
    /// log containing this text, so the proposal drops it. Any other
    /// omission is retried.
    Dropped(&'static str),
}

/// Acknowledgement bytes relayed for the transfer packets the chain under
/// test sent: `null`, other JSON shapes, non-JSON and non-ASCII text.
pub const ACKS: [(&str, &[u8]); 9] = [
    ("null", b"null"),
    ("empty_object", b"{}"),
    ("not_json", b"fuzz: not json"),
    ("empty_error", br#"{"error":""}"#),
    ("empty_result", br#"{"result":""}"#),
    ("result_and_error", br#"{"result":"AQ==","error":"x"}"#),
    (
        "non_ascii_error",
        "{\"error\":\"\u{e9}\u{fffd}\u{10ffff}\"}".as_bytes(),
    ),
    ("non_canonical_result", br#"{"result": "AQ=="}"#),
    ("null_result", br#"{"result":null}"#),
];

/// An incoming ICS-20 packet with a valid proof and edge-case data.
/// Placeholders: `{chan}` the local transfer channel, `{cp}` the
/// counterparty's, `{rcv}` a funded account, `{module}` the distribution
/// module account, `{empty}` a celestia bech32 without data, `{cosmos}` a
/// valid bech32 with another HRP, `{long}` a 300-byte celestia bech32.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecvData {
    /// Name for diagnostics.
    pub name: &'static str,
    /// The raw packet data instead of the JSON fields.
    pub raw: Option<&'static str>,
    /// `amount`.
    pub amount: &'static str,
    /// `denom`.
    pub denom: &'static str,
    /// `receiver`.
    pub receiver: &'static str,
    /// `sender`.
    pub sender: &'static str,
    /// `memo` (a PFM forward memo where it starts with `{`).
    pub memo: &'static str,
}

const fn data(name: &'static str, denom: &'static str, receiver: &'static str) -> RecvData {
    RecvData {
        name,
        raw: None,
        amount: "1",
        denom,
        receiver,
        sender: "cosmos1proofsender",
        memo: "",
    }
}

const fn memo(name: &'static str, memo: &'static str) -> RecvData {
    RecvData {
        memo,
        ..data(name, "uproofmemo", "{rcv}")
    }
}

/// Incoming packet data: malformed ICS-20 fields, edge denominations
/// (traced, invalid, non-ASCII), receivers the chain must refuse, and PFM
/// forward memos with each decode and validation failure.
pub const RECV_DATA: [RecvData; 44] = [
    RecvData {
        raw: Some("nope"),
        ..data("not_json", "uproofdata", "{rcv}")
    },
    RecvData {
        amount: "1.5",
        ..data("amount_decimal", "uproofdata", "{rcv}")
    },
    RecvData {
        amount: "abc",
        ..data("amount_text", "uproofdata", "{rcv}")
    },
    data("receiver_blank", "uproofdata", " "),
    RecvData {
        sender: "",
        ..data("sender_empty", "uproofdata", "{rcv}")
    },
    data("denom_empty", "", "{rcv}"),
    data("denom_blank_base", "transfer/channel-99/", "{rcv}"),
    data(
        "denom_all_pairs",
        "transfer/channel-99/transfer/channel-98",
        "{rcv}",
    ),
    data("denom_invalid_base", "transfer/{cp}/a", "{rcv}"),
    data(
        "denom_traced_return",
        "transfer/{cp}/transfer/channel-0/uatom",
        "{rcv}",
    ),
    RecvData {
        memo: r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}"}}"#,
        ..data(
            "denom_traced_return_forward",
            "transfer/{cp}/transfer/channel-0/uatom",
            "{rcv}",
        )
    },
    data("receiver_module", "transfer/{cp}/utia", "{module}"),
    data("receiver_empty_bech32", "uproofdata", "{empty}"),
    data("receiver_other_hrp", "uproofdata", "{cosmos}"),
    data("receiver_long_bech32", "uproofdata", "{long}"),
    data("denom_non_ascii", "u\u{b5}\u{e0}\u{100}", "{rcv}"),
    data("denom_upper_stride", "u\u{102}\u{101}", "{rcv}"),
    memo(
        "next_string_escapes",
        "{\"forward\":{\"receiver\":\"cosmos1forward\",\"port\":\"transfer\",\"channel\":\"{chan}\",\"next\":\"{\\\"a\\\":\\\"\u{2028}\u{2029}<>&\\\\u2028\\\"}\"}}",
    ),
    memo(
        "timeout_overflow",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}","timeout":1e400}}"#,
    ),
    memo(
        "timeout_float",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}","timeout":60000000000.5}}"#,
    ),
    memo(
        "timeout_huge",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}","timeout":1e19}}"#,
    ),
    memo(
        "unknown_key",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}","foo":1}}"#,
    ),
    memo(
        "retries_256",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}","retries":256}}"#,
    ),
    memo(
        "retries_negative",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}","retries":-1}}"#,
    ),
    memo(
        "two_type_errors",
        r#"{"forward":{"receiver":1,"port":2,"channel":"{chan}"}}"#,
    ),
    memo(
        "other_top_level",
        r#"{"wasm":{},"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}"}}"#,
    ),
    memo(
        "timeout_text",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}","timeout":"bogus"}}"#,
    ),
    memo(
        "timeout_bool",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}","timeout":true}}"#,
    ),
    memo("forward_string", r#"{"forward":"x"}"#),
    memo("forward_twice", r#"{"forward":1,"forward":2}"#),
    memo(
        "next_duplicate_key",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}","next":{"a":1,"a":2}}}"#,
    ),
    memo(
        "next_number",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}","next":12}}"#,
    ),
    memo(
        "channel_bad_char",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"channel-0!"}}"#,
    ),
    memo(
        "port_slash",
        r#"{"forward":{"receiver":"cosmos1forward","port":"trans/fer","channel":"{chan}"}}"#,
    ),
    memo(
        "port_missing",
        r#"{"forward":{"receiver":"cosmos1forward","channel":"{chan}"}}"#,
    ),
    memo(
        "channel_long",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"channel-999999999999999999999999999999999999999999999999999999999"}}"#,
    ),
    memo(
        "port_long",
        r#"{"forward":{"receiver":"cosmos1forward","port":"pppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppppp","channel":"{chan}"}}"#,
    ),
    memo("memo_array", "[1]"),
    memo("memo_number", "1"),
    memo(
        "number_elsewhere",
        r#"{"x":1e400,"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}"}}"#,
    ),
    memo(
        "receiver_empty",
        r#"{"forward":{"receiver":"","port":"transfer","channel":"{chan}"}}"#,
    ),
    memo(
        "retry_with_next",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}","timeout":"1s","retries":1,"next":{"forward":{"receiver":"x","port":"transfer","channel":"{chan}"}}}}"#,
    ),
    memo("plain_text", "fuzz memo"),
    memo(
        "forward_to_counterparty_native",
        r#"{"forward":{"receiver":"cosmos1forward","port":"transfer","channel":"{chan}","timeout":"10m"}}"#,
    ),
];

/// The `CosmosTx` an ICS-27 case carries (proto3 encoding).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IcaTx {
    /// A `MsgSend` from the interchain account.
    Send,
    /// An `Any` with an empty type URL.
    EmptyTypeUrl,
    /// A registered type that is not a message (`BaseAccount`).
    NonMsg,
    /// A message outside the host allow list (`MsgSoftwareUpgrade`).
    NotAllowed,
    /// A `MsgSend` from another account.
    OtherSigner,
}

/// An ICS-27 host packet: `(name, packet data template, tx)`; `{data}` is
/// the base64 `CosmosTx`, `{ica}` the interchain account.
pub const ICA_DATA: [(&str, &str, IcaTx); 13] = [
    (
        "unknown_key",
        r#"{"data":"{data}","memo":"","type":"TYPE_EXECUTE_TX","x":1}"#,
        IcaTx::Send,
    ),
    (
        "memo_number",
        r#"{"data":"{data}","memo":5,"type":"TYPE_EXECUTE_TX"}"#,
        IcaTx::Send,
    ),
    (
        "memo_object",
        r#"{"data":"{data}","memo":{},"type":"TYPE_EXECUTE_TX"}"#,
        IcaTx::Send,
    ),
    (
        "no_data",
        r#"{"memo":"","type":"TYPE_EXECUTE_TX"}"#,
        IcaTx::Send,
    ),
    (
        "no_memo",
        r#"{"data":"{data}","type":"TYPE_EXECUTE_TX"}"#,
        IcaTx::Send,
    ),
    ("no_type", r#"{"data":"{data}","memo":""}"#, IcaTx::Send),
    (
        "type_unspecified",
        r#"{"data":"{data}","memo":"","type":"TYPE_UNSPECIFIED"}"#,
        IcaTx::Send,
    ),
    (
        "type_zero",
        r#"{"data":"{data}","memo":"","type":0}"#,
        IcaTx::Send,
    ),
    (
        "empty_type_url",
        r#"{"data":"{data}","memo":"","type":"TYPE_EXECUTE_TX"}"#,
        IcaTx::EmptyTypeUrl,
    ),
    (
        "non_msg_any",
        r#"{"data":"{data}","memo":"","type":"TYPE_EXECUTE_TX"}"#,
        IcaTx::NonMsg,
    ),
    (
        "not_allowed",
        r#"{"data":"{data}","memo":"","type":"TYPE_EXECUTE_TX"}"#,
        IcaTx::NotAllowed,
    ),
    (
        "other_signer",
        r#"{"data":"{data}","memo":"","type":"TYPE_EXECUTE_TX"}"#,
        IcaTx::OtherSigner,
    ),
    (
        "valid_send",
        r#"{"data":"{data}","memo":"","type":"TYPE_EXECUTE_TX"}"#,
        IcaTx::Send,
    ),
];

/// An outgoing `MsgTransfer` with an edge-case field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transfer {
    /// Name for diagnostics.
    pub name: &'static str,
    /// Token denomination.
    pub denom: &'static str,
    /// Token amount.
    pub amount: &'static str,
    /// Receiver length (`0`: a short valid receiver).
    pub receiver_len: usize,
    /// Memo length.
    pub memo_len: usize,
}

const fn transfer(name: &'static str, denom: &'static str) -> Transfer {
    Transfer {
        name,
        denom,
        amount: "1",
        receiver_len: 0,
        memo_len: 0,
    }
}

/// Outgoing transfers: malformed `ibc/` hashes, over-long receivers and
/// memos, and the unbounded amount of a denomination the sender lacks.
pub const TRANSFERS: [Transfer; 9] = [
    transfer("ibc_odd_hex", "ibc/ABC"),
    transfer("ibc_bad_hex_high", "ibc/ZZ"),
    transfer("ibc_bad_hex_low", "ibc/AZ"),
    transfer("ibc_short_hash", "ibc/ABCD"),
    transfer("ibc_bare", "ibc"),
    transfer("ibc_empty_hash", "ibc/"),
    Transfer {
        memo_len: 32_769,
        ..transfer("memo_too_long", "utia")
    },
    Transfer {
        receiver_len: 2049,
        ..transfer("receiver_too_long", "utia")
    },
    Transfer {
        amount: "115792089237316195423570985008687907853269984665640564039457584007913129639935",
        ..transfer("unbounded_unheld", "uproofnone")
    },
];

/// Transfer packets the timeout cases need: one for the rejected proofs and
/// one per valid wire variant (a successful timeout removes its packet).
pub const TIMEOUT_PACKETS: usize = 4;

/// One relay of the catalogue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    /// `MsgRecvPacket` of a fresh counterparty packet, proof mutated.
    Recv(Exist),
    /// `MsgRecvPacket` with a proof height above the client's latest.
    RecvHeightAhead,
    /// `MsgRecvPacket` at a height without a consensus state.
    RecvHeightMissing,
    /// `MsgAcknowledgement` of the first acknowledged packet, proof mutated.
    Ack(Exist),
    /// `MsgAcknowledgement` with a proof height above the client's latest.
    AckHeightAhead,
    /// `MsgAcknowledgement` at a height without a consensus state.
    AckHeightMissing,
    /// `MsgAcknowledgement` of packet `1 + i` with acknowledgement `ACKS[i]`.
    AckBytes(usize),
    /// `MsgRecvPacket` of `RECV_DATA[i]` with a valid proof.
    RecvData(usize),
    /// `MsgRecvPacket` of `ICA_DATA[i]` on the ICS-27 host channel.
    IcaData(usize),
    /// `MsgTransfer` of `TRANSFERS[i]` (no client update).
    Transfer(usize),
    /// `MsgTimeout` of the first timeout packet, non-existence proof
    /// mutated.
    Timeout(Nonexist),
    /// `MsgTimeout` with only the non-existence proof.
    TimeoutOneProof,
    /// `MsgTimeout` whose left neighbour is a non-adjacent earlier key.
    TimeoutNonAdjacentLeft,
    /// `MsgTimeout` with the non-existence proof of another key.
    TimeoutOtherKey(&'static str),
    /// `MsgTimeout` with a proof height above the client's latest.
    TimeoutHeightAhead,
    /// `MsgTimeout` at a height without a consensus state.
    TimeoutHeightMissing,
    /// `MsgTimeout` of timeout packet `i` with a wire variant of a valid
    /// proof.
    TimeoutValid(Nonexist, usize),
}

impl Case {
    /// A stable name for diagnostics.
    #[must_use]
    pub fn name(&self) -> String {
        match self {
            Self::Recv(m) => format!("recv_{}", m.name()),
            Self::RecvHeightAhead => "recv_height_ahead".into(),
            Self::RecvHeightMissing => "recv_height_missing".into(),
            Self::Ack(m) => format!("ack_{}", m.name()),
            Self::AckHeightAhead => "ack_height_ahead".into(),
            Self::AckHeightMissing => "ack_height_missing".into(),
            Self::AckBytes(i) => format!("ack_bytes_{}", ACKS.get(*i).map_or("?", |a| a.0)),
            Self::RecvData(i) => format!("recv_data_{}", RECV_DATA.get(*i).map_or("?", |d| d.name)),
            Self::IcaData(i) => format!("ica_data_{}", ICA_DATA.get(*i).map_or("?", |d| d.0)),
            Self::Transfer(i) => format!("transfer_{}", TRANSFERS.get(*i).map_or("?", |t| t.name)),
            Self::Timeout(m) => format!("timeout_{}", m.name()),
            Self::TimeoutOneProof => "timeout_one_proof".into(),
            Self::TimeoutNonAdjacentLeft => "timeout_non_adjacent_left".into(),
            Self::TimeoutOtherKey(k) => format!("timeout_other_key_{k}"),
            Self::TimeoutHeightAhead => "timeout_height_ahead".into(),
            Self::TimeoutHeightMissing => "timeout_height_missing".into(),
            Self::TimeoutValid(m, _) => format!("timeout_valid_{}", m.name()),
        }
    }
}

/// The whole catalogue, in relay order: every case that leaves its packet
/// in place comes before the valid relay that consumes it.
#[must_use]
pub fn catalogue() -> Vec<(Case, Expect)> {
    let mut out: Vec<(Case, Expect)> = Exist::ALL
        .iter()
        .map(|m| (Case::Recv(*m), Expect::Fail))
        .collect();
    out.extend((0..RECV_DATA.len()).map(|i| (Case::RecvData(i), Expect::Any)));
    out.extend((0..ICA_DATA.len()).map(|i| (Case::IcaData(i), Expect::Any)));
    out.extend((0..TRANSFERS.len()).map(|i| (Case::Transfer(i), Expect::Any)));
    out.push((Case::RecvHeightAhead, Expect::Fail));
    out.push((Case::RecvHeightMissing, Expect::Fail));
    for m in [Exist::OneProof, Exist::LeafHash, Exist::TmInnerSuffix31] {
        out.push((Case::Ack(m), Expect::Fail));
    }
    out.push((Case::AckHeightAhead, Expect::Fail));
    out.push((Case::AckHeightMissing, Expect::Fail));
    out.extend((0..ACKS.len()).map(|i| (Case::AckBytes(i), Expect::Any)));
    for m in [
        Nonexist::DropLeft,
        Nonexist::DropRight,
        Nonexist::RightValueByte,
        Nonexist::RepeatPrefix {
            first: 300,
            second: Some(400),
            right: false,
        },
        Nonexist::RepeatPrefix {
            first: 3,
            second: Some(20),
            right: false,
        },
        // Grows a small backing array within twice its capacity
        // (`nextslicecap` doubles it).
        Nonexist::RepeatPrefix {
            first: 3,
            second: Some(10),
            right: false,
        },
        Nonexist::RepeatPrefix {
            first: 10,
            second: Some(12),
            right: true,
        },
        Nonexist::RepeatPrefix {
            first: 300,
            second: Some(2000),
            right: true,
        },
    ] {
        out.push((Case::Timeout(m), Expect::Fail));
    }
    out.push((Case::TimeoutOneProof, Expect::Fail));
    out.push((Case::TimeoutNonAdjacentLeft, Expect::Fail));
    out.push((Case::TimeoutOtherKey("a"), Expect::Fail));
    out.push((Case::TimeoutOtherKey("zzzz"), Expect::Fail));
    out.push((Case::TimeoutHeightAhead, Expect::Fail));
    out.push((Case::TimeoutHeightMissing, Expect::Fail));
    let valid = [
        Nonexist::RepeatPrefix {
            first: 40,
            second: None,
            right: false,
        },
        Nonexist::RepeatPrefix {
            first: 40,
            second: None,
            right: true,
        },
        Nonexist::RepeatPrefix {
            first: 2,
            second: None,
            right: false,
        },
        Nonexist::GroupField,
    ];
    for (i, m) in valid.into_iter().enumerate() {
        out.push((Case::TimeoutValid(m, i), Expect::Ok));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ibcmock::Cp;

    const KEYS: [&str; 6] = [
        "acks/ports/transfer/channels/channel-7/sequences/1",
        "channelEnds/ports/transfer/channels/channel-7",
        "commitments/ports/transfer/channels/channel-7/sequences/1",
        "connections/connection-0",
        "receipts/ports/transfer/channels/channel-7/sequences/1",
        "zzfuzz/sentinel",
    ];
    const ABSENT: &str = "receipts/ports/transfer/channels/channel-7/sequences/2";

    fn chain() -> Cp {
        let mut cp = Cp::new();
        for (i, k) in KEYS.iter().enumerate() {
            cp.put(k, Some(vec![u8::try_from(i).unwrap_or(0) + 1; 9]));
        }
        cp.put_in("upgrade", "x", Some(vec![1]));
        cp.commit(10);
        cp
    }

    fn path(key: &str) -> celestia_proto::ibc::core::commitment::v1::MerklePath {
        x_ibc::commitment::apply_prefix(
            Some(&celestia_proto::ibc::core::commitment::v1::MerklePrefix {
                key_prefix: b"ibc".to_vec(),
            }),
            &[key.to_owned()],
        )
        .unwrap_or_default()
    }

    fn member(cp: &Cp, proof: &[u8], key: &str, value: &[u8]) -> Result<(), String> {
        let p = x_ibc::commitment::decode_proof(proof).map_err(|e| e.to_string())?;
        x_ibc::commitment::verify_membership(
            &p,
            &x_ibc::commitment::sdk_specs(),
            &cp.app_hash(cp.height()),
            &path(key),
            value,
        )
        .map_err(|e| e.to_string())
    }

    fn absent(cp: &Cp, proof: &[u8], key: &str) -> Result<(), String> {
        let p = x_ibc::commitment::decode_proof(proof).map_err(|e| e.to_string())?;
        x_ibc::commitment::verify_non_membership(
            &p,
            &x_ibc::commitment::sdk_specs(),
            &cp.app_hash(cp.height()),
            &path(key),
            proof,
        )
        .map_err(|e| e.to_string())
    }

    #[test]
    fn every_exist_mutation_changes_a_valid_proof_into_a_rejected_one() {
        let cp = chain();
        let key = KEYS[2];
        let proof = cp.proof(key);
        let value = vec![3; 9];
        member(&cp, &proof, key, &value).expect("unmutated proof verifies");
        for m in Exist::ALL {
            let mutated = mutate_exist(&proof, m).unwrap_or_else(|| panic!("{m:?} applies"));
            assert_ne!(mutated, proof, "{m:?} changes the proof");
            assert!(
                member(&cp, &mutated, key, &value).is_err(),
                "{m:?} must be rejected"
            );
        }
    }

    #[test]
    fn exist_mutations_change_the_named_field() {
        let cp = chain();
        let proof = cp.proof(KEYS[2]);
        let get = |m| decode(&mutate_exist(&proof, m).unwrap_or_default()).unwrap_or_default();
        let exist = |ps: &[CommitmentProof], i: usize| match ps[i].proof.clone() {
            Some(Proof::Exist(e)) => e,
            _ => panic!("exist proof"),
        };
        let leaf = |m| exist(&get(m), 0).leaf.unwrap_or_default();
        assert_eq!(leaf(Exist::LeafHash).hash, 2);
        assert_eq!(leaf(Exist::LeafRequire32).length, 7);
        assert_eq!(leaf(Exist::LeafRequire32).prehash_key, 1);
        assert_eq!(leaf(Exist::LeafRequire64).prehash_value, 2);
        assert_eq!(leaf(Exist::LeafPrefixInVarint).prefix, [0, 0, 0x80]);
        assert_eq!(leaf(Exist::LeafPrefixTenByteVarint).prefix.len(), 12);
        assert!(exist(&get(Exist::KeyEmpty), 0).key.is_empty());
        let inner = |m, i| exist(&get(m), i).path[0].clone();
        assert_eq!(inner(Exist::InnerHeightZero, 0).prefix[0], 0);
        assert_eq!(inner(Exist::TmInnerSuffix31, 1).suffix.len(), 31);
        assert_eq!(inner(Exist::TmInnerPrefixLong, 1).prefix.len(), 34);
        assert_eq!(inner(Exist::TmInnerPrefixLeaf, 1).prefix[0], 0);
        assert_eq!(
            exist(&get(Exist::TmLeafPrefix), 1)
                .leaf
                .unwrap_or_default()
                .prefix[0],
            1
        );
        assert_eq!(get(Exist::OneProof).len(), 1);
        assert_eq!(get(Exist::ThreeProofs).len(), 3);
    }

    #[test]
    fn nonexist_mutations_reject_an_interior_key() {
        let cp = chain();
        let proof = cp.proof(ABSENT);
        absent(&cp, &proof, ABSENT).expect("unmutated proof verifies");
        let rejected = catalogue().into_iter().filter_map(|(c, _)| match c {
            Case::Timeout(m) => Some(m),
            _ => None,
        });
        for m in rejected {
            let mutated = mutate_nonexist(&proof, m).unwrap_or_else(|| panic!("{m:?} applies"));
            assert!(
                absent(&cp, &mutated, ABSENT).is_err(),
                "{m:?} must be rejected"
            );
        }
        let other = cp.proof(KEYS[1]);
        let left = nonexist_with_left(&proof, &other).expect("left replaced");
        assert!(absent(&cp, &left, ABSENT).is_err(), "non-adjacent left");
        for key in ["a", "zzzz"] {
            assert!(
                absent(&cp, &cp.proof(key), ABSENT).is_err(),
                "proof of {key}"
            );
        }
    }

    #[test]
    fn catalogue_uses_each_timeout_packet_once_and_last() {
        let cases = catalogue();
        let valid: Vec<usize> = cases
            .iter()
            .filter_map(|(c, _)| match c {
                Case::TimeoutValid(_, i) => Some(*i),
                _ => None,
            })
            .collect();
        assert_eq!(valid, (0..TIMEOUT_PACKETS).collect::<Vec<_>>());
        let first_valid = cases
            .iter()
            .position(|(c, _)| matches!(c, Case::TimeoutValid(..)))
            .unwrap_or(0);
        assert!(
            cases[first_valid..]
                .iter()
                .all(|(c, e)| matches!(c, Case::TimeoutValid(..)) && *e == Expect::Ok)
        );
        let names: std::collections::BTreeSet<String> =
            cases.iter().map(|(c, _)| c.name()).collect();
        assert_eq!(names.len(), cases.len(), "case names are unique");
        assert!(
            cases
                .iter()
                .any(|(c, _)| *c == Case::AckBytes(ACKS.len() - 1))
        );
    }

    #[test]
    fn wire_variants_keep_a_valid_proof_valid() {
        let cp = chain();
        let proof = cp.proof(ABSENT);
        let valid = catalogue().into_iter().filter_map(|(c, _)| match c {
            Case::TimeoutValid(m, _) => Some(m),
            _ => None,
        });
        for m in valid {
            let mutated = mutate_nonexist(&proof, m).unwrap_or_else(|| panic!("{m:?} applies"));
            assert_ne!(mutated, proof);
            absent(&cp, &mutated, ABSENT).unwrap_or_else(|e| panic!("{m:?}: {e}"));
        }
        // The repeated field: two prefix entries, the last one decoded.
        let raw = raw_inner_op(
            &InnerOp {
                hash: 1,
                prefix: vec![1, 2],
                suffix: vec![],
            },
            &[vec![9; 5], vec![1, 2]],
            false,
        );
        assert_eq!(
            InnerOp::decode(raw.as_slice()).unwrap_or_default().prefix,
            [1, 2]
        );
        assert_eq!(raw.iter().filter(|&&b| b == 0x12).take(3).count(), 2);
    }
}
