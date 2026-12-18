//! The 06-solomachine light client of ibc-go v6 (celestiaorg `v6.3.0`,
//! `modules/light-clients/06-solomachine`, protobuf package
//! `ibc.lightclients.solomachine.v2`): `MsgCreateClient`'s checks and
//! `Initialize`, and the proofs of the connection and channel handshakes
//! and of packets (`VerifyClientState` ... `VerifyPacketReceiptAbsence`:
//! a signature over v2 `SignBytes` whose data names the path). Header
//! updates, misbehaviour and upgrades are in [`super::ibc_solomachine_client`].
//!
//! Public keys and signatures are checked with the 06-solomachine helpers
//! of `x-ibc` (ibc-go v8): the key types, `UnmarshalSignatureData` and
//! `VerifySignature` are the same in v6.

use celestia_proto::Any;
use celestia_proto::ibc::core::client::v1::{self as clpb, Height};
use celestia_proto::ibc::lightclients::solomachine::v2 as sm;
use celestia_proto::ibc::lightclients::tendermint::v1 as tmpb;
use prost::{Message, Name};
use sdk::error::sdk as errs;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use x_ibc::errors::client as clerr;
use x_ibc::lightclients::solomachine as smc;
use x_ibc::lightclients::tendermint as tmc;
use x_ibc::{client, height};

use super::ibc::Proven;

/// `exported.Solomachine`.
pub(super) const SOLOMACHINE: &str = "06-solomachine";

/// A stored client state of ibc-go v6.
pub(super) enum V6Client {
    /// 07-tendermint.
    Tendermint(Box<tmpb::ClientState>),
    /// 06-solomachine (v2).
    Solomachine(Box<sm::ClientState>),
}

impl V6Client {
    /// `GetClientState` (`MustUnmarshalClientState` panics on a value
    /// that does not decode). Any other stored type is not ported.
    pub(super) fn read(ctx: &mut Context<'_>, client_id: &str) -> Result<Option<Self>> {
        let Some(any) = client::get_client_state(ctx, client_id)? else {
            return Ok(None);
        };
        let panic = |e: prost::DecodeError| sdk::error::go_panic(e.to_string());
        if any.type_url == sm::ClientState::type_url() {
            let cs = sm::ClientState::decode(any.value.as_slice()).map_err(panic)?;
            return Ok(Some(Self::Solomachine(Box::new(cs))));
        }
        if any.type_url == tmpb::ClientState::type_url() {
            let cs = tmpb::ClientState::decode(any.value.as_slice()).map_err(panic)?;
            return Ok(Some(Self::Tendermint(Box::new(cs))));
        }
        Err(super::not_ported(errs::not_supported(format!(
            "the ibc-go v6 client state {}",
            any.type_url
        ))))
    }
}

/// `ErrInvalidProof` (ibc-go v6 registers the 06-solomachine errors under
/// the codespace `solo machine`; [`super::ibc::v6_codespace`] maps the
/// `x-ibc` ones).
fn invalid_proof(log: impl AsRef<str>) -> SdkError {
    SdkError::new("solo machine", 6, "invalid solo machine proof").wrap(log)
}

/// Whether prost re-encodes `raw` (a message as gogoproto marshaled it)
/// to the same bytes. A public key `Any` keeps unknown fields in Go
/// (`XXX_unrecognized`: stored, compared and signed over), which prost
/// drops; such a message is not ported.
pub(super) fn check_reencodes<M: Message + Default>(raw: &[u8]) -> Result<M> {
    let m = M::decode(raw).map_err(|e| errs::unpack_any(e.to_string()))?;
    if m.encode_to_vec() != raw {
        return Err(super::not_ported(errs::not_supported(
            "a 06-solomachine public key with unknown fields",
        )));
    }
    Ok(m)
}

