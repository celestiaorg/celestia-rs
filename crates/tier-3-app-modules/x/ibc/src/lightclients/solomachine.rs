//! 06-solomachine (ibc-go v8.7.2 `modules/light-clients/06-solomachine`):
//! header and misbehaviour verification, membership proofs over
//! `TimestampedSignatureData` / `SignBytes`, and client recovery.
//!
//! Signatures are checked with the SDK public keys (`x-ante`): secp256k1,
//! secp256r1, ed25519 and `LegacyAminoPubKey` multisig.

use celestia_proto::Any;
use celestia_proto::cosmos::tx::signing::v1beta1::signature_descriptor::{Data, data};
use celestia_proto::ibc::core::client::v1::Height;
use celestia_proto::ibc::core::commitment::v1::MerklePath;
use celestia_proto::ibc::lightclients::solomachine::v3 as sm;
use prost::{Message, Name};
use sdk::{Result, SdkError};
use x_ante::pubkey::PubKey;
use x_ante::txview::SigData;

use crate::errors::{client as cerr, host as herr, solomachine as serr};

/// The bytes of the length-delimited field `num` of the gogoproto-marshaled
/// message `b` (`Marshal` writes a field once).
#[must_use]
pub fn raw_field(b: &[u8], num: u32) -> Option<&[u8]> {
    use prost::encoding::{WireType, decode_key, decode_varint};
    let mut rest = b;
    while !rest.is_empty() {
        let (tag, wire) = decode_key(&mut rest).ok()?;
        match wire {
            WireType::Varint => {
                decode_varint(&mut rest).ok()?;
            }
            WireType::SixtyFourBit => rest = rest.get(8..)?,
            WireType::ThirtyTwoBit => rest = rest.get(4..)?,
            WireType::LengthDelimited => {
                let len = usize::try_from(decode_varint(&mut rest).ok()?).ok()?;
                let (field, tail) = (rest.get(..len)?, rest.get(len..)?);
                if tag == num {
                    return Some(field);
                }
                rest = tail;
            }
            WireType::StartGroup | WireType::EndGroup => return None,
        }
    }
    None
}

/// The gogoproto `Marshal` of the public key `Any` of the solo machine
/// client state `cs` (its `XXX_unrecognized` kept).
#[must_use]
pub fn client_state_pk_raw(cs: &Any) -> Option<Vec<u8>> {
    let raw = txdecode::gogo_repack(cs).value;
    raw_field(raw_field(&raw, 3)?, 1).map(<[u8]>::to_vec)
}

/// `field` as a length-delimited protobuf field.
fn length_delimited(field: u32, b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len() + 6);
    prost::encoding::encode_key(field, prost::encoding::WireType::LengthDelimited, &mut out);
    prost::encoding::encode_varint(b.len() as u64, &mut out);
    out.extend_from_slice(b);
    out
}

/// The first of `candidates` (gogoproto-marshaled key `Any`s) that is `pk`
/// once prost drops its unknown fields.
fn matching_raw<'a>(pk: &Any, candidates: &[&'a [u8]]) -> Option<&'a [u8]> {
    candidates
        .iter()
        .copied()
        .find(|raw| Any::decode(*raw).is_ok_and(|a| &a == pk))
}

/// gogoproto `Marshal` of the client state `cs`, writing its public key
/// `Any` as the first matching candidate: Go keeps the decoded `Any`'s
/// `XXX_unrecognized` on every re-marshal (#1011). Without a match it is
/// prost's encoding (no unknown fields).
#[must_use]
pub fn encode_client_state(cs: &sm::ClientState, candidates: &[&[u8]]) -> Vec<u8> {
    let Some(c) = &cs.consensus_state else {
        return cs.encode_to_vec();
    };
    let Some(raw) = c
        .public_key
        .as_ref()
        .and_then(|pk| matching_raw(pk, candidates))
    else {
        return cs.encode_to_vec();
    };
    // Field order: `public_key` (1) is the consensus state's first field,
    // `consensus_state` (3) the client state's last.
    let mut cons = length_delimited(1, raw);
    cons.extend(
        sm::ConsensusState {
            public_key: None,
            ..c.clone()
        }
        .encode_to_vec(),
    );
    let mut out = sm::ClientState {
        consensus_state: None,
        ..cs.clone()
    }
    .encode_to_vec();
    out.extend(length_delimited(3, &cons));
    out
}

