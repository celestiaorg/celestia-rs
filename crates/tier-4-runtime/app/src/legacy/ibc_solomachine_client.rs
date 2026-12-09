//! The 06-solomachine client messages of ibc-go v6 (celestiaorg `v6.3.0`,
//! `modules/light-clients/06-solomachine`, package
//! `ibc.lightclients.solomachine.v2`): `MsgUpdateClient` with a solo
//! machine header (`CheckHeaderAndUpdateState`), `MsgSubmitMisbehaviour`
//! (`CheckMisbehaviourAndUpdateState`), `MsgUpgradeClient` (always
//! refused), and the timestamp a channel timeout reads from a stored
//! consensus state.

use celestia_proto::Any;
use celestia_proto::ibc::core::client::v1::{self as clpb, Height};
use celestia_proto::ibc::lightclients::solomachine::v2 as sm;
use celestia_proto::ibc::lightclients::tendermint::v1 as tmpb;
use prost::{Message, Name};
use sdk::error::sdk as errs;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use x_ibc::errors::client as clerr;
use x_ibc::errors::solomachine as serr;
use x_ibc::lightclients::solomachine as smc;
use x_ibc::{client, height, host};

use super::ibc_solomachine::{SOLOMACHINE, V6Client, check_reencodes, consensus_pub_key};

/// Whether `any` is a v6 solo machine header.
pub(super) fn is_header(any: &Any) -> bool {
    any.type_url == sm::Header::type_url()
}

/// Whether `any` is a v6 solo machine misbehaviour.
pub(super) fn is_misbehaviour(any: &Any) -> bool {
    any.type_url == sm::Misbehaviour::type_url()
}

fn not_ported(what: &str) -> SdkError {
    super::not_ported(errs::not_supported(what))
}

/// `ErrInvalidDataType` (registered under `solo machine` in v6).
fn invalid_data_type(log: &str) -> SdkError {
    SdkError::new("solo machine", 7, "invalid data type").wrap(log)
}

/// The solo machine header in `any` (see [`check_reencodes`]).
fn decode_header(any: &Any) -> Result<sm::Header> {
    check_reencodes(&any.value)
}

/// v6 `Header.ValidateBasic` of the header in `any`.
pub(super) fn validate_header(any: &Any) -> Result<()> {
    let h = decode_header(any)?;
    if h.sequence == 0 {
        return Err(clerr::invalid_header("sequence number cannot be zero"));
    }
    if h.timestamp == 0 {
        return Err(clerr::invalid_header("timestamp cannot be zero"));
    }
    if !h.new_diversifier.is_empty() && h.new_diversifier.trim().is_empty() {
        return Err(clerr::invalid_header(
            "diversifier cannot contain only spaces",
        ));
    }
    if h.signature.is_empty() {
        return Err(clerr::invalid_header("signature cannot be empty"));
    }
    if smc::key_missing(h.new_public_key.as_ref())? {
        return Err(clerr::invalid_header("new public key cannot be empty"));
    }
    Ok(())
}

/// The client's consensus state (`Validate` at creation refuses nil; a nil
/// one would panic in Go).
fn consensus(cs: &sm::ClientState) -> Result<&sm::ConsensusState> {
    cs.consensus_state
        .as_ref()
        .ok_or_else(|| not_ported("a 06-solomachine client without a consensus state"))
}

/// The stored solo machine client `client_id` (`None`: not found).
fn read(ctx: &mut Context<'_>, client_id: &str, other: &str) -> Result<Option<sm::ClientState>> {
    match V6Client::read(ctx, client_id)? {
        Some(V6Client::Solomachine(cs)) => Ok(Some(*cs)),
        Some(V6Client::Tendermint(_)) => Err(not_ported(other)),
        None => Ok(None),
    }
}

