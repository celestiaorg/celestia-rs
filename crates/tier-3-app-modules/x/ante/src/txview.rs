//! The `sdk.Tx` interfaces the ante decorators use (cosmos-sdk fork
//! `x/auth/tx/builder.go` wrapper, `types/tx/types.go`, `x/auth/tx/sigs.go`),
//! including the places where Go panics on malformed input.

use celestia_proto::Any;
use celestia_proto::cosmos::crypto::multisig::v1beta1::CompactBitArray;
use celestia_proto::cosmos::tx::v1beta1::{Fee, ModeInfo, mode_info};
use celestia_proto::signers::Signer;
use sdk::SdkError;
use sdk::error::sdk as errs;
use sdk::tx::Tx;

use crate::pubkey::PubKey;
use crate::{Fail, R, idx, internal, panic};

/// Bech32 prefix of account addresses.
pub const ACCOUNT_PREFIX: &str = "celestia";
/// Bech32 prefix of validator operator addresses.
pub const VALIDATOR_PREFIX: &str = "celestiavaloper";
/// `address.MaxAddrLen`.
pub const MAX_ADDR_LEN: usize = 255;

/// `tx.AuthInfo.Fee` (a nil pointer dereference in Go when absent).
pub fn fee(tx: &Tx) -> R<&Fee> {
    tx.auth_info.fee.as_ref().map_or_else(
        || panic("runtime error: invalid memory address or nil pointer dereference"),
        Ok,
    )
}

/// `GetGas`.
pub fn gas(tx: &Tx) -> R<u64> {
    Ok(fee(tx)?.gas_limit)
}

/// `address.Bech32Codec.StringToBytes`.
pub fn bech32_to_bytes(text: &str, prefix: &str) -> Result<Vec<u8>, SdkError> {
    if text.trim().is_empty() {
        return Err(internal("empty address string is not allowed"));
    }
    let (hrp, bz) = encoding::bech32::decode_and_convert(text).map_err(internal)?;
    if hrp != prefix {
        return Err(errs::logic(format!(
            "hrp does not match bech32 prefix: expected '{prefix}' got '{hrp}'"
        )));
    }
    verify_address_format(&bz)?;
    Ok(bz)
}

/// `sdk.VerifyAddressFormat`.
pub fn verify_address_format(bz: &[u8]) -> Result<(), SdkError> {
    if bz.is_empty() {
        return Err(errs::unknown_address("addresses cannot be empty"));
    }
    if bz.len() > MAX_ADDR_LEN {
        return Err(errs::unknown_address(format!(
            "address max length is {MAX_ADDR_LEN}, got {}",
            bz.len()
        )));
    }
    Ok(())
}

/// `sdk.AccAddressFromBech32`.
pub fn acc_address_from_bech32(text: &str) -> Result<Vec<u8>, SdkError> {
    if text.trim().is_empty() {
        return Err(internal("empty address string is not allowed"));
    }
    let (hrp, bz) = encoding::bech32::decode_and_convert(text).map_err(internal)?;
    if hrp != ACCOUNT_PREFIX {
        return Err(internal(format!(
            "invalid Bech32 prefix; expected {ACCOUNT_PREFIX}, got {hrp}"
        )));
    }
    verify_address_format(&bz)?;
    Ok(bz)
}

/// `Bech32Codec.BytesToString` for account addresses.
#[must_use]
pub fn bytes_to_bech32(bz: &[u8]) -> String {
    if bz.is_empty() {
        return String::new();
    }
    encoding::bech32::encode(ACCOUNT_PREFIX, bz).unwrap_or_default()
}

/// Signers of one message (`codec.GetMsgAnySigners` via `x/tx` signing
/// context).
pub fn msg_signers(any: &Any) -> Result<Vec<Vec<u8>>, SdkError> {
    if let Some(s) = v046_msg_signers(any) {
        return s;
    }
    let Some(res) = celestia_proto::signers::get_signers(&any.type_url, &any.value) else {
        return Err(internal(format!(
            "no cosmos.msg.v1.signer option found for message {}; use DefineCustomGetSigners to specify a custom getter",
            any.type_url.trim_start_matches('/')
        )));
    };
    let signers = res.map_err(|e| internal(e.to_string()))?;
    signer_bytes(&any.type_url, signers)
}