/// v6 `ConsensusState.ValidateBasic`.
fn validate_consensus_state(c: &sm::ConsensusState) -> Result<()> {
    if c.timestamp == 0 {
        return Err(clerr::invalid_consensus("timestamp cannot be 0"));
    }
    if !c.diversifier.is_empty() && c.diversifier.trim().is_empty() {
        return Err(clerr::invalid_consensus(
            "diversifier cannot contain only spaces",
        ));
    }
    if smc::key_missing(c.public_key.as_ref())? {
        return Err(clerr::invalid_consensus("public key cannot be empty"));
    }
    Ok(())
}

/// v6 `ClientState.Validate`.
fn validate_client_state(cs: &sm::ClientState) -> Result<()> {
    if cs.sequence == 0 {
        return Err(clerr::invalid_client("sequence cannot be 0"));
    }
    let Some(c) = cs.consensus_state.as_ref() else {
        return Err(clerr::invalid_consensus("consensus state cannot be nil"));
    };
    validate_consensus_state(c)
}

/// Whether `any` is a 06-solomachine client or consensus state.
pub(super) fn is_solomachine_state(any: Option<&Any>) -> bool {
    any.is_some_and(|a| {
        a.type_url == sm::ClientState::type_url() || a.type_url == sm::ConsensusState::type_url()
    })
}

/// The client type of a packed client (`true`) or consensus (`false`)
/// state that `ValidateBasic` can check; others are not ported.
fn state_type(any: &Any, client: bool) -> Result<&'static str> {
    let (sm_url, tm_url) = if client {
        (sm::ClientState::type_url(), tmpb::ClientState::type_url())
    } else {
        (
            sm::ConsensusState::type_url(),
            tmpb::ConsensusState::type_url(),
        )
    };
    if any.type_url == sm_url {
        return Ok(SOLOMACHINE);
    }
    if any.type_url == tm_url {
        return Ok(super::ibc::TENDERMINT);
    }
    Err(super::not_ported(errs::not_supported(format!(
        "the ibc-go v6 ValidateBasic of a client with {}",
        any.type_url
    ))))
}

/// v6 `MsgCreateClient.ValidateBasic` when the client or the consensus
/// state is a solo machine's (`None`: neither is).
pub(super) fn validate_create_client(m: &clpb::MsgCreateClient) -> Option<Result<()>> {
    (is_solomachine_state(m.client_state.as_ref())
        || is_solomachine_state(m.consensus_state.as_ref()))
    .then(|| validate_create_solomachine(m))
}

fn validate_create_solomachine(m: &clpb::MsgCreateClient) -> Result<()> {
    super::ibc::check_signer_v6(&m.signer)?;
    let nil = || errs::unpack_any("protobuf Any message cannot be nil");
    let cs_any = m.client_state.as_ref().ok_or_else(nil)?;
    let client_type = state_type(cs_any, true)?;
    if client_type == SOLOMACHINE {
        validate_client_state(&check_reencodes(&cs_any.value)?)?;
    } else {
        let cs = tmpb::ClientState::decode(cs_any.value.as_slice())
            .map_err(|e| errs::unpack_any(e.to_string()))?;
        tmc::validate(&cs)?;
    }
    let cons_any = m.consensus_state.as_ref().ok_or_else(nil)?;
    if state_type(cons_any, false)? != client_type {
        return Err(clerr::invalid_client_type(
            "client type for client state and consensus state do not match",
        ));
    }
    // Both are solo machine states here.
    validate_consensus_state(&check_reencodes(&cons_any.value)?)
}