/// `HeaderData` as Go marshals it for the header's sign bytes: the new key
/// `Any` with its unknown fields.
fn header_data_bytes(h: &Header) -> Vec<u8> {
    let raw = h
        .new_public_key
        .as_ref()
        .zip(h.new_pk_raw.as_deref())
        .and_then(|(pk, raw)| matching_raw(pk, &[raw]));
    let Some(raw) = raw else {
        return sm::HeaderData {
            new_pub_key: h.new_public_key.clone(),
            new_diversifier: h.new_diversifier.clone(),
        }
        .encode_to_vec();
    };
    let mut out = length_delimited(1, raw);
    out.extend(
        sm::HeaderData {
            new_pub_key: None,
            new_diversifier: h.new_diversifier.clone(),
        }
        .encode_to_vec(),
    );
    out
}

/// `SentinelHeaderPath`.
pub const SENTINEL_HEADER_PATH: &str = "solomachine:header";

/// A solo machine `Header` and the gogoproto `Marshal` of its
/// `new_public_key` `Any`: the tx decoder keeps that `Any`'s unknown fields
/// (`XXX_unrecognized`), which Go signs over (`HeaderData`) and stores in
/// the new consensus state; prost drops them (#1011).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Header {
    /// The decoded header.
    pub header: sm::Header,
    /// The key `Any` as gogoproto marshals it (`None` when absent).
    pub new_pk_raw: Option<Vec<u8>>,
}

impl Header {
    /// gogoproto `Marshal`: the new key `Any` (field 3) with its unknown
    /// fields, between `signature` (2) and `new_diversifier` (4).
    #[must_use]
    pub fn marshal(&self) -> Vec<u8> {
        let raw = self
            .new_public_key
            .as_ref()
            .zip(self.new_pk_raw.as_deref())
            .and_then(|(pk, raw)| matching_raw(pk, &[raw]));
        let Some(raw) = raw else {
            return self.header.encode_to_vec();
        };
        let mut out = sm::Header {
            timestamp: self.timestamp,
            signature: self.signature.clone(),
            ..sm::Header::default()
        }
        .encode_to_vec();
        out.extend(length_delimited(3, raw));
        out.extend(
            sm::Header {
                new_diversifier: self.new_diversifier.clone(),
                ..sm::Header::default()
            }
            .encode_to_vec(),
        );
        out
    }
}

impl From<sm::Header> for Header {
    /// A header without its raw key (prost's form, no unknown fields).
    fn from(header: sm::Header) -> Self {
        Self {
            header,
            new_pk_raw: None,
        }
    }
}

impl std::ops::Deref for Header {
    type Target = sm::Header;
    fn deref(&self) -> &sm::Header {
        &self.header
    }
}

/// A decoded 06-solomachine client message.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientMessage {
    /// `Header`.
    Header(Box<Header>),
    /// `Misbehaviour`.
    Misbehaviour(Box<sm::Misbehaviour>),
}

impl ClientMessage {
    /// Go `%T` of the message.
    #[must_use]
    pub fn go_type(&self) -> &'static str {
        match self {
            Self::Header(_) => "*solomachine.Header",
            Self::Misbehaviour(_) => "*solomachine.Misbehaviour",
        }
    }

    /// The packed form.
    #[must_use]
    pub fn to_any(&self) -> Any {
        match self {
            Self::Header(h) => Any {
                type_url: sm::Header::type_url(),
                value: h.marshal(),
            },
            Self::Misbehaviour(m) => Any::pack(m.as_ref()),
        }
    }
}

/// `UnpackClientMessage` for the solo machine types (`None` for others).
#[must_use]
pub fn unpack_client_message(any: &Any) -> Option<Result<ClientMessage>> {
    let dec = |e: prost::DecodeError| crate::errors::ibc::unpack_any(e.to_string());
    if let Some(r) = any.unpack::<sm::Header>() {
        return Some(
            r.map(|header| {
                let raw = txdecode::gogo_repack(any).value;
                let new_pk_raw = raw_field(&raw, 3).map(<[u8]>::to_vec);
                ClientMessage::Header(Box::new(Header { header, new_pk_raw }))
            })
            .map_err(dec),
        );
    }
    if let Some(r) = any.unpack::<sm::Misbehaviour>() {
        return Some(
            r.map(|m| ClientMessage::Misbehaviour(Box::new(m)))
                .map_err(dec),
        );
    }
    None
}