/// blobstream's `MsgRegisterEVMAddress` (celestia-app v1, executing
/// cosmos-sdk v0.46): its validator, as an account (`GetSigners`; it has
/// no `cosmos.msg.v1.signer` option). `None` for any other message or
/// outside a v0.46 block.
fn v046_msg_signers(any: &Any) -> Option<Result<Vec<Vec<u8>>, SdkError>> {
    #[derive(Clone, PartialEq, prost::Message)]
    struct RegisterEvmAddress {
        #[prost(string, tag = "1")]
        validator_address: String,
    }
    if any.type_url != "/celestia.qgb.v1.MsgRegisterEVMAddress" || !sdk::version::is_sdk_v046(0) {
        return None;
    }
    Some(
        <RegisterEvmAddress as prost::Message>::decode(any.value.as_slice())
            .map_err(|e| internal(e.to_string()))
            .and_then(|m| bech32_to_bytes(&m.validator_address, VALIDATOR_PREFIX))
            .map(|v| vec![v]),
    )
}

/// The signing context's address decoding of a message's signer fields:
/// the validator address codec for `cosmos.ValidatorAddressString`
/// signer fields, the account codec otherwise (`Bech32Codec.StringToBytes`:
/// a wrong prefix is `ErrLogic`, decoding errors plain errors).
pub fn signer_bytes(type_url: &str, signers: Vec<Signer>) -> Result<Vec<Vec<u8>>, SdkError> {
    let prefix = if crate::signing::is_validator_signer(type_url) {
        VALIDATOR_PREFIX
    } else {
        ACCOUNT_PREFIX
    };
    signers
        .into_iter()
        .map(|s| match s {
            Signer::Str(s) => bech32_to_bytes(&s, prefix),
            Signer::Raw(b) => Ok(b),
        })
        .collect()
}

/// Signers of the tx's `i`-th message as `Tx.GetSigners` computes them
/// (cosmos-proto `anyutil.Unpack`, then the signing context). A type with
/// a registered protobuf-go (pulsar) Go type is decoded with its generated
/// unmarshal, which keeps invalid UTF-8 in strings like gogoproto; any
/// other type with `dynamicpb`, which rejects invalid UTF-8 only in the
/// string fields whose resolved descriptor is proto3
/// ([`crate::getsigners_schema`]). The signers are read from the
/// normalized message (the decoded gogoproto struct; strings in Go form,
/// `gostr`) after `dynamicpb`'s check on the bytes as received.
pub fn tx_msg_signers(tx: &Tx, i: usize) -> Result<Vec<Vec<u8>>, SdkError> {
    let raw = &tx.body.messages[i];
    // cosmos-sdk v0.46 (app versions 1 to 3) calls the gogoproto
    // `GetSigners` of the message the tx decoder unpacked: no protobuf-go
    // (UTF-8, varint) checks.
    if !sdk::version::is_sdk_v046(0) {
        celestia_proto::signers::unpack_check(&raw.type_url, &raw.value).map_err(internal)?;
    }
    match tx.normalized_msgs.get(i) {
        Some(n) if n.type_url == raw.type_url => msg_signers(n),
        _ => msg_signers(raw),
    }
}