/// `MsgCreateClient` of a solo machine client (02-client keeper
/// `CreateClient` and 06-solomachine `Initialize`).
pub(super) fn create_client(ctx: &mut Context<'_>, m: &clpb::MsgCreateClient) -> Result<Any> {
    let nil = || errs::unpack_any("protobuf Any message cannot be nil");
    let cs_any = m.client_state.as_ref().ok_or_else(nil)?;
    let cons_any = m.consensus_state.as_ref().ok_or_else(nil)?;
    let cs: sm::ClientState = check_reencodes(&cs_any.value)?;
    // `ValidateBasic` checked that both are solo machine states.
    let cons: sm::ConsensusState = check_reencodes(&cons_any.value)?;
    if !super::ibc::allowed_clients(ctx)?
        .iter()
        .any(|c| c == SOLOMACHINE)
    {
        return Err(clerr::invalid_client_type(format!(
            "client state type {SOLOMACHINE} is not registered in the allowlist"
        )));
    }
    let client_id = client::generate_client_identifier(ctx, SOLOMACHINE)?;
    client::set_client_state(ctx, &client_id, &Any::pack(&cs))?;
    // `Initialize`: `reflect.DeepEqual` of the two consensus states (the
    // keys' `Any`s as received, see `check_reencodes`).
    if cs.consensus_state.as_ref() != Some(&cons) {
        return Err(super::not_ported(errs::not_supported(
            "the v6 log of a solo machine whose initial consensus states differ (gogoproto text)",
        )));
    }
    let latest = Height {
        revision_number: 0,
        revision_height: cs.sequence,
    };
    client::set_client_consensus_state(ctx, &client_id, &latest, &Any::pack(&cons))?;
    ctx.events.emit(event(
        "create_client",
        [
            ("client_id", client_id),
            ("client_type", SOLOMACHINE.to_owned()),
            ("consensus_height", height::to_string(&latest)),
        ],
    ));
    ctx.events
        .emit(event("message", [("module", "ibc_client")]));
    Ok(Any::pack(&clpb::MsgCreateClientResponse {}))
}

/// Go `url.PathEscape` of a byte string.
fn path_escape(b: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(b.len());
    for &c in b {
        if c.is_ascii_alphanumeric() || b"-_.~$&+=:@".contains(&c) {
            out.push(char::from(c));
        } else {
            let _ = write!(out, "%{c:02X}");
        }
    }
    out
}

/// The 06-solomachine v6 `VerifyX` of `value` at `path` (a key under the
/// counterparty `prefix`), with the proof at `proof_height`: on success
/// the client's sequence is consumed and its timestamp is the proof's.
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors 06-solomachine VerifyMembership: one argument per proof input"
)]
pub(super) fn verify(
    ctx: &mut Context<'_>,
    client_id: &str,
    mut cs: sm::ClientState,
    proof_height: &Height,
    prefix: &[u8],
    proof: &[u8],
    path: &[u8],
    value: &Proven<'_>,
) -> Result<()> {
    // "the proof height sequence is incremented by one (two) due to the
    // connection handshake verification ordering".
    let mut h = *proof_height;
    match value {
        Proven::ClientState(_) => h.revision_height = h.revision_height.wrapping_add(1),
        Proven::ConsensusState(_) => h.revision_height = h.revision_height.wrapping_add(2),
        Proven::Connection(_)
        | Proven::Channel(_)
        | Proven::PacketCommitment(_)
        | Proven::Acknowledgement(_)
        | Proven::ReceiptAbsence => {}
    }
    // `produceVerificationArgs`.
    if h.revision_number != 0 {
        return Err(errs::invalid_height(format!(
            "revision must be 0 for solomachine, got revision-number: {}",
            h.revision_number
        )));
    }
    let sequence = h.revision_height;
    if proof.is_empty() {
        // `ValidateBasic` refuses every empty proof that reaches here, and
        // the re-encoded message no longer tells nil from empty.
        return Err(super::not_ported(errs::not_supported(
            "an empty 06-solomachine proof",
        )));
    }
    let ts = smc::decode_timestamped_signature_data(proof).map_err(|e| {
        x_ibc::errors::unregistered(format!(
            "failed to unmarshal proof into type *types.TimestampedSignatureData: {e}"
        ))
    })?;
    if ts.signature_data.is_empty() {
        return Err(invalid_proof("signature data cannot be empty"));
    }
    let sig = smc::unmarshal_signature_data(&ts.signature_data)?;
    let Some(cons) = cs.consensus_state.as_mut() else {
        return Err(clerr::invalid_consensus("consensus state cannot be empty"));
    };
    if cs.sequence != sequence {
        return Err(errs::invalid_height(format!(
            "client state sequence != proof sequence ({} != {sequence})",
            cs.sequence
        )));
    }
    if cons.timestamp > ts.timestamp {
        return Err(invalid_proof(format!(
            "the consensus state timestamp is greater than the signature timestamp ({} >= {})",
            cons.timestamp, ts.timestamp
        )));
    }
    let pk = consensus_pub_key(cons)?;
    // `ApplyPrefix`, then `MerklePath.String()`.
    if prefix.is_empty() {
        return Err(x_ibc::errors::commitment::invalid_prefix(
            "prefix can't be empty",
        ));
    }
    let path = format!("/{}/{}", path_escape(prefix), path_escape(path)).into_bytes();
    let (data_type, data) = sign_data(value, path)?;
    let sign_bytes = sm::SignBytes {
        sequence,
        timestamp: ts.timestamp,
        diversifier: cons.diversifier.clone(),
        data_type: data_type as i32,
        data,
    }
    .encode_to_vec();
    smc::verify_signature(&pk, &sign_bytes, &sig)?;
    cons.timestamp = ts.timestamp;
    cs.sequence = cs.sequence.wrapping_add(1);
    client::set_client_state(ctx, client_id, &Any::pack(&cs))
}

