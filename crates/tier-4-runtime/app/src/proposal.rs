//! `PrepareProposal` / `ProcessProposal` (celestia-app v10
//! `app/prepare_proposal.go`, `app/filtered_square_builder.go`,
//! `app/process_proposal.go`) on top of cosmos-sdk `BaseApp`'s proposal
//! state handling.
//!
//! Both run on a branch of the latest state that is always discarded:
//! committed state, plus the InitChain writes at the initial height
//! (`getContextForProposal`). v10.5.0's PrepareProposal branches again for
//! each ante run, so a rejected transaction leaves no partial writes or
//! replacement gas meter behind. v9 keeps its original in-place ante runs.
//!
//! Unlike Go v9 / v10, a tx whose decoding or ante handler panics is
//! dropped from the proposal instead of aborting the whole PrepareProposal
//! (Go's `BaseApp` then returns the request's txs with no square, which the
//! proposer's own ProcessProposal rejects: the round is lost). This is a
//! deliberate, proposer-local divergence (`docs/security.md` findings 38
//! and 92); ProcessProposal is unchanged.
//!
//! The `RequestProcessProposal.header` celestia-core sends is not read by
//! v10 (BaseApp builds the header from the request fields and the handler
//! only logs it).
//!
//! `MsgPayForFibre` promises are settled, and fibre escrow messages
//! replayed, on the proposal branch (`executeTxMsgs`) through the x/fibre
//! Msg server.

use celestia_proto::celestia::blob::v1::MsgPayForBlobs;
use celestia_proto::celestia_core_proto::abci::{
    RequestPrepareProposal, RequestProcessProposal, ResponsePrepareProposal,
    ResponseProcessProposal, response_process_proposal::ProposalStatus,
};
use prost::Name;
use sdk::tx::Tx;
use sdk::{Context, ExecMode, Header, SdkError};
use square::v4::{self, BlobTx, Builder, ClassifiedTx};
use txdecode::UnwrappedBlobTx;

use crate::msg_count::{
    MAX_SDK_MESSAGES, count_executable_msgs, validate_local_module_query_requests,
};
use crate::{App, fibre_tx, router};

/// `appconsts.MaxSDKGas` for normal SDK transactions in a v12 block.
pub(crate) const MAX_SDK_GAS: u64 = 100_000_000;

/// Budget left if this transaction is included. Earlier versions have no SDK gas cap.
pub(crate) fn remaining_sdk_gas(version: u64, remaining: u64, tx_gas: u64) -> Option<u64> {
    if sdk::version::is_v12(version) {
        remaining.checked_sub(tx_gas)
    } else {
        Some(remaining)
    }
}

/// `appconsts.MaxTxSize`.
pub const MAX_TX_SIZE: usize = 8_388_608;
/// `appconsts.MaxPFBMessages`.
pub const MAX_PFB_MESSAGES: usize = 200;
/// `appconsts.MaxPayForFibreMessages`.
pub const MAX_PAY_FOR_FIBRE_MESSAGES: usize = 200;
/// `appconsts.SubtreeRootThreshold`.
pub const SUBTREE_ROOT_THRESHOLD: usize = 64;
/// `appconsts.SquareSizeUpperBound`.
pub const SQUARE_SIZE_UPPER_BOUND: u64 = 512;

/// Whether `resp` is what Go celestia-app v9 / v10 returns when its
/// PrepareProposal handler fails or panics: `BaseApp` returns the request's
/// txs with no square size or data root. celestia-rs drops a tx that panics
/// instead (see the module docs), so differential checks against Go use
/// [`App::replaces_go_prepare_abort`] for such a request.
#[must_use]
pub fn is_go_prepare_abort(req: &RequestPrepareProposal, resp: &ResponsePrepareProposal) -> bool {
    resp.square_size == 0 && resp.data_root_hash.is_empty() && resp.txs == req.txs
}

