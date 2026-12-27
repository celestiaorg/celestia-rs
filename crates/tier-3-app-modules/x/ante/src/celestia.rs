//! celestia-app decorators (`app/ante`, `x/blob/ante`, `x/fibre/ante`) and
//! ibc-go's `RedundantRelayDecorator`.

use celestia_proto::Any;
use celestia_proto::celestia::blob::v1::MsgPayForBlobs;
use celestia_proto::celestia::fibre::v1::{MsgDepositToEscrow, MsgPayForFibre};
use celestia_proto::hyperlane::core::interchain_security::v1::{
    MsgCreateMerkleRootMultisigIsm, MsgCreateMessageIdMultisigIsm,
};
use celestia_proto::hyperlane::core::v1::MsgProcessMessage;
use celestia_proto::ibc::applications::interchain_accounts::host::v1::MsgModuleQuerySafe;
use kvstore::GasMeter;
use prost::{Message, Name};
use sdk::error::sdk as errs;
use sdk::tx::Tx;
use sdk::{Context, ExecMode, SdkError};

use crate::deps::{AnteDeps, IbcPacketMsg};
use crate::{Fail, R, consume_gas, idx, is_check_tx, is_recheck_tx, txview};

/// `MsgPayForBlobs` type URL.
pub const PFB_TYPE_URL: &str = "/celestia.blob.v1.MsgPayForBlobs";
/// `MsgPayForFibre` type URL.
pub const PFF_TYPE_URL: &str = "/celestia.fibre.v1.MsgPayForFibre";
/// `MsgExec` type URL.
pub const MSG_EXEC_TYPE_URL: &str = "/cosmos.authz.v1beta1.MsgExec";
/// gov v1 `MsgSubmitProposal` type URL.
pub const SUBMIT_PROPOSAL_TYPE_URL: &str = "/cosmos.gov.v1.MsgSubmitProposal";

/// `appconsts.GasPerBlobByte`.
pub const GAS_PER_BLOB_BYTE: u64 = 8;
/// `appconsts.SquareSizeUpperBound`.
pub const SQUARE_SIZE_UPPER_BOUND: u64 = 512;
/// `appconsts.PFFibreTxGasFixedCost`.
pub const PFF_TX_GAS_FIXED_COST: u64 = 1_378;
/// `appconsts.PFFibreGasPerValidatorSignature`.
pub const PFF_GAS_PER_VALIDATOR_SIGNATURE: u64 = 1_000;

/// `appconsts.MaxMultisigISMValidators`. `x_hyperlane::ism` applies the same
/// limit when the message runs.
pub const MULTISIG_ISM_VALIDATORS_MAX: usize = 100;

/// hyperlane-cosmos `GasPerSignatureRecovery` (`x_hyperlane::ism` charges it).
pub const GAS_PER_ISM_SIGNATURE_RECOVERY: u64 = 36_000;

const MODULE_QUERY_REQUESTS_MAX: usize = 1;
pub(crate) const SHARE_SIZE: u64 = 512;
const NAMESPACE_SIZE: u32 = 29;
const FIRST_COMPACT_SHARE_CONTENT_SIZE: u32 = 512 - NAMESPACE_SIZE - 1 - 4 - 4;
const CONTINUATION_COMPACT_SHARE_CONTENT_SIZE: u32 = 512 - NAMESPACE_SIZE - 1 - 4;
const FIRST_SPARSE_SHARE_CONTENT_SIZE: u32 = 512 - NAMESPACE_SIZE - 1 - 4;
const FIRST_SPARSE_SHARE_CONTENT_SIZE_WITH_SIGNER: u32 = 512 - NAMESPACE_SIZE - 1 - 4 - 20;
const CONTINUATION_SPARSE_SHARE_CONTENT_SIZE: u32 = 512 - NAMESPACE_SIZE - 1;

/// `share.CompactSharesNeeded`.
#[must_use]
pub fn compact_shares_needed(len: u32) -> u64 {
    if len == 0 {
        return 0;
    }
    if len < FIRST_COMPACT_SHARE_CONTENT_SIZE {
        return 1;
    }
    let rem = len - FIRST_COMPACT_SHARE_CONTENT_SIZE;
    let mut n = rem / CONTINUATION_COMPACT_SHARE_CONTENT_SIZE;
    if !rem.is_multiple_of(CONTINUATION_COMPACT_SHARE_CONTENT_SIZE) {
        n += 1;
    }
    1 + u64::from(n)
}

/// `share.SparseSharesNeeded`.
#[must_use]
pub fn sparse_shares_needed(len: u32, contains_signer: bool) -> u64 {
    if len == 0 {
        return 0;
    }
    let first = if contains_signer {
        FIRST_SPARSE_SHARE_CONTENT_SIZE_WITH_SIGNER
    } else {
        FIRST_SPARSE_SHARE_CONTENT_SIZE
    };
    if len <= first {
        return 1;
    }
    let rem = len - first;
    let mut n = rem / CONTINUATION_SPARSE_SHARE_CONTENT_SIZE;
    if !rem.is_multiple_of(CONTINUATION_SPARSE_SHARE_CONTENT_SIZE) {
        n += 1;
    }
    1 + u64::from(n)
}