/// `MsgUpdateClient` with a solo machine header (02-client keeper
/// `UpdateClient` and v6 `CheckHeaderAndUpdateState`).
pub(super) fn update_client(
    ctx: &mut Context<'_>,
    m: &clpb::MsgUpdateClient,
    any: &Any,
) -> Result<Any> {
    let header = decode_header(any)?;
    let client_id = &m.client_id;
    let Some(mut cs) = read(
        ctx,
        client_id,
        "a solo machine header for a 07-tendermint client",
    )?
    else {
        return Err(clerr::client_not_found(format!(
            "cannot update client with ID {client_id}"
        )));
    };
    if cs.is_frozen {
        return Err(super::ibc::client_not_active(format!(
            "cannot update client ({client_id}) with status Frozen"
        )));
    }
    check_header(&cs, &header)
        .map_err(|e| e.wrap(format!("cannot update client with ID {client_id}")))?;
    let new_cons = sm::ConsensusState {
        public_key: header.new_public_key.clone(),
        diversifier: header.new_diversifier.clone(),
        timestamp: header.timestamp,
    };
    cs.sequence = cs.sequence.wrapping_add(1);
    cs.consensus_state = Some(new_cons.clone());
    // `MustMarshalHeader`: the header as received (`check_reencodes`).
    let header_str = hex::encode(Any::pack(&header).encode_to_vec());
    let consensus_height = Height {
        revision_number: 0,
        revision_height: header.sequence,
    };
    client::set_client_state(ctx, client_id, &Any::pack(&cs))?;
    // An update never freezes a solo machine.
    client::set_client_consensus_state(ctx, client_id, &consensus_height, &Any::pack(&new_cons))?;
    ctx.events.emit(event(
        "update_client",
        [
            ("client_id", client_id.clone()),
            ("client_type", SOLOMACHINE.to_owned()),
            ("consensus_height", height::to_string(&consensus_height)),
            ("header", header_str),
        ],
    ));
    super::ibc::client_message_event(ctx);
    Ok(Any::pack(&clpb::MsgUpdateClientResponse {}))
}

/// v6 `checkHeader`.
fn check_header(cs: &sm::ClientState, h: &sm::Header) -> Result<()> {
    if h.sequence != cs.sequence {
        return Err(clerr::invalid_header(format!(
            "header sequence does not match the client state sequence ({} != {})",
            h.sequence, cs.sequence
        )));
    }
    let cons = consensus(cs)?;
    if h.timestamp < cons.timestamp {
        return Err(clerr::invalid_header(format!(
            "header timestamp is less than to the consensus state timestamp ({} < {})",
            h.timestamp, cons.timestamp
        )));
    }
    // `HeaderSignBytes`: signed with the new diversifier.
    let data = sm::HeaderData {
        new_pub_key: h.new_public_key.clone(),
        new_diversifier: h.new_diversifier.clone(),
    }
    .encode_to_vec();
    let sign_bytes = sm::SignBytes {
        sequence: h.sequence,
        timestamp: h.timestamp,
        diversifier: h.new_diversifier.clone(),
        data_type: sm::DataType::Header as i32,
        data,
    }
    .encode_to_vec();
    let sig = smc::unmarshal_signature_data(&h.signature)?;
    let pk = consensus_pub_key(cons)?;
    smc::verify_signature(&pk, &sign_bytes, &sig).map_err(|e| serr::invalid_header(e.log))
}

/// v6 `Misbehaviour.ValidateBasic` of the misbehaviour in `any`.
pub(super) fn validate_misbehaviour(any: &Any) -> Result<sm::Misbehaviour> {
    let mb = sm::Misbehaviour::decode(any.value.as_slice())
        .map_err(|e| errs::unpack_any(e.to_string()))?;
    host::client_identifier_validator(&mb.client_id)
        .map_err(|e| e.wrap("invalid client identifier for solo machine"))?;
    if mb.sequence == 0 {
        return Err(clerr::invalid_misbehaviour("sequence cannot be 0"));
    }
    // Go calls `ValidateBasic` on a nil pointer: a panic.
    let nil = || not_ported("a 06-solomachine misbehaviour without a signature");
    let one = mb.signature_one.as_ref().ok_or_else(nil)?;
    validate_signature_and_data(one)
        .map_err(|e| e.wrap("signature one failed basic validation"))?;
    let two = mb.signature_two.as_ref().ok_or_else(nil)?;
    validate_signature_and_data(two)
        .map_err(|e| e.wrap("signature two failed basic validation"))?;
    if one.signature == two.signature {
        return Err(clerr::invalid_misbehaviour(
            "misbehaviour signatures cannot be equal",
        ));
    }
    if one.data == two.data {
        return Err(clerr::invalid_misbehaviour(
            "misbehaviour signature data must be signed over different messages",
        ));
    }
    Ok(mb)
}

