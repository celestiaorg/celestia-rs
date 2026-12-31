//! Query services that need the application rather than a store view:
//! the SDK tx service (`Simulate`, `TxDecode`, `TxEncode`), the node
//! service, celestia's gas estimation, and the `/custom` proof routes.
//! Registered on the same `GRPCQueryRouter` as the module services in Go.

use celestia_proto::cosmos::base::abci::v1beta1::{GasInfo, Result as SdkResult};
use celestia_proto::cosmos::base::node::v1beta1::{
    ConfigRequest, ConfigResponse, StatusRequest, StatusResponse,
};
use celestia_proto::cosmos::tx::v1beta1::{
    SimulateRequest, SimulateResponse, Tx, TxDecodeAminoRequest, TxDecodeAminoResponse,
    TxDecodeRequest, TxDecodeResponse, TxEncodeAminoRequest, TxEncodeAminoResponse,
    TxEncodeRequest, TxEncodeResponse, TxRaw,
};
use grpc_query::{Code, QResult, QueryError};
use prost::Message;
use sdk::error::sdk as errs;
use sdk::{Context, ExecMode, SdkError};

use crate::query::QueryState;
use crate::{App, tx, txpipe};

/// An app-level query handler that needs the app (it runs under the app
/// lock).
pub type AppHandler = fn(&mut App, &mut QueryState, &[u8]) -> QResult<Vec<u8>>;

/// An app-level query handler that needs only its query context (it runs
/// without the app lock).
pub type StateHandler = fn(&mut QueryState, &[u8]) -> QResult<Vec<u8>>;

/// The handler of an app-level route.
#[derive(Debug, Clone, Copy)]
pub enum AppRoute {
    /// The handler uses the app.
    App(AppHandler),
    /// The handler uses only the query context.
    State(StateHandler),
}

macro_rules! typed {
    ($f:path, $req:ty) => {{
        fn h(state: &mut QueryState, data: &[u8]) -> QResult<Vec<u8>> {
            let req = <$req>::decode(data).map_err(|e| grpc_query::decode_error(&e))?;
            Ok($f(state, req)?.encode_to_vec())
        }
        AppRoute::State(h)
    }};
}

macro_rules! typed_app {
    ($f:path, $req:ty) => {{
        fn h(app: &mut App, state: &mut QueryState, data: &[u8]) -> QResult<Vec<u8>> {
            let req = <$req>::decode(data).map_err(|e| grpc_query::decode_error(&e))?;
            Ok($f(app, state, req)?.encode_to_vec())
        }
        AppRoute::App(h)
    }};
}

/// The handler of an app-level route. `Simulate` runs on the check state
/// and `Config` reads the node's settings, so both need the app; the
/// codec services and `Status` do not.
#[must_use]
pub fn route(path: &str) -> Option<AppRoute> {
    Some(match path {
        "/cosmos.tx.v1beta1.Service/Simulate" => typed_app!(simulate_grpc, SimulateRequest),
        "/cosmos.tx.v1beta1.Service/TxDecode" => typed!(tx_decode, TxDecodeRequest),
        "/cosmos.tx.v1beta1.Service/TxEncode" => typed!(tx_encode, TxEncodeRequest),
        "/cosmos.tx.v1beta1.Service/TxDecodeAmino" => AppRoute::State(tx_decode_amino),
        "/cosmos.tx.v1beta1.Service/TxEncodeAmino" => AppRoute::State(tx_encode_amino),
        "/cosmos.base.node.v1beta1.Service/Config" => typed_app!(node_config, ConfigRequest),
        "/cosmos.base.node.v1beta1.Service/Status" => typed!(node_status, StatusRequest),
        _ => return None,
    })
}

/// `checkSimulateTxSize` (celestia-app PROTOCO-4182 patch): simulation
/// rejects a tx larger than MaxTxSize, the limit CheckTx applies, before it
/// decodes it. Simulate has no size limit of its own, and some messages hold
/// data whose decoding cost grows faster than its size.
pub fn check_simulate_tx_size(tx_bytes: &[u8]) -> Result<(), SdkError> {
    let max = crate::proposal::MAX_TX_SIZE;
    if tx_bytes.len() <= max {
        return Ok(());
    }
    Err(SdkError::new(
        "app",
        11_142,
        format!(
            "tx size {} bytes is larger than the application's configured MaxTxSize of {max} bytes: transaction size exceeds maximum allowed limit",
            tx_bytes.len()
        ),
    ))
}