/// The public key packed in `any` (`GetCachedValue().(cryptotypes.PubKey)`).
/// The tx decoder keeps a solo machine key's `Any` as received (Go stores
/// and compares those bytes), so the cached value is its gogoproto decoding.
#[must_use]
pub fn unpack_pub_key(any: &Any) -> Option<PubKey> {
    PubKey::from_any(&cached(any)).ok()
}

/// `any` with its value as gogoproto decodes it (as received when it does
/// not decode).
fn cached(any: &Any) -> std::borrow::Cow<'_, Any> {
    txdecode::prost_compatible(any).map_or(std::borrow::Cow::Borrowed(any), std::borrow::Cow::Owned)
}

/// `GetPubKey` then `err != nil || publicKey == nil || len(publicKey.Bytes())
/// == 0` of `ValidateBasic`: `Ok(true)` when the key is missing, not a
/// public key or empty. A multisig key's `Bytes()` is its amino encoding,
/// which panics on a sub-key that was never unpacked (an empty type URL:
/// `UnpackAny` leaves it nil) or has no amino registration (secp256r1).
pub fn key_missing(any: Option<&Any>) -> Result<bool> {
    fn has_empty_sub_key(any: &Any) -> bool {
        any.type_url == x_ante::pubkey::MULTISIG_TYPE_URL
            && celestia_proto::cosmos::crypto::multisig::LegacyAminoPubKey::decode(
                cached(any).value.as_slice(),
            )
            .is_ok_and(|m| {
                m.public_keys
                    .iter()
                    .any(|k| k.type_url.is_empty() || has_empty_sub_key(k))
            })
    }
    let Some(any) = any else { return Ok(true) };
    if has_empty_sub_key(any) {
        return Err(sdk::error::go_panic(
            "amino: cannot marshal a nil sub-key of a multisig public key",
        ));
    }
    let Some(pk) = unpack_pub_key(any) else {
        return Ok(true);
    };
    Ok(match &pk {
        PubKey::Secp256k1(k) | PubKey::Secp256r1(k) | PubKey::Ed25519(k) => k.is_empty(),
        PubKey::Multisig { .. } => {
            pk.amino_bytes().map_err(ante_fail)?;
            false
        }
    })
}

/// `ConsensusState.GetPubKey`.
fn consensus_pub_key(c: &sm::ConsensusState) -> Result<PubKey> {
    let Some(any) = c.public_key.as_ref() else {
        return Err(cerr::invalid_consensus(
            "consensus state PublicKey cannot be nil",
        ));
    };
    unpack_pub_key(any).ok_or_else(|| {
        cerr::invalid_consensus("consensus state PublicKey is not cryptotypes.PubKey")
    })
}

/// `ConsensusState.ValidateBasic`.
pub fn validate_consensus_state(c: &sm::ConsensusState) -> Result<()> {
    if c.timestamp == 0 {
        return Err(cerr::invalid_consensus("timestamp cannot be 0"));
    }
    if !c.diversifier.is_empty() && c.diversifier.trim().is_empty() {
        return Err(cerr::invalid_consensus(
            "diversifier cannot contain only spaces",
        ));
    }
    if key_missing(c.public_key.as_ref())? {
        return Err(cerr::invalid_consensus("public key cannot be empty"));
    }
    Ok(())
}

/// `Header.ValidateBasic`.
pub fn validate_header(h: &sm::Header) -> Result<()> {
    if h.timestamp == 0 {
        return Err(cerr::invalid_header("timestamp cannot be zero"));
    }
    if !h.new_diversifier.is_empty() && h.new_diversifier.trim().is_empty() {
        return Err(cerr::invalid_header(
            "diversifier cannot contain only spaces",
        ));
    }
    if h.signature.is_empty() {
        return Err(cerr::invalid_header("signature cannot be empty"));
    }
    if key_missing(h.new_public_key.as_ref())? {
        return Err(cerr::invalid_header("new public key cannot be empty"));
    }
    Ok(())
}