/// The message as Go's decorators see it (gogoproto's decoding; see
/// `txdecode::prost_compatible`).
pub(crate) fn decode<M: Message + Default>(any: &Any) -> R<M> {
    let fixed = txdecode::prost_compatible(any);
    let any = fixed.as_ref().unwrap_or(any);
    M::decode(any.value.as_slice()).map_err(|e| Fail::Err(errs::tx_decode(e.to_string())))
}

fn is_type<M: Name>(any: &Any) -> bool {
    any.type_url == M::type_url()
}

/// `rejectWrapped`.
fn reject_wrapped(msgs: &[Any], container: &str) -> R<()> {
    for m in msgs {
        let name = match m.type_url.as_str() {
            PFB_TYPE_URL => "MsgPayForBlobs",
            PFF_TYPE_URL => "MsgPayForFibre",
            "/celestia.fibre.v1.MsgPaymentPromiseTimeout" => "MsgPaymentPromiseTimeout",
            "/celestia.fibre.v1.MsgDepositToEscrow" => "MsgDepositToEscrow",
            "/celestia.fibre.v1.MsgRequestWithdrawal" => "MsgRequestWithdrawal",
            MSG_EXEC_TYPE_URL => "MsgExec",
            SUBMIT_PROPOSAL_TYPE_URL => "MsgSubmitProposal",
            _ => continue,
        };
        return Err(
            errs::not_supported(format!("{name} inside {container} is not supported")).into(),
        );
    }
    Ok(())
}

/// celestia-app v9.0.8 `MsgExecDecorator` (app version 9): a `MsgExec` may
/// not wrap a `MsgExec` or a `MsgPayForBlobs`; `MsgSubmitProposal` is not
/// inspected.
pub fn msg_exec_v9(tx: &Tx) -> R<()> {
    for m in tx.msgs() {
        if let Some(nested) = txview::msg_exec_msgs(m)? {
            for n in &nested {
                let name = match n.type_url.as_str() {
                    MSG_EXEC_TYPE_URL => "MsgExec",
                    PFB_TYPE_URL => "MsgPayForBlobs",
                    _ => continue,
                };
                return Err(
                    errs::not_supported(format!("{name} inside MsgExec is not supported")).into(),
                );
            }
        }
    }
    Ok(())
}

/// `NestedMsgDecorator`.
pub fn nested_msg(tx: &Tx) -> R<()> {
    for m in tx.msgs() {
        if let Some(nested) = txview::msg_exec_msgs(m)? {
            reject_wrapped(&nested, "MsgExec")?;
        } else if let Some(nested) = txview::submit_proposal_msgs(m)? {
            reject_wrapped(&nested, "MsgSubmitProposal")?;
        }
    }
    Ok(())
}

/// Messages that are routed but can never succeed with celestia-app's
/// configuration: no evidence router, an empty gov legacy proposal router,
/// vesting handlers that always fail, and channel callbacks that reject
/// user-initiated close and host-initiated upgrades.
const UNSUPPORTED_TYPE_URLS: [&str; 7] = [
    "/cosmos.evidence.v1beta1.MsgSubmitEvidence",
    "/cosmos.gov.v1.MsgExecLegacyContent",
    "/cosmos.gov.v1beta1.MsgSubmitProposal",
    "/cosmos.vesting.v1beta1.MsgCreatePeriodicVestingAccount",
    "/cosmos.vesting.v1beta1.MsgCreatePermanentLockedAccount",
    "/ibc.core.channel.v1.MsgChannelCloseInit",
    "/ibc.core.channel.v1.MsgChannelUpgradeInit",
];

fn reject_unsupported(msgs: &[Any], location: &str) -> R<()> {
    match msgs
        .iter()
        .find(|m| UNSUPPORTED_TYPE_URLS.contains(&m.type_url.as_str()))
    {
        Some(m) => {
            Err(errs::not_supported(format!("{}{location} is not supported", m.type_url)).into())
        }
        None => Ok(()),
    }
}

/// `UnsupportedMsgDecorator` (app version 12): reject the messages in
/// [`UNSUPPORTED_TYPE_URLS`] at the top level, then inside a `MsgExec` or
/// gov v1 `MsgSubmitProposal`.
pub fn unsupported_msg(tx: &Tx) -> R<()> {
    reject_unsupported(tx.msgs(), "")?;
    for m in tx.msgs() {
        if let Some(nested) = txview::msg_exec_msgs(m)? {
            reject_unsupported(&nested, " inside MsgExec")?;
        } else if let Some(nested) = txview::submit_proposal_msgs(m)? {
            reject_unsupported(&nested, " inside MsgSubmitProposal")?;
        }
    }
    Ok(())
}

/// `FibreLegacyEscrowDecorator` (celestia-app v10.6.0): reject deposits
/// which would require a v12 migration outside consensus execution.
pub fn fibre_legacy_escrow(ctx: &Context<'_>, tx: &Tx) -> R<()> {
    if !matches!(
        ctx.mode,
        ExecMode::Check | ExecMode::ReCheck | ExecMode::Simulate | ExecMode::PrepareProposal
    ) {
        return Ok(());
    }
    for any in tx.gogo_msgs() {
        if !is_type::<MsgDepositToEscrow>(any) {
            continue;
        }
        let msg: MsgDepositToEscrow = decode(any)?;
        let address = txview::acc_address_from_bech32(&msg.signer).map_err(|e| {
            Fail::Err(errs::invalid_address(format!(
                "invalid signer address: {}",
                e.log
            )))
        })?;
        let canonical = txview::bytes_to_bech32(&address);
        if msg.signer != canonical {
            return Err(errs::invalid_address(format!(
                "signer {} is not canonical, use {canonical}",
                msg.signer
            ))
            .into());
        }
        let denom = msg
            .amount
            .as_ref()
            .map_or("", |amount| amount.denom.as_str());
        if denom != "utia" {
            return Err(errs::invalid_coins(format!(
                "escrow deposits must be in utia, got {denom}"
            ))
            .into());
        }
    }
    Ok(())
}