/// `BaseApp.Simulate`: `runTx(execModeSimulate)` on a branch of the check
/// state that is discarded afterwards.
pub fn simulate(app: &mut App, tx_bytes: &[u8]) -> (GasInfo, Result<SdkResult, SdkError>) {
    // `simulateWithMaxTxSize`: no gas is used.
    if let Err(e) = check_simulate_tx_size(tx_bytes) {
        return (GasInfo::default(), Err(e));
    }
    sdk::version::set_app_version(app.execution_version());
    let next = app.pending_next_sequence_reader();
    let header = app.check_header.clone();
    let mut ctx = Context::new(&mut app.ms, header, ExecMode::Check);
    ctx.mode = ExecMode::Simulate;
    ctx.initial_block = app.last_height == 0;
    ctx.consensus_params = x_consensus::get_params(&mut ctx)
        .ok()
        .flatten()
        .unwrap_or_default();
    let cp = ctx.branch();
    // The tx decoder of the current app version (v9.0.8's registry at
    // app version 9).
    let app_version =
        sdk::version::executing(ctx.consensus_params.version.as_ref().map_or(0, |v| v.app));
    let (mut p, res) = tx::run_ante(
        &mut ctx,
        tx_bytes,
        txpipe::decoder(app_version),
        |ctx, tx, _| {
            x_ante::ante_simulate(ctx, tx, &txpipe::ante_deps(None), next.as_deref())
                .map(|out| out.gas_wanted)
                .map_err(|err| (err.error, err.gas_wanted))
        },
        true,
    );
    let result = match res {
        Ok(()) => tx::run_msgs(&mut ctx, &mut p, false).map(|r| {
            let msg_responses =
                celestia_proto::cosmos::base::abci::v1beta1::TxMsgData::decode(r.data.as_slice())
                    .map(|d| d.msg_responses)
                    .unwrap_or_default();
            // Go marks events for indexing only in CheckTx / FinalizeBlock
            // (`MarkEventsToIndex`); a simulation returns them unmarked.
            let mut events = r.events;
            for a in events.iter_mut().flat_map(|e| e.attributes.iter_mut()) {
                a.index = false;
            }
            #[expect(deprecated, reason = "Go still fills the deprecated Result.data field")]
            SdkResult {
                data: r.data,
                log: String::new(),
                events,
                msg_responses,
            }
        }),
        Err(e) => Err(e),
    };
    let gas = GasInfo {
        gas_wanted: p.gas_wanted,
        gas_used: p.gas.consumed(),
    };
    ctx.discard(cp);
    (gas, result)
}

/// `/app/simulate`: the JSON `SimulationResponse`.
pub fn simulate_json(app: &mut App, tx_bytes: &[u8]) -> Result<Vec<u8>, SdkError> {
    let (gas_info, result) = simulate(app, tx_bytes);
    let resp = celestia_proto::cosmos::base::abci::v1beta1::SimulationResponse {
        gas_info: Some(gas_info),
        result: Some(result?),
    };
    serde_json::to_vec(&resp).map_err(|e| errs::json_marshal(e.to_string()))
}

fn simulate_grpc(
    app: &mut App,
    _: &mut QueryState,
    req: SimulateRequest,
) -> QResult<SimulateResponse> {
    #[expect(
        deprecated,
        reason = "Go still accepts the deprecated tx field when tx_bytes is empty"
    )]
    let legacy_tx = req.tx;
    let tx_bytes = if req.tx_bytes.is_empty() {
        match &legacy_tx {
            Some(tx) => tx.encode_to_vec(),
            None => {
                return Err(QueryError::Status(
                    Code::InvalidArgument,
                    "empty txBytes is not allowed".into(),
                ));
            }
        }
    } else {
        req.tx_bytes
    };
    let (gas_info, result) = simulate(app, &tx_bytes);
    match result {
        Ok(result) => Ok(SimulateResponse {
            gas_info: Some(gas_info),
            result: Some(result),
        }),
        Err(e) => Err(QueryError::Status(
            Code::Unknown,
            format!(
                // Go formats the error with `%v`, which appends the Go
                // source location of the wrap (`[…/sigverify.go:290]`);
                // that diagnostic build identity is the documented Simulate
                // deviation in conformance/mainnet-rpc/simulation/README.md.
                "{} with gas used: '{}'",
                e.log, gas_info.gas_used
            ),
        )),
    }
}

