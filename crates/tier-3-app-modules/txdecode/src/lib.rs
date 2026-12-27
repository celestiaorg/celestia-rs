//! Consensus-exact port of celestia-app v10.4.0's transaction decoder.
//!
//! [`decode`] is `encoding.MakeConfig(...).TxConfig.TxDecoder()`, the decoder
//! `BaseApp` runs on every block tx in FinalizeBlock (and CheckTx /
//! ProcessProposal run on unwrapped bytes). It is a chain of wrappers:
//!
//! 1. `rejectEmptyTxDecoder`: empty bytes are an (unregistered) error.
//! 2. `blobTxDecoder`: if the bytes parse as a go-square v4 `BlobTx` with type
//!    id `BLOB`, it must be canonical and valid ([`unmarshal_blob_tx`]); the
//!    inner tx continues down the chain.
//! 3. `indexWrapperDecoder`: if the bytes parse (gogoproto) as an
//!    `IndexWrapper` with type id `INDX`, the inner tx is decoded and must
//!    hold exactly one `MsgPayForBlobs`.
//! 4. cosmos-sdk `DefaultTxDecoder` ([`default_tx_decode`]): ADR-027 check on
//!    `TxRaw`, `unknownproto` on `TxRaw` / `TxBody` (non-critical fields
//!    allowed) / `AuthInfo`, gogoproto unmarshal and `UnpackInterfaces`.
//!
//! No other wrapper exists in v10: go-square's `FibreTx` is only used
//! during square construction and never reaches the decoder.
//!
//! Errors carry the ABCI codespace/code Go reports for the error
//! (`errorsmod.ABCIInfo`): `sdk`/2 for decode failures, `undefined`/1 for
//! unregistered errors (empty tx, invalid `BlobTx`), `app`/11144–11145 for
//! invalid `IndexWrapper` contents, and `undefined`/111222 (`ErrPanic`) where
//! Go panics and `BaseApp` recovers.

#![expect(
    clippy::many_single_char_names,
    reason = "short names follow the Go decoder"
)]

mod canonical;
mod convert;
mod custom;
mod go_types;
mod gogo;
pub use gogo::{WireField, count_cosmos_tx_entries, wire_fields};
mod jsonpb;
pub mod protowire;
mod registry;
pub use go_types::go_type_name;
pub use registry::{absent_from_release, added_in_v10};
mod unknownproto;
mod unpack;
mod v1;
mod wrappers;

use celestia_proto::cosmos::tx::v1beta1::{AuthInfo, ModeInfo, mode_info};
use sdk::SdkError;
use sdk::tx::Tx;

pub use wrappers::{
    BlobTxError, PgoField, UnwrappedBlobTx, marshal_blob_tx, pgo_fields, unmarshal_blob_tx,
    unmarshal_blob_tx_v9, unmarshal_blob_tx_v034, unmarshal_index_wrapper,
};

use crate::gogo::{Dyn, GoError, Mode};
use crate::unpack::UnpackError;

/// Codespace of errors Go does not register (`errorsmod.UndefinedCodespace`).
pub const UNDEFINED_CODESPACE: &str = "undefined";

/// `MsgPayForBlobs` type URL.
const MSG_PAY_FOR_BLOBS: &str = "/celestia.blob.v1.MsgPayForBlobs";

/// An unregistered Go error (`ABCIInfo` → `undefined`/1).
fn undefined(log: impl Into<String>) -> SdkError {
    SdkError::new(UNDEFINED_CODESPACE, 1, log)
}

/// `errorsmod.ErrPanic` (`BaseApp` recovers decoder panics into it); it is
/// registered in the `undefined` codespace.
fn panic_err(log: impl AsRef<str>) -> SdkError {
    SdkError::new(
        UNDEFINED_CODESPACE,
        111_222,
        format!("{}: panic", log.as_ref()),
    )
}

/// Inputs longer than this are decoded on a thread with a large stack: Go's
/// recursion limits (10 000 nested messages) need more than a default thread
/// stack in the recursive Rust walkers.
const LARGE_INPUT: usize = 8 * 1024;
const LARGE_STACK: usize = 256 * 1024 * 1024;

fn with_stack(len: usize, f: impl FnOnce() -> sdk::Result<Tx> + Send) -> sdk::Result<Tx> {
    if len <= LARGE_INPUT {
        return f();
    }
    let app_version = sdk::version::app_version();
    std::thread::scope(|s| {
        match std::thread::Builder::new()
            .stack_size(LARGE_STACK)
            .spawn_scoped(s, || {
                sdk::version::set_app_version(app_version);
                f()
            }) {
            Ok(h) => match h.join() {
                Ok(v) => v,
                Err(e) => std::panic::resume_unwind(e),
            },
            Err(e) => Err(undefined(format!("spawning decoder thread: {e}"))),
        }
    })
}