/// `PayForFibreMessage`: the tx's only message, if it is a
/// `MsgPayForFibre`.
pub fn pay_for_fibre_message(tx: &Tx) -> R<Option<MsgPayForFibre>> {
    match tx.msgs() {
        [m] if m.type_url == PFF_TYPE_URL => Ok(Some(decode(m)?)),
        _ => Ok(None),
    }
}

/// `FibreSignatureGasDecorator`.
pub fn fibre_signature_gas(ctx: &mut Context<'_>, tx: &Tx) -> R<()> {
    if let Some(msg) = pay_for_fibre_message(tx)? {
        let n = msg.validator_signatures.len() as u64;
        consume_gas(
            ctx,
            PFF_TX_GAS_FIXED_COST.wrapping_add(n.wrapping_mul(PFF_GAS_PER_VALIDATOR_SIGNATURE)),
            "ante verify: pay for fibre validator signatures",
        )?;
    }
    Ok(())
}

/// `GasToConsume` (uint64 arithmetic wraps like Go). `counts_signer`:
/// share version 1 blobs count their signer bytes (go-square v3 and later,
/// [`sdk::version::Release::blob_shares_count_signer`]); go-square v2 reads
/// only the sizes.
fn pfb_gas(pfb: &MsgPayForBlobs, counts_signer: bool) -> R<u64> {
    let mut shares: u64 = 0;
    for (i, size) in pfb.blob_sizes.iter().enumerate() {
        let signer = counts_signer && *idx(&pfb.share_versions, i)? == 1;
        shares = shares.wrapping_add(sparse_shares_needed(*size, signer));
    }
    Ok(shares
        .wrapping_mul(SHARE_SIZE)
        .wrapping_mul(GAS_PER_BLOB_BYTE))
}

fn validate_pfb_has_enough_gas(msgs: &[Any], tx_gas: u64, counts_signer: bool) -> R<()> {
    for m in msgs {
        if let Some(nested) = txview::msg_exec_msgs(m)? {
            validate_pfb_has_enough_gas(&nested, tx_gas, counts_signer)?;
        }
        if is_type::<MsgPayForBlobs>(m) {
            let pfb: MsgPayForBlobs = decode(m)?;
            let need = pfb_gas(&pfb, counts_signer)?;
            if need > tx_gas {
                return Err(errs::insufficient_fee(format!(
                    "not enough gas to pay for blobs (minimum: {need}, got: {tx_gas})"
                ))
                .into());
            }
        }
    }
    Ok(())
}

/// The gas that a tx has left to pay for its blobs. Simulation is without
/// limit in Go. Its local budget bounds execution and is not the tx's gas.
pub(crate) fn blob_gas(ctx: &Context<'_>) -> u64 {
    if ctx.mode == ExecMode::Simulate {
        return u64::MAX;
    }
    ctx.gas.remaining().unwrap_or(u64::MAX)
}

/// `MinGasPFBDecorator`.
pub fn min_gas_pfb(ctx: &mut Context<'_>, tx: &Tx) -> R<()> {
    if is_recheck_tx(ctx.mode) || ctx.height() == 0 {
        return Ok(());
    }
    let remaining = blob_gas(ctx);
    let counts_signer = ctx.release().blob_shares_count_signer();
    validate_pfb_has_enough_gas(tx.msgs(), remaining, counts_signer)
}

/// `blobtypes.ErrBlobsTooLarge`.
fn blobs_too_large(log: String) -> SdkError {
    SdkError::new("blob", 11139, format!("{log}: blob(s) too large"))
}

fn validate_blob_shares(msgs: &[Any], tx_size: u32, max_shares: u64, counts_signer: bool) -> R<()> {
    for m in msgs {
        if let Some(nested) = txview::msg_exec_msgs(m)? {
            validate_blob_shares(&nested, tx_size, max_shares, counts_signer)?;
        }
        if is_type::<MsgPayForBlobs>(m) {
            let pfb: MsgPayForBlobs = decode(m)?;
            let mut need = compact_shares_needed(tx_size);
            for (i, size) in pfb.blob_sizes.iter().enumerate() {
                let signer = counts_signer && *idx(&pfb.share_versions, i)? == 1;
                need += sparse_shares_needed(*size, signer);
            }
            if need > max_shares {
                return Err(blobs_too_large(format!(
                    "the number of shares occupied by blobs in this MsgPayForBlobs {need} exceeds the max number of shares available for blob data {max_shares}"
                ))
                .into());
            }
        }
    }
    Ok(())
}