fn tx_decode(_: &mut QueryState, req: TxDecodeRequest) -> QResult<TxDecodeResponse> {
    let decode = if sdk::version::release(0).v9_registry() {
        txdecode::default_tx_decode_v9
    } else {
        txdecode::default_tx_decode
    };
    if req.tx_bytes.is_empty() {
        return Err(QueryError::Status(
            Code::InvalidArgument,
            "invalid empty tx bytes".into(),
        ));
    }
    let tx = decode(&req.tx_bytes)?;
    Ok(TxDecodeResponse {
        tx: Some(Tx {
            body: Some(tx.body),
            auth_info: Some(tx.auth_info),
            signatures: tx.signatures,
        }),
    })
}

fn amino_error(e: legacy_amino::Error) -> QueryError {
    match e {
        legacy_amino::Error::Go(s) => QueryError::Plain(s),
        legacy_amino::Error::Panic(s) => QueryError::Panic(s),
        legacy_amino::Error::Sdk(code, s) => QueryError::Sdk(SdkError::new("sdk", code, s)),
    }
}

/// Whether field 1 occurs in `data` (gogoproto sets a present but empty
/// bytes field to `[]byte{}`, which Go's `== nil` check lets through).
fn has_field_1(mut data: &[u8]) -> bool {
    use prost::encoding::{DecodeContext, decode_key, skip_field};
    while !data.is_empty() {
        let Ok((tag, wt)) = decode_key(&mut data) else {
            return false;
        };
        if tag == 1 {
            return true;
        }
        if skip_field(wt, tag, &mut data, DecodeContext::default()).is_err() {
            return false;
        }
    }
    false
}

/// The deepest `TxDecodeAmino` accepts amino values that carry a type prefix,
/// the `StdTx` itself included (celestia-app `maxAminoNestingDepth`). A
/// `StdTx` whose message sits in n nested `MsgExec` and that has a nested
/// multisig public key measures n+3. The protobuf decoder already rejects
/// `Any` values nested deeper than 10, so no tx that the chain accepts comes
/// near this limit.
const MAX_AMINO_NESTING_DEPTH: usize = 16;

/// The length of the type prefix that amino writes before a registered
/// concrete value. A prefix never starts with 0x00.
const AMINO_PREFIX_LEN: usize = 4;

/// The length of a type prefix that amino writes after 0x00 and three
/// disambiguation bytes.
const AMINO_DISAMB_PREFIX_LEN: usize = 1 + 3 + AMINO_PREFIX_LEN;

/// Returns an error if `amino_binary` is larger than MaxTxSize or nests amino
/// values deeper than [`MAX_AMINO_NESTING_DEPTH`] (celestia-app
/// `checkTxDecodeAminoLimits`). Amino copies the remaining bytes at each
/// nesting level, so the memory it uses grows with depth times size.
fn check_tx_decode_amino_limits(amino_binary: &[u8]) -> Result<(), SdkError> {
    check_simulate_tx_size(amino_binary)?;
    check_amino_nesting_depth(amino_prefixed_body(amino_binary).unwrap_or(&[]), 1)
}

/// The fields of `value` after its amino type prefix, or `None` if `value`
/// is too short to hold a prefix (celestia-app `aminoPrefixedBody`).
fn amino_prefixed_body(value: &[u8]) -> Option<&[u8]> {
    let prefix_len = if value.first() == Some(&0x00) {
        AMINO_DISAMB_PREFIX_LEN
    } else {
        AMINO_PREFIX_LEN
    };
    value.get(prefix_len..)
}

/// Reads a varint as Go's `protowire.ConsumeVarint` does: at most 10 bytes,
/// and the 10th byte at most 1. Returns the value and its length.
fn consume_varint(bytes: &[u8]) -> Option<(u64, usize)> {
    const MAX_VARINT_LEN: usize = 10;
    let mut value: u64 = 0;
    for (index, &byte) in bytes.iter().take(MAX_VARINT_LEN).enumerate() {
        if index == MAX_VARINT_LEN - 1 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte < 0x80 {
            return Some((value, index + 1));
        }
    }
    None
}