/// Runs `f` on a thread with a stack of `stack_bytes`, for the recursive
/// gogoproto walkers ([`gogo_unmarshal`]) on deeply nested input. The
/// thread takes the caller's app version and decoder schema ([`V1`],
/// [`V9`]). A panic in `f` resumes on the caller's thread.
///
/// # Errors
///
/// `f`'s error, or an error when the thread cannot be spawned.
pub fn on_stack<T: Send>(
    stack_bytes: usize,
    f: impl FnOnce() -> sdk::Result<T> + Send,
) -> sdk::Result<T> {
    let app_version = sdk::version::app_version();
    let (v1, v9) = (v1(), v9());
    std::thread::scope(|s| {
        match std::thread::Builder::new()
            .stack_size(stack_bytes)
            .spawn_scoped(s, || {
                sdk::version::set_app_version(app_version);
                V1.with(|v| v.set(v1));
                V9.with(|v| v.set(v9));
                f()
            }) {
            Ok(h) => match h.join() {
                Ok(v) => v,
                Err(e) => std::panic::resume_unwind(e),
            },
            Err(e) => Err(undefined(format!("spawning decoder thread: {e}"))),
        }
    })
}

std::thread_local! {
    /// Set while decoding with celestia-app v9.0.8's decoder ([`decode_v9`]).
    static V9: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set while decoding with celestia-app v3.13.0's decoder ([`decode_v1`]).
    static V1: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the current decode runs with v9.0.8's registry and schema.
pub(crate) fn v9() -> bool {
    V9.with(std::cell::Cell::get)
}

/// Whether the current decode runs with v3.13.0's registry and schema
/// (app version 1, [`v1`]).
pub(crate) fn v1() -> bool {
    V1.with(std::cell::Cell::get)
}

/// Restores [`V1`] to its value before [`with_v1`] when dropped, also
/// while a panic unwinds (the thread may be a pooled worker that decodes
/// production transactions next).
struct V1Restore(bool);

impl Drop for V1Restore {
    fn drop(&mut self) {
        V1.with(|v| v.set(self.0));
    }
}

/// Runs `f` with celestia-app v3.13.0's registry and schema (app version
/// 1): the gogoproto helpers ([`gogo_repack`], [`gogo_marshaled`],
/// [`prost_compatible`]) and decoding.
fn with_v1<T>(f: impl FnOnce() -> T) -> T {
    let _restore = V1Restore(V1.with(|v| v.replace(true)));
    f()
}

/// Whether a gogoproto helper called outside a v1 decode must take the v1
/// schema: on a thread executing a cosmos-sdk v0.46 block (the legacy
/// driver's scope, app versions 1 to 3, which run celestia-app v3.13.0).
fn enter_v1() -> bool {
    !v1() && sdk::version::is_sdk_v046(0)
}

/// Codespace of [`decode_v1`]'s error for a nesting limit of this decoder
/// that cosmos-sdk v0.46 does not have (see [`is_v1_unsupported_limit`]).
const V1_UNSUPPORTED_LIMIT_CODESPACE: &str = "txdecode-v1-unsupported-limit";

/// Whether `e` is [`decode_v1`] tripping a nesting limit that Go v0.46's
/// decoder does not have (`unknownproto`'s recursion limit): Go would
/// decode further, so the caller must not report a decode failure.
#[must_use]
pub fn is_v1_unsupported_limit(e: &SdkError) -> bool {
    e.codespace == V1_UNSUPPORTED_LIMIT_CODESPACE && e.code == 1
}

/// celestia-app v3.13.0's `TxConfig.TxDecoder()` (app version 1, as the
/// multiplexer runs it for app versions 1 to 3): celestia-core v0.34's
/// `UnmarshalIndexWrapper` (the inner tx of an `IndexWrapper`, with no
/// check of its messages), then cosmos-sdk v0.46's `DefaultTxDecoder`
/// with the v1 interface registry and v0.46 message schema ([`v1`]).
/// celestia-core v0.34 delivers only the inner tx of a `BlobTx`, so no
/// `BlobTx` reaches it; empty bytes decode (to a tx without messages).
pub fn decode_v1(raw: &[u8]) -> sdk::Result<Tx> {
    with_stack(raw.len(), || {
        with_v1(|| match unmarshal_index_wrapper(raw) {
            Some((inner, _)) => decode_sdk_tx(&inner, false),
            None => decode_sdk_tx(raw, false),
        })
    })
}

/// Runs `f` with celestia-app v9.0.8's registry and schema when `v9` (the
/// gogoproto helpers, [`unpack_cosmos_tx_msgs`]), else as is.
pub fn scoped_v9<T>(v9: bool, f: impl FnOnce() -> T) -> T {
    if v9 { with_v9(f) } else { f() }
}

fn with_v9<T>(f: impl FnOnce() -> T) -> T {
    let prev = V9.with(|v| v.replace(true));
    let out = f();
    V9.with(|v| v.set(prev));
    out
}

/// celestia-app v9.0.8's `TxConfig.TxDecoder()` (app version 9, ADR 0004).
///
/// Differs from [`decode`] in: no empty-tx rejection; go-square
/// v4.0.0-rc4's `UnmarshalBlobTx` (no canonical / nested / unknown-field
/// checks); an `IndexWrapper` may wrap any tx; the interface registry has no
/// `celestia.fibre.v1` / `celestia.valaddr.v1` types and no
/// `MsgCreateNativeSyntheticToken` (hyperlane-cosmos v1.1.0); `MsgForward`
/// has no fields 7 / 8.
pub fn decode_v9(raw: &[u8]) -> sdk::Result<Tx> {
    with_stack(raw.len(), || {
        with_v9(|| {
            // blobTxDecoder (rc4)
            match unmarshal_blob_tx_v9(raw) {
                Some(Ok(UnwrappedBlobTx { tx: inner, blobs })) => {
                    let mut tx = index_wrapper_decode_v9(&inner)?;
                    tx.blobs = blobs;
                    Ok(tx)
                }
                Some(Err(e)) => Err(undefined(e.to_string())),
                None => index_wrapper_decode_v9(raw),
            }
        })
    })
}

/// v9 `indexWrapperDecoder`: decodes the wrapped tx, whatever it holds.
fn index_wrapper_decode_v9(raw: &[u8]) -> sdk::Result<Tx> {
    let Some((inner, share_indexes)) = unmarshal_index_wrapper(raw) else {
        return decode_sdk_tx(raw, false);
    };
    let mut tx = decode_sdk_tx(&inner, false)?;
    tx.share_indexes = share_indexes;
    Ok(tx)
}

/// celestia-app v9.0.8 `hasDuplicateTxRawField`: whether a top-level field
/// other than `signatures` (3) appears more than once (undecodable bytes:
/// `false`).
#[must_use]
pub fn has_duplicate_tx_raw_field(mut tx: &[u8]) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    while !tx.is_empty() {
        let (num, _, n) = protowire::consume_field(tx);
        if n < 0 {
            return false;
        }
        if num != 3 && !seen.insert(num) {
            return true;
        }
        #[expect(
            clippy::cast_sign_loss,
            reason = "the guard above makes n not negative"
        )]
        let rest = &tx[n as usize..];
        tx = rest;
    }
    false
}