/// `Tx.GetSigners`: unique message signers in order, then the fee payer.
pub fn signers(tx: &Tx) -> Result<Vec<Vec<u8>>, SdkError> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    for i in 0..tx.msgs().len() {
        for s in tx_msg_signers(tx, i)? {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    let payer = tx.auth_info.fee.as_ref().map_or("", |f| f.payer.as_str());
    if !payer.is_empty() {
        let addr = bech32_to_bytes(payer, ACCOUNT_PREFIX)?;
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
    Ok(out)
}

/// `wrapper.FeePayer`.
pub fn fee_payer(tx: &Tx) -> R<Vec<u8>> {
    let f = fee(tx)?;
    if !f.payer.is_empty() {
        return bech32_to_bytes(&f.payer, ACCOUNT_PREFIX).or_else(|e| panic(e.log));
    }
    match signers(tx) {
        Ok(s) => Ok(idx(&s, 0)?.clone()),
        // GetSigners error → nil fee payer.
        Err(_) => Ok(Vec::new()),
    }
}

/// `wrapper.FeeGranter`.
pub fn fee_granter(tx: &Tx) -> R<Option<Vec<u8>>> {
    let f = fee(tx)?;
    if f.granter.is_empty() {
        return Ok(None);
    }
    bech32_to_bytes(&f.granter, ACCOUNT_PREFIX).map_or_else(|e| panic(e.log), |b| Ok(Some(b)))
}

/// `wrapper.GetPubKeys`.
pub fn pub_keys(tx: &Tx) -> R<Vec<Option<PubKey>>> {
    tx.auth_info
        .signer_infos
        .iter()
        .map(|si| match &si.public_key {
            None => Ok(None),
            Some(any) => PubKey::from_any(any)
                .map(Some)
                .map_err(|e| Fail::Err(errs::logic(format!("Expecting PubKey, got: {}", e.log)))),
        })
        .collect()
}

/// `signing.SignatureData`.
#[derive(Debug, Clone, PartialEq)]
pub enum SigData {
    /// `SingleSignatureData`.
    Single {
        /// Sign mode (`signing.SignMode`).
        mode: i32,
        /// Raw signature.
        signature: Vec<u8>,
    },
    /// `MultiSignatureData`.
    Multi {
        /// Signer bit array (may be nil).
        bitarray: Option<CompactBitArray>,
        /// Sub-signatures: one per `MultiSignature` entry, `None` (Go's nil
        /// interface) past the mode infos.
        signatures: Vec<Option<SigData>>,
    },
}

/// Drops nested signature data with a loop, not recursion: gogoproto
/// decodes any nesting depth, so a deep value must not overflow the stack
/// when it is dropped.
impl Drop for SigData {
    fn drop(&mut self) {
        let SigData::Multi { signatures, .. } = self else {
            return;
        };
        let mut pending: Vec<SigData> = signatures.drain(..).flatten().collect();
        while let Some(mut sig) = pending.pop() {
            if let SigData::Multi { signatures, .. } = &mut sig {
                pending.extend(signatures.drain(..).flatten());
            }
        }
    }
}

/// Visit each node, including Go's nil entries, with a heap stack. A
/// multisig can be much deeper than the public key supplied alongside it.
pub(crate) fn signature_nodes(data: Option<&SigData>) -> impl Iterator<Item = Option<&SigData>> {
    let mut pending = vec![data];
    std::iter::from_fn(move || {
        let node = pending.pop()?;
        if let Some(SigData::Multi { signatures, .. }) = node {
            pending.extend(signatures.iter().rev().map(Option::as_ref));
        }
        Some(node)
    })
}

/// `isIncompleteSignature` for both versions of the simulation decorator.
pub(crate) fn is_incomplete(data: Option<&SigData>) -> bool {
    signature_nodes(data).any(|node| match node {
        None => true,
        Some(SigData::Single { signature, .. }) => signature.is_empty(),
        Some(SigData::Multi { signatures, .. }) => signatures.is_empty(),
    })
}

/// `signing.SignatureV2`.
#[derive(Debug, Clone, PartialEq)]
pub struct SignatureV2 {
    /// Public key from the signer info.
    pub pub_key: Option<PubKey>,
    /// Signature data (`nil` when the signer info has no mode info).
    pub data: Option<SigData>,
    /// Signer sequence.
    pub sequence: u64,
}

/// `decodeMultisignatures`: a `MultiSignature` with no unknown fields.
/// Borrow each child from the original wire bytes until we reach a leaf.
pub fn decode_multisignatures(bz: &[u8]) -> Result<Vec<&[u8]>, SdkError> {
    let mut out = Vec::new();
    let mut buf = bz;
    let mut unknown = false;
    while !buf.is_empty() {
        let (key, n) = varint(buf).ok_or_else(|| internal("unexpected EOF"))?;
        buf = &buf[n..];
        // gogoproto: `int32(wire >> 3)`, so keys past `u32::MAX` truncate
        // (a field number of 1 in the low 32 bits is a signature).
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_possible_wrap,
            reason = "gogoproto computes int32(wire >> 3), which truncates and wraps the same way"
        )]
        let field = (key >> 3) as u32 as i32;
        let wire = key & 7;
        if wire == 4 {
            return Err(internal(
                "proto: MultiSignature: wiretype end group for non-group",
            ));
        }
        if field <= 0 {
            return Err(internal(format!(
                "proto: MultiSignature: illegal tag {field} (wire type {key})"
            )));
        }
        if field == 1 {
            if wire != 2 {
                return Err(internal(format!(
                    "proto: wrong wireType = {wire} for field Signatures"
                )));
            }
            let (len, n) = varint(buf).ok_or_else(|| internal("unexpected EOF"))?;
            buf = &buf[n..];
            let len = usize::try_from(len).map_err(|_| internal("invalid length"))?;
            if len > buf.len() {
                return Err(internal("unexpected EOF"));
            }
            out.push(&buf[..len]);
            buf = &buf[len..];
        } else {
            unknown = true;
            buf = skip_field(buf, wire)?;
        }
    }
    if unknown {
        return Err(internal(
            "rejecting unrecognized fields found in MultiSignature",
        ));
    }
    Ok(out)
}