/// Walks the protobuf wire fields of `body`, which sits at `depth`, and
/// descends into every length-delimited field as if it held a prefixed amino
/// value (celestia-app `checkAminoNestingDepth`). It returns an error when a
/// value sits deeper than [`MAX_AMINO_NESTING_DEPTH`]. It stops at bytes that
/// are not valid wire fields and leaves the error for them to amino. A field
/// holds its value's length, so each walk skips over nested values and each
/// byte is read once. The recursion is at most [`MAX_AMINO_NESTING_DEPTH`]
/// deep.
fn check_amino_nesting_depth(mut body: &[u8], depth: usize) -> Result<(), SdkError> {
    if depth > MAX_AMINO_NESTING_DEPTH {
        return Err(SdkError::new(
            "sdk",
            18,
            format!("amino nesting depth exceeds {MAX_AMINO_NESTING_DEPTH}: invalid request"),
        ));
    }
    while !body.is_empty() {
        let Some((tag, tag_len)) = consume_varint(body) else {
            return Ok(());
        };
        // protowire.ConsumeTag accepts field numbers 1..=MaxInt32.
        let field_number = tag >> 3;
        if field_number < 1 || field_number > i32::MAX as u64 {
            return Ok(());
        }
        body = &body[tag_len..];
        let value_len = match tag & 0x7 {
            0 => match consume_varint(body) {
                Some((_, len)) => len,
                None => return Ok(()),
            },
            1 => 8,
            5 => 4,
            2 => {
                let Some((len, len_len)) = consume_varint(body) else {
                    return Ok(());
                };
                let Some(value) = usize::try_from(len)
                    .ok()
                    .and_then(|len| body.get(len_len..len_len.checked_add(len)?))
                else {
                    return Ok(());
                };
                body = &body[len_len + value.len()..];
                if let Some(inner) = amino_prefixed_body(value) {
                    check_amino_nesting_depth(inner, depth + 1)?;
                }
                continue;
            }
            // Go reads a group with field number 0, which never ends, and
            // rejects wire types 4, 6 and 7.
            _ => return Ok(()),
        };
        if body.len() < value_len {
            return Ok(());
        }
        body = &body[value_len..];
    }
    Ok(())
}

/// `TxDecodeAmino`: the legacy amino codec of `StdTx` (`legacy-amino`).
fn tx_decode_amino(_: &mut QueryState, data: &[u8]) -> QResult<Vec<u8>> {
    let req = TxDecodeAminoRequest::decode(data).map_err(|e| grpc_query::decode_error(&e))?;
    check_tx_decode_amino_limits(&req.amino_binary).map_err(QueryError::Sdk)?;
    if req.amino_binary.is_empty() && !has_field_1(data) {
        return Err(QueryError::Status(
            Code::InvalidArgument,
            "invalid empty tx bytes".into(),
        ));
    }
    let schema = legacy_amino::Schema::for_app_version(sdk::version::app_version());
    let json = legacy_amino::tx_decode_amino_in(schema, &req.amino_binary).map_err(amino_error)?;
    Ok(TxDecodeAminoResponse { amino_json: json }.encode_to_vec())
}

/// `TxEncodeAmino`.
fn tx_encode_amino(_: &mut QueryState, data: &[u8]) -> QResult<Vec<u8>> {
    let req = TxEncodeAminoRequest::decode(data).map_err(|e| grpc_query::decode_error(&e))?;
    if req.amino_json.is_empty() {
        return Err(QueryError::Status(
            Code::InvalidArgument,
            "invalid empty tx json".into(),
        ));
    }
    let schema = legacy_amino::Schema::for_app_version(sdk::version::app_version());
    let bz =
        legacy_amino::tx_encode_amino_in(schema, req.amino_json.as_bytes()).map_err(amino_error)?;
    Ok(TxEncodeAminoResponse { amino_binary: bz }.encode_to_vec())
}

fn tx_encode(_: &mut QueryState, req: TxEncodeRequest) -> QResult<TxEncodeResponse> {
    let Some(tx) = req.tx else {
        return Err(QueryError::Status(
            Code::InvalidArgument,
            "invalid empty tx".into(),
        ));
    };
    let raw = TxRaw {
        body_bytes: tx.body.map(|b| b.encode_to_vec()).unwrap_or_default(),
        auth_info_bytes: tx.auth_info.map(|a| a.encode_to_vec()).unwrap_or_default(),
        signatures: tx.signatures,
    };
    Ok(TxEncodeResponse {
        tx_bytes: raw.encode_to_vec(),
    })
}

fn node_config(app: &mut App, _: &mut QueryState, _: ConfigRequest) -> QResult<ConfigResponse> {
    let pruning = app.ms.root().pruning();
    Ok(ConfigResponse {
        minimum_gas_price: app
            .node_min_gas_price
            .as_ref()
            .map(|p| format!("{p}utia"))
            .unwrap_or_default(),
        pruning_keep_recent: pruning.keep_recent.to_string(),
        pruning_interval: pruning.interval.to_string(),
        halt_height: 0,
    })
}