/// A Go panic (or handler error) that aborts the whole handler.
#[derive(Debug)]
struct Abort(#[allow(dead_code, reason = "the message is kept for the Debug output only")] String);

impl From<SdkError> for Abort {
    fn from(e: SdkError) -> Self {
        Self(e.log)
    }
}

thread_local! {
    /// Request txs that the current PrepareProposal dropped because their
    /// decoding or ante handler panicked (Go aborts the whole handler for
    /// these). Differential harnesses use them to ask Go for the same
    /// proposal without these txs ([`App::last_prepare_panic_drops`]).
    static PANIC_DROPS: std::cell::RefCell<Vec<Vec<u8>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Records request tx `raw` as dropped for a panic (once).
fn note_panic_drop(raw: &[u8]) {
    PANIC_DROPS.with(|d| {
        let mut d = d.borrow_mut();
        if !d.iter().any(|r| r == raw) {
            d.push(raw.to_vec());
        }
    });
}

/// The recorded panic drops, leaving the record empty.
fn take_panic_drops() -> Vec<Vec<u8>> {
    PANIC_DROPS.with(|d| std::mem::take(&mut *d.borrow_mut()))
}

/// A tx decoding in `Fill`: `None` when the decoder returns an error,
/// including a Go panic in the decoder (`UnpackInterfaces` through a nil
/// pointer); the tx is skipped.
/// `raw` is the request tx (recorded when the decoder panicked).
fn fill_decode(r: sdk::Result<Tx>, raw: &[u8]) -> Option<Tx> {
    match r {
        Ok(tx) => Some(tx),
        Err(e) => {
            if e.is_panic() {
                tracing::error!(error = %e.log, "dropping tx whose decoding panicked in PrepareProposal");
                note_panic_drop(raw);
            }
            None
        }
    }
}

impl From<square::Error> for Abort {
    fn from(e: square::Error) -> Self {
        Self(e.to_string())
    }
}

/// Converts a decoded `BlobTx` into go-square's representation.
pub fn to_square_blob_tx(u: &UnwrappedBlobTx) -> Result<BlobTx, String> {
    let blobs = u
        .blobs
        .iter()
        .map(to_share_blob)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(BlobTx {
        tx: u.tx.clone(),
        blobs,
    })
}

/// `sdk::tx::Blob` (already validated by `UnmarshalBlobTx`) as a
/// `shares::Blob`.
pub fn to_share_blob(b: &sdk::tx::Blob) -> Result<shares::Blob, String> {
    let mut ns = Vec::with_capacity(shares::NAMESPACE_SIZE);
    ns.push(u8::try_from(b.namespace_version).map_err(|e| e.to_string())?);
    ns.extend_from_slice(&b.namespace_id);
    let ns = shares::Namespace::from_slice(&ns).map_err(|e| e.to_string())?;
    let signer = if b.signer.is_empty() {
        None
    } else {
        Some(
            <[u8; shares::SIGNER_SIZE]>::try_from(b.signer.as_slice())
                .map_err(|e| e.to_string())?,
        )
    };
    shares::Blob::new_with_signer(
        ns,
        b.data.clone(),
        u8::try_from(b.share_version).map_err(|e| e.to_string())?,
        signer,
    )
    .map_err(|e| e.to_string())
}

/// `ValidateBlobTx` on a decoded `BlobTx` (`inner` is its decoded SDK tx).
pub fn validate_blob_tx(inner: &Tx, u: &UnwrappedBlobTx) -> sdk::Result<()> {
    validate_blob_tx_with_commitments(inner, u, true)
}

fn validate_blob_tx_with_commitments(
    inner: &Tx,
    u: &UnwrappedBlobTx,
    check_commitments: bool,
) -> sdk::Result<()> {
    let pfb = x_blob::pfb_from_msgs(inner.gogo_msgs())?;
    let blobs = u
        .blobs
        .iter()
        .map(to_share_blob)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| SdkError::new("undefined", 1, e))?;
    x_blob::validate_blob_tx(&pfb, &blobs, check_commitments)
}

/// `MaxEffectiveSquareSize`.
fn max_effective_square_size(ctx: &mut Context<'_>) -> Result<usize, Abort> {
    let gov = x_blob::get_params(ctx)?.gov_max_square_size;
    let size = gov.min(ctx.release().square_size_upper_bound());
    usize::try_from(size).map_err(|e| Abort(e.to_string()))
}

/// `executeTxMsgs`: runs a tx's messages on a branch written only if all
/// succeed.
fn execute_tx_msgs(ctx: &mut Context<'_>, tx: &Tx) -> sdk::Result<()> {
    let outer_events = std::mem::take(&mut ctx.events);
    let cp = ctx.branch();
    // `defer recover()`: a handler panic (out of gas included) fails the tx.
    let res = sdk::error::recover(|| {
        for msg in tx.msgs() {
            if !router::has_handler(&msg.type_url) {
                return Err(sdk::error::sdk::unknown_request(format!(
                    "no message handler found for {}",
                    msg.type_url
                )));
            }
            router::route(ctx, msg)?;
        }
        Ok(())
    });
    if res.is_ok() {
        ctx.write(cp);
    } else {
        ctx.multistore().discard_branch();
    }
    ctx.events = outer_events;
    res
}

fn has_pfb(tx: &Tx) -> bool {
    let url = MsgPayForBlobs::type_url();
    tx.msgs().iter().any(|m| m.type_url == url)
}

/// `coretypes.ComputeProtoSizeForTxs([]Tx{tx})`.
fn proto_size(tx: &[u8]) -> i64 {
    let n = 1 + encoding::varint::encode_uvarint(tx.len() as u64).len() + tx.len();
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// `ClassifyTxs`, with go-square's blob-tx unmarshalling done here.
pub(crate) fn classify_txs(txs: &[Vec<u8>]) -> Result<Vec<ClassifiedTx>, String> {
    txs.iter()
        .map(|raw| {
            if let Some(f) = fibre_tx::try_parse(raw)? {
                return Ok(ClassifiedTx::Fibre(f));
            }
            match txdecode::unmarshal_blob_tx(raw) {
                Some(Ok(u)) => Ok(ClassifiedTx::Blob(to_square_blob_tx(&u)?)),
                Some(Err(e)) => Err(format!("unmarshalling blob tx: {e:?}")),
                None => Ok(ClassifiedTx::Normal(raw.clone())),
            }
        })
        .collect()
}

/// go-square v4.0.0-rc4 `populateBuilder`'s classification (app version 9):
/// a `BlobTx` (an invalid one fails), else a pay-for-fibre tx by rc4's
/// `TryParseFibreTx` (a malformed one fails), else a normal tx. A v9 block
/// cannot hold a decodable `MsgPayForFibre` tx, but rc4 parses txs its own
/// way and lays out a tx whose repeated `body_bytes` put a `MsgPayForFibre`
/// first as a fibre tx ([`fibre_tx::try_parse_v9`]). Earlier go-square
/// releases share the legacy BlobTx decoder but classify only blobs and
/// ordinary transactions.
fn classify_legacy_txs(
    txs: &[Vec<u8>],
    release: &sdk::version::Release,
) -> Result<Vec<ClassifiedTx>, String> {
    txs.iter()
        .enumerate()
        .map(|(i, raw)| match txdecode::unmarshal_blob_tx_v9(raw) {
            Some(Ok(u)) => to_square_blob_tx(&u).map(ClassifiedTx::Blob),
            Some(Err(e)) => Err(format!("unmarshalling blob tx at index {i}: {e:?}")),
            None if release.go_square_v4_rc4() => match fibre_tx::try_parse_v9(raw) {
                Ok(Some(f)) => Ok(ClassifiedTx::Fibre(f)),
                Ok(None) => Ok(ClassifiedTx::Normal(raw.clone())),
                Err(e) => Err(format!("parsing fibre tx at index {i}: {e}")),
            },
            None => Ok(ClassifiedTx::Normal(raw.clone())),
        })
        .collect()
}

/// The square size and data root of a block's txs (`da.ConstructEDS` with
/// `SquareSizeUpperBound`, as celestia-app's proof and DAH helpers build
/// it): go-square v3 classification at app version 8, rc4 at app
/// version 9, and the v10 classification for newer versions.
pub fn block_data_root(app_version: u64, txs: &[Vec<u8>]) -> Result<(u64, Vec<u8>), String> {
    let size = usize::try_from(SQUARE_SIZE_UPPER_BOUND).map_err(|e| e.to_string())?;
    block_data_root_with_max(app_version, txs, size)
}

/// [`block_data_root`] with an explicit max square size
/// (`da.ConstructEDS(txs, appVersion, maxSquareSize)`).
pub fn block_data_root_with_max(
    app_version: u64,
    txs: &[Vec<u8>],
    max_square_size: usize,
) -> Result<(u64, Vec<u8>), String> {
    let eds = if app_version == 8 {
        historical_eds(app_version, txs, max_square_size)?
    } else {
        block_eds_with_max(app_version, txs, max_square_size)?
    };
    let (width, root) = eds_data_root(&eds).map_err(|e| e.0)?;
    Ok((width as u64, root))
}

/// Reconstruct the shares and axis roots for a block whose consensus header
/// has already been authenticated. Return them only if they reproduce its
/// data hash. The caller supplies the app version from that same header.
pub fn verified_block_eds(
    app_version: u64,
    txs: &[Vec<u8>],
    committed_data_hash: &[u8],
) -> Result<(square::ExtendedDataSquare, square::DataAvailabilityHeader), String> {
    if app_version == 0 {
        return Err("app version cannot be 0".to_owned());
    }
    let max_size = usize::try_from(SQUARE_SIZE_UPPER_BOUND).map_err(|e| e.to_string())?;
    let eds = if app_version <= 8 {
        historical_eds(app_version, txs, max_size)?
    } else {
        block_eds_with_max(app_version, txs, max_size)?
    };
    let dah = square::new_data_availability_header(&eds).map_err(|e| e.to_string())?;
    let data_hash = dah.hash();
    if data_hash != committed_data_hash {
        return Err(format!(
            "reconstructed data hash {} does not match committed {}",
            hex::encode(data_hash),
            hex::encode(committed_data_hash)
        ));
    }
    Ok((eds, dah))
}

/// The newest app version whose committed blocks catch-up (follow, block
/// sync) checks by data root instead of ProcessProposal.
///
/// This binary does not run the ProcessProposal rules of these versions
/// (v1 to v3 are not ported; v4 to v8 would get v9 rules), so asking it
/// could reject a block the network validly committed. Every such block
/// already carries a verified +2/3 commit whose block ID binds the header
/// (with its data hash) and all txs; rebuilding the square from those txs
/// and matching the committed data hash proves the data is complete and
/// laid out as committed. Executing the block then checks the next app
/// hash. Consensus at the tip still runs full ProcessProposal.
pub const LAST_DATA_ROOT_ONLY_APP_VERSION: u64 = 8;

/// The data check of a committed (+2/3 signed) block during catch-up:
/// `Some` result of [`verified_block_eds`] for app versions 1 to
/// [`LAST_DATA_ROOT_ONLY_APP_VERSION`], `None` (ask ProcessProposal) for
/// every other version.
#[must_use]
pub fn verify_committed_block_data(
    app_version: u64,
    txs: &[Vec<u8>],
    committed_data_hash: &[u8],
) -> Option<Result<(), String>> {
    if !(1..=LAST_DATA_ROOT_ONLY_APP_VERSION).contains(&app_version) {
        return None;
    }
    Some(verified_block_eds(app_version, txs, committed_data_hash).map(|_| ()))
}

// Historical blocks use go-square v2 for app versions 1–5 and v3 for 6–8.
// Both recognize BlobTx envelopes before canonical encoding checks were introduced.
// A normal SDK transaction is never interpreted as a pay-for-fibre in these versions.
fn historical_eds(
    version: u64,
    txs: &[Vec<u8>],
    max_size: usize,
) -> Result<square::ExtendedDataSquare, String> {
    let mut classified = Vec::with_capacity(txs.len());
    for raw in txs {
        let tx = match txdecode::unmarshal_blob_tx_v9(raw) {
            Some(Ok(tx)) => ClassifiedTx::Blob(to_square_blob_tx(&tx)?),
            Some(Err(e)) => return Err(format!("unmarshalling historical blob tx: {e:?}")),
            None => ClassifiedTx::Normal(raw.clone()),
        };
        classified.push(tx);
    }
    let square = if version <= 5 {
        let mut builder =
            square::Builder::new(128, SUBTREE_ROOT_THRESHOLD, &[]).map_err(|e| e.to_string())?;
        let mut seen_blob = false;
        for tx in classified {
            let fits = match tx {
                ClassifiedTx::Normal(bytes) if !seen_blob => builder.append_tx(bytes),
                ClassifiedTx::Blob(b) => {
                    seen_blob = true;
                    builder.append_blob_tx(square::BlobTx {
                        tx: b.tx,
                        blobs: b.blobs,
                    })
                }
                _ => return Err("invalid historical transaction order".to_owned()),
            };
            if !fits {
                return Err("transaction does not fit the historical data square".to_owned());
            }
        }
        builder.export()
    } else {
        // The v3 layout accounts for signer bytes and uses 512-wide index estimates.
        // The rc4 builder implements that layout for normal and blob transactions.
        v4::construct_rc4(&classified, max_size, SUBTREE_ROOT_THRESHOLD)
    }
    .map_err(|e| e.to_string())?;
    square::extend_shares(square.as_shares()).map_err(|e| e.to_string())
}

fn block_eds_with_max(
    app_version: u64,
    txs: &[Vec<u8>],
    max_square_size: usize,
) -> Result<square::ExtendedDataSquare, String> {
    let release = sdk::version::Release::executing(app_version);
    let square = if release.go_square_v4_rc4() {
        v4::construct_rc4(
            &classify_legacy_txs(txs, release)?,
            max_square_size,
            SUBTREE_ROOT_THRESHOLD,
        )
    } else {
        v4::construct(&classify_txs(txs)?, max_square_size, SUBTREE_ROOT_THRESHOLD)
    }
    .map_err(|e| e.to_string())?;
    square::extend_shares(square.as_shares()).map_err(|e| e.to_string())
}

/// Erasure-extends `square` and returns `(original width, data root)`.
fn data_root(square: &square::Square) -> Result<(usize, Vec<u8>), Abort> {
    eds_data_root(&square::extend_shares(square.as_shares())?)
}

fn eds_data_root(eds: &square::ExtendedDataSquare) -> Result<(usize, Vec<u8>), Abort> {
    let dah = square::new_data_availability_header(eds)?;
    Ok((eds.width() / 2, dah.hash().to_vec()))
}

/// The square this node built in its last PrepareProposal, with its
/// [`data_root`]. The data root is a pure function of the square's shares,
/// so ProcessProposal of a proposal whose (independently constructed)
/// square is byte-identical reuses it instead of erasure-extending the
/// square again: the proposer's own proposal skips the second EDS + DAH.
/// Any other square is extended as before, so acceptance is unchanged.
#[derive(Debug, Default)]
pub(crate) struct ProposedSquare(Option<(square::Square, usize, Vec<u8>)>);

impl ProposedSquare {
    /// [`data_root`] of `square`, from the cache when it holds this square.
    fn data_root(&self, square: &square::Square) -> Result<(usize, Vec<u8>), Abort> {
        match &self.0 {
            Some((cached, width, root)) if cached == square => Ok((*width, root.clone())),
            _ => data_root(square),
        }
    }
}

fn ante(ctx: &mut Context<'_>, tx: &Tx, deps: &x_ante::StoreDeps) -> Result<(), x_ante::AnteError> {
    x_ante::ante_handle_in_place(ctx, tx, false, deps).map(|_| ())
}

/// The ante handler as `FilteredSquareBuilder.Fill` runs it in place
/// (v9, pay-for-fibre txs). Go's `HandlePanicDecorator` re-panics and
/// `Fill` does not recover, which aborts the whole PrepareProposal; here a
/// panic fails the tx, and its writes and events are discarded so the
/// following txs see the state ProcessProposal will see without it.
fn ante_fill(
    ctx: &mut Context<'_>,
    tx: &Tx,
    deps: &x_ante::StoreDeps,
    raw: &[u8],
) -> Result<(), x_ante::AnteError> {
    let cp = ctx.branch();
    let result = ante(ctx, tx, deps);
    match &result {
        Err(e) if e.panicked => {
            ctx.discard(cp);
            tracing::error!(error = %e.error.log, "dropping tx whose ante handler panicked in PrepareProposal");
            note_panic_drop(raw);
        }
        _ => ctx.write(cp),
    }
    result
}

/// v10.5.0's per-tx `CacheContext` in `FilteredSquareBuilder.Fill`.
/// On error Go keeps the parent context, including its gas meter; on
/// success it keeps the tx meter and writes only the cached store changes.
/// A panic fails the tx like an error (Go aborts the whole handler).
fn ante_fill_cached(ctx: &mut Context<'_>, tx: &Tx, deps: &x_ante::StoreDeps, raw: &[u8]) -> bool {
    let gas = ctx.gas.clone();
    let events = std::mem::take(&mut ctx.events);
    let cp = ctx.branch();
    let result = ante(ctx, tx, deps);
    if result.is_ok() {
        ctx.write(cp);
    } else {
        if let Err(e) = &result
            && e.panicked
        {
            tracing::error!(error = %e.error.log, "dropping tx whose ante handler panicked in PrepareProposal");
            note_panic_drop(raw);
        }
        ctx.discard(cp);
        ctx.gas = gas;
    }
    ctx.events = events;
    result.is_ok()
}

impl App {
    /// The header `BaseApp` gives the proposal state: at the initial height
    /// the InitChain context with its header cleared (the chain id stays).
    fn proposal_header(
        &self,
        height: i64,
        time: Option<protobuf_wkt::Timestamp>,
        proposer: &[u8],
        next_validators_hash: &[u8],
    ) -> Header {
        let mut h = Header {
            chain_id: self.chain_id.clone(),
            height,
            time: time.unwrap_or_default(),
            proposer_address: proposer.to_vec(),
            ..Header::default()
        };
        if height != self.initial_height {
            h.app_hash.clone_from(&self.last_commit_hash);
            h.next_validators_hash = next_validators_hash.to_vec();
        }
        h
    }

    /// Runs `f` on a discarded branch of the proposal state.
    fn with_proposal_ctx<T>(
        &mut self,
        header: Header,
        mode: ExecMode,
        f: impl FnOnce(&mut Context<'_>, &x_ante::StoreDeps) -> T,
    ) -> T {
        let deps = crate::txpipe::ante_deps(None);
        let configured_execution_version = self.execution_version;
        let mut ctx = Context::new(&mut self.ms, header, mode);
        let base = ctx.multistore().depth();
        ctx.multistore().branch();
        ctx.consensus_params = x_consensus::get_params(&mut ctx)
            .ok()
            .flatten()
            .unwrap_or_default();
        let consensus_version = ctx.consensus_params.version.as_ref().map_or(0, |v| v.app);
        sdk::version::set_app_version(configured_execution_version.unwrap_or(consensus_version));
        let out = f(&mut ctx, &deps);
        while ctx.multistore().depth() > base {
            ctx.multistore().discard_branch();
        }
        out
    }

    /// `PrepareProposal`. Errors and panics of the handler make `BaseApp`
    /// return the request's txs unchanged (no square size, no data root).
    pub fn prepare_proposal(
        &mut self,
        req: &RequestPrepareProposal,
    ) -> sdk::Result<ResponsePrepareProposal> {
        if let Some(e) = self.v046_unsupported("PrepareProposal") {
            return Err(e);
        }
        if req.height < 1 {
            return Err(sdk::error::sdk::invalid_request(
                "PrepareProposal called with invalid height",
            ));
        }
        let header = self.proposal_header(
            req.height,
            req.time,
            &req.proposer_address,
            &req.next_validators_hash,
        );
        let mut proposed = std::mem::take(&mut self.proposed);
        proposed.0 = None;
        let blob_tx_cache = std::mem::take(&mut self.blob_tx_cache);
        let version = self.execution_version();
        take_panic_drops();
        let res = self.with_proposal_ctx(header, ExecMode::PrepareProposal, |ctx, deps| {
            prepare(ctx, deps, req, &mut proposed, &blob_tx_cache, version)
        });
        self.prepare_panic_drops = take_panic_drops();
        self.proposed = proposed;
        self.blob_tx_cache = blob_tx_cache;
        Ok(res.unwrap_or_else(|_| ResponsePrepareProposal {
            txs: req.txs.clone(),
            ..ResponsePrepareProposal::default()
        }))
    }

    /// Request txs that the last [`Self::prepare_proposal`] dropped because
    /// their decoding or ante handler panicked (each once). Go v9 /
    /// v10 abort the whole handler for such a tx; a differential check asks
    /// Go again without these txs and requires an equal response.
    #[must_use]
    pub fn last_prepare_panic_drops(&self) -> &[Vec<u8>] {
        &self.prepare_panic_drops
    }

    /// Whether `ours` may stand in for `go` in a differential check that
    /// has only recorded Go responses: `go` is the Go abort response to
    /// `req` (see [`is_go_prepare_abort`]), the last `prepare_proposal`
    /// dropped a tx for a panic, and `ours` is a proposal without those txs
    /// that `ProcessProposal` accepts. A check that can ask Go again should
    /// instead require `ours` to equal Go's response to `req` without
    /// [`Self::last_prepare_panic_drops`].
    pub fn replaces_go_prepare_abort(
        &mut self,
        req: &RequestPrepareProposal,
        go: &ResponsePrepareProposal,
        ours: &ResponsePrepareProposal,
    ) -> bool {
        let drops = &self.prepare_panic_drops;
        if drops.is_empty()
            || ours.txs.iter().any(|t| drops.contains(t))
            || !is_go_prepare_abort(req, go)
        {
            return false;
        }
        let status = self
            .process_proposal(&RequestProcessProposal {
                txs: ours.txs.clone(),
                square_size: ours.square_size,
                data_root_hash: ours.data_root_hash.clone(),
                height: req.height,
                time: req.time,
                proposer_address: req.proposer_address.clone(),
                next_validators_hash: req.next_validators_hash.clone(),
                ..RequestProcessProposal::default()
            })
            .map(|r| r.status);
        status.ok() == Some(ProposalStatus::Accept as i32)
    }

    /// `ProcessProposal`.
    pub fn process_proposal(
        &mut self,
        req: &RequestProcessProposal,
    ) -> sdk::Result<ResponseProcessProposal> {
        if let Some(e) = self.v046_unsupported("ProcessProposal") {
            return Err(e);
        }
        if req.height < 1 {
            return Err(sdk::error::sdk::invalid_request(
                "ProcessProposal called with invalid height",
            ));
        }
        let header = self.proposal_header(
            req.height,
            req.time,
            &req.proposer_address,
            &req.next_validators_hash,
        );
        let proposed = std::mem::take(&mut self.proposed);
        let blob_tx_cache = std::mem::take(&mut self.blob_tx_cache);
        let version = self.execution_version();
        let accept = self
            .with_proposal_ctx(header, ExecMode::ProcessProposal, |ctx, deps| {
                process(ctx, deps, req, &proposed, &blob_tx_cache, version)
            })
            .unwrap_or(false);
        self.proposed = proposed;
        self.blob_tx_cache = blob_tx_cache;
        Ok(ResponseProcessProposal {
            status: if accept {
                ProposalStatus::Accept
            } else {
                ProposalStatus::Reject
            }
            .into(),
        })
    }
}

/// The SDK txs of a proposal, split like `separateTxs`.
#[derive(Default)]
struct Separated<'a> {
    /// With their decoding (`fill` would decode them again).
    normal: Vec<(&'a [u8], Tx)>,
    blob: Vec<(&'a [u8], UnwrappedBlobTx)>,
    pff: Vec<&'a [u8]>,
}

/// `separateTxs`.
fn separate<'a>(txs: impl Iterator<Item = &'a [u8]>) -> Separated<'a> {
    let mut s = Separated::default();
    for raw in txs {
        if raw.len() > MAX_TX_SIZE {
            continue;
        }
        match txdecode::unmarshal_blob_tx(raw) {
            Some(Ok(u)) => s.blob.push((raw, u)),
            Some(Err(_)) => {}
            None => {
                let Some(tx) = fill_decode(txdecode::decode(raw), raw) else {
                    continue;
                };
                if has_pfb(&tx) {
                    continue;
                }
                if fibre_tx::count_pff(tx.msgs()) > 0 {
                    if fibre_tx::validate_shape(&tx).is_ok() {
                        s.pff.push(raw);
                    }
                    continue;
                }
                s.normal.push((raw, tx));
            }
        }
    }
    s
}

/// `PrepareProposalHandler`.
fn prepare(
    ctx: &mut Context<'_>,
    deps: &x_ante::StoreDeps,
    req: &RequestPrepareProposal,
    proposed: &mut ProposedSquare,
    blob_tx_cache: &crate::blob_cache::BlobTxCache,
    version: u64,
) -> Result<ResponsePrepareProposal, Abort> {
    let max_square_size = max_effective_square_size(ctx)?;
    let mut builder = Builder::new(max_square_size, SUBTREE_ROOT_THRESHOLD)?;
    let txs = if ctx.release().v9_registry() {
        fill_v9(ctx, deps, &mut builder, &req.txs, req.max_tx_bytes)?
    } else {
        x_fibre::begin_block(ctx)?;
        let cache = |raw: &[u8]| blob_tx_cache.contains(version, raw);
        fill(ctx, deps, &mut builder, &req.txs, req.max_tx_bytes, &cache)?
    };
    let square = builder.export()?;
    let (width, root) = data_root(&square)?;
    proposed.0 = Some((square, width, root.clone()));
    Ok(ResponsePrepareProposal {
        txs,
        square_size: width as u64,
        data_root_hash: root,
    })
}

/// `FilteredSquareBuilder.Fill`. `verified(raw)`: whether a successful
/// CheckTx already verified blob tx `raw`'s share commitments at this app
/// version (v10.5.0 `ValidateBlobTxWithCache`, as in ProcessProposal).
fn fill(
    ctx: &mut Context<'_>,
    deps: &x_ante::StoreDeps,
    builder: &mut Builder,
    txs: &[Vec<u8>],
    max_tx_bytes: i64,
    verified: &dyn Fn(&[u8]) -> bool,
) -> Result<Vec<Vec<u8>>, Abort> {
    let mut within_bytes: Vec<&[u8]> = Vec::with_capacity(txs.len());
    let mut current = 0i64;
    for tx in txs {
        if max_tx_bytes > 0 {
            let size = proto_size(tx);
            if current + size > max_tx_bytes {
                continue;
            }
            current += size;
        }
        within_bytes.push(tx);
    }
    let sep = separate(within_bytes.into_iter());

    let mut kept = Vec::new();

    let mut sdk_count = 0usize;
    let mut remaining_gas = MAX_SDK_GAS;
    let version = sdk::version::app_version();
    for (raw, tx) in &sep.normal {
        ctx.tx_bytes = raw.to_vec();
        if validate_local_module_query_requests(version, tx.gogo_msgs()).is_err() {
            continue;
        }
        let exec = count_executable_msgs(Some(&mut *ctx), tx.gogo_msgs())
            .map_err(|_| Abort("nil multistore".into()))?;
        if sdk_count + exec > MAX_SDK_MESSAGES {
            continue;
        }
        let Some(next_gas) = remaining_sdk_gas(version, remaining_gas, tx.gas_limit()) else {
            continue;
        };
        if !builder.append_tx(raw) {
            continue;
        }
        if !ante_fill_cached(ctx, tx, deps, raw) {
            let _ = builder.revert_last_tx();
            continue;
        }
        if fibre_tx::contains_fibre_state_msg(tx) {
            let _ = execute_tx_msgs(ctx, tx);
        }
        remaining_gas = next_gas;
        sdk_count += exec;
        kept.push(raw.to_vec());
    }

    let mut blob_msgs = 0usize;
    for (raw, u) in &sep.blob {
        let Some(tx) = fill_decode(txdecode::decode(&u.tx), raw) else {
            continue;
        };
        ctx.tx_bytes.clone_from(&u.tx);
        if blob_msgs + tx.msgs().len() > MAX_PFB_MESSAGES {
            continue;
        }
        if validate_blob_tx_with_commitments(&tx, u, !verified(raw)).is_err() {
            continue;
        }
        let Ok(btx) = to_square_blob_tx(u) else {
            continue;
        };
        match builder.append_blob_tx(&btx) {
            Ok(true) => {}
            Ok(false) | Err(_) => continue,
        }
        if !ante_fill_cached(ctx, &tx, deps, raw) {
            let _ = builder.revert_last_blob_tx();
            continue;
        }
        blob_msgs += tx.msgs().len();
        kept.push(raw.to_vec());
    }

    kept.extend(process_fibre_txs(ctx, deps, builder, &sep.pff)?);
    Ok(kept)
}

/// celestia-app v9.0.8 `FilteredSquareBuilder.Fill` (app version 9): txs
/// sized by `len(tx)`, go-square rc4 blob unmarshalling, duplicate-field
/// txs dropped, `len(msgs)` message counts, blob txs re-marshaled.
fn fill_v9(
    ctx: &mut Context<'_>,
    deps: &x_ante::StoreDeps,
    builder: &mut Builder,
    txs: &[Vec<u8>],
    max_tx_bytes: i64,
) -> Result<Vec<Vec<u8>>, Abort> {
    let mut within_bytes: Vec<&[u8]> = Vec::with_capacity(txs.len());
    let mut current = 0i64;
    for tx in txs {
        if max_tx_bytes > 0 {
            let size = i64::try_from(tx.len()).unwrap_or(i64::MAX);
            if current + size > max_tx_bytes {
                continue;
            }
            current += size;
        }
        within_bytes.push(tx);
    }
    // separateTxs (v9): no fibre txs exist at app version 9.
    let rejects_duplicates = ctx.release().rejects_duplicate_tx_raw_fields();
    let max_tx_size = ctx.release().max_tx_size();
    let mut normal: Vec<&[u8]> = Vec::new();
    let mut blobs: Vec<(&[u8], UnwrappedBlobTx)> = Vec::new();
    for raw in within_bytes {
        if raw.len() > max_tx_size {
            continue;
        }
        let b = txdecode::unmarshal_blob_tx_v9(raw);
        let sdk_bytes = match &b {
            Some(Ok(u)) => u.tx.as_slice(),
            _ => raw,
        };
        if rejects_duplicates && txdecode::has_duplicate_tx_raw_field(sdk_bytes) {
            continue;
        }
        match b {
            Some(Ok(u)) => blobs.push((raw, u)),
            Some(Err(_)) => {}
            None => {
                if fill_decode(txdecode::decode_v9(raw), raw).is_some() {
                    normal.push(raw);
                }
            }
        }
    }

    let mut zeroed = false;
    let mut kept = Vec::new();
    let mut sdk_count = 0usize;
    for raw in &normal {
        let Some(tx) = fill_decode(txdecode::decode_v9(raw), raw) else {
            continue;
        };
        ctx.tx_bytes = raw.to_vec();
        let n = tx.msgs().len();
        if sdk_count + n > MAX_SDK_MESSAGES {
            continue;
        }
        if !builder.append_tx(raw) {
            continue;
        }
        if zeroed {
            let _ = builder.revert_last_tx();
            continue;
        }
        if let Err(e) = ante_fill(ctx, &tx, deps, raw) {
            zeroed |= e.zero_ctx;
            let _ = builder.revert_last_tx();
            continue;
        }
        sdk_count += n;
        kept.push(raw.to_vec());
    }

    let mut blob_msgs = 0usize;
    for (raw, u) in &blobs {
        let Some(tx) = fill_decode(txdecode::decode_v9(&u.tx), raw) else {
            continue;
        };
        ctx.tx_bytes.clone_from(&u.tx);
        if blob_msgs + tx.msgs().len() > MAX_PFB_MESSAGES {
            continue;
        }
        let Ok(btx) = to_square_blob_tx(u) else {
            continue;
        };
        match builder.append_blob_tx(&btx) {
            Ok(true) => {}
            Ok(false) | Err(_) => continue,
        }
        if zeroed {
            let _ = builder.revert_last_blob_tx();
            continue;
        }
        if let Err(e) = ante_fill(ctx, &tx, deps, raw) {
            zeroed |= e.zero_ctx;
            let _ = builder.revert_last_blob_tx();
            continue;
        }
        blob_msgs += tx.msgs().len();
        // encodeBlobTxs: MarshalBlobTx of the decoded blob tx.
        kept.push(txdecode::marshal_blob_tx(&u.tx, &u.blobs));
    }
    Ok(kept)
}

/// celestia-app v9.0.8 `ProcessProposalHandler` (app version 9).
fn process_v9(
    ctx: &mut Context<'_>,
    deps: &x_ante::StoreDeps,
    req: &RequestProcessProposal,
    proposed: &ProposedSquare,
    blob_tx_cache: &crate::blob_cache::BlobTxCache,
    version: u64,
) -> Result<bool, Abort> {
    let (mut sdk_msgs, mut blob_msgs) = (0usize, 0usize);
    let max_tx_size = ctx.release().max_tx_size();
    for raw in &req.txs {
        if raw.len() > max_tx_size {
            return Ok(false);
        }
        let blob = match txdecode::unmarshal_blob_tx_v9(raw) {
            Some(Err(_)) => return Ok(false),
            Some(Ok(u)) => Some(u),
            None => None,
        };
        let sdk_bytes = blob.as_ref().map_or(raw.as_slice(), |u| u.tx.as_slice());
        ctx.tx_bytes = sdk_bytes.to_vec();
        let Ok(tx) = txdecode::decode_v9(sdk_bytes) else {
            return Ok(false);
        };
        let Some(blob) = blob else {
            if has_pfb(&tx) {
                return Ok(false);
            }
            sdk_msgs += tx.msgs().len();
            if sdk_msgs > MAX_SDK_MESSAGES {
                return Ok(false);
            }
            if ante(ctx, &tx, deps).is_err() {
                return Ok(false);
            }
            continue;
        };
        if validate_blob_tx_with_commitments(&tx, &blob, !blob_tx_cache.contains(version, raw))
            .is_err()
        {
            return Ok(false);
        }
        blob_msgs += tx.msgs().len();
        if blob_msgs > MAX_PFB_MESSAGES {
            return Ok(false);
        }
        if ante(ctx, &tx, deps).is_err() {
            return Ok(false);
        }
    }
    // v9 reads the max square size after the ante loop, on the gas meter
    // the last ante handler left in the context; running out of gas there
    // panics and the proposal is rejected.
    let Ok(max_square_size) = max_effective_square_size(ctx) else {
        return Ok(false);
    };
    // Classify with the executing release's square rules, independently
    // of which SDK transaction registry it shares.
    let Ok(classified) = classify_legacy_txs(&req.txs, ctx.release()) else {
        return Ok(false);
    };
    let Ok(square) = v4::construct_rc4(&classified, max_square_size, SUBTREE_ROOT_THRESHOLD) else {
        return Ok(false);
    };
    let Ok((width, root)) = proposed.data_root(&square) else {
        return Ok(false);
    };
    Ok(width as u64 == req.square_size && root == req.data_root_hash)
}

/// `processFibreTxsForSquare`.
fn process_fibre_txs(
    ctx: &mut Context<'_>,
    deps: &x_ante::StoreDeps,
    builder: &mut Builder,
    pff: &[&[u8]],
) -> Result<Vec<Vec<u8>>, Abort> {
    let mut kept = Vec::new();
    let mut fibre_msgs = 0usize;
    for raw in pff {
        let Ok(Some(fibre)) = fibre_tx::try_parse(raw) else {
            continue;
        };
        let Ok(tx) = txdecode::decode(raw) else {
            continue;
        };
        if fibre_msgs + tx.msgs().len() > MAX_PAY_FOR_FIBRE_MESSAGES {
            continue;
        }
        let base = ctx.multistore().depth();
        let cp = ctx.branch();
        ctx.tx_bytes = raw.to_vec();
        let discard = |ctx: &mut Context<'_>| {
            while ctx.multistore().depth() > base {
                ctx.multistore().discard_branch();
            }
        };
        if !matches!(builder.append_fibre_tx(&fibre), Ok(true)) {
            discard(ctx);
            continue;
        }
        if ante_fill(ctx, &tx, deps, raw).is_err() || execute_tx_msgs(ctx, &tx).is_err() {
            let _ = builder.revert_last_pay_for_fibre_tx();
            discard(ctx);
            continue;
        }
        ctx.write(cp);
        fibre_msgs += tx.msgs().len();
        kept.push(raw.to_vec());
    }
    Ok(kept)
}

/// `ProcessProposalHandler`: `Ok(true)` accepts.
fn process(
    ctx: &mut Context<'_>,
    deps: &x_ante::StoreDeps,
    req: &RequestProcessProposal,
    proposed: &ProposedSquare,
    blob_tx_cache: &crate::blob_cache::BlobTxCache,
    version: u64,
) -> Result<bool, Abort> {
    if ctx.release().v9_registry() {
        return process_v9(ctx, deps, req, proposed, blob_tx_cache, version);
    }
    let max_square_size = max_effective_square_size(ctx)?;
    if x_fibre::begin_block(ctx).is_err() {
        return Ok(false);
    }
    let mut remaining_gas = MAX_SDK_GAS;
    let (mut sdk_msgs, mut blob_msgs, mut fibre_msgs) = (0usize, 0usize, 0usize);
    for raw in &req.txs {
        if raw.len() > MAX_TX_SIZE {
            return Ok(false);
        }
        let blob = match txdecode::unmarshal_blob_tx(raw) {
            Some(Err(_)) => return Ok(false),
            Some(Ok(u)) => Some(u),
            None => None,
        };
        let sdk_bytes = blob.as_ref().map_or(raw.as_slice(), |u| u.tx.as_slice());
        ctx.tx_bytes = sdk_bytes.to_vec();
        let Ok(tx) = txdecode::decode(sdk_bytes) else {
            return Ok(false);
        };
        let Some(blob) = blob else {
            if has_pfb(&tx) || fibre_tx::validate_shape(&tx).is_err() {
                return Ok(false);
            }
            let is_pff = fibre_tx::is_pff(&tx);
            if is_pff {
                fibre_msgs += 1;
                if fibre_msgs > MAX_PAY_FOR_FIBRE_MESSAGES {
                    return Ok(false);
                }
            } else {
                sdk_msgs += count_executable_msgs(Some(&mut *ctx), tx.gogo_msgs())
                    .map_err(|_| Abort("nil multistore".into()))?;
                if sdk_msgs > MAX_SDK_MESSAGES {
                    return Ok(false);
                }
                let Some(next_gas) = remaining_sdk_gas(version, remaining_gas, tx.gas_limit())
                else {
                    return Ok(false);
                };
                remaining_gas = next_gas;
            }
            if ante(ctx, &tx, deps).is_err() {
                return Ok(false);
            }
            if is_pff {
                if execute_tx_msgs(ctx, &tx).is_err() {
                    return Ok(false);
                }
            } else if fibre_tx::contains_fibre_state_msg(&tx) {
                let _ = execute_tx_msgs(ctx, &tx);
            }
            continue;
        };
        if validate_blob_tx_with_commitments(&tx, &blob, !blob_tx_cache.contains(version, raw))
            .is_err()
        {
            return Ok(false);
        }
        blob_msgs += tx.msgs().len();
        if blob_msgs > MAX_PFB_MESSAGES {
            return Ok(false);
        }
        if ante(ctx, &tx, deps).is_err() {
            return Ok(false);
        }
    }

    let Ok(classified) = classify_txs(&req.txs) else {
        return Ok(false);
    };
    let Ok(square) = v4::construct(&classified, max_square_size, SUBTREE_ROOT_THRESHOLD) else {
        return Ok(false);
    };
    let Ok((width, root)) = proposed.data_root(&square) else {
        return Ok(false);
    };
    Ok(width as u64 == req.square_size && root == req.data_root_hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_gas_budget_is_cumulative_from_v12() {
        let first = remaining_sdk_gas(12, MAX_SDK_GAS, 60_000_000).unwrap();
        assert_eq!(remaining_sdk_gas(12, first, 40_000_000), Some(0));
        assert_eq!(remaining_sdk_gas(12, first, 40_000_001), None);
        assert_eq!(
            remaining_sdk_gas(11, MAX_SDK_GAS, u64::MAX),
            Some(MAX_SDK_GAS)
        );
    }

    #[test]
    fn empty_block_data_root_matches_go() {
        // ProcessProposal.data_root_hash recorded from Go celestia-app v10.
        let (w, root) = data_root(&square::empty_square()).unwrap_or_default();
        assert_eq!(w, 1);
        assert_eq!(
            hex::encode(root),
            "3d96b7d238e7e0456f6af8e7cdf0a67bd6cf9c2089ecb559c659dcaa1f880353"
        );
    }

    // Recorded using celestia-app v11.0.0 da.ConstructEDS(txs, 11, -1).
    // The blob wrapper is go-square v4.3.1 MarshalBlobTx with inner tx
    // 0a00 and one v0 blob ("rollup", "one committed rollup batch").
    #[test]
    fn bridge_reconstructs_go_v11_shares_and_checks_commitment() {
        let raw = hex::decode("0a020a00123a0a1c00000000000000000000000000000000000000000000726f6c6c7570121a6f6e6520636f6d6d697474656420726f6c6c75702062617463681a04424c4f42").unwrap();
        for (txs, width, cells, root) in [
            (
                vec![],
                2,
                "8bc6b5dd653da1c781e24bacac59ede3e17ce16b3709da428e723ada89cab711",
                "3d96b7d238e7e0456f6af8e7cdf0a67bd6cf9c2089ecb559c659dcaa1f880353",
            ),
            (
                vec![raw],
                4,
                "ddca934c04bffef33563be7e87a5681e098f39ad76cb202cd38a1ddb7004714b",
                "0dac083083ebd284926ba1e86404eff366064ec191fdb52aaceae6bf2a337183",
            ),
        ] {
            let root = hex::decode(root).unwrap();
            let (eds, dah) = verified_block_eds(11, &txs, &root).unwrap();
            assert_eq!(eds.width(), width);
            assert_eq!(hex::encode(hash::sha256(&eds.flattened().concat())), cells);
            assert_eq!(dah.hash().as_slice(), root);
            assert!(verified_block_eds(11, &txs, &[0; 32]).is_err());
            assert!(verified_block_eds(0, &txs, &root).is_err());
        }
    }

    /// Catch-up (follow, block sync) checks committed blocks of app
    /// versions 1 to 8 by data root and asks ProcessProposal from v9 on.
    #[test]
    fn committed_block_data_policy() {
        let root = hex::decode("3d96b7d238e7e0456f6af8e7cdf0a67bd6cf9c2089ecb559c659dcaa1f880353")
            .unwrap();
        for v in 1..=8 {
            assert_eq!(
                verify_committed_block_data(v, &[], &root),
                Some(Ok(())),
                "v{v}"
            );
            assert!(
                matches!(verify_committed_block_data(v, &[], &[0; 32]), Some(Err(_))),
                "v{v}"
            );
        }
        for v in [0, 9, 10, 11, 12] {
            assert_eq!(verify_committed_block_data(v, &[], &[0; 32]), None, "v{v}");
        }
    }

    /// A `MsgPayForBlobs` whose `blob_sizes` are packed 10-byte varints
    /// with high bits in the last byte: the tx decoder's unknown-field
    /// check does not parse packed runs and gogoproto keeps the low bits
    /// (`ValidateBlobTxSkipCommitment` reads `GetMsgs()`), so Go accepts
    /// the blob tx; prost rejects the varint. Also an element read past
    /// its packed run is not reachable without a valid field after it.
    #[test]
    fn blob_tx_validation_reads_the_gogoproto_message() {
        use celestia_proto::Any;
        use celestia_proto::cosmos::tx::v1beta1::TxBody;
        use prost::Message as _;
        let ns = shares::Namespace::new_v0(&[1u8; 10]).unwrap();
        let data = vec![7u8; 100];
        let blob = shares::Blob::new_v0(ns, data.clone()).unwrap();
        let c = square::create_commitment(&blob, merkle::root_from_byte_slices, 64).unwrap();
        let signer = encoding::bech32::encode("celestia", &[3u8; 20]).unwrap();
        let field = |num: u8, v: &[u8]| {
            let mut o = vec![num << 3 | 2, u8::try_from(v.len()).unwrap()];
            o.extend_from_slice(v);
            o
        };
        // 100 as 10 bytes, last byte 0x7e (bits past 64 that gogoproto drops).
        let mut long = vec![0xe4];
        long.extend([0x80; 8]);
        long.push(0x7e);
        let pfb = [
            field(1, signer.as_bytes()),
            field(2, ns.as_bytes()),
            field(3, &long),
            field(4, &c),
            field(8, &[0]),
        ]
        .concat();
        let msg = Any {
            type_url: "/celestia.blob.v1.MsgPayForBlobs".into(),
            value: pfb,
        };
        assert!(MsgPayForBlobs::decode(msg.value.as_slice()).is_err());
        let body = TxBody {
            messages: vec![msg],
            ..Default::default()
        };
        let raw = celestia_proto::cosmos::tx::v1beta1::TxRaw {
            body_bytes: body.encode_to_vec(),
            auth_info_bytes: Vec::new(),
            signatures: Vec::new(),
        }
        .encode_to_vec();
        let tx = txdecode::decode(&raw).unwrap();
        let u = UnwrappedBlobTx {
            tx: raw,
            blobs: vec![sdk::tx::Blob {
                namespace_id: ns.id().to_vec(),
                namespace_version: 0,
                share_version: 0,
                data,
                signer: Vec::new(),
            }],
        };
        validate_blob_tx(&tx, &u).unwrap();
    }

    /// A tx without a fee: the ante handler dereferences the nil fee and
    /// panics. Fill drops the tx and keeps no writes instead of aborting
    /// the whole PrepareProposal (both the v10 per-tx branch and the v9
    /// in-place run).
    #[test]
    fn ante_panic_drops_tx() {
        use celestia_proto::Any;
        use celestia_proto::cosmos::tx::v1beta1::{AuthInfo, TxBody, TxRaw};
        use prost::Message as _;
        let mut ms = sdk::MultiStore::new();
        for (name, kind) in crate::stores::all() {
            ms.mount(name, kind).unwrap();
        }
        let mut ctx = Context::new(&mut ms, Header::default(), ExecMode::PrepareProposal);
        let deps = x_ante::StoreDeps::new(None);
        let raw = TxRaw {
            body_bytes: TxBody {
                messages: vec![Any {
                    type_url: "/cosmos.bank.v1beta1.MsgSend".into(),
                    value: Vec::new(),
                }],
                ..Default::default()
            }
            .encode_to_vec(),
            auth_info_bytes: AuthInfo::default().encode_to_vec(),
            signatures: vec![Vec::new()],
        }
        .encode_to_vec();
        let tx = txdecode::decode(&raw).unwrap();
        let depth = ctx.multistore().depth();
        take_panic_drops();
        assert!(!ante_fill_cached(&mut ctx, &tx, &deps, &raw));
        assert!(ante_fill(&mut ctx, &tx, &deps, &raw).is_err_and(|e| e.panicked));
        assert_eq!(ctx.multistore().depth(), depth);
        // The differential harness re-asks Go without the dropped tx.
        assert_eq!(take_panic_drops(), vec![raw]);
    }

    /// A `MsgCreateClient` whose solo machine `ClientState` has no
    /// consensus state: Go's tx decoder panics in `UnpackInterfaces`.
    /// `separate` drops the tx like one that fails to decode instead of
    /// aborting the whole PrepareProposal.
    #[test]
    fn decoder_panic_skips_tx() {
        use celestia_proto::Any;
        use celestia_proto::cosmos::tx::v1beta1::{TxBody, TxRaw};
        use prost::Message as _;
        let client_state = Any {
            type_url: "/ibc.lightclients.solomachine.v3.ClientState".into(),
            value: Vec::new(),
        };
        let msg = Any {
            type_url: "/ibc.core.client.v1.MsgCreateClient".into(),
            value: [
                vec![0x0a, u8::try_from(client_state.encoded_len()).unwrap()],
                client_state.encode_to_vec(),
            ]
            .concat(),
        };
        let raw = TxRaw {
            body_bytes: TxBody {
                messages: vec![msg],
                ..Default::default()
            }
            .encode_to_vec(),
            auth_info_bytes: Vec::new(),
            signatures: Vec::new(),
        }
        .encode_to_vec();
        assert!(txdecode::decode(&raw).is_err_and(|e| e.is_panic()));
        take_panic_drops();
        let s = separate(std::iter::once(raw.as_slice()));
        assert!(s.normal.is_empty());
        assert!(s.pff.is_empty());
        assert!(fill_decode(txdecode::decode(b"\x01"), b"\x01").is_none());
        // Only the panicking decode is recorded, not the plain decode error.
        assert_eq!(take_panic_drops(), vec![raw]);
    }

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// `raw` with the first byte of its first non-empty blob flipped: the
    /// signed SDK tx is unchanged, the share commitment no longer matches.
    fn tampered_blob_tx(raw: &[u8]) -> Option<Vec<u8>> {
        let mut u = txdecode::unmarshal_blob_tx(raw)?.ok()?;
        let blob = u.blobs.iter_mut().find(|b| !b.data.is_empty())?;
        blob.data[0] ^= 1;
        Some(txdecode::marshal_blob_tx(&u.tx, &u.blobs))
    }

    /// `prepare_proposal` with `cache` in place of the app's blob cache.
    fn prepare_with_cache(
        app: &mut App,
        cache: crate::blob_cache::BlobTxCache,
        req: &RequestPrepareProposal,
    ) -> TestResult<ResponsePrepareProposal> {
        let saved = std::mem::replace(&mut app.blob_tx_cache, cache);
        let res = app.prepare_proposal(req);
        app.blob_tx_cache = saved;
        Ok(res?)
    }

    /// Replays recorded devnets (Go v10.4 / v10.5 / v9 validators, every
    /// CheckTx before each proposal) and checks, for every recorded
    /// PrepareProposal and for the same request with invalid txs mixed in
    /// (a blob tx whose commitment no longer matches, a malformed blob tx,
    /// garbage bytes, a duplicate), that the response with the blob cache
    /// CheckTx filled is the response with an empty cache, and that the
    /// former is the recorded Go response.
    #[test]
    fn prepare_proposal_output_does_not_depend_on_the_blob_cache() -> TestResult {
        use crate::blob_cache::BlobTxCache;
        use abci_server::Application;
        use celestia_proto::celestia_core_proto::abci::{request, response};
        for fixture in ["blob", "v105-closure-blob", "v9-blob"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../conformance/fixtures/devnet")
                .join(fixture)
                .join("abci.rec");
            let records = abci_server::record::parse(&std::fs::read(path)?)?;
            let adapter = crate::AbciApp::new(App::new());
            let shared = adapter.shared();
            shared.lock().map_err(|e| e.to_string())?.blob_tx_cache =
                BlobTxCache::with_capacity(10_000);
            let (mut compared, mut warm_hits) = (0, 0);
            for exchange in abci_server::record::exchanges(&records)? {
                let Some(req) = exchange.request.value else {
                    continue;
                };
                if let (
                    request::Value::PrepareProposal(r),
                    Some(response::Value::PrepareProposal(go)),
                ) = (&req, &exchange.response.value)
                {
                    let mut app = shared.lock().map_err(|e| e.to_string())?;
                    let version = app.execution_version();
                    warm_hits += r
                        .txs
                        .iter()
                        .filter(|t| app.blob_tx_cache.contains(version, t))
                        .count();
                    let mut mixed = r.clone();
                    if let Some(bad) = r.txs.iter().find_map(|t| tampered_blob_tx(t)) {
                        mixed.txs.insert(0, bad);
                    }
                    if let Some(first) = r.txs.first() {
                        mixed.txs.push(first.clone());
                    }
                    mixed.txs.push(vec![0xff; 40]);
                    mixed.txs.push(b"\x0a\x01".to_vec());
                    for req in [r, &mixed] {
                        let warm = app.prepare_proposal(req)?;
                        let cold =
                            prepare_with_cache(&mut app, BlobTxCache::with_capacity(0), req)?;
                        assert_eq!(warm, cold, "{fixture} h={}", req.height);
                        compared += 1;
                    }
                    let ours = app.prepare_proposal(r)?;
                    assert_eq!(&ours, go, "{fixture} h={}", r.height);
                }
                adapter.handle(req);
            }
            assert!(compared > 0, "{fixture}: {compared} {warm_hits}");
            assert!(warm_hits > 0, "{fixture}: {compared} {warm_hits}");
        }
        Ok(())
    }

    /// PrepareProposal skips the commitment check of a blob tx that a
    /// successful CheckTx admitted to the blob cache (Go v10.5.0's
    /// `ValidateBlobTxWithCache`), as ProcessProposal does. A cache entry
    /// for a tx whose commitment does not match (impossible through
    /// CheckTx; inserted here) shows which path ran. ProcessProposal on a
    /// node whose cache lacks the tx still recomputes the commitment and
    /// rejects the block.
    #[test]
    fn prepare_proposal_uses_the_check_tx_blob_cache() -> TestResult {
        use crate::blob_cache::BlobTxCache;
        use abci_server::Application;
        use celestia_proto::celestia_core_proto::abci::request;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../conformance/fixtures/devnet/blob/abci.rec");
        let records = abci_server::record::parse(&std::fs::read(path)?)?;
        let adapter = crate::AbciApp::new(App::new());
        let shared = adapter.shared();
        for exchange in abci_server::record::exchanges(&records)? {
            let Some(req) = exchange.request.value else {
                continue;
            };
            if let request::Value::PrepareProposal(r) = &req
                && let Some((i, bad)) = r
                    .txs
                    .iter()
                    .enumerate()
                    .find_map(|(i, t)| tampered_blob_tx(t).map(|b| (i, b)))
            {
                let mut app = shared.lock().map_err(|e| e.to_string())?;
                let version = app.execution_version();
                let mut req = r.clone();
                req.txs[i] = bad.clone();
                let cold = prepare_with_cache(&mut app, BlobTxCache::with_capacity(0), &req)?;
                assert!(!cold.txs.contains(&bad));
                let mut cache = BlobTxCache::with_capacity(1);
                cache.remember(version, &bad);
                let warm = prepare_with_cache(&mut app, cache, &req)?;
                assert!(warm.txs.contains(&bad));
                app.blob_tx_cache = BlobTxCache::with_capacity(0);
                let status = app
                    .process_proposal(&RequestProcessProposal {
                        txs: warm.txs.clone(),
                        square_size: warm.square_size,
                        data_root_hash: warm.data_root_hash.clone(),
                        height: req.height,
                        time: req.time,
                        proposer_address: req.proposer_address.clone(),
                        next_validators_hash: req.next_validators_hash.clone(),
                        ..RequestProcessProposal::default()
                    })?
                    .status;
                assert_eq!(status, ProposalStatus::Reject as i32);
                return Ok(());
            }
            adapter.handle(req);
        }
        Err("no proposal with a blob tx".into())
    }

    #[test]
    fn proposed_square_is_reused_only_for_the_same_square() {
        let empty = square::empty_square();
        let other = square::Square::from_shares_unchecked(shares::tail_padding_shares(4));
        let fresh = |s: &square::Square| data_root(s).unwrap_or_default();
        // A cached entry with a deliberately wrong root shows which path ran.
        let cached = ProposedSquare(Some((empty.clone(), 1, vec![7])));
        assert_eq!(cached.data_root(&empty).unwrap_or_default(), (1, vec![7]));
        assert_eq!(cached.data_root(&other).unwrap_or_default(), fresh(&other));
        assert_eq!(
            ProposedSquare::default()
                .data_root(&empty)
                .unwrap_or_default(),
            fresh(&empty)
        );
    }
}