fn varint(b: &[u8]) -> Option<(u64, usize)> {
    let mut v: u64 = 0;
    for (i, byte) in b.iter().enumerate().take(10) {
        v |= u64::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

fn skip_field(buf: &[u8], wire: u64) -> Result<&[u8], SdkError> {
    let eof = || internal("unexpected EOF");
    match wire {
        0 => {
            let (_, n) = varint(buf).ok_or_else(eof)?;
            Ok(&buf[n..])
        }
        1 => buf.get(8..).ok_or_else(eof),
        2 => {
            let (len, n) = varint(buf).ok_or_else(eof)?;
            let len = usize::try_from(len).map_err(|_| eof())?;
            buf.get(n..).and_then(|b| b.get(len..)).ok_or_else(eof)
        }
        5 => buf.get(4..).ok_or_else(eof),
        w => Err(internal(format!("proto: illegal wireType {w}"))),
    }
}

/// `ModeInfoAndSigToSignatureData`. Before app version 12 the mode tree can
/// be thousands of levels deep. Keep one frame per open multisig on the heap.
pub fn mode_info_to_sig_data(mi: &ModeInfo, sig: &[u8]) -> R<SigData> {
    struct Frame<'m, 's> {
        multi: &'m mode_info::Multi,
        bytes: Vec<&'s [u8]>,
        children: Vec<Option<SigData>>,
    }

    let mut pending = Vec::new();
    let mut next = (mi, sig);
    'visit: loop {
        let (mode, bytes) = next;
        let mut completed = match &mode.sum {
            Some(mode_info::Sum::Single(s)) => SigData::Single {
                mode: s.mode,
                signature: bytes.to_vec(),
            },
            Some(mode_info::Sum::Multi(multi)) => {
                let bytes = decode_multisignatures(bytes)?;
                if let Some(first) = multi.mode_infos.first() {
                    next = (first, *idx(&bytes, 0)?);
                    pending.push(Frame {
                        multi,
                        children: Vec::with_capacity(bytes.len()),
                        bytes,
                    });
                    continue;
                }
                SigData::Multi {
                    bitarray: multi.bitarray.clone(),
                    signatures: vec![None; bytes.len()],
                }
            }
            None => return panic("unexpected ModeInfo data type <nil>"),
        };
        // Finish children left-to-right. Go only checks a child's index after
        // converting earlier siblings, whose errors take precedence.
        while let Some(mut frame) = pending.pop() {
            frame.children.push(Some(completed));
            let i = frame.children.len();
            if let Some(child) = frame.multi.mode_infos.get(i) {
                next = (child, *idx(&frame.bytes, i)?);
                pending.push(frame);
                continue 'visit;
            }
            // Go leaves entries past the mode infos nil.
            frame.children.resize_with(frame.bytes.len(), || None);
            completed = SigData::Multi {
                bitarray: frame.multi.bitarray.clone(),
                signatures: frame.children,
            };
        }
        return Ok(completed);
    }
}

/// `wrapper.GetSignaturesV2`.
pub fn signatures_v2(tx: &Tx) -> R<Vec<SignatureV2>> {
    let pks = pub_keys(tx)?;
    let mut out = Vec::with_capacity(tx.auth_info.signer_infos.len());
    for (i, si) in tx.auth_info.signer_infos.iter().enumerate() {
        let pub_key = idx(&pks, i)?.clone();
        match &si.mode_info {
            None => out.push(SignatureV2 {
                pub_key,
                data: None,
                sequence: 0,
            }),
            Some(mi) => {
                let data = mode_info_to_sig_data(mi, idx(&tx.signatures, i)?)?;
                out.push(SignatureV2 {
                    pub_key,
                    data: Some(data),
                    sequence: si.sequence,
                });
            }
        }
    }
    Ok(out)
}

/// `CompactBitArray.Count` (nil → 0; may be negative for malformed input).
#[must_use]
#[expect(clippy::cast_possible_wrap, reason = "a slice length fits in i64")]
pub fn bit_count(ba: Option<&CompactBitArray>) -> i64 {
    match ba {
        None => 0,
        Some(b) if b.extra_bits_stored == 0 => (b.elems.len() as i64) * 8,
        Some(b) => (b.elems.len() as i64 - 1) * 8 + i64::from(b.extra_bits_stored),
    }
}

/// `CompactBitArray.GetIndex`.
pub fn bit_get(ba: Option<&CompactBitArray>, i: i64) -> R<bool> {
    let Some(b) = ba else {
        return Ok(false);
    };
    if i < 0 || i >= bit_count(ba) {
        return Ok(false);
    }
    let byte = *idx(&b.elems, usize::try_from(i >> 3).unwrap_or(usize::MAX))?;
    let shift = 7 - (i % 8);
    Ok(byte & (1u8 << shift) > 0)
}

/// `CompactBitArray.NumTrueBitsBefore`.
pub fn bit_num_true_before(ba: Option<&CompactBitArray>, index: i64) -> R<i64> {
    let Some(b) = ba else {
        return panic("runtime error: invalid memory address or nil pointer dereference");
    };
    let max = bit_count(ba);
    let index = index.min(max);
    let mut ones = 0i64;
    for (elem, byte) in b.elems.iter().enumerate() {
        #[expect(clippy::cast_possible_wrap, reason = "a slice index fits in i64")]
        let elem = elem as i64;
        if elem * 8 + 7 >= index {
            // Go: shift by (7 - index%8 + 1); a shift >= 8 yields 0. A
            // negative index makes Go's `%` negative and the shift > 8.
            let shift = 7 - (index % 8) + 1;
            let v = if (0..8).contains(&shift) {
                byte >> shift
            } else if shift < 0 {
                return panic("runtime error: negative shift amount");
            } else {
                0
            };
            ones += i64::from(v.count_ones());
            return Ok(ones);
        }
        ones += i64::from(byte.count_ones());
    }
    Ok(ones)
}

/// `any.unpack::<M>()` as Go holds the message (gogoproto's decoding, see
/// `txdecode::prost_compatible`): e.g. a key past `u32::MAX` is an unknown
/// field to Go, where prost fails.
fn unpack_go<M: prost::Message + prost::Name + Default>(
    any: &Any,
) -> Option<Result<M, prost::DecodeError>> {
    if any.type_url != M::type_url() {
        return None;
    }
    let fixed = txdecode::prost_compatible(any);
    fixed.as_ref().unwrap_or(any).unpack::<M>()
}

/// Unpacks `authz.MsgExec.Msgs`.
pub fn msg_exec_msgs(any: &Any) -> R<Option<Vec<Any>>> {
    use celestia_proto::cosmos::authz::v1beta1::MsgExec;
    match unpack_go::<MsgExec>(any) {
        Some(Ok(m)) => Ok(Some(m.msgs)),
        Some(Err(e)) => Err(Fail::Err(errs::tx_decode(e.to_string()))),
        None => Ok(None),
    }
}

/// Unpacks `govv1.MsgSubmitProposal.Messages`.
pub fn submit_proposal_msgs(any: &Any) -> R<Option<Vec<Any>>> {
    use celestia_proto::cosmos::gov::v1::MsgSubmitProposal;
    match unpack_go::<MsgSubmitProposal>(any) {
        Some(Ok(m)) => Ok(Some(m.messages)),
        Some(Err(e)) => Err(Fail::Err(errs::tx_decode(e.to_string()))),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use celestia_proto::cosmos::crypto::multisig::v1beta1::MultiSignature;
    use prost::Message as _;

    use super::*;

    fn single() -> ModeInfo {
        ModeInfo {
            sum: Some(mode_info::Sum::Single(mode_info::Single { mode: 1 })),
        }
    }

    fn multi(mode_infos: Vec<ModeInfo>) -> ModeInfo {
        ModeInfo {
            sum: Some(mode_info::Sum::Multi(mode_info::Multi {
                bitarray: None,
                mode_infos,
            })),
        }
    }

    #[test]
    fn multisig_entries_past_the_mode_infos_are_nil() {
        // Go: `make([]SignatureData, len(sigs))` filled per mode info.
        let sig = MultiSignature {
            signatures: vec![vec![1; 64], vec![2; 64]],
        }
        .encode_to_vec();
        let d = mode_info_to_sig_data(&multi(vec![single()]), &sig).unwrap();
        let SigData::Multi { signatures, .. } = &d else {
            unreachable!()
        };
        assert_eq!(signatures.len(), 2);
        assert!(signatures[0].is_some());
        assert!(signatures[1].is_none());
        // More mode infos than signatures: index out of range.
        let r = mode_info_to_sig_data(&multi(vec![single(), single(), single()]), &sig);
        assert!(matches!(r, Err(Fail::Panic(_))));
    }

    // Each decoded entry points inside the original wire buffer.
    #[test]
    fn multisig_signatures_borrow_their_payloads() {
        let wire = [10, 2, 1, 2, 10, 1, 3];
        let parts = decode_multisignatures(&wire).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].as_ptr_range(), wire[2..4].as_ptr_range());
        assert_eq!(parts[1].as_ptr_range(), wire[6..].as_ptr_range());
    }

    // Go visits earlier children before indexing any missing later signature.
    #[test]
    fn nested_mode_errors_precede_missing_siblings() {
        let modes = multi(vec![multi(vec![ModeInfo::default()]), single()]);
        let wire = MultiSignature {
            signatures: vec![
                MultiSignature {
                    signatures: vec![vec![]],
                }
                .encode_to_vec(),
            ],
        }
        .encode_to_vec();
        assert!(matches!(
            mode_info_to_sig_data(&modes, &wire),
            Err(Fail::Panic(message)) if message == "unexpected ModeInfo data type <nil>"
        ));
    }

    // A completed inner multisig is followed by the correct outer sibling.
    // Conversion, simulation and drop must work beyond the v12 depth limit.
    #[test]
    fn legacy_nested_modes_preserve_sibling_order() {
        let mut modes = single();
        let mut wire = vec![7];
        for _ in 0..256 {
            modes = multi(vec![modes]);
            wire = MultiSignature {
                signatures: vec![wire],
            }
            .encode_to_vec();
        }
        let modes = multi(vec![modes, single()]);
        let wire = MultiSignature {
            signatures: vec![wire, vec![9]],
        }
        .encode_to_vec();
        let data = mode_info_to_sig_data(&modes, &wire).unwrap();
        assert!(!is_incomplete(Some(&data)));
        let leaves = signature_nodes(Some(&data))
            .filter_map(|node| match node {
                Some(SigData::Single { signature, .. }) => Some(signature.as_slice()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(leaves, [&[7][..], &[9][..]]);
        let missing = mode_info_to_sig_data(&multi(Vec::new()), &wire).unwrap();
        assert!(is_incomplete(Some(&missing)));
    }

    /// Key 17179869176: gogoproto's field `int32(key >> 3)` is 2^31 - 1, an
    /// unknown field it skips; prost rejects keys past `u32::MAX`.
    const WIDE_KEY_VARINT: [u8; 6] = [0xf8, 0xff, 0xff, 0xff, 0x3f, 0x00];

    #[test]
    fn nested_msgs_are_read_as_gogoproto_decodes_them() {
        use celestia_proto::cosmos::authz::v1beta1::MsgExec;
        use celestia_proto::cosmos::gov::v1::MsgSubmitProposal;
        let inner = Any {
            type_url: "/cosmos.staking.v1beta1.MsgUndelegate".into(),
            value: Vec::new(),
        };
        let mut v = MsgSubmitProposal {
            messages: vec![inner.clone()],
            ..Default::default()
        }
        .encode_to_vec();
        v.extend_from_slice(&WIDE_KEY_VARINT);
        let prop = Any {
            type_url: "/cosmos.gov.v1.MsgSubmitProposal".into(),
            value: v,
        };
        assert!(MsgSubmitProposal::decode(prop.value.as_slice()).is_err());
        assert_eq!(
            submit_proposal_msgs(&prop).unwrap(),
            Some(vec![inner.clone()])
        );
        let mut v = MsgExec {
            grantee: "g".into(),
            msgs: vec![inner.clone()],
        }
        .encode_to_vec();
        v.extend_from_slice(&WIDE_KEY_VARINT);
        let exec = Any {
            type_url: "/cosmos.authz.v1beta1.MsgExec".into(),
            value: v,
        };
        assert_eq!(msg_exec_msgs(&exec).unwrap(), Some(vec![inner]));
    }

    #[test]
    fn multisignature_keys_truncate_to_int32() {
        // Key (1 << 35) | (1 << 3) | 2: field `int32(key >> 3)` = 1.
        let mut sig = vec![0x8a, 0x80, 0x80, 0x80, 0x80, 0x01];
        sig.extend_from_slice(&[0x02, 0xaa, 0xbb]);
        assert_eq!(
            decode_multisignatures(&sig).unwrap(),
            vec![vec![0xaa, 0xbb]]
        );
        // Field 2^31 - 1: unknown, rejected.
        let r = decode_multisignatures(&WIDE_KEY_VARINT);
        assert_eq!(
            r.unwrap_err().log,
            "rejecting unrecognized fields found in MultiSignature"
        );
        // `int32(key >> 3)` negative: illegal tag.
        let r = decode_multisignatures(&[0x80, 0x80, 0x80, 0x80, 0x40, 0x00]);
        assert_eq!(
            r.unwrap_err().log,
            "proto: MultiSignature: illegal tag -2147483648 (wire type 17179869184)"
        );
        // End group.
        let r = decode_multisignatures(&[0x0c]);
        assert_eq!(
            r.unwrap_err().log,
            "proto: MultiSignature: wiretype end group for non-group"
        );
    }

    /// The `MsgExec` of issue #60 (deliver-diff `ibc`, seed 3022, h=352):
    /// `grantee` after a key past `u32::MAX` and no `msgs`. Go holds an empty
    /// `MsgExec` (`ParamFilterDecorator`: `must include at least one
    /// message`, code 18); prost failed (code 2).
    #[test]
    fn issue_60_msg_exec() {
        let value = hex::decode(
            "f8ffffff3f010a2f63656c6573746961317474307936336d677a336768613233653976676a386a76673836616338617575306e73776a64",
        )
        .unwrap();
        let exec = Any {
            type_url: "/cosmos.authz.v1beta1.MsgExec".into(),
            value,
        };
        assert_eq!(msg_exec_msgs(&exec).unwrap(), Some(Vec::new()));
    }
}