pub use jsonpb::Fail as GoFail;

/// ibc-go `CosmosTx.UnpackInterfaces` with the interface registry as the
/// unpacker (what `ProtoCodec.Unmarshal` and `UnmarshalJSON` run after
/// decoding a `CosmosTx`): each message is resolved as an `sdk.Msg` by a
/// fresh `statefulUnpacker`, so nested `Any`s (`MsgExec` in `MsgExec` ...)
/// fail past 10 levels or 100 unpack calls. `Err` is Go's error; Go panics
/// where an `UnpackInterfaces` method dereferences a nil pointer (a
/// solo machine `ClientState` without a consensus state).
pub fn unpack_cosmos_tx_msgs(msgs: &[celestia_proto::Any]) -> Result<(), GoFail> {
    for m in msgs {
        let bz = prost::Message::encode_to_vec(m);
        let mut any = gogo::unmarshal("google.protobuf.Any", &bz).map_err(|e| GoFail::Err(e.0))?;
        unpack::registry_unpack_any(Some(&mut any), registry::iface::MSG).map_err(|e| match e {
            UnpackError::Err(e) => GoFail::Err(e.0),
            UnpackError::Panic(p) => GoFail::Panic(p),
        })?;
    }
    Ok(())
}

/// ICS-27 `DeserializeCosmosTx` with `EncodingProto3JSON` up to its loop:
/// `ProtoCodec.UnmarshalJSON(data, &CosmosTx{})`, i.e. gogoproto `jsonpb`
/// with the interface registry resolving `Any`s (see the `jsonpb` module),
/// then [`unpack_cosmos_tx_msgs`]. A `null` message is a nil `*Any`
/// (`None`); every other `Any` holds gogoproto's `Marshal` of the decoded
/// message, as Go stores it. `v9`: celestia-app v9.0.8's registry and
/// schema.
pub fn unmarshal_cosmos_tx_json(
    data: &[u8],
    v9: bool,
) -> Result<Vec<Option<celestia_proto::Any>>, GoFail> {
    let run = || {
        let msgs = jsonpb::unmarshal_cosmos_tx(data)?;
        let msgs: Vec<Option<celestia_proto::Any>> = msgs
            .into_iter()
            .map(|m| {
                m.map(|(t, value)| celestia_proto::Any {
                    type_url: gostr::from_go_vec(t),
                    value,
                })
            })
            .collect();
        let present: Vec<celestia_proto::Any> = msgs.iter().flatten().cloned().collect();
        unpack_cosmos_tx_msgs(&present)?;
        Ok(msgs)
    };
    gojson::on_large_stack(data.len(), || if v9 { with_v9(run) } else { run() })
}

