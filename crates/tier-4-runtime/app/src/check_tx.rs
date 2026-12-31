//! `CheckTx` (celestia-app v10 `app/check_tx.go` over cosmos-sdk
//! `BaseApp.CheckTx`): mempool admission on the check state.
//!
//! `Err(message)` is a Go error returned from `CheckTx`; the ABCI socket
//! server answers it with `ResponseException`.

use celestia_proto::celestia::blob::v1::MsgPayForBlobs;
use celestia_proto::celestia_core_proto::abci::{
    CheckTxType, RequestCheckTx, ResponseCheckTx, TxUsage,
};
use prost::Name;
use sdk::tx::Tx;
use sdk::{Context, ExecMode, SdkError};
use txdecode::{BlobTxError, UnwrappedBlobTx};

use crate::msg_count::{
    MAX_ISM_SIGNATURES, MAX_SDK_MESSAGES, MAX_ZK_PROOF_MESSAGES, count_executable_msgs,
    count_ism_signatures, count_zk_proof_msgs, max_sdk_messages,
    validate_local_module_query_requests,
};
use crate::proposal::{MAX_SDK_GAS, MAX_TX_SIZE, remaining_sdk_gas, validate_blob_tx};
use crate::{App, fibre_tx, tx};

/// `responseCheckTxWithEvents(err, gw, gu, nil, false)`.
#[expect(
    clippy::cast_possible_wrap,
    reason = "Go reports gas as int64(uint64), which wraps the same way"
)]
fn error_response(e: &SdkError, gas_wanted: u64, gas_used: u64) -> ResponseCheckTx {
    ResponseCheckTx {
        code: e.code,
        codespace: e.codespace.to_owned(),
        log: e.log.clone(),
        gas_wanted: gas_wanted as i64,
        gas_used: gas_used as i64,
        ..ResponseCheckTx::default()
    }
}

/// `signerDataFromTx`: the first signature's public key address and
/// sequence.
fn signer_data(tx: &Tx) -> Result<(Vec<u8>, u64), String> {
    let failed = |e: x_ante::Fail| match e {
        x_ante::Fail::Err(e) | x_ante::Fail::ZeroCtx(e) => e.log,
        x_ante::Fail::Panic(p) => format!("failed to get signer data: {p}"),
    };
    let sigs = x_ante::txview::signatures_v2(tx).map_err(failed)?;
    let Some(first) = sigs.first() else {
        return Err("tx of type *tx.wrapper contains no signatures".into());
    };
    let Some(pk) = &first.pub_key else {
        return Err("tx signer 0 has no associated pubkey".into());
    };
    let addr = pk.address().map_err(failed)?;
    Ok((addr, first.sequence))
}

impl App {
    /// `CheckTx`.
    pub fn check_tx(&mut self, req: &RequestCheckTx) -> Result<ResponseCheckTx, String> {
        let mut response = self.check_tx_inner(req)?;
        if sdk::version::is_v12(self.execution_version()) {
            // Not nullable in Go: responses without usage carry a zero one.
            response.usage.get_or_insert_default();
        }
        Ok(response)
    }