fn node_status(state: &mut QueryState, _: StatusRequest) -> QResult<StatusResponse> {
    let h = &state.header;
    Ok(StatusResponse {
        earliest_store_height: 0,
        height: u64::try_from(h.height).unwrap_or_default(),
        timestamp: Some(h.time),
        app_hash: h.app_hash.clone(),
        validator_hash: h.next_validators_hash.clone(),
    })
}

/// Whether `/custom/<route>` is registered (`CustomQueryRouter`).
#[must_use]
pub fn has_custom_route(route: &str) -> bool {
    route == crate::inclusion_proof::TX_INCLUSION_QUERY_PATH
        || route == crate::inclusion_proof::SHARE_INCLUSION_QUERY_PATH
}

/// Runs a `/custom/<route>/<args...>` query on the request's `data` at
/// `app_version`. The routes read no state.
pub fn custom(
    app_version: u64,
    route: &str,
    args: &[&str],
    data: &[u8],
) -> Result<Vec<u8>, SdkError> {
    match route {
        crate::inclusion_proof::TX_INCLUSION_QUERY_PATH => {
            crate::inclusion_proof::query_tx_inclusion_proof(args, data, app_version)
        }
        crate::inclusion_proof::SHARE_INCLUSION_QUERY_PATH => {
            crate::inclusion_proof::query_share_inclusion_proof(args, data, app_version)
        }
        _ => Err(errs::unknown_request(format!(
            "no custom querier found for route {route}"
        ))),
    }
}

#[cfg(test)]
mod tests {

    use celestia_proto::Any;
    use celestia_proto::cosmos::auth::v1beta1::{BaseAccount, Params as AuthParams};
    use celestia_proto::cosmos::bank::v1beta1::{MsgSend, Params as BankParams};
    use celestia_proto::cosmos::base::v1beta1::Coin;
    use celestia_proto::cosmos::tx::v1beta1::{
        AuthInfo, Fee, ModeInfo, SignerInfo, TxBody, mode_info,
    };

    use super::*;

    const SIGNER: [u8; 20] = [1; 20];

    fn simulate_send(sequence: u64) -> Vec<u8> {
        TxRaw {
            body_bytes: TxBody {
                messages: vec![Any::pack(&MsgSend {
                    from_address: x_auth::bech32(&SIGNER).unwrap(),
                    to_address: x_auth::bech32(&[2; 20]).unwrap(),
                    amount: vec![Coin {
                        denom: "utia".into(),
                        amount: "1".into(),
                    }],
                })],
                ..Default::default()
            }
            .encode_to_vec(),
            auth_info_bytes: AuthInfo {
                signer_infos: vec![SignerInfo {
                    mode_info: Some(ModeInfo {
                        sum: Some(mode_info::Sum::Single(mode_info::Single { mode: 1 })),
                    }),
                    sequence,
                    ..Default::default()
                }],
                fee: Some(Fee::default()),
                ..Default::default()
            }
            .encode_to_vec(),
            signatures: vec![vec![0; 64]],
        }
        .encode_to_vec()
    }

    /// At height one CheckTx first sees the initial header and then
    /// the committed header. Only the latter checks the next height.
    #[test]
    fn check_timeout_height_across_the_first_commit() {
        use crate::abci::{CheckTxType, RequestCheckTx, RequestFinalizeBlock};
        let mut raw = TxRaw::decode(simulate_send(0).as_slice()).unwrap();
        let mut body = TxBody::decode(raw.body_bytes.as_slice()).unwrap();
        body.timeout_height = 1;
        raw.body_bytes = body.encode_to_vec();
        let mut auth = AuthInfo::decode(raw.auth_info_bytes.as_slice()).unwrap();
        auth.fee.as_mut().unwrap().gas_limit = 200_000;
        raw.auth_info_bytes = auth.encode_to_vec();
        let tx = raw.encode_to_vec();
        for version in [11, 12] {
            let mut app = App::new();
            let mut request =
                crate::init_chain_validator_tests::genesis_request(version, Vec::new());
            request.initial_height = 1;
            app.init_chain(request).unwrap();
            if version == 12 {
                assert_eq!(app.check_header.height, 1);
            }
            for committed in [false, true] {
                if committed {
                    let block = app
                        .finalize_block(RequestFinalizeBlock {
                            height: 1,
                            txs: vec![tx.clone()],
                            ..Default::default()
                        })
                        .unwrap();
                    // Delivery checks height one itself on both releases.
                    assert_eq!(block.tx_results.len(), 1);
                    assert_ne!(block.tx_results[0].code, 30);
                    app.commit().unwrap();
                }
                let expired = version == 12 && committed;
                for kind in [CheckTxType::New, CheckTxType::Recheck] {
                    let response = app
                        .check_tx(&RequestCheckTx {
                            tx: tx.clone(),
                            r#type: kind.into(),
                        })
                        .unwrap();
                    assert_eq!(
                        response.code == 30,
                        expired,
                        "v{version} {kind:?} {committed}: {}",
                        response.log
                    );
                    if expired {
                        assert_eq!(response.codespace, "sdk");
                        assert_eq!(
                            response.log,
                            "block height: 1, timeout height: 1: tx timeout height"
                        );
                    }
                }
                let (_, res) = simulate(&mut app, &tx);
                assert_eq!(res.is_err_and(|e| e.code == 30), expired);
            }
        }
    }