/// gogoproto `Unmarshal` of `data` into the registered message `name` (full
/// proto name, e.g. `cosmos.tx.v1beta1.TxRaw`) with Go's semantics (no UTF-8
/// checks, customtype and stdtime validation, last-wins scalars), re-encoded
/// so prost decodes the struct Go holds (strings in Go form, `gostr`). `Err` is
/// Go's unmarshal error. `Any` fields are not unpacked.
pub fn gogo_unmarshal(name: &str, data: &[u8]) -> Result<Vec<u8>, String> {
    let d = gogo::unmarshal(name, data).map_err(|e| e.0)?;
    Ok(gogo::marshal(&d, Mode::Struct))
}

/// The decoded message of `any` (in [`gogo_unmarshal`]'s form) as Go holds
/// it after gogoproto marshaled it once: `MarshalTo` of a nil `math.Int`
/// (pointer receiver) sets it to zero in place, so every nil `Int` of the
/// message (nested `Any`s aside) reads as zero afterwards; a nil
/// `LegacyDec` stays nil (its `MarshalTo` works on a copy). Go marshals a
/// message this way in `GetMsgV1Signers` (`NewAnyWithValue`): authz
/// `DispatchActions` and the ICA host's `authenticateTx` run handlers on
/// messages changed so. `any` is returned unchanged when it does not
/// decode.
#[must_use]
pub fn gogo_marshaled(any: &celestia_proto::Any) -> celestia_proto::Any {
    if enter_v1() {
        return with_v1(|| gogo_marshaled(any));
    }
    if !v1() && !v9() && sdk::version::release(0).v9_registry() {
        return with_v9(|| gogo_marshaled(any));
    }
    let name = any.type_url.rsplit('/').next().unwrap_or_default();
    let Ok(mut d) = gogo::unmarshal(name, &any.value) else {
        return any.clone();
    };
    gogo::zero_nil_ints(&mut d);
    celestia_proto::Any {
        type_url: any.type_url.clone(),
        value: gogo::marshal(&d, Mode::Struct),
    }
}

/// [`gogo_marshaled`] as gogoproto's wire bytes ([`Mode::Marshal`]): the
/// struct Go holds after `GetMsgV1Signers` marshaled it once (nil `Int`s
/// zero), with every nested `Any` keeping its `Value` as received
/// (`codectypes.Any.Marshal` writes `Value`, not the cached message). This
/// is what `fmt` prints of that struct, e.g. authz `DispatchActions`'
/// `failed to execute message; message %v`, which gov stores as a
/// proposal's `failed_reason`. `any` is returned unchanged when it does not
/// decode.
#[must_use]
pub fn gogo_marshaled_wire(any: &celestia_proto::Any) -> celestia_proto::Any {
    if enter_v1() {
        return with_v1(|| gogo_marshaled_wire(any));
    }
    if !v1() && !v9() && sdk::version::release(0).v9_registry() {
        return with_v9(|| gogo_marshaled_wire(any));
    }
    let name = any.type_url.rsplit('/').next().unwrap_or_default();
    let Ok(mut d) = gogo::unmarshal(name, &any.value) else {
        return any.clone();
    };
    gogo::zero_nil_ints(&mut d);
    celestia_proto::Any {
        type_url: any.type_url.clone(),
        value: gogo::marshal(&d, Mode::Marshal),
    }
}