/// `BlobShareDecorator` (CheckTx only).
pub fn blob_share(ctx: &mut Context<'_>, tx: &Tx, deps: &impl AnteDeps) -> R<()> {
    if !is_check_tx(ctx.mode) {
        return Ok(());
    }
    let Ok(tx_size) = u32::try_from(ctx.tx_bytes.len()) else {
        return Err(blobs_too_large("the tx size exceeds the max uint32".into()).into());
    };
    let gov_max = deps.blob_gov_max_square_size(ctx)?;
    let release = ctx.release();
    let square = gov_max.min(release.square_size_upper_bound());
    validate_blob_shares(
        tx.msgs(),
        tx_size,
        square * square,
        release.blob_shares_count_signer(),
    )
}

fn with_infinite_gas<T>(
    ctx: &mut Context<'_>,
    f: impl FnOnce(&mut Context<'_>) -> Result<T, SdkError>,
) -> Result<T, SdkError> {
    let saved = std::mem::replace(&mut ctx.gas, GasMeter::infinite());
    let r = f(ctx);
    ctx.gas = saved;
    r
}

/// `SimulateSequenceDecorator`: lift lagging signer accounts in the
/// simulation branch without charging gas for the account accesses.
pub(crate) fn simulate_sequence(
    ctx: &mut Context<'_>,
    tx: &Tx,
    pending_next_sequence: &dyn Fn(&[u8]) -> Option<u64>,
) -> sdk::Result<()> {
    let Ok(signers) = txview::signers(tx) else {
        return Ok(());
    };
    with_infinite_gas(ctx, |ctx| {
        for signer in signers {
            let Some(mut account) = x_auth::get_account(ctx, &signer)? else {
                continue;
            };
            let Some(next) = pending_next_sequence(&signer) else {
                continue;
            };
            if next <= account.sequence() {
                continue;
            }
            if matches!(account, x_auth::Account::Interchain(_)) {
                return Err(SdkError::new(
                    "interchainaccounts",
                    14,
                    "cannot set sequence number for interchain account: interchain account does not support this action",
                ));
            }
            account.base_mut().sequence = next;
            x_auth::set_account(ctx, &account)?;
        }
        Ok(())
    })
}

/// `FibreStatefulValidationDecorator` (CheckTx and ReCheckTx only).
pub fn fibre_stateful_validation(
    ctx: &mut Context<'_>,
    tx: &Tx,
    simulate: bool,
    deps: &impl AnteDeps,
) -> R<()> {
    let Some(msg) = pay_for_fibre_message(tx)? else {
        return Ok(());
    };
    if simulate || !is_check_tx(ctx.mode) {
        return Ok(());
    }
    let promise = msg.payment_promise.clone().unwrap_or_default();
    with_infinite_gas(ctx, |c| deps.fibre_validate_payment_promise(c, &promise))?;
    Ok(())
}

/// `NewPffSigCacheKey`: sha256 of the message without its signer.
#[must_use]
pub fn pff_sig_cache_key(msg: &MsgPayForFibre) -> [u8; 32] {
    let cert = MsgPayForFibre {
        signer: String::new(),
        payment_promise: Some(msg.payment_promise.clone().unwrap_or_default()),
        validator_signatures: msg.validator_signatures.clone(),
    };
    hash::sha256(&cert.encode_to_vec())
}

/// `FibreSignatureVerificationDecorator` (skipped in simulation and
/// FinalizeBlock; v12 also skips ReCheckTx).
pub fn fibre_sig_verification(
    ctx: &mut Context<'_>,
    tx: &Tx,
    simulate: bool,
    deps: &impl AnteDeps,
) -> R<()> {
    let Some(msg) = pay_for_fibre_message(tx)? else {
        return Ok(());
    };
    if simulate || ctx.mode == ExecMode::Finalize {
        return Ok(());
    }
    let version =
        sdk::version::executing(ctx.consensus_params.version.as_ref().map_or(0, |v| v.app));
    let v12 = sdk::version::is_v12(version);
    if v12 && ctx.mode == ExecMode::ReCheck {
        return Ok(());
    }
    let mut key = pff_sig_cache_key(&msg);
    if v12 {
        // A pre-upgrade cache entry verified a different historical height.
        let mut digest = hash::Sha256Hasher::new();
        digest.update(b"fibre-v12");
        digest.update(&key);
        key = digest.finalize();
    }
    if deps.pff_sig_cached(&key) {
        if v12 {
            let height = msg.payment_promise.as_ref().map_or(0, |p| p.height);
            with_infinite_gas(ctx, |c| {
                x_fibre::msgs::validate_validator_set_available(c, height)
            })?;
        }
        return Ok(());
    }
    with_infinite_gas(ctx, |c| deps.fibre_validate_signatures(c, &msg))?;
    deps.pff_sig_cache(key);
    Ok(())
}

/// `ProcessMessageSignatures`: the signatures that Hyperlane multisig ISM
/// metadata carries, from its hex length alone. The metadata is a header,
/// then whole signatures. Another layout weighs nothing.
#[must_use]
pub fn process_message_signatures(metadata: &str) -> usize {
    const MESSAGE_ID_HEADER_BYTES: usize = 68;
    const MERKLE_ROOT_HEADER_BYTES: usize = 1096;
    const SIGNATURE_BYTES: usize = 65;
    let hex_len = metadata.strip_prefix("0x").unwrap_or(metadata).len();
    if !hex_len.is_multiple_of(2) {
        return 0;
    }
    [MESSAGE_ID_HEADER_BYTES, MERKLE_ROOT_HEADER_BYTES]
        .into_iter()
        .filter_map(|header| (hex_len / 2).checked_sub(header))
        .find(|signatures| signatures.is_multiple_of(SIGNATURE_BYTES))
        .map_or(0, |signatures| signatures / SIGNATURE_BYTES)
}

/// `ISMSignatureGasDecorator`: rejects a tx whose gas limit does not cover a
/// recovery for each signature that its `MsgProcessMessage`s carry. It
/// consumes no gas: hyperlane charges each recovery when the message runs.
/// A simulated tx has no gas limit, so the simulation reports at least the
/// required gas.
pub fn ism_signature_gas(ctx: &mut Context<'_>, tx: &Tx, simulate: bool) -> R<()> {
    let signatures = ism_signature_count(tx.gogo_msgs());
    if signatures == 0 {
        return Ok(());
    }
    // The tx size bounds the count, so the product cannot overflow.
    let required = signatures as u64 * GAS_PER_ISM_SIGNATURE_RECOVERY;
    if simulate {
        ctx.gas.set_floor(required);
        return Ok(());
    }
    let gas_limit = txview::gas(tx)?;
    if gas_limit < required {
        return Err(errs::out_of_gas(format!(
            "gas limit {gas_limit} is below the {required} required for {signatures} ISM signatures"
        ))
        .into());
    }
    Ok(())
}

/// `ismSignatureCount`: one level of `MsgExec`, whose nesting ante rejects.
/// An exec with undecodable messages counts as zero.
fn ism_signature_count(msgs: &[Any]) -> usize {
    msgs.iter()
        .map(|msg| match txview::msg_exec_msgs(msg) {
            Ok(Some(nested)) => nested
                .iter()
                .filter(|inner| inner.type_url == MsgProcessMessage::type_url())
                .filter_map(txdecode::prost_compatible)
                .map(|inner| carried_ism_signatures(&inner))
                .sum(),
            Ok(None) => carried_ism_signatures(msg),
            Err(_) => 0,
        })
        .sum()
}

fn carried_ism_signatures(msg: &Any) -> usize {
    match msg.unpack::<MsgProcessMessage>() {
        Some(Ok(process)) => process_message_signatures(&process.metadata),
        _ => 0,
    }
}

/// `MultisigISMValidatorsDecorator`: rejects a multisig ISM with too many
/// validators, also one level inside a `MsgExec` or `MsgSubmitProposal`
/// (ante rejects deeper nesting).
pub fn multisig_ism_validators(tx: &Tx) -> R<()> {
    for msg in tx.gogo_msgs() {
        check_multisig_validators(msg)?;
        let nested = match txview::msg_exec_msgs(msg)? {
            Some(nested) => Some(nested),
            None => txview::submit_proposal_msgs(msg)?,
        };
        for inner in nested.iter().flatten() {
            if is_multisig_ism(inner)
                && let Some(inner) = txdecode::prost_compatible(inner)
            {
                check_multisig_validators(&inner)?;
            }
        }
    }
    Ok(())
}

fn is_multisig_ism(msg: &Any) -> bool {
    is_type::<MsgCreateMessageIdMultisigIsm>(msg) || is_type::<MsgCreateMerkleRootMultisigIsm>(msg)
}

/// `checkMultisigValidators`.
fn check_multisig_validators(msg: &Any) -> R<()> {
    let count = if is_type::<MsgCreateMessageIdMultisigIsm>(msg) {
        decode::<MsgCreateMessageIdMultisigIsm>(msg)?
            .validators
            .len()
    } else if is_type::<MsgCreateMerkleRootMultisigIsm>(msg) {
        decode::<MsgCreateMerkleRootMultisigIsm>(msg)?
            .validators
            .len()
    } else {
        return Ok(());
    };
    if count > MULTISIG_ISM_VALIDATORS_MAX {
        return Err(errs::invalid_request(format!(
            "multisig ISM has {count} validators, limit is {MULTISIG_ISM_VALIDATORS_MAX}"
        ))
        .into());
    }
    Ok(())
}

/// The request limit shared by v11 local admission and v12 ante. The
/// nested message decorator reports undecodable inner messages.
pub fn validate_module_query_requests(msgs: &[Any]) -> sdk::Result<()> {
    for msg in msgs {
        check_module_query_requests(msg)?;
        let nested = txview::msg_exec_msgs(msg).and_then(|exec| match exec {
            Some(msgs) => Ok(Some(msgs)),
            None => txview::submit_proposal_msgs(msg),
        });
        if let Ok(Some(nested)) = nested {
            for inner in nested {
                if inner.type_url == MsgModuleQuerySafe::type_url()
                    && let Some(inner) = txdecode::prost_compatible(&inner)
                {
                    check_module_query_requests(&inner)?;
                }
            }
        }
    }
    Ok(())
}

fn check_module_query_requests(msg: &Any) -> sdk::Result<()> {
    if let Some(Ok(query)) = msg.unpack::<MsgModuleQuerySafe>()
        && query.requests.len() > MODULE_QUERY_REQUESTS_MAX
    {
        return Err(errs::invalid_request(format!(
            "MsgModuleQuerySafe has {} requests, limit is {MODULE_QUERY_REQUESTS_MAX}",
            query.requests.len()
        )));
    }
    Ok(())
}

/// `ParamFilterDecorator.validateMsgs`.
fn validate_param_msgs(ctx: &Context<'_>, msgs: &[Any], deps: &impl AnteDeps) -> R<()> {
    if msgs.is_empty() {
        return Err(errs::invalid_request("must include at least one message").into());
    }
    for m in msgs {
        if let Some(nested) = txview::msg_exec_msgs(m)? {
            validate_param_msgs(ctx, &nested, deps)?;
        } else if let Some(nested) = txview::submit_proposal_msgs(m)? {
            validate_param_msgs(ctx, &nested, deps)?;
        } else if let Some(r) = deps.param_filter(ctx, m) {
            r?;
        }
    }
    Ok(())
}

/// `ParamFilterDecorator`.
pub fn param_filter(ctx: &Context<'_>, tx: &Tx, deps: &impl AnteDeps) -> R<()> {
    for m in tx.msgs() {
        if let Some(nested) = txview::submit_proposal_msgs(m)? {
            validate_param_msgs(ctx, &nested, deps)?;
        }
        if let Some(nested) = txview::msg_exec_msgs(m)? {
            validate_param_msgs(ctx, &nested, deps)?;
        }
    }
    Ok(())
}

/// `channeltypes.ErrRedundantTx`.
fn redundant_tx() -> SdkError {
    SdkError::new("channel", 22, "packet messages are redundant")
}

/// ibc-go `RedundantRelayDecorator` (CheckTx/ReCheckTx, not simulation).
pub fn redundant_relay(
    ctx: &mut Context<'_>,
    tx: &Tx,
    simulate: bool,
    deps: &impl AnteDeps,
) -> R<()> {
    if !is_check_tx(ctx.mode) || simulate {
        return Ok(());
    }
    let recheck = is_recheck_tx(ctx.mode);
    let mut redundancies = 0usize;
    let mut packet_msgs = 0usize;
    for m in tx.gogo_msgs() {
        let kind = match m.type_url.as_str() {
            "/ibc.core.channel.v1.MsgRecvPacket" => IbcPacketMsg::RecvPacket,
            "/ibc.core.channel.v1.MsgAcknowledgement" => IbcPacketMsg::Acknowledgement,
            "/ibc.core.channel.v1.MsgTimeout" => IbcPacketMsg::Timeout,
            "/ibc.core.channel.v1.MsgTimeoutOnClose" => IbcPacketMsg::TimeoutOnClose,
            "/ibc.core.client.v1.MsgUpdateClient" => {
                deps.ibc_update_client_check(ctx, m, recheck)?;
                continue;
            }
            // Any other message: the tx is processed regardless.
            _ => return Ok(()),
        };
        if deps.ibc_packet_is_noop(ctx, kind, m, recheck)? {
            redundancies += 1;
        }
        packet_msgs += 1;
    }
    if redundancies == packet_msgs && packet_msgs > 0 {
        return Err(redundant_tx().into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use celestia_proto::cosmos::base::v1beta1::Coin;
    use celestia_proto::cosmos::tx::v1beta1::{Fee, TxBody};
    use sdk::{Header, MultiStore};

    use super::*;

    fn deposit(signer: &str, denom: &str) -> Tx {
        deposits(&[(signer, denom)])
    }

    fn deposits(entries: &[(&str, &str)]) -> Tx {
        Tx {
            body: TxBody {
                messages: entries
                    .iter()
                    .map(|(signer, denom)| {
                        Any::pack(&MsgDepositToEscrow {
                            signer: (*signer).into(),
                            amount: Some(Coin {
                                denom: (*denom).into(),
                                amount: "1".into(),
                            }),
                        })
                    })
                    .collect(),
                ..TxBody::default()
            },
            ..Tx::default()
        }
    }

    fn result(mode: ExecMode, tx: &Tx) -> R<()> {
        let mut ms = MultiStore::new();
        let ctx = Context::new(&mut ms, Header::default(), mode);
        fibre_legacy_escrow(&ctx, tx)
    }

    /// A multisig ISM of 101 validators is rejected at the top level and one
    /// level inside a `MsgExec` or `MsgSubmitProposal`.
    #[test]
    fn multisig_isms_have_at_most_100_validators() {
        let message_id = |count| {
            Any::pack(&MsgCreateMessageIdMultisigIsm {
                validators: vec![String::new(); count],
                ..Default::default()
            })
        };
        let merkle_root = |count| {
            Any::pack(&MsgCreateMerkleRootMultisigIsm {
                validators: vec![String::new(); count],
                ..Default::default()
            })
        };
        let proposal = |msg| {
            Any::pack(&celestia_proto::cosmos::gov::v1::MsgSubmitProposal {
                messages: vec![msg],
                ..Default::default()
            })
        };
        let run = |msg: Any| multisig_ism_validators(&tx_of(vec![msg]));
        let at_and_over: [&dyn Fn(usize) -> Any; 6] = [
            &message_id,
            &merkle_root,
            &|count| msg_exec(vec![message_id(count)]),
            &|count| msg_exec(vec![merkle_root(count)]),
            &|count| proposal(message_id(count)),
            &|count| proposal(merkle_root(count)),
        ];
        for (i, msg) in at_and_over.iter().enumerate() {
            assert!(run(msg(100)).is_ok(), "case {i}");
            let Err(Fail::Err(e)) = run(msg(101)) else {
                panic!("case {i}: 101 validators were accepted");
            };
            assert_eq!((e.codespace, e.code), ("sdk", 18));
            assert_eq!(
                e.log,
                "multisig ISM has 101 validators, limit is 100: invalid request"
            );
        }
    }

    /// The gas limit must cover a recovery for each signature, also inside a
    /// `MsgExec`. A simulation reports at least that gas instead.
    #[test]
    fn ism_signatures_need_a_covering_gas_limit() {
        let process = |signatures: usize| {
            Any::pack(&MsgProcessMessage {
                metadata: "00".repeat(68 + 65 * signatures),
                ..Default::default()
            })
        };
        let run = |msgs: Vec<Any>, gas_limit, simulate| {
            let mut tx = tx_of(msgs);
            tx.auth_info.fee = Some(Fee {
                gas_limit,
                ..Default::default()
            });
            let mut ms = MultiStore::new();
            let mut ctx = Context::new(&mut ms, Header::default(), ExecMode::Finalize);
            let r = ism_signature_gas(&mut ctx, &tx, simulate);
            (r, ctx.gas.consumed())
        };
        let msgs = || vec![process(1), msg_exec(vec![process(2)])];
        let (r, gas) = run(msgs(), 107_999, false);
        let Err(Fail::Err(e)) = r else {
            panic!("a low gas limit was accepted");
        };
        assert_eq!((e.codespace, e.code), ("sdk", 11));
        assert_eq!(
            e.log,
            "gas limit 107999 is below the 108000 required for 3 ISM signatures: out of gas"
        );
        assert_eq!(gas, 0);
        let (r, gas) = run(msgs(), 108_000, false);
        assert!(r.is_ok());
        assert_eq!(gas, 0);
        let (r, gas) = run(msgs(), 0, true);
        assert!(r.is_ok());
        assert_eq!(gas, 108_000);
        // No signatures: any gas limit passes, and none is reported.
        assert!(run(vec![process(0)], 0, false).0.is_ok());
        assert_eq!(run(vec![process(0)], 0, true).1, 0);
    }

    fn code(fail: Fail) -> (&'static str, u32) {
        match fail {
            Fail::Err(e) | Fail::ZeroCtx(e) => (e.codespace, e.code),
            Fail::Panic(_) => panic!("unexpected panic"),
        }
    }

    fn tx_of(msgs: Vec<Any>) -> Tx {
        Tx {
            body: TxBody {
                messages: msgs,
                ..TxBody::default()
            },
            ..Tx::default()
        }
    }

    fn msg_exec(msgs: Vec<Any>) -> Any {
        Any::pack(&celestia_proto::cosmos::authz::v1beta1::MsgExec {
            grantee: String::new(),
            msgs,
        })
    }

    fn submit_proposal(messages: Vec<Any>) -> Any {
        Any::pack(&celestia_proto::cosmos::gov::v1::MsgSubmitProposal {
            messages,
            ..Default::default()
        })
    }

    #[test]
    fn governance_proposals_use_chain_and_release_age_limits() {
        use celestia_proto::celestia_core_proto::tendermint::types::{
            BlockParams, EvidenceParams, ValidatorParams, VersionParams,
        };
        use celestia_proto::cosmos::{consensus, staking};

        let previous = sdk::version::app_version();
        for (release, committed, chain, seconds, blocks) in [
            (11, 11, "corto-1", 337 * 3600, 404_400),
            (11, 12, "corto-1", 337 * 3600, 404_400),
            (12, 11, "corto-1", 337 * 3600, 1_011_000),
            (12, 12, "corto-1", 600, 500),
            (12, 12, "mocha-5", 337 * 3600, 1_011_000),
        ] {
            sdk::version::set_app_version(release);
            let mut ms = MultiStore::new();
            let mut ctx = Context::new(
                &mut ms,
                Header {
                    chain_id: chain.into(),
                    ..Default::default()
                },
                ExecMode::Finalize,
            );
            ctx.consensus_params.version = Some(VersionParams { app: committed });
            let check = |m| {
                param_filter(
                    &ctx,
                    &tx_of(vec![msg_exec(vec![submit_proposal(vec![m])])]),
                    &crate::deps::StoreDeps::default(),
                )
            };
            for duration in [600, 337 * 3600] {
                let staking = Any::pack(&staking::v1beta1::MsgUpdateParams {
                    params: Some(staking::v1beta1::Params {
                        bond_denom: "utia".into(),
                        unbonding_time: Some(protobuf_wkt::Duration {
                            seconds: duration,
                            nanos: 0,
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                assert_eq!(check(staking).is_ok(), duration == seconds);
                for age in [500, 404_400, 1_011_000] {
                    let evidence = Any::pack(&consensus::v1::MsgUpdateParams {
                        block: Some(BlockParams::default()),
                        evidence: Some(EvidenceParams {
                            max_age_num_blocks: age,
                            max_age_duration: Some(protobuf_wkt::Duration {
                                seconds: duration,
                                nanos: 0,
                            }),
                            max_bytes: 1_048_576,
                        }),
                        validator: Some(ValidatorParams {
                            pub_key_types: vec!["ed25519".into()],
                        }),
                        ..Default::default()
                    });
                    assert_eq!(
                        check(evidence).is_ok(),
                        duration == seconds && age == blocks
                    );
                }
            }
        }
        sdk::version::set_app_version(previous);
    }

    /// celestia-app v4.1.0 and v5.0.12: the staking filter requires
    /// `DefaultUnbondingTime` (21 days) and the consensus filter checks only
    /// the validator params (v6.4.10 added the evidence check).
    #[test]
    fn v4_governance_filters() {
        use celestia_proto::celestia_core_proto::tendermint::types::{
            BlockParams, EvidenceParams, ValidatorParams, VersionParams,
        };
        use celestia_proto::cosmos::{consensus, staking};

        let previous = sdk::version::app_version();
        sdk::version::set_app_version(4);
        let mut ms = MultiStore::new();
        let mut ctx = Context::new(&mut ms, Header::default(), ExecMode::Finalize);
        ctx.consensus_params.version = Some(VersionParams { app: 4 });
        let check = |m| {
            param_filter(
                &ctx,
                &tx_of(vec![msg_exec(vec![submit_proposal(vec![m])])]),
                &crate::deps::StoreDeps::default(),
            )
        };
        for (duration, ok) in [(21 * 24 * 3600, true), (337 * 3600, false)] {
            let staking = Any::pack(&staking::v1beta1::MsgUpdateParams {
                params: Some(staking::v1beta1::Params {
                    bond_denom: "utia".into(),
                    unbonding_time: Some(protobuf_wkt::Duration {
                        seconds: duration,
                        nanos: 0,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
            assert_eq!(check(staking).is_ok(), ok, "{duration}");
        }
        for (pub_key_types, ok) in [(vec!["ed25519".to_owned()], true), (vec![], false)] {
            let consensus = Any::pack(&consensus::v1::MsgUpdateParams {
                block: Some(BlockParams::default()),
                evidence: Some(EvidenceParams {
                    max_age_num_blocks: 1,
                    max_age_duration: Some(protobuf_wkt::Duration {
                        seconds: 1,
                        nanos: 0,
                    }),
                    max_bytes: 1,
                }),
                validator: Some(ValidatorParams { pub_key_types }),
                ..Default::default()
            });
            assert_eq!(check(consensus).is_ok(), ok);
        }
        sdk::version::set_app_version(previous);
    }

    #[test]
    fn unsupported_msgs_are_rejected_also_when_nested() {
        use celestia_proto::cosmos::bank::v1beta1::MsgSend;
        use celestia_proto::cosmos::evidence::v1beta1::MsgSubmitEvidence;
        use celestia_proto::cosmos::gov::{v1::MsgExecLegacyContent, v1beta1};
        use celestia_proto::cosmos::vesting::v1beta1::{
            MsgCreatePeriodicVestingAccount, MsgCreatePermanentLockedAccount,
            MsgCreateVestingAccount,
        };
        use celestia_proto::ibc::core::channel::v1::{
            MsgChannelCloseConfirm, MsgChannelCloseInit, MsgChannelUpgradeInit,
        };

        let unsupported = [
            Any::pack(&MsgSubmitEvidence::default()),
            Any::pack(&MsgExecLegacyContent::default()),
            Any::pack(&v1beta1::MsgSubmitProposal::default()),
            Any::pack(&MsgCreatePeriodicVestingAccount::default()),
            Any::pack(&MsgCreatePermanentLockedAccount::default()),
            Any::pack(&MsgChannelCloseInit::default()),
            Any::pack(&MsgChannelUpgradeInit::default()),
        ];
        for msg in unsupported {
            for wrapped in [
                msg.clone(),
                msg_exec(vec![msg.clone()]),
                submit_proposal(vec![msg.clone()]),
            ] {
                let e = unsupported_msg(&tx_of(vec![wrapped])).unwrap_err();
                assert_eq!(code(e), ("sdk", 37), "{}", msg.type_url);
            }
        }
        let supported = [
            Any::pack(&MsgSend::default()),
            Any::pack(&MsgCreateVestingAccount::default()),
            Any::pack(&MsgChannelCloseConfirm::default()),
            msg_exec(vec![Any::pack(&MsgSend::default())]),
            submit_proposal(vec![Any::pack(&MsgSend::default())]),
        ];
        for msg in supported {
            assert!(unsupported_msg(&tx_of(vec![msg])).is_ok());
        }
    }

    #[test]
    fn legacy_escrow_is_filtered_only_outside_consensus_execution() {
        let canonical = txview::bytes_to_bech32(&[1; 20]);
        let uppercase = canonical.to_uppercase();
        for mode in [
            ExecMode::Check,
            ExecMode::ReCheck,
            ExecMode::Simulate,
            ExecMode::PrepareProposal,
        ] {
            assert!(result(mode, &Tx::default()).is_ok());
            assert!(result(mode, &deposit(&canonical, "utia")).is_ok());
            let e = result(mode, &deposit("invalid", "utia")).unwrap_err();
            assert_eq!(code(e), ("sdk", 7));
            let e = result(mode, &deposit(&uppercase, "utia")).unwrap_err();
            assert_eq!(code(e), ("sdk", 7));
            let e = result(mode, &deposit(&canonical, "stake")).unwrap_err();
            assert_eq!(code(e), ("sdk", 10));
            let e = result(
                mode,
                &deposits(&[(&canonical, "utia"), (&canonical, "stake")]),
            )
            .unwrap_err();
            assert_eq!(code(e), ("sdk", 10));
        }
        for mode in [ExecMode::ProcessProposal, ExecMode::Finalize] {
            assert!(result(mode, &deposit(&uppercase, "stake")).is_ok());
        }
    }
}