/// The `DataType` and `XStateData` of `value` at `path` that v6 signs.
fn sign_data(value: &Proven<'_>, path: Vec<u8>) -> Result<(sm::DataType, Vec<u8>)> {
    Ok(match value {
        Proven::ClientState(c) => (
            sm::DataType::ClientState,
            sm::ClientStateData {
                path,
                client_state: Some(tmc::client_state_any(c)),
            }
            .encode_to_vec(),
        ),
        Proven::ConsensusState(c) => (
            sm::DataType::ConsensusState,
            sm::ConsensusStateData {
                path,
                consensus_state: Some(tmc::consensus_state_any(c)),
            }
            .encode_to_vec(),
        ),
        Proven::Connection(c) => (
            sm::DataType::ConnectionState,
            sm::ConnectionStateData {
                path,
                connection: Some((*c).clone()),
            }
            .encode_to_vec(),
        ),
        Proven::Channel(c) => (
            sm::DataType::ChannelState,
            sm::ChannelStateData {
                path,
                channel: Some((*c).clone()),
            }
            .encode_to_vec(),
        ),
        Proven::PacketCommitment(commitment) => (
            sm::DataType::PacketCommitment,
            sm::PacketCommitmentData {
                path,
                commitment: commitment.to_vec(),
            }
            .encode_to_vec(),
        ),
        Proven::Acknowledgement(ack) => (
            sm::DataType::PacketAcknowledgement,
            sm::PacketAcknowledgementData {
                path,
                acknowledgement: ack.to_vec(),
            }
            .encode_to_vec(),
        ),
        Proven::ReceiptAbsence => (
            sm::DataType::PacketReceiptAbsence,
            sm::PacketReceiptAbsenceData { path }.encode_to_vec(),
        ),
    })
}

/// v6 `ConsensusState.GetPubKey`.
pub(super) fn consensus_pub_key(c: &sm::ConsensusState) -> Result<x_ante::pubkey::PubKey> {
    let Some(any) = c.public_key.as_ref() else {
        return Err(clerr::invalid_consensus(
            "consensus state PublicKey cannot be nil",
        ));
    };
    smc::unpack_pub_key(any).ok_or_else(|| {
        clerr::invalid_consensus("consensus state PublicKey is not cryptotypes.PubKey")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_text_is_v6_merkle_path_string() {
        assert_eq!(
            format!(
                "/{}/{}",
                path_escape(b"ibc"),
                path_escape(b"connections/connection-0")
            ),
            "/ibc/connections%2Fconnection-0"
        );
        assert_eq!(path_escape(b"a b\xff~$"), "a%20b%FF~$");
    }

    #[test]
    fn solo_machine_errors_take_the_v6_codespace() {
        let e = super::super::ibc::v6_codespace(x_ibc::errors::solomachine::invalid_proof("p"));
        assert_eq!((e.codespace, e.code), ("solo machine", 6));
        assert_eq!(invalid_proof("p").codespace, "solo machine");
    }
}