    fn check_tx_inner(&mut self, req: &RequestCheckTx) -> Result<ResponseCheckTx, String> {
        if let Some(e) = self.v046_unsupported("CheckTx") {
            return Ok(error_response(&e, 0, 0));
        }
        let version = self.execution_version();
        sdk::version::set_app_version(version);
        if sdk::version::Release::executing(version).v9_registry() {
            return self.check_tx_v9(req);
        }
        let raw = &req.tx;
        if raw.len() > MAX_TX_SIZE {
            // Zero selects the default executable before the first block.
            let release = version.max(crate::upgrades::APP_VERSION);
            let e = SdkError::new(
                "app",
                11_142,
                format!(
                    "tx size {} bytes is larger than the application's configured MaxTxSize of {MAX_TX_SIZE} bytes for version {release}: transaction size exceeds maximum allowed limit",
                    raw.len()
                ),
            );
            return Ok(error_response(&e, 0, 0));
        }
        match txdecode::unmarshal_blob_tx(raw) {
            Some(Err(
                BlobTxError::NonCanonical | BlobTxError::Nested | BlobTxError::NonCanonicalBlob(_),
            )) => {
                let e = SdkError::new("app", 11_147, "blob tx is not canonically encoded");
                return Ok(error_response(&e, 0, 0));
            }
            Some(Err(BlobTxError::Invalid(e))) => return Err(e),
            Some(Ok(u)) => return self.check_blob_tx(req, &u, crate::txpipe::decode_tx),
            None => {}
        }
        let sdk_tx = txdecode::decode(raw).map_err(|e| e.log)?;
        let pfb = MsgPayForBlobs::type_url();
        if sdk_tx.msgs().iter().any(|m| m.type_url == pfb) {
            return Ok(error_response(&x_blob::errors::no_blobs(), 0, 0));
        }
        let header = self.check_header.clone();
        let mut ctx = Context::new(&mut self.ms, header, ExecMode::Check);
        let count = count_executable_msgs(Some(&mut ctx), sdk_tx.gogo_msgs()).unwrap_or_default();
        drop(ctx);
        let (proof_count, signature_count) = if sdk::version::is_v12(version) {
            (
                count_zk_proof_msgs(sdk_tx.gogo_msgs()),
                count_ism_signatures(sdk_tx.gogo_msgs()),
            )
        } else {
            (0, 0)
        };
        if let Err(e) = check_message_limits(version, count, proof_count, signature_count) {
            return Ok(error_response(&e, 0, 0));
        }
        if let Err(e) = fibre_tx::validate_shape(&sdk_tx) {
            return Ok(error_response(&e, 0, 0));
        }
        if let Err(e) = validate_local_module_query_requests(version, sdk_tx.gogo_msgs()) {
            return Ok(error_response(&e, 0, 0));
        }
        let gas = sdk_tx.gas_limit();
        if remaining_sdk_gas(version, MAX_SDK_GAS, gas).is_none() && !fibre_tx::is_pff(&sdk_tx) {
            let e = SdkError::new(
                "app",
                11_150,
                format!(
                    "tx gas limit is {gas}, limit is {MAX_SDK_GAS}: transaction gas limit exceeds maximum allowed SDK gas per block"
                ),
            );
            return Ok(error_response(&e, 0, 0));
        }
        let mut response =
            self.forward_check_tx(req.r#type, raw, &sdk_tx, crate::txpipe::decode_tx)?;
        // The mempool keeps the usage of the first check, and the limits do
        // not count blob or PayForFibre txs.
        if sdk::version::is_v12(version)
            && response.code == 0
            && req.r#type == i32::from(CheckTxType::New)
            && !fibre_tx::is_pff(&sdk_tx)
        {
            response.usage = Some(TxUsage {
                sdk_gas: gas,
                sdk_messages: count as u64,
                zk_proof_messages: proof_count as u64,
                ism_signatures: signature_count as u64,
            });
        }
        Ok(response)
    }

    /// celestia-app v9.0.8 `CheckTx` (app version 9, ADR 0004).
    fn check_tx_v9(&mut self, req: &RequestCheckTx) -> Result<ResponseCheckTx, String> {
        let raw = &req.tx;
        let release = sdk::version::release(0);
        let max_tx_size = release.max_tx_size();
        if raw.len() > max_tx_size {
            let e = SdkError::new(
                "app",
                11_142,
                format!(
                    "tx size {} bytes is larger than the application's configured MaxTxSize of {max_tx_size} bytes for version {}: transaction size exceeds maximum allowed limit",
                    raw.len(),
                    release.app_version
                ),
            );
            return Ok(error_response(&e, 0, 0));
        }
        let blob = match txdecode::unmarshal_blob_tx_v9(raw) {
            Some(Err(BlobTxError::Invalid(e))) => return Err(e),
            Some(Err(e)) => return Err(e.to_string()),
            Some(Ok(u)) => Some(u),
            None => None,
        };
        // Txs repeating a top-level TxRaw field are rejected with an error.
        let sdk_bytes = blob.as_ref().map_or(raw.as_slice(), |u| u.tx.as_slice());
        if sdk::version::release(0).rejects_duplicate_tx_raw_fields()
            && txdecode::has_duplicate_tx_raw_field(sdk_bytes)
        {
            return Err("transaction contains a duplicate TxRaw field".into());
        }
        if let Some(u) = blob {
            return self.check_blob_tx(req, &u, crate::txpipe::decode_tx_v9);
        }
        let sdk_tx = txdecode::decode_v9(raw).map_err(|e| e.log)?;
        let pfb = MsgPayForBlobs::type_url();
        if sdk_tx.msgs().iter().any(|m| m.type_url == pfb) {
            return Ok(error_response(&x_blob::errors::no_blobs(), 0, 0));
        }
        let count = sdk_tx.msgs().len();
        if count > MAX_SDK_MESSAGES {
            let e = SdkError::new(
                "app",
                11_143,
                format!(
                    "tx contains {count} messages, limit is {MAX_SDK_MESSAGES}: transaction exceeds maximum allowed SDK message count"
                ),
            );
            return Ok(error_response(&e, 0, 0));
        }
        self.forward_check_tx(req.r#type, raw, &sdk_tx, crate::txpipe::decode_tx_v9)
    }

    /// `handleBlobCheckTx`.
    fn check_blob_tx(
        &mut self,
        req: &RequestCheckTx,
        u: &UnwrappedBlobTx,
        decode: tx::DecodeFn,
    ) -> Result<ResponseCheckTx, String> {
        match CheckTxType::try_from(req.r#type) {
            Ok(CheckTxType::New) => {
                let inner = decode(&u.tx).map_err(|e| e.log)?;
                validate_blob_tx(&inner, u).map_err(|e| e.log)?;
            }
            Ok(CheckTxType::Recheck) => {}
            Err(_) => return Err(format!("unknown RequestCheckTx type: {}", req.r#type)),
        }
        let sdk_tx = decode(&u.tx).map_err(|e| e.log)?;
        let response = self.forward_check_tx(req.r#type, &u.tx, &sdk_tx, decode)?;
        if req.r#type == i32::from(CheckTxType::New) && response.code == 0 {
            self.blob_tx_cache
                .remember(self.execution_version(), &req.tx);
        }
        Ok(response)
    }

    /// `forwardCheckTx`: `BaseApp.CheckTx` plus the priority-mempool
    /// signer fields.
    fn forward_check_tx(
        &mut self,
        check_type: i32,
        tx_bytes: &[u8],
        sdk_tx: &Tx,
        decode: tx::DecodeFn,
    ) -> Result<ResponseCheckTx, String> {
        let mode = match CheckTxType::try_from(check_type) {
            Ok(CheckTxType::New) => ExecMode::Check,
            Ok(CheckTxType::Recheck) => ExecMode::ReCheck,
            Err(_) => return Err(format!("unknown RequestCheckTx type: {check_type}")),
        };
        let res = self.run_check_tx(mode, tx_bytes, decode);
        if res.code != 0 {
            return Ok(res);
        }
        let (address, sequence) = signer_data(sdk_tx)?;
        Ok(ResponseCheckTx {
            address,
            sequence,
            ..res
        })
    }

    /// `BaseApp.CheckTx` → `runTx(execModeCheck|ReCheck)`.
    #[expect(
        clippy::cast_possible_wrap,
        reason = "Go reports gas as int64(uint64), which wraps the same way"
    )]
    fn run_check_tx(
        &mut self,
        mode: ExecMode,
        tx_bytes: &[u8],
        decode: tx::DecodeFn,
    ) -> ResponseCheckTx {
        let header = self.check_header.clone();
        let deps = crate::txpipe::ante_deps(self.node_min_gas_price.clone())
            .with_ibc(crate::ibc::ANTE_HOOKS);
        let mut ctx = Context::new(&mut self.ms, header, mode);
        ctx.initial_block = self.last_height == 0;
        ctx.consensus_params = x_consensus::get_params(&mut ctx)
            .ok()
            .flatten()
            .unwrap_or_default();
        ctx.tx_bytes = tx_bytes.to_vec();
        let decoded = match decode(tx_bytes) {
            Ok(t) => t,
            Err(e) => return error_response(&e, 0, ctx.gas.consumed()),
        };
        if let Err(e) = tx::check_msgs(&decoded) {
            return error_response(&e, 0, ctx.gas.consumed());
        }
        match x_ante::ante_handle(&mut ctx, &decoded, false, &deps) {
            Ok(out) => ResponseCheckTx {
                gas_wanted: out.gas_wanted as i64,
                gas_used: ctx.gas.consumed() as i64,
                priority: out.priority,
                ..ResponseCheckTx::default()
            },
            Err(e) => error_response(&e.error, e.gas_wanted, ctx.gas.consumed()),
        }
    }
}

/// Rejects a tx that alone exceeds a per-block message limit of `version`, in
/// Go's order. The last two counts are zero before v12, which has no such
/// limits.
fn check_message_limits(
    version: u64,
    sdk_messages: usize,
    zk_proof_messages: usize,
    ism_signatures: usize,
) -> sdk::Result<()> {
    let limit = max_sdk_messages(version);
    if sdk_messages > limit {
        return Err(SdkError::new(
            "app",
            11_143,
            format!(
                "tx contains {sdk_messages} messages, limit is {limit}: transaction exceeds maximum allowed SDK message count"
            ),
        ));
    }
    if zk_proof_messages > MAX_ZK_PROOF_MESSAGES {
        return Err(SdkError::new(
            "app",
            11_148,
            format!(
                "tx contains {zk_proof_messages} proof-work messages, limit is {MAX_ZK_PROOF_MESSAGES}: transaction exceeds maximum allowed ZK proof message count"
            ),
        ));
    }
    if ism_signatures > MAX_ISM_SIGNATURES {
        return Err(SdkError::new(
            "app",
            11_149,
            format!(
                "tx carries {ism_signatures} ISM signatures, limit is {MAX_ISM_SIGNATURES}: transaction exceeds maximum allowed ISM signature count"
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(tx: Vec<u8>) -> Result<ResponseCheckTx, String> {
        App::new().check_tx(&RequestCheckTx { tx, r#type: 0 })
    }

    #[test]
    fn size_limit_reports_the_executing_release() -> Result<(), String> {
        let request = RequestCheckTx {
            tx: vec![0; MAX_TX_SIZE + 1],
            r#type: 0,
        };
        let mut app = App::new();
        for (selected, release) in [(None, 10), (Some(9), 9), (Some(10), 10), (Some(11), 11)] {
            app.execution_version = selected;
            let response = app.check_tx(&request)?;
            assert_eq!(
                (response.codespace.as_str(), response.code),
                ("app", 11_142)
            );
            assert_eq!((response.gas_used, response.gas_wanted), (0, 0));
            assert_eq!(
                response.log,
                format!(
                    "tx size {} bytes is larger than the application's configured MaxTxSize of {MAX_TX_SIZE} bytes for version {release}: transaction size exceeds maximum allowed limit",
                    request.tx.len()
                )
            );
        }
        Ok(())
    }

    #[test]
    fn stateless_rejections() {
        // Non-canonical BlobTx: app/11147.
        let r = check(b"\x1a\x04BLOB\x78\x01".to_vec()).unwrap_or_default();
        assert_eq!((r.codespace.as_str(), r.code), ("app", 11_147));
        // A BlobTx without blobs and an undecodable tx are Go errors
        // (ResponseException).
        assert!(check(b"\x0a\x02\x0a\x00\x1a\x04BLOB".to_vec()).is_err());
        assert!(check(vec![0xff, 0xff]).is_err());
    }

    #[test]
    fn sdk_gas_limit_applies_to_new_and_rechecked_transactions_from_v12() -> TestResult {
        use celestia_proto::Any;
        use celestia_proto::cosmos::bank::v1beta1::MsgSend;
        use celestia_proto::cosmos::tx::v1beta1::{AuthInfo, Fee, TxBody, TxRaw};
        use prost::Message;

        let tx = TxRaw {
            body_bytes: TxBody {
                messages: vec![Any::pack(&MsgSend::default())],
                ..Default::default()
            }
            .encode_to_vec(),
            auth_info_bytes: AuthInfo {
                fee: Some(Fee {
                    gas_limit: MAX_SDK_GAS + 1,
                    ..Default::default()
                }),
                ..Default::default()
            }
            .encode_to_vec(),
            ..Default::default()
        }
        .encode_to_vec();
        let mut app = App::new();
        for kind in [CheckTxType::New, CheckTxType::Recheck] {
            let request = RequestCheckTx {
                tx: tx.clone(),
                r#type: kind.into(),
            };
            app.execution_version = Some(11);
            assert_ne!(app.check_tx(&request)?.code, 11_150);
            app.execution_version = Some(12);
            let response = app.check_tx(&request)?;
            assert_eq!(
                (response.codespace.as_str(), response.code),
                ("app", 11_150)
            );
            assert_eq!((response.gas_wanted, response.gas_used), (0, 0));
        }
        Ok(())
    }

    /// A tx that no block can hold is rejected before ante. v11 has only the
    /// SDK message limit of 600.
    #[test]
    fn per_block_message_limits_reject_a_tx_from_v12() -> TestResult {
        use celestia_proto::Any;
        use celestia_proto::celestia::zkism::v1::MsgSubmitMessages;
        use celestia_proto::cosmos::bank::v1beta1::MsgSend;
        use celestia_proto::cosmos::tx::v1beta1::{AuthInfo, Fee, TxBody, TxRaw};
        use celestia_proto::hyperlane::core::v1::MsgProcessMessage;
        use prost::Message;

        let send = Any::pack(&MsgSend::default());
        let submit = Any::pack(&MsgSubmitMessages::default());
        let process = Any::pack(&MsgProcessMessage {
            metadata: "00".repeat(68 + 2049 * 65),
            ..Default::default()
        });
        let mut app = App::new();
        for (messages, code, log) in [
            (
                vec![send; 301],
                11_143,
                "tx contains 301 messages, limit is 300: transaction exceeds maximum allowed SDK message count",
            ),
            (
                vec![submit; 65],
                11_148,
                "tx contains 65 proof-work messages, limit is 64: transaction exceeds maximum allowed ZK proof message count",
            ),
            (
                vec![process],
                11_149,
                "tx carries 2049 ISM signatures, limit is 2048: transaction exceeds maximum allowed ISM signature count",
            ),
        ] {
            let body = TxBody {
                messages,
                ..Default::default()
            };
            let auth = AuthInfo {
                fee: Some(Fee::default()),
                ..Default::default()
            };
            let request = RequestCheckTx {
                tx: TxRaw {
                    body_bytes: body.encode_to_vec(),
                    auth_info_bytes: auth.encode_to_vec(),
                    ..Default::default()
                }
                .encode_to_vec(),
                r#type: CheckTxType::New.into(),
            };
            app.execution_version = Some(11);
            assert_ne!(app.check_tx(&request)?.codespace, "app");
            app.execution_version = Some(12);
            let response = app.check_tx(&request)?;
            assert_eq!(
                (
                    response.codespace.as_str(),
                    response.code,
                    response.log.as_str()
                ),
                ("app", code, log)
            );
        }
        Ok(())
    }

    #[test]
    fn module_query_request_limit_matches_v11_admission() -> TestResult {
        use celestia_proto::Any;
        use celestia_proto::cosmos::authz::v1beta1::MsgExec;
        use celestia_proto::cosmos::gov::v1::MsgSubmitProposal;
        use celestia_proto::cosmos::tx::v1beta1::{AuthInfo, Fee, TxBody, TxRaw};
        use celestia_proto::ibc::applications::interchain_accounts::host::v1::{
            MsgModuleQuerySafe, QueryRequest,
        };
        use prost::Message;

        let signer = x_auth::bech32(&[1; 20])?;
        let query = |requests| {
            Any::pack(&MsgModuleQuerySafe {
                signer: signer.clone(),
                requests: vec![
                    QueryRequest {
                        path: "/cosmos.bank.v1beta1.Query/TotalSupply".into(),
                        ..Default::default()
                    };
                    requests
                ],
            })
        };
        let encoded = |msg| {
            TxRaw {
                body_bytes: TxBody {
                    messages: vec![msg],
                    ..Default::default()
                }
                .encode_to_vec(),
                auth_info_bytes: AuthInfo {
                    fee: Some(Fee {
                        gas_limit: 100_000,
                        ..Default::default()
                    }),
                    ..Default::default()
                }
                .encode_to_vec(),
                ..Default::default()
            }
            .encode_to_vec()
        };
        let two_requests = [
            query(2),
            Any::pack(&MsgExec {
                grantee: signer.clone(),
                msgs: vec![query(2)],
            }),
            Any::pack(&MsgSubmitProposal {
                proposer: signer.clone(),
                messages: vec![query(2)],
                ..Default::default()
            }),
        ];

        let mut app = App::new();
        app.execution_version = Some(11);
        for check_type in [CheckTxType::New, CheckTxType::Recheck] {
            for msg in &two_requests {
                let response = app.check_tx(&RequestCheckTx {
                    tx: encoded(msg.clone()),
                    r#type: i32::from(check_type),
                })?;
                assert_eq!((response.codespace.as_str(), response.code), ("sdk", 18));
                assert_eq!((response.gas_wanted, response.gas_used), (0, 0));
                assert_eq!(
                    response.log,
                    "MsgModuleQuerySafe has 2 requests, limit is 1: invalid request"
                );
            }
        }

        let one = app.check_tx(&RequestCheckTx {
            tx: encoded(query(1)),
            r#type: i32::from(CheckTxType::New),
        })?;
        app.execution_version = Some(10);
        let historical = app.check_tx(&RequestCheckTx {
            tx: encoded(query(2)),
            r#type: i32::from(CheckTxType::New),
        })?;
        app.execution_version = Some(12);
        let v12 = app.check_tx(&RequestCheckTx {
            tx: encoded(query(2)),
            r#type: i32::from(CheckTxType::New),
        })?;
        // These reach the existing unsigned-transaction check.
        assert_eq!(one.code, 15);
        assert_eq!(historical.code, 15);
        assert_eq!(v12.code, 15);
        Ok(())
    }

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn reject_changed_blob(
        app: &mut App,
        proposal: &celestia_proto::celestia_core_proto::abci::RequestProcessProposal,
    ) -> TestResult<bool> {
        use celestia_proto::celestia_core_proto::abci::response_process_proposal::ProposalStatus;
        let version = app.execution_version();
        let Some((index, mut blob)) = proposal.txs.iter().enumerate().find_map(|(i, raw)| {
            if !app.blob_tx_cache.contains(version, raw) {
                return None;
            }
            txdecode::unmarshal_blob_tx_v9(raw)?
                .ok()
                .map(|blob| (i, blob))
        }) else {
            return Ok(false);
        };
        assert_eq!(
            app.process_proposal(proposal)?.status,
            i32::from(ProposalStatus::Accept)
        );
        let data = blob
            .blobs
            .iter_mut()
            .find(|b| !b.data.is_empty())
            .ok_or("nonempty blob required")?;
        data.data[0] ^= 1;
        let mut altered = proposal.clone();
        altered.txs[index] = txdecode::marshal_blob_tx(&blob.tx, &blob.blobs);
        let (size, root) = crate::proposal::block_data_root(version, &altered.txs)?;
        altered.square_size = size;
        altered.data_root_hash = root;
        assert!(!app.blob_tx_cache.contains(version, &altered.txs[index]));
        assert_eq!(
            app.process_proposal(&altered)?.status,
            i32::from(ProposalStatus::Reject)
        );
        Ok(true)
    }

    fn reject_failed_signature(app: &mut App, raw: &[u8], version: u64) -> TestResult {
        use celestia_proto::cosmos::tx::v1beta1::TxRaw;
        use prost::Message;
        let mut blob = txdecode::unmarshal_blob_tx_v9(raw)
            .ok_or("blob required")?
            .map_err(|e| e.to_string())?;
        let mut inner = TxRaw::decode(blob.tx.as_slice())?;
        inner.signatures[0][0] ^= 1;
        blob.tx = inner.encode_to_vec();
        let invalid = txdecode::marshal_blob_tx(&blob.tx, &blob.blobs);
        // Valid blob commitments must not authorize failed SDK/ante validation.
        for check_type in [CheckTxType::New, CheckTxType::Recheck] {
            let failed = app.check_tx(&RequestCheckTx {
                tx: invalid.clone(),
                r#type: i32::from(check_type),
            });
            assert!(!matches!(failed, Ok(ref r) if r.code == 0));
            assert!(!app.blob_tx_cache.contains(version, &invalid));
        }
        Ok(())
    }

    #[test]
    fn recorded_blob_admission_and_proposals_respect_cache_boundaries() -> TestResult {
        use abci_server::Application;
        use celestia_proto::celestia_core_proto::abci::{request, response};
        for fixture in ["blob", "v9-blob"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../conformance/fixtures/devnet")
                .join(fixture)
                .join("abci.rec");
            let records = abci_server::record::parse(&std::fs::read(path)?)?;
            let adapter = crate::AbciApp::new(App::new());
            let shared = adapter.shared();
            shared.lock().map_err(|e| e.to_string())?.blob_tx_cache =
                crate::blob_cache::BlobTxCache::with_capacity(10_000);
            let (mut admitted, mut mutated) = (0, 0);
            for exchange in abci_server::record::exchanges(&records)? {
                let Some(req) = exchange.request.value else {
                    continue;
                };
                if let request::Value::ProcessProposal(proposal) = &req {
                    let mut app = shared.lock().map_err(|e| e.to_string())?;
                    mutated += usize::from(reject_changed_blob(&mut app, proposal)?);
                }
                let check = if let request::Value::CheckTx(check) = &req {
                    let app = shared.lock().map_err(|e| e.to_string())?;
                    Some((
                        check.clone(),
                        app.execution_version(),
                        app.blob_tx_cache
                            .contains(app.execution_version(), &check.tx),
                    ))
                } else {
                    None
                };
                let result = adapter.handle(req);
                if let Some((check, version, before)) = check {
                    if txdecode::unmarshal_blob_tx_v9(&check.tx).is_none() {
                        continue;
                    }
                    let mut app = shared.lock().map_err(|e| e.to_string())?;
                    let after = app.blob_tx_cache.contains(version, &check.tx);
                    if check.r#type == i32::from(CheckTxType::New)
                        && matches!(result, response::Value::CheckTx(ref r) if r.code == 0)
                    {
                        assert!(after);
                        admitted += 1;
                        reject_failed_signature(&mut app, &check.tx, version)?;
                    } else {
                        assert_eq!(
                            after, before,
                            "failed or rechecked tx must not populate cache"
                        );
                    }
                }
            }
            assert!(admitted > 0, "{fixture}: successful admission exercised");
            assert!(
                mutated > 0,
                "{fixture}: warm proposal and changed blob exercised"
            );
        }
        Ok(())
    }
}