/// v6 `SignatureAndData.ValidateBasic`.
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
    if sd.data_type == sm::DataType::UninitializedUnspecified as i32 {
        return Err(serr::invalid_signature_and_data(
            "data type cannot be UNSPECIFIED",
        ));
    }
    if sd.timestamp == 0 {
        return Err(serr::invalid_signature_and_data("timestamp cannot be 0"));
    }
    Ok(())
}

/// `MsgSubmitMisbehaviour` with a solo machine misbehaviour (02-client
/// keeper `CheckMisbehaviourAndUpdateState` and its v6 06-solomachine
/// namesake). `ValidateBasic` already passed, and passes again.
pub(super) fn submit_misbehaviour(ctx: &mut Context<'_>, any: &Any) -> Result<()> {
    let mb = validate_misbehaviour(any)?;
    let client_id = &mb.client_id;
    let Some(mut cs) = read(
        ctx,
        client_id,
        "a solo machine misbehaviour of a 07-tendermint client",
    )?
    else {
        return Err(clerr::client_not_found(format!(
            "cannot check misbehaviour for client with ID {client_id}"
        )));
    };
    if cs.is_frozen {
        return Err(super::ibc::client_not_active(format!(
            "cannot process misbehaviour for client ({client_id}) with status Frozen"
        )));
    }
    // `validate_misbehaviour` checked both signatures are present.
    let (one, two) = (
        mb.signature_one.clone().unwrap_or_default(),
        mb.signature_two.clone().unwrap_or_default(),
    );
    verify_signature_and_data(&cs, &mb, &one)
        .map_err(|e| e.wrap("failed to verify signature one"))?;
    verify_signature_and_data(&cs, &mb, &two)
        .map_err(|e| e.wrap("failed to verify signature two"))?;
    cs.is_frozen = true;
    client::set_client_state(ctx, client_id, &Any::pack(&cs))?;
    ctx.events.emit(event(
        "client_misbehaviour",
        [
            ("client_id", client_id.clone()),
            ("client_type", SOLOMACHINE.to_owned()),
        ],
    ));
    Ok(())
}

/// v6 `verifySignatureAndData` (no timestamp check: past misbehaviour is
/// allowed).
fn verify_signature_and_data(
    cs: &sm::ClientState,
    mb: &sm::Misbehaviour,
    sd: &sm::SignatureAndData,
) -> Result<()> {
    unmarshal_data_by_type(sd.data_type, &sd.data)?;
    let cons = consensus(cs)?;
    let sign_bytes = sm::SignBytes {
        sequence: mb.sequence,
        timestamp: sd.timestamp,
        diversifier: cons.diversifier.clone(),
        data_type: sd.data_type,
        data: sd.data.clone(),
    }
    .encode_to_vec();
    let sig = smc::unmarshal_signature_data(&sd.signature)?;
    let pk = consensus_pub_key(cons)?;
    smc::verify_signature(&pk, &sign_bytes, &sig)
}

/// gogoproto `Unmarshal` of `data` into `M` (`Err`: Go's error, which v6
/// returns unregistered).
fn gogo_check<M: Message + Name + Default>(data: &[u8]) -> Result<M> {
    let canon =
        txdecode::gogo_unmarshal(&M::full_name(), data).map_err(x_ibc::errors::unregistered)?;
    M::decode(canon.as_slice()).map_err(|e| x_ibc::errors::unregistered(e.to_string()))
}