/// `SignatureAndData.ValidateBasic`.
fn validate_signature_and_data(sd: &sm::SignatureAndData) -> Result<()> {
    if sd.signature.is_empty() {
        return Err(serr::invalid_signature_and_data(
            "signature cannot be empty",
        ));
    }
    if sd.data.is_empty() {
        return Err(serr::invalid_signature_and_data(
            "data for signature cannot be empty",
        ));
    }
    if sd.path.is_empty() {
        return Err(serr::invalid_signature_and_data(
            "path for signature cannot be empty",
        ));
    }
    if sd.timestamp == 0 {
        return Err(serr::invalid_signature_and_data("timestamp cannot be 0"));
    }
    Ok(())
}

fn nil_deref() -> SdkError {
    sdk::error::go_panic("runtime error: invalid memory address or nil pointer dereference")
}

/// `Misbehaviour.ValidateBasic`.
pub fn validate_misbehaviour(m: &sm::Misbehaviour) -> Result<()> {
    if m.sequence == 0 {
        return Err(cerr::invalid_misbehaviour("sequence cannot be 0"));
    }
    let one = m.signature_one.as_ref().ok_or_else(nil_deref)?;
    validate_signature_and_data(one)
        .map_err(|e| e.wrap("signature one failed basic validation"))?;
    let two = m.signature_two.as_ref().ok_or_else(nil_deref)?;
    validate_signature_and_data(two)
        .map_err(|e| e.wrap("signature two failed basic validation"))?;
    if one.signature == two.signature {
        return Err(cerr::invalid_misbehaviour(
            "misbehaviour signatures cannot be equal",
        ));
    }
    if one.path == two.path && one.data == two.data {
        return Err(cerr::invalid_misbehaviour(
            "misbehaviour signature data must be signed over different messages",
        ));
    }
    Ok(())
}

/// `ClientMessage.ValidateBasic`.
pub fn validate_client_message(m: &ClientMessage) -> Result<()> {
    match m {
        ClientMessage::Header(h) => validate_header(h),
        ClientMessage::Misbehaviour(mb) => validate_misbehaviour(mb),
    }
}

/// Inputs up to this size decode on the caller's thread: a few hundred
/// nested levels at most.
const SIGNATURE_DATA_INLINE_BYTES_MAX: usize = 1024;

/// Stack for the decoder thread, per input byte. Each nested `Multi` level
/// takes at least 4 input bytes and runs both recursive walkers (gogoproto
/// and [`signature_data_from_canonical`]). Measured on 100 000 levels: a
/// release build needs 128 to 256 bytes per input byte, a debug build 1 to
/// 2 KiB. Both values leave a margin of 2 or more. The stack is reserved,
/// not touched: only the depth that the input reaches is used.
const SIGNATURE_DATA_STACK_BYTES_PER_INPUT_BYTE: usize =
    if cfg!(debug_assertions) { 4096 } else { 512 };

/// The smallest decoder thread stack.
const SIGNATURE_DATA_STACK_BYTES_MIN: usize = 64 << 20;

/// Calls `f` with each field of the message `buf`: its number and, for a
/// length-delimited field, its bytes. Other wire types are skipped.
fn for_each_field(
    mut buf: &[u8],
    mut f: impl FnMut(u32, &[u8]) -> Result<()>,
) -> core::result::Result<Result<()>, prost::DecodeError> {
    use prost::encoding::{DecodeContext, WireType, decode_key, decode_varint, skip_field};
    while !buf.is_empty() {
        let (number, wire_type) = decode_key(&mut buf)?;
        if wire_type != WireType::LengthDelimited {
            skip_field(wire_type, number, &mut buf, DecodeContext::default())?;
            continue;
        }
        let len = usize::try_from(decode_varint(&mut buf)?)
            .map_err(|_| prost::DecodeError::new("buffer underflow"))?;
        if len > buf.len() {
            return Err(prost::DecodeError::new("buffer underflow"));
        }
        let (value, rest) = buf.split_at(len);
        buf = rest;
        if let Err(e) = f(number, value) {
            return Ok(Err(e));
        }
    }
    Ok(Ok(()))
}