    #[test]
    fn tx_decode_query_keeps_the_legacy_decoder_at_v12() {
        let mut raw = TxRaw::decode(simulate_send(0).as_slice()).unwrap();
        for memo in ["first", "second"] {
            TxBody {
                memo: memo.into(),
                ..Default::default()
            }
            .encode(&mut raw.body_bytes)
            .unwrap();
        }
        let tx_bytes = raw.encode_to_vec();
        assert!(txdecode::decode_for(12, &tx_bytes).is_err());

        let mut app = App::new();
        app.last_height = app.ms.commit().unwrap().version;
        app.execution_version = Some(12);
        let (data, _) = app
            .grpc_query(
                "/cosmos.tx.v1beta1.Service/TxDecode",
                &TxDecodeRequest { tx_bytes }.encode_to_vec(),
                0,
            )
            .unwrap();
        let decoded = TxDecodeResponse::decode(data.as_slice()).unwrap();
        assert_eq!(decoded.tx.unwrap().body.unwrap().memo, "second");
    }

    /// A simulation observes pending sequences and leaves the check state intact.
    #[test]
    fn simulate_uses_pending_sequence_without_mutating_check_state() {
        let mut app = App::new();
        app.execution_version = Some(12);
        app.set_pending_sequencer(|signer| (signer == SIGNER).then_some(5));
        {
            let mut ctx = Context::new(&mut app.ms, sdk::Header::default(), ExecMode::Check);
            x_auth::set_params(
                &mut ctx,
                &AuthParams {
                    max_memo_characters: 256,
                    tx_sig_limit: 7,
                    tx_size_cost_per_byte: 10,
                    sig_verify_cost_secp256k1: 1000,
                    ..Default::default()
                },
            )
            .unwrap();
            let account_number = x_auth::next_account_number(&mut ctx).unwrap();
            x_auth::set_account(
                &mut ctx,
                &x_auth::Account::Base(BaseAccount {
                    address: x_auth::bech32(&SIGNER).unwrap(),
                    account_number,
                    sequence: 3,
                    ..Default::default()
                }),
            )
            .unwrap();
            x_bank::set_params(
                &mut ctx,
                BankParams {
                    default_send_enabled: true,
                    ..Default::default()
                },
            )
            .unwrap();
            x_blob::set_params(&mut ctx, &x_blob::default_params()).unwrap();
            x_bank::set_balance(&mut ctx, &SIGNER, &sdk::coins::Coin::new("utia", 10)).unwrap();
        }

        for sequence in [5, 7] {
            let (_, result) = simulate(&mut app, &simulate_send(sequence));
            let error = result.unwrap_err();
            assert_eq!((error.codespace, error.code), ("sdk", 32));
            assert!(
                error
                    .log
                    .contains(&format!("sequence mismatch, expected 6, got {sequence}")),
                "expected a sequence mismatch for sequence {sequence}"
            );
        }
        let (gas, result) = simulate(&mut app, &simulate_send(6));
        assert_eq!(gas.gas_wanted, u64::MAX);
        assert!(result.is_ok(), "{result:?}");
        let mut ctx = Context::new(&mut app.ms, sdk::Header::default(), ExecMode::Check);
        let account = x_auth::get_account(&mut ctx, &SIGNER).unwrap().unwrap();
        assert_eq!(account.sequence(), 3);
        assert!(account.pub_key().is_none());
        assert!(x_auth::get_account(&mut ctx, &[2; 20]).unwrap().is_none());
    }
}