/// `codectypes.NewAnyWithValue(msg)` of a message Go holds as a decoded
/// struct: gogoproto `Marshal(Unmarshal(any.value))`, which is what Go
/// stores when it re-packs a message (gov `Proposal.Messages`, authz
/// grants, feegrant allowances). Differs from the bytes as received when
/// they are not gogoproto's canonical encoding (field order, repeated
/// scalars, non-nullable `stdtime` / customtype fields left out, ...).
/// `any` is returned unchanged when its type is unknown or does not
/// decode (Go fails earlier in those cases). Executing at app version 9
/// (`sdk::version`), the v9.0.8 schema applies (e.g. hyperlane-cosmos
/// v1.1.0's `RemoteRouter.receiver_contract` is a string, not a
/// non-nullable `HexAddress`).
#[must_use]
pub fn gogo_repack(any: &celestia_proto::Any) -> celestia_proto::Any {
    if enter_v1() {
        return with_v1(|| gogo_repack(any));
    }
    if !v1() && !v9() && sdk::version::release(0).v9_registry() {
        return with_v9(|| gogo_repack(any));
    }
    let name = any.type_url.rsplit('/').next().unwrap_or_default();
    match gogo::unmarshal(name, &any.value) {
        Ok(d) => celestia_proto::Any {
            type_url: any.type_url.clone(),
            value: gogo::marshal(&d, Mode::Marshal),
        },
        Err(_) => any.clone(),
    }
}

/// An `Any` from its JSON as gogoproto's jsonpb decodes it with the
/// interface registry (`ProtoCodec.UnmarshalJSON`, for example of a
/// genesis file; see the `jsonpb` module). jsonpb decodes the members into
/// the registered Go type and sets the value to `proto.Marshal` of it
/// (gogoproto v1.7.0 `jsonpb/jsonpb.go`, `Unmarshaler.unmarshal`), also
/// for an `Any` nested in the message. The bytes thus have the
/// non-nullable fields that prost leaves out when they are empty, and a
/// `LegacyDec` as its 18-decimal integer. `None` when the JSON does not
/// decode this way, or on a thread that executes a cosmos-sdk v0.46 block
/// (the schema table is that of later releases).
#[must_use]
pub fn unmarshal_any_json(data: &[u8]) -> Option<celestia_proto::Any> {
    if v1() || sdk::version::is_sdk_v046(0) {
        return None;
    }
    let run = || {
        let (type_url, value) = jsonpb::unmarshal_any(data).ok()?;
        Some(celestia_proto::Any {
            type_url: gostr::from_go_vec(type_url),
            value,
        })
    };
    let v9 = !v9() && sdk::version::release(0).v9_registry();
    gojson::on_large_stack(data.len(), || if v9 { with_v9(run) } else { run() })
}

/// The message `any` as Go's handlers see it, re-encoded so prost decodes
/// the same struct: gogoproto's decoding ([`gogo_unmarshal`], with the
/// executing app version's schema; nested `Any` values too, see
/// `gogo::Mode::Struct`). prost reads some encodings differently or not at
/// all: a repeated `stdtime` / `stdduration` field is merged by prost and
/// replaced by gogoproto (`StdTimeUnmarshal` overwrites); keys past
/// `u32::MAX`, mismatched groups and 10-byte varints above 1 fail prost;
/// v9.0.8's `MsgForward` has no fields 7 and 8.
/// `None` when gogoproto cannot decode it (Go never runs such a message).
#[must_use]
pub fn prost_compatible(any: &celestia_proto::Any) -> Option<celestia_proto::Any> {
    if enter_v1() {
        return with_v1(|| prost_compatible(any));
    }
    let name = any.type_url.rsplit('/').next().unwrap_or_default();
    let v9 = !v1() && (v9() || sdk::version::release(0).v9_registry());
    let value = scoped_v9(v9, || gogo_unmarshal(name, &any.value)).ok()?;
    Some(celestia_proto::Any {
        type_url: any.type_url.clone(),
        value,
    })
}

/// The decoder of the release that executes `app_version`
/// ([`sdk::version::Release::v9_registry`]): [`decode_v9`] for v9.0.8 (and
/// app versions 1 to 8), else [`decode`].
pub fn decode_for(app_version: u64, raw: &[u8]) -> sdk::Result<Tx> {
    let previous = sdk::version::app_version();
    sdk::version::set_app_version(app_version);
    let result = if sdk::version::Release::executing(app_version).v9_registry() {
        decode_v9(raw)
    } else {
        decode(raw)
    };
    sdk::version::set_app_version(previous);
    result
}

/// celestia-app's `TxConfig.TxDecoder()`: decodes raw block tx bytes.
///
/// Go accepts messages nested up to `unknownproto`'s recursion limit (e.g.
/// ~5 000 levels of multisig `ModeInfo`), so the returned struct can be very
/// deep. Nested modes drop iteratively, but recursive `Clone` or `PartialEq`
/// on the returned transaction may need several MB of stack.
pub fn decode(raw: &[u8]) -> sdk::Result<Tx> {
    with_stack(raw.len(), || decode_inner(raw))
}