fn unmarshal_error(e: impl std::fmt::Display) -> SdkError {
    crate::errors::unregistered(format!(
        "failed to unmarshal proof into type *signing.SignatureDescriptor_Data: {e}"
    ))
}

/// prost decoding of `SignatureDescriptor.Data` in [`txdecode::gogo_unmarshal`]'s
/// form, then `signing.SignatureDataFromProto` (a nil `Sum` panics in Go).
/// Unlike `Data::decode` it has no recursion limit, like gogoproto: run it
/// on a stack sized for the input.
fn signature_data_from_canonical(bz: &[u8]) -> Result<SigData> {
    // `Data.sum` (oneof): 1 `Single`, 2 `Multi`; the last one is kept.
    let mut sum: Option<SigData> = None;
    for_each_field(bz, |number, value| {
        match number {
            1 => {
                let single = data::Single::decode(value).map_err(unmarshal_error)?;
                sum = Some(SigData::Single {
                    mode: single.mode,
                    signature: single.signature,
                });
            }
            2 => {
                let mut bitarray = None;
                let mut signatures = Vec::new();
                // `Multi`: 1 `bitarray`, 2 repeated `signatures`.
                for_each_field(value, |number, value| {
                    match number {
                        1 => {
                            let decoded =
                                celestia_proto::cosmos::crypto::multisig::v1beta1::CompactBitArray::decode(value)
                                    .map_err(unmarshal_error)?;
                            bitarray = Some(decoded);
                        }
                        2 => signatures.push(Some(signature_data_from_canonical(value)?)),
                        _ => {}
                    }
                    Ok(())
                })
                .map_err(unmarshal_error)??;
                sum = Some(SigData::Multi {
                    bitarray,
                    signatures,
                });
            }
            _ => {}
        }
        Ok(())
    })
    .map_err(unmarshal_error)??;
    sum.ok_or_else(|| sdk::error::go_panic("unexpected case <nil>"))
}

/// `UnmarshalSignatureData`. gogoproto decodes any nesting depth, so a
/// large input decodes on a thread whose stack grows with the input.
pub fn unmarshal_signature_data(bz: &[u8]) -> Result<SigData> {
    let decode = || {
        let canon = txdecode::gogo_unmarshal(&Data::full_name(), bz).map_err(unmarshal_error)?;
        signature_data_from_canonical(&canon)
    };
    if bz.len() <= SIGNATURE_DATA_INLINE_BYTES_MAX {
        return decode();
    }
    let stack_bytes = bz
        .len()
        .saturating_mul(SIGNATURE_DATA_STACK_BYTES_PER_INPUT_BYTE)
        .max(SIGNATURE_DATA_STACK_BYTES_MIN);
    txdecode::on_stack(stack_bytes, decode)
}

/// gogoproto `Unmarshal` of a `TimestampedSignatureData` proof (`Err` is
/// Go's unmarshal error; the v2 message of ibc-go v6 has the same wire).
pub fn decode_timestamped_signature_data(
    bz: &[u8],
) -> core::result::Result<sm::TimestampedSignatureData, String> {
    crate::gogo_decode(bz)
}

fn ante_fail(f: x_ante::Fail) -> SdkError {
    match f {
        x_ante::Fail::Err(e) | x_ante::Fail::ZeroCtx(e) => e,
        x_ante::Fail::Panic(p) => sdk::error::go_panic(p),
    }
}

/// `VerifySignature`.
pub fn verify_signature(pk: &PubKey, sign_bytes: &[u8], sig: &SigData) -> Result<()> {
    if matches!(pk, PubKey::Multisig { .. }) {
        let SigData::Multi { .. } = sig else {
            return Err(serr::signature_verification_failed(
                "invalid signature data type, expected *signing.MultiSignatureData, got *signing.MultiSignatureData",
            ));
        };
        return x_ante::signing::verify_multisig_with(pk, sig, &mut |_| {
            Ok(Ok(sign_bytes.to_vec()))
        })
        .map_err(ante_fail)?
        .map_err(crate::errors::unregistered);
    }
    let SigData::Single { signature, .. } = sig else {
        return Err(serr::signature_verification_failed(
            "invalid signature data type, expected *signing.SingleSignatureData, got *signing.SingleSignatureData",
        ));
    };
    if pk
        .verify_signature(sign_bytes, signature)
        .map_err(ante_fail)?
    {
        Ok(())
    } else {
        Err(serr::signature_verification_failed(""))
    }
}