/// v6 `UnmarshalDataByType`. Its `UnpackClientState` (`UnpackConsensusState`)
/// is ported for a 07-tendermint state only.
fn unmarshal_data_by_type(data_type: i32, data: &[u8]) -> Result<()> {
    use sm::DataType as D;
    if data.is_empty() {
        return Err(serr::invalid_signature_and_data("data cannot be empty"));
    }
    match D::try_from(data_type) {
        Ok(D::UninitializedUnspecified) => {
            Err(invalid_data_type("data type cannot be UNSPECIFIED"))
        }
        Ok(D::ClientState) => {
            let d: sm::ClientStateData = gogo_check(data)?;
            unpack_tm_state::<tmpb::ClientState>(d.client_state.as_ref())
        }
        Ok(D::ConsensusState) => {
            let d: sm::ConsensusStateData = gogo_check(data)?;
            unpack_tm_state::<tmpb::ConsensusState>(d.consensus_state.as_ref())
        }
        Ok(D::ConnectionState) => gogo_check::<sm::ConnectionStateData>(data).map(drop),
        Ok(D::ChannelState) => gogo_check::<sm::ChannelStateData>(data).map(drop),
        Ok(D::PacketCommitment) => gogo_check::<sm::PacketCommitmentData>(data).map(drop),
        Ok(D::PacketAcknowledgement) => gogo_check::<sm::PacketAcknowledgementData>(data).map(drop),
        Ok(D::PacketReceiptAbsence) => gogo_check::<sm::PacketReceiptAbsenceData>(data).map(drop),
        Ok(D::NextSequenceRecv) => gogo_check::<sm::NextSequenceRecvData>(data).map(drop),
        // v6 has no case for HEADER.
        Ok(D::Header) | Err(_) => Err(invalid_data_type("unsupported data type types.DataType")),
    }
}

/// `UnpackClientState` (`UnpackConsensusState`) of a packed 07-tendermint
/// state; any other packed type is not ported.
fn unpack_tm_state<M: Message + Name + Default>(any: Option<&Any>) -> Result<()> {
    let Some(any) = any else {
        return Err(errs::unpack_any("protobuf Any message cannot be nil"));
    };
    if any.type_url != M::type_url()
        || txdecode::gogo_unmarshal(&M::full_name(), &any.value).is_err()
    {
        return Err(not_ported(
            "06-solomachine misbehaviour data that packs a state other than 07-tendermint",
        ));
    }
    Ok(())
}

/// `MsgUpgradeClient` of a solo machine client: v6 refuses it once the
/// client is active.
pub(super) fn upgrade_client(client_id: &str, cs: &sm::ClientState) -> Result<Any> {
    if cs.is_frozen {
        return Err(super::ibc::client_not_active(format!(
            "cannot upgrade client ({client_id}) with status Frozen"
        )));
    }
    Err(
        clerr::invalid_upgrade_client("cannot upgrade solomachine client")
            .wrap(format!("cannot upgrade client with ID {client_id}")),
    )
}

/// A stored consensus state of an ibc-go v6 client.
pub(super) enum V6Consensus {
    Tendermint(tmpb::ConsensusState),
    Solomachine(sm::ConsensusState),
}

/// `GetClientConsensusState` (one store read) as the timeout reads it;
/// another stored type is not ported.
pub(super) fn consensus_state(
    ctx: &mut Context<'_>,
    client_id: &str,
    h: &Height,
) -> Result<Option<V6Consensus>> {
    let bz = ctx
        .get(
            x_ibc::STORE_KEY,
            &host::full_consensus_state_key(client_id, h),
        )?
        .unwrap_or_default();
    if bz.is_empty() {
        return Ok(None);
    }
    let other = || not_ported("the ibc-go v6 consensus state of this client type");
    let any = Any::decode(bz.as_slice()).map_err(|_| other())?;
    if any.type_url == tmpb::ConsensusState::type_url() {
        let c = tmpb::ConsensusState::decode(any.value.as_slice()).map_err(|_| other())?;
        return Ok(Some(V6Consensus::Tendermint(c)));
    }
    if any.type_url == sm::ConsensusState::type_url() {
        let c = sm::ConsensusState::decode(any.value.as_slice()).map_err(|_| other())?;
        return Ok(Some(V6Consensus::Solomachine(c)));
    }
    Err(other())
}