fn decode_inner(raw: &[u8]) -> sdk::Result<Tx> {
    // rejectEmptyTxDecoder
    if raw.is_empty() {
        return Err(undefined("tx bytes are empty"));
    }
    // blobTxDecoder
    match unmarshal_blob_tx(raw) {
        Some(Ok(UnwrappedBlobTx { tx: inner, blobs })) => {
            let mut tx = index_wrapper_decode(&inner)?;
            tx.blobs = blobs;
            Ok(tx)
        }
        Some(Err(e)) => Err(undefined(e.to_string())),
        None => index_wrapper_decode(raw),
    }
}

/// `indexWrapperDecoder` applied to `raw`.
fn index_wrapper_decode(raw: &[u8]) -> sdk::Result<Tx> {
    let strict = !v9() && sdk::version::is_v12(sdk::version::app_version());
    let Some((inner, share_indexes)) = unmarshal_index_wrapper(raw) else {
        return decode_sdk_tx(raw, strict);
    };
    let mut tx = decode_sdk_tx(&inner, strict)?;
    if tx.body.messages.len() != 1 {
        return Err(SdkError::new(
            "app",
            11_145,
            "index wrapper txs must contain exactly one message",
        ));
    }
    if tx.body.messages[0].type_url != MSG_PAY_FOR_BLOBS {
        return Err(SdkError::new(
            "app",
            11_144,
            "index wrapper txs must contain a MsgPayForBlobs",
        ));
    }
    tx.share_indexes = share_indexes;
    Ok(tx)
}

fn tx_decode_err(e: &GoError) -> SdkError {
    sdk::error::sdk::tx_decode(&e.0)
}

fn unpack_err(e: UnpackError) -> SdkError {
    match e {
        UnpackError::Err(e) => tx_decode_err(&e),
        UnpackError::Panic(p) => panic_err(p),
    }
}

/// cosmos-sdk `DefaultTxDecoder` (no celestia wrappers), used by transaction
/// queries to read committed transactions across app versions.
pub fn default_tx_decode(tx_bytes: &[u8]) -> sdk::Result<Tx> {
    with_stack(tx_bytes.len(), || decode_sdk_tx(tx_bytes, false))
}

/// [`default_tx_decode`] with celestia-app v9.0.8's interface registry
/// (app version 9).
pub fn default_tx_decode_v9(tx_bytes: &[u8]) -> sdk::Result<Tx> {
    with_stack(tx_bytes.len(), || {
        with_v9(|| decode_sdk_tx(tx_bytes, false))
    })
}

/// SDK StrictTxDecoder replaces the unknown-field walk at each component,
/// before gogoproto decoding and UnpackInterfaces, with a fresh depth budget.
fn reject_tx_fields(
    bytes: &[u8],
    info: &'static celestia_proto::wire_table::MessageInfo,
    allow_non_critical: bool,
    strict: bool,
) -> sdk::Result<bool> {
    if strict {
        canonical::check_message(bytes, info, 0).map_err(|e| tx_decode_err(&e))?;
        Ok(false)
    } else {
        let r = unknownproto::reject_unknown_fields(bytes, info, allow_non_critical);
        if let Err(e) = r.result {
            // cosmos-sdk v0.46's `RejectUnknownFields` has no recursion
            // limit: Go would walk on, so this is no decode failure of
            // the v1 decoder.
            if r.recursion_limit && v1() {
                return Err(SdkError::new(V1_UNSUPPORTED_LIMIT_CODESPACE, 1, e.0));
            }
            return Err(tx_decode_err(&e));
        }
        let has = r.has_unknown_non_criticals;
        Ok(has)
    }
}