fn consensus(cs: &sm::ClientState) -> Result<&sm::ConsensusState> {
    cs.consensus_state.as_ref().ok_or_else(nil_deref)
}

/// `VerifyClientMessage` for a solo machine message.
pub fn verify_client_message(cs: &sm::ClientState, msg: &ClientMessage) -> Result<()> {
    match msg {
        ClientMessage::Header(h) => verify_header(cs, h),
        ClientMessage::Misbehaviour(m) => {
            verify_signature_and_data(cs, m, m.signature_one.as_ref())
                .map_err(|e| e.wrap("failed to verify signature one"))?;
            verify_signature_and_data(cs, m, m.signature_two.as_ref())
                .map_err(|e| e.wrap("failed to verify signature two"))
        }
    }
}

fn verify_header(cs: &sm::ClientState, h: &Header) -> Result<()> {
    let cons = consensus(cs)?;
    if h.timestamp < cons.timestamp {
        return Err(cerr::invalid_header(format!(
            "header timestamp is less than to the consensus state timestamp ({} < {})",
            h.timestamp, cons.timestamp
        )));
    }
    let data = header_data_bytes(h);
    let sign_bytes = sm::SignBytes {
        sequence: cs.sequence,
        timestamp: h.timestamp,
        diversifier: cons.diversifier.clone(),
        path: SENTINEL_HEADER_PATH.as_bytes().to_vec(),
        data,
    }
    .encode_to_vec();
    let sig = unmarshal_signature_data(&h.signature)?;
    let pk = consensus_pub_key(cons)?;
    verify_signature(&pk, &sign_bytes, &sig).map_err(|e| serr::invalid_header(e.log))
}

fn verify_signature_and_data(
    cs: &sm::ClientState,
    m: &sm::Misbehaviour,
    sd: Option<&sm::SignatureAndData>,
) -> Result<()> {
    let sd = sd.ok_or_else(nil_deref)?;
    crate::gogo_decode::<MerklePath>(sd.path.as_slice()).map_err(crate::errors::unregistered)?;
    let cons = consensus(cs)?;
    let sign_bytes = sm::SignBytes {
        sequence: m.sequence,
        timestamp: sd.timestamp,
        diversifier: cons.diversifier.clone(),
        path: sd.path.clone(),
        data: sd.data.clone(),
    }
    .encode_to_vec();
    let sig = unmarshal_signature_data(&sd.signature)?;
    let pk = consensus_pub_key(cons)?;
    verify_signature(&pk, &sign_bytes, &sig)
}

/// `UpdateState`: the new consensus state from the header; returns the
/// consensus heights.
#[must_use]
pub fn update_state(cs: &sm::ClientState, h: &sm::Header) -> (sm::ClientState, Vec<Height>) {
    let mut cs = cs.clone();
    cs.sequence = cs.sequence.wrapping_add(1);
    cs.consensus_state = Some(sm::ConsensusState {
        public_key: h.new_public_key.clone(),
        diversifier: h.new_diversifier.clone(),
        timestamp: h.timestamp,
    });
    let heights = vec![Height {
        revision_number: 0,
        revision_height: cs.sequence,
    }];
    (cs, heights)
}

/// `UpdateStateOnMisbehaviour`.
#[must_use]
pub fn update_state_on_misbehaviour(cs: &sm::ClientState) -> sm::ClientState {
    let mut cs = cs.clone();
    cs.is_frozen = true;
    cs
}