fn decode_sdk_tx(tx_bytes: &[u8], strict: bool) -> sdk::Result<Tx> {
    reject_non_adr027_tx_raw(tx_bytes).map_err(|e| tx_decode_err(&e))?;
    let tx_raw_info = gogo::info("cosmos.tx.v1beta1.TxRaw").map_err(|e| tx_decode_err(&e))?;
    reject_tx_fields(tx_bytes, tx_raw_info, false, strict)?;
    // cdc.Unmarshal(txBytes, &raw): its error is returned unwrapped.
    let raw = gogo::unmarshal("cosmos.tx.v1beta1.TxRaw", tx_bytes).map_err(|e| undefined(e.0))?;
    let body_bytes = raw.bytes(1).to_vec();
    let auth_info_bytes = raw.bytes(2).to_vec();
    let signatures = raw.bytes_list(3);

    let body_info = gogo::info("cosmos.tx.v1beta1.TxBody").map_err(|e| tx_decode_err(&e))?;
    let has_unknown_non_criticals = reject_tx_fields(&body_bytes, body_info, true, strict)?;
    let mut body =
        gogo::unmarshal("cosmos.tx.v1beta1.TxBody", &body_bytes).map_err(|e| tx_decode_err(&e))?;
    unpack::unpack_tx_body(&mut body).map_err(unpack_err)?;

    let auth_info = gogo::info("cosmos.tx.v1beta1.AuthInfo").map_err(|e| tx_decode_err(&e))?;
    reject_tx_fields(&auth_info_bytes, auth_info, false, strict)?;
    let mut auth = gogo::unmarshal("cosmos.tx.v1beta1.AuthInfo", &auth_info_bytes)
        .map_err(|e| tx_decode_err(&e))?;
    unpack::unpack_auth_info(&mut auth).map_err(unpack_err)?;

    let auth_info = convert::auth_info(&auth);
    if !v9() && sdk::version::is_v12(sdk::version::app_version()) {
        for signer in &auth_info.signer_infos {
            check_multisig_depth(signer.mode_info.as_ref()).map_err(|e| tx_decode_err(&e))?;
        }
    }
    if strict {
        for (signer, signature) in auth_info.signer_infos.iter().zip(&signatures) {
            if let Some(mode) = &signer.mode_info {
                canonical::check_multisignature(mode, signature).map_err(|e| tx_decode_err(&e))?;
            }
        }
    }

    build_tx(
        tx_bytes,
        body_bytes,
        auth_info_bytes,
        signatures,
        &body,
        auth_info,
        has_unknown_non_criticals,
    )
}

/// cosmos-sdk `MaxMultisigDepth` (celestiaorg/cosmos-sdk #335): the deepest
/// multisig nesting of a mode info that the decoders accept from app
/// version 12. A multisig of single signers has depth 1.
const MAX_MULTISIG_DEPTH: usize = 4;

/// `checkMultisigDepth`: fails if `mode_info` nests multisigs deeper than
/// [`MAX_MULTISIG_DEPTH`]. The walk stops at the limit, so it is bounded.
fn check_multisig_depth(mode_info: Option<&ModeInfo>) -> Result<(), GoError> {
    let mut pending = vec![(mode_info, 0usize)];
    while let Some((mode_info, outer_multisig_count)) = pending.pop() {
        let Some(mode_info::Sum::Multi(multi)) = mode_info.and_then(|m| m.sum.as_ref()) else {
            continue;
        };
        if outer_multisig_count >= MAX_MULTISIG_DEPTH {
            return Err(GoError::new(format!(
                "multisig nesting depth exceeds {MAX_MULTISIG_DEPTH}"
            )));
        }
        let depth = outer_multisig_count + 1;
        pending.extend(multi.mode_infos.iter().map(|m| (Some(m), depth)));
    }
    Ok(())
}

fn build_tx(
    tx_bytes: &[u8],
    body_bytes: Vec<u8>,
    auth_info_bytes: Vec<u8>,
    signatures: Vec<Vec<u8>>,
    body: &Dyn,
    auth_info: AuthInfo,
    body_has_unknown_non_criticals: bool,
) -> sdk::Result<Tx> {
    // `GetMsgs` panics if a message was not unpacked (empty type URL).
    let mut normalized_msgs = Vec::new();
    for any in body.msg_list(1) {
        let Some(cached) = &any.cached else {
            return Err(panic_err(
                "any cached value is nil, transaction messages must be correctly packed any values",
            ));
        };
        normalized_msgs.push(celestia_proto::Any {
            type_url: gostr::from_go_bytes(any.bytes(1)).into_owned(),
            value: gogo::marshal(cached, Mode::Struct),
        });
    }
    Ok(Tx {
        tx_bytes: tx_bytes.to_vec(),
        body_bytes,
        auth_info_bytes,
        signatures,
        body: convert::tx_body(body),
        auth_info,
        body_has_unknown_non_criticals,
        normalized_msgs,
        ..Tx::default()
    })
}

/// `rejectNonADR027TxRaw`: ascending field numbers (repeats allowed), only
/// wire type 2, minimal length-prefix varints.
#[expect(
    clippy::cast_sign_loss,
    reason = "m and n are not negative after their guards"
)]
fn reject_non_adr027_tx_raw(mut tx: &[u8]) -> Result<(), GoError> {
    let mut prev: i64 = 0;
    while !tx.is_empty() {
        let (num, wt, m) = protowire::consume_tag(tx);
        if m < 0 {
            return Err(GoError::new(format!(
                "invalid length; {}",
                protowire::parse_error(m)
            )));
        }
        if wt != protowire::BYTES {
            return Err(GoError::new(format!("expected 2 wire type, got {wt}")));
        }
        if num < prev {
            return Err(GoError::new(format!(
                "txRaw must follow ADR-027, got tagNum {num} after tagNum {prev}"
            )));
        }
        prev = num;
        let (len, n) = protowire::consume_varint(&tx[m as usize..]);
        if n < 0 {
            return Err(GoError::new(format!(
                "invalid length; {}",
                protowire::parse_error(n)
            )));
        }
        if protowire::size_varint(len) != n as usize {
            return Err(GoError::new(format!(
                "length prefix varint for tagNum {num} is not as short as possible"
            )));
        }
        let (_, _, m) = protowire::consume_field(tx);
        if m < 0 {
            return Err(GoError::new(format!(
                "invalid length; {}",
                protowire::parse_error(m)
            )));
        }
        tx = &tx[m as usize..];
    }
    Ok(())
}

/// Test-only access to the gogoproto re-encoding of a decoded tx, used by the
/// conformance tests to compare against Go's `Marshal` output.
#[doc(hidden)]
pub mod testing {
    /// gogoproto `Marshal` output of a decoded tx.
    pub struct CanonicalTx {
        /// `TxBody`.
        pub body: Vec<u8>,
        /// `AuthInfo`.
        pub auth_info: Vec<u8>,
        /// Each unpacked message.
        pub msgs: Vec<Vec<u8>>,
    }

    /// gogoproto `Marshal` of the decoded `TxBody`, `AuthInfo` and of each
    /// unpacked message, as Go holds them after decoding.
    #[must_use]
    pub fn canonical_tx(body_bytes: &[u8], auth_info_bytes: &[u8]) -> Option<CanonicalTx> {
        use crate::gogo::{Mode, marshal, unmarshal};
        let mut body = unmarshal("cosmos.tx.v1beta1.TxBody", body_bytes).ok()?;
        crate::unpack::unpack_tx_body(&mut body).ok()?;
        let mut auth = unmarshal("cosmos.tx.v1beta1.AuthInfo", auth_info_bytes).ok()?;
        crate::unpack::unpack_auth_info(&mut auth).ok()?;
        let msgs = body
            .msg_list(1)
            .iter()
            .map(|a| a.cached.as_ref().map(|c| marshal(c, Mode::Marshal)))
            .collect::<Option<Vec<_>>>()?;
        Some(CanonicalTx {
            body: marshal(&body, Mode::Marshal),
            auth_info: marshal(&auth, Mode::Marshal),
            msgs,
        })
    }

    /// [`canonical_tx`] with the registry and schema of `app_version`
    /// (celestia-app v9.0.8's below 10).
    #[must_use]
    pub fn canonical_tx_for(
        app_version: u64,
        body_bytes: &[u8],
        auth_info_bytes: &[u8],
    ) -> Option<CanonicalTx> {
        if sdk::version::Release::executing(app_version).v9_registry() {
            crate::with_v9(|| canonical_tx(body_bytes, auth_info_bytes))
        } else {
            canonical_tx(body_bytes, auth_info_bytes)
        }
    }

    /// Message types the registry dump says implement
    /// `UnpackInterfacesMessage` and that this crate ports.
    pub const UNPACK_IMPLEMENTED: &[&str] = crate::unpack::IMPLEMENTED;

    /// Message types whose Go struct retains unknown fields.
    pub const RETAINS_UNKNOWN: &[&str] = crate::gogo::RETAINS_UNKNOWN;

    /// Custom types the decoder implements.
    pub const CUSTOM_TYPES: &[&str] = crate::custom::SUPPORTED;

    /// The static registry: `(type URL, message, interface bits)`.
    #[must_use]
    pub fn type_urls() -> &'static [(&'static str, &'static str, u32)] {
        crate::registry::TYPE_URLS
    }
}

#[cfg(test)]
mod v1_scope_tests {
    /// A panic inside [`super::with_v1`] restores the flag, so a later
    /// production decode on the same thread uses the production registry.
    #[test]
    fn with_v1_restores_the_flag_after_a_panic() {
        use celestia_proto::Any;
        use celestia_proto::cosmos::tx::v1beta1::{TxBody, TxRaw};
        use prost::Message;
        let r = std::panic::catch_unwind(|| super::with_v1(|| panic!("inside the v1 scope")));
        assert!(r.is_err());
        assert!(!super::v1());
        // A message only the production registry knows.
        let raw = TxRaw {
            body_bytes: TxBody {
                messages: vec![Any::pack(
                    &celestia_proto::cosmos::bank::v1beta1::MsgUpdateParams::default(),
                )],
                ..Default::default()
            }
            .encode_to_vec(),
            ..Default::default()
        }
        .encode_to_vec();
        assert!(super::decode(&raw).is_ok());
    }
}