/// `VerifyMembership` / `VerifyNonMembership` (`value = None`): returns the
/// client state with the sequence consumed.
pub fn verify_membership(
    cs: &sm::ClientState,
    proof: &[u8],
    path: &MerklePath,
    value: Option<&[u8]>,
) -> Result<sm::ClientState> {
    // produceVerificationArgs (the `proof == nil` check is the caller's).
    let ts = crate::gogo_decode::<sm::TimestampedSignatureData>(proof).map_err(|e| {
        crate::errors::unregistered(format!(
            "failed to unmarshal proof into type solomachine.TimestampedSignatureData: {e}"
        ))
    })?;
    if ts.signature_data.is_empty() {
        return Err(serr::invalid_proof("signature data cannot be empty"));
    }
    let sig = unmarshal_signature_data(&ts.signature_data)?;
    let cons = consensus(cs)?;
    if cons.timestamp > ts.timestamp {
        return Err(serr::invalid_proof(format!(
            "the consensus state timestamp is greater than the signature timestamp ({} >= {})",
            cons.timestamp, ts.timestamp
        )));
    }
    let pk = consensus_pub_key(cons)?;
    if path.key_path.len() != 2 {
        return Err(herr::invalid_path(format!(
            "path must be of length 2: [{}]",
            path.key_path.join(" ")
        )));
    }
    let sign_bytes = sm::SignBytes {
        sequence: cs.sequence,
        timestamp: ts.timestamp,
        diversifier: cons.diversifier.clone(),
        path: path.key_path[1].as_bytes().to_vec(),
        data: value.map(<[u8]>::to_vec).unwrap_or_default(),
    }
    .encode_to_vec();
    verify_signature(&pk, &sign_bytes, &sig)?;
    let mut cs = cs.clone();
    cs.sequence = cs.sequence.wrapping_add(1);
    if let Some(c) = cs.consensus_state.as_mut() {
        c.timestamp = ts.timestamp;
    }
    Ok(cs)
}

/// `CheckSubstituteAndUpdateState`: the recovered subject client state.
pub fn check_substitute_and_update_state(
    subject: &sm::ClientState,
    substitute: Option<&sm::ClientState>,
    substitute_go_type: &str,
) -> Result<sm::ClientState> {
    let Some(sub) = substitute else {
        return Err(cerr::invalid_client_type(format!(
            "substitute client state type {substitute_go_type}, expected  *solomachine.ClientState"
        )));
    };
    let subject_pk = consensus_pub_key(consensus(subject)?)
        .map_err(|e| e.wrap("failed to get consensus public key"))?;
    let sub_pk = consensus_pub_key(consensus(sub)?)
        .map_err(|e| e.wrap("failed to get substitute client public key"))?;
    if subject_pk == sub_pk {
        return Err(cerr::invalid_header(
            "subject and substitute have the same public key",
        ));
    }
    let mut cs = subject.clone();
    cs.sequence = sub.sequence;
    cs.consensus_state.clone_from(&sub.consensus_state);
    cs.is_frozen = false;
    Ok(cs)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Go signs and stores the header's new key `Any` with the unknown
    /// fields the tx decoder kept (`HeaderData` marshals the decoded
    /// `Any`); prost dropped them (#1011).
    #[test]
    fn header_data_keeps_new_key_unknown_fields() {
        let mut pk = Any {
            type_url: "/cosmos.crypto.secp256k1.PubKey".into(),
            value: vec![0x0a, 0x01, 2],
        }
        .encode_to_vec();
        pk.extend([0x80, 0x40, 0xff, 0x01]);
        let mut header = length_delimited(3, &pk);
        header.extend(length_delimited(4, b"d"));
        let any = Any {
            type_url: "/ibc.lightclients.solomachine.v3.Header".into(),
            value: header,
        };
        let Some(Ok(ClientMessage::Header(h))) = unpack_client_message(&any) else {
            panic!("a solo machine header");
        };
        let mut want = length_delimited(1, &pk);
        want.extend(length_delimited(2, b"d"));
        assert_eq!(header_data_bytes(&h), want);
        // Without the raw key it would be prost's form, without the field.
        let prost_form = sm::HeaderData {
            new_pub_key: h.new_public_key.clone(),
            new_diversifier: "d".into(),
        }
        .encode_to_vec();
        assert_ne!(prost_form, want);
        // The `update_client` event's header (`MarshalClientMessage`) keeps
        // the key's unknown field too.
        assert_eq!(ClientMessage::Header(h).to_any(), any);
    }
}
