//! ICS-02 client submodule (`core/02-client`): params, client and
//! consensus state storage, the 09-localhost client, genesis and the
//! begin blocker.

use celestia_proto::Any;
use celestia_proto::ibc::core::client::v1::{GenesisState, Height, Params};
use celestia_proto::ibc::core::commitment::v1::{MerklePath, MerkleRoot};
use celestia_proto::ibc::lightclients::localhost::v2::ClientState as LocalhostClientState;
use celestia_proto::ibc::lightclients::solomachine::v3 as sm;
use celestia_proto::ibc::lightclients::tendermint::v1 as tmpb;
use celestia_proto::ibc::lightclients::tendermint::v1::ConsensusState as TmConsensusState;
use prost::{Message, Name};
use sdk::{Context, Result, SdkError};

use crate::errors::{client as cerr, ibc as ierr};
use crate::height;
use crate::host;
use crate::lightclients::solomachine as smc;
use crate::lightclients::tendermint as tmc;

/// Sub-module name.
pub const SUB_MODULE_NAME: &str = "client";
/// `KeyNextClientSequence`.
pub const KEY_NEXT_CLIENT_SEQUENCE: &[u8] = b"nextClientSequence";
/// `ParamsKey`.
pub const PARAMS_KEY: &[u8] = b"clientParams";
/// `AllowAllClients` wildcard.
pub const ALLOW_ALL_CLIENTS: &str = "*";

/// `exported.Solomachine`.
pub const SOLOMACHINE: &str = "06-solomachine";
/// `exported.Tendermint`.
pub const TENDERMINT: &str = "07-tendermint";
/// `exported.Localhost` client type.
pub const LOCALHOST: &str = "09-localhost";
/// `exported.LocalhostClientID`.
pub const LOCALHOST_CLIENT_ID: &str = LOCALHOST;

/// Event type emitted when the upgraded consensus state is stored.
pub const EVENT_TYPE_UPGRADE_CHAIN: &str = "upgrade_chain";
/// `AttributeKeyUpgradePlanHeight`.
pub const ATTRIBUTE_KEY_UPGRADE_PLAN_HEIGHT: &str = "upgrade_plan_height";
/// `AttributeKeyUpgradeStore`.
pub const ATTRIBUTE_KEY_UPGRADE_STORE: &str = "upgrade_store";
/// `AttributeValueCategory` (`ibc_client`).
pub const ATTRIBUTE_VALUE_CATEGORY: &str = "ibc_client";

/// Light client status (`exported.Status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// `Active`.
    Active,
    /// `Frozen`.
    Frozen,
    /// `Expired`.
    Expired,
    /// `Unknown`.
    Unknown,
    /// `Unauthorized`: the client type is not on the allow list.
    Unauthorized,
}

/// Client type of a packed client state, by type URL (the light-client
/// modules registered by celestia-app: 06-solomachine, 07-tendermint and
/// 09-localhost).
#[must_use]
pub fn client_type(client_state: &Any) -> Option<&'static str> {
    match client_state.type_url.as_str() {
        "/ibc.lightclients.solomachine.v3.ClientState" => Some(SOLOMACHINE),
        "/ibc.lightclients.tendermint.v1.ClientState" => Some(TENDERMINT),
        "/ibc.lightclients.localhost.v2.ClientState" => Some(LOCALHOST),
        _ => None,
    }
}

fn is_consensus_state(cs: &Any) -> bool {
    matches!(
        cs.type_url.as_str(),
        "/ibc.lightclients.solomachine.v3.ConsensusState"
            | "/ibc.lightclients.tendermint.v1.ConsensusState"
    )
}

fn decode_err(e: impl std::fmt::Display) -> SdkError {
    sdk::error::sdk::json_unmarshal(e.to_string())
}

// ---------------------------------------------------------------------------
// Params
// ---------------------------------------------------------------------------

/// `Params.Validate`: no blank or duplicate client types; the `*` wildcard
/// must be alone.
pub fn validate_params(p: &Params) -> Result<()> {
    let clients = &p.allowed_clients;
    if clients.iter().any(|c| c == ALLOW_ALL_CLIENTS) && clients.len() > 1 {
        return Err(crate::errors::unregistered(format!(
            "allow list must have only one element because the allow all clients wildcard ({ALLOW_ALL_CLIENTS}) is present"
        )));
    }
    let mut seen = std::collections::BTreeSet::new();
    for (i, c) in clients.iter().enumerate() {
        if c.trim().is_empty() {
            return Err(crate::errors::unregistered(format!(
                "client type {i} cannot be blank"
            )));
        }
        if !seen.insert(c.as_str()) {
            return Err(crate::errors::unregistered(format!(
                "duplicate client type: {c}"
            )));
        }
    }
    Ok(())
}

/// `Params.IsAllowedClient`.
#[must_use]
pub fn is_allowed_client(p: &Params, client_type: &str) -> bool {
    if client_type.trim().is_empty() {
        return false;
    }
    if p.allowed_clients.len() == 1 && p.allowed_clients[0] == ALLOW_ALL_CLIENTS {
        return true;
    }
    p.allowed_clients.iter().any(|c| c == client_type)
}

/// `SetParams`.
pub fn set_params(ctx: &mut Context<'_>, p: &Params) -> Result<()> {
    ctx.set(crate::STORE_KEY, PARAMS_KEY.to_vec(), p.encode_to_vec())
}

/// `GetParams` (Go panics when unset; this returns an error).
pub fn get_params(ctx: &mut Context<'_>) -> Result<Params> {
    let bz = ctx
        .get(crate::STORE_KEY, PARAMS_KEY)?
        .ok_or_else(|| sdk::error::sdk::logic("client params are not set in store"))?;
    Params::decode(bz.as_slice()).map_err(decode_err)
}

// ---------------------------------------------------------------------------
// Client store
// ---------------------------------------------------------------------------

/// `GetClientState` (packed).
pub fn get_client_state(ctx: &mut Context<'_>, client_id: &str) -> Result<Option<Any>> {
    let bz = ctx
        .get(crate::STORE_KEY, &host::full_client_state_key(client_id))?
        .unwrap_or_default();
    if bz.is_empty() {
        return Ok(None);
    }
    Any::decode(bz.as_slice()).map(Some).map_err(decode_err)
}

/// `SetClientState` (stores the client state packed as `Any`).
pub fn set_client_state(ctx: &mut Context<'_>, client_id: &str, cs: &Any) -> Result<()> {
    set_client_state_with_key(ctx, client_id, cs, None)
}

/// The stored solo machine client's public key `Any` as gogoproto marshals
/// it. Go holds the decoded struct and never reads the store for it, so the
/// read is not gas-metered.
fn stored_solomachine_key(ctx: &mut Context<'_>, client_id: &str) -> Result<Option<Vec<u8>>> {
    let bz = ctx
        .multistore()
        .get(crate::STORE_KEY, &host::full_client_state_key(client_id))?;
    Ok(bz
        .and_then(|bz| Any::decode(bz.as_slice()).ok())
        .filter(|a| a.type_url == sm::ClientState::type_url())
        .and_then(|a| smc::client_state_pk_raw(&a)))
}

/// `setClientState`, writing a solo machine client's public key `Any` as Go
/// re-marshals it (#1011). Go keeps the decoded `Any` and its unknown
/// fields: `new_key` (a header's new key, a recovery substitute's key),
/// else the stored client's key, else the key as `cs` carries it (a new
/// client).
pub fn set_client_state_with_key(
    ctx: &mut Context<'_>,
    client_id: &str,
    cs: &Any,
    new_key: Option<&[u8]>,
) -> Result<()> {
    let mut cs = cs.clone();
    if cs.type_url == sm::ClientState::type_url()
        && let Ok(next) = sm::ClientState::decode(cs.value.as_slice())
    {
        let stored = stored_solomachine_key(ctx, client_id)?;
        let given = smc::client_state_pk_raw(&cs);
        let candidates: Vec<&[u8]> = [new_key, stored.as_deref(), given.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        cs.value = smc::encode_client_state(&next, &candidates);
    }
    ctx.set(
        crate::STORE_KEY,
        host::full_client_state_key(client_id),
        cs.encode_to_vec(),
    )
}

/// `SetClientConsensusState`.
pub fn set_client_consensus_state(
    ctx: &mut Context<'_>,
    client_id: &str,
    height: &Height,
    cs: &Any,
) -> Result<()> {
    ctx.set(
        crate::STORE_KEY,
        host::full_consensus_state_key(client_id, height),
        cs.encode_to_vec(),
    )
}

/// `SetNextClientSequence`.
pub fn set_next_client_sequence(ctx: &mut Context<'_>, seq: u64) -> Result<()> {
    ctx.set(
        crate::STORE_KEY,
        KEY_NEXT_CLIENT_SEQUENCE.to_vec(),
        seq.to_be_bytes().to_vec(),
    )
}

/// `GetNextClientSequence`.
pub fn get_next_client_sequence(ctx: &mut Context<'_>) -> Result<u64> {
    let bz = ctx
        .get(crate::STORE_KEY, KEY_NEXT_CLIENT_SEQUENCE)?
        .unwrap_or_default();
    crate::be_u64(&bz).ok_or_else(|| sdk::error::sdk::logic("next client sequence is nil"))
}

/// `SetAllClientMetadata`: raw key/value pairs in each client's store.
pub fn set_all_client_metadata(
    ctx: &mut Context<'_>,
    metadata: &[celestia_proto::ibc::core::client::v1::IdentifiedGenesisMetadata],
) -> Result<()> {
    for igm in metadata {
        let prefix = host::client_store_prefix(&igm.client_id);
        for md in &igm.client_metadata {
            let key = [prefix.as_bytes(), md.key.as_slice()].concat();
            ctx.set(crate::STORE_KEY, key, md.value.clone())?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Self height and the 09-localhost client
// ---------------------------------------------------------------------------

/// `ParseChainID`: the revision number of a `{chain}-{N}` chain ID, else 0.
///
/// Mirrors the regex `^.*[^\n-]-{1}[1-9][0-9]*$`.
pub fn parse_chain_id(chain_id: &str) -> Result<u64> {
    let Some((head, rev)) = chain_id.rsplit_once('-') else {
        return Ok(0);
    };
    let rev_ok = rev
        .as_bytes()
        .first()
        .is_some_and(|b| (b'1'..=b'9').contains(b))
        && rev.bytes().all(|b| b.is_ascii_digit());
    let head_ok = !head.contains('\n') && head.chars().last().is_some_and(|c| c != '-');
    if !(rev_ok && head_ok) {
        return Ok(0);
    }
    // Go panics here (`ErrPanic` once baseapp recovers it).
    rev.parse::<u64>().map_err(|_| {
        sdk::error::go_panic(format!(
            "regex allowed non-number value as last split element for chainID: {chain_id}"
        ))
    })
}

/// `GetSelfHeight`: `(ParseChainID(chain_id), block height)`.
pub fn get_self_height(ctx: &Context<'_>) -> Result<Height> {
    Ok(Height {
        revision_number: parse_chain_id(&ctx.header.chain_id)?,
        revision_height: u64::try_from(ctx.height()).unwrap_or_default(),
    })
}

fn localhost_client_state(height: Height) -> Any {
    Any::pack(&LocalhostClientState {
        latest_height: Some(height),
    })
}

/// `CreateLocalhostClient`: (re)writes the 09-localhost client state at
/// the current self height.
pub fn create_localhost_client(ctx: &mut Context<'_>) -> Result<()> {
    let h = get_self_height(ctx)?;
    set_client_state(ctx, LOCALHOST_CLIENT_ID, &localhost_client_state(h))
}

/// `UpdateLocalhostClient`: sets the localhost latest height to the self
/// height.
pub fn update_localhost_client(ctx: &mut Context<'_>) -> Result<()> {
    create_localhost_client(ctx)
}

// ---------------------------------------------------------------------------
// Upgrade keeper (expected keeper: x/upgrade store)
// ---------------------------------------------------------------------------

/// `upgradetypes.UpgradedClientKey`: `upgradedIBCState/<h>/upgradedClient`.
#[must_use]
pub fn upgraded_client_key(height: i64) -> Vec<u8> {
    format!("upgradedIBCState/{height}/upgradedClient").into_bytes()
}

/// `upgradetypes.UpgradedConsStateKey`: `upgradedIBCState/<h>/upgradedConsState`.
#[must_use]
pub fn upgraded_cons_state_key(height: i64) -> Vec<u8> {
    format!("upgradedIBCState/{height}/upgradedConsState").into_bytes()
}

fn get_upgraded_client(ctx: &mut Context<'_>, height: i64) -> Result<Option<Vec<u8>>> {
    ctx.get(x_upgrade::STORE_KEY, &upgraded_client_key(height))
}

fn set_upgraded_consensus_state(ctx: &mut Context<'_>, height: i64, bz: Vec<u8>) -> Result<()> {
    ctx.set(x_upgrade::STORE_KEY, upgraded_cons_state_key(height), bz)
}

// ---------------------------------------------------------------------------
// Genesis and begin blocker
// ---------------------------------------------------------------------------

/// Client `InitGenesis`.
pub fn init_genesis(ctx: &mut Context<'_>, gs: &GenesisState) -> Result<()> {
    let params = gs.params.clone().unwrap_or_default();
    validate_params(&params).map_err(|e| e.wrap("invalid ibc client genesis state parameters"))?;
    set_params(ctx, &params)?;

    if !gs.clients_metadata.is_empty() {
        set_all_client_metadata(ctx, &gs.clients_metadata)?;
    }

    for client in &gs.clients {
        let cs = client.client_state.clone().unwrap_or_default();
        let ty = client_type(&cs).ok_or_else(|| sdk::error::sdk::logic("invalid client state"))?;
        if !is_allowed_client(&params, ty) {
            return Err(sdk::error::sdk::logic(format!(
                "client state type {ty} is not registered on the allowlist"
            )));
        }
        set_client_state(ctx, &client.client_id, &cs)?;
    }

    for cs in &gs.clients_consensus {
        for cons in &cs.consensus_states {
            let height = cons.height.unwrap_or_default();
            let state = cons.consensus_state.clone().unwrap_or_default();
            if !is_consensus_state(&state) {
                return Err(sdk::error::sdk::logic(format!(
                    "invalid consensus state with client ID {} at height {}",
                    cs.client_id,
                    host::height_string(&height)
                )));
            }
            set_client_consensus_state(ctx, &cs.client_id, &height, &state)?;
        }
    }

    set_next_client_sequence(ctx, gs.next_client_sequence)?;

    // The localhost client is always (re)created at the genesis height.
    create_localhost_client(ctx)
}

/// Client `BeginBlocker`: stores the upgraded consensus state one block
/// before a scheduled upgrade that carries an upgraded client, and keeps an
/// active 09-localhost client at the current height.
pub fn begin_blocker(ctx: &mut Context<'_>) -> Result<()> {
    // `GetUpgradePlan` errors (no plan, undecodable plan) skip this part.
    if let Ok(Some(plan)) = x_upgrade::get_upgrade_plan(ctx) {
        let upgraded = get_upgraded_client(ctx, plan.height)?;
        if upgraded.is_some() && ctx.height() == plan.height - 1 {
            let cons = TmConsensusState {
                timestamp: Some(ctx.header.time),
                root: Some(MerkleRoot::default()),
                next_validators_hash: ctx.header.next_validators_hash.clone(),
            };
            set_upgraded_consensus_state(ctx, plan.height, Any::pack(&cons).encode_to_vec())?;
            ctx.events.emit_all([
                sdk::event::event(
                    EVENT_TYPE_UPGRADE_CHAIN,
                    [
                        (ATTRIBUTE_KEY_UPGRADE_PLAN_HEIGHT, plan.height.to_string()),
                        (ATTRIBUTE_KEY_UPGRADE_STORE, x_upgrade::STORE_KEY.to_owned()),
                    ],
                ),
                sdk::event::event("message", [("module", ATTRIBUTE_VALUE_CATEGORY)]),
            ]);
        }
    }

    if let Some(cs) = client_state(ctx, LOCALHOST_CLIENT_ID)?
        && client_status(ctx, LOCALHOST_CLIENT_ID, &cs)? == Status::Active
    {
        update_localhost_client(ctx)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Light-client dispatch
// ---------------------------------------------------------------------------

/// A decoded client state of one of the registered light clients.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientState {
    /// 07-tendermint.
    Tendermint(Box<tmpb::ClientState>),
    /// 06-solomachine.
    Solomachine(Box<sm::ClientState>),
    /// 09-localhost.
    Localhost(LocalhostClientState),
}

impl ClientState {
    /// `UnpackClientState` (the type URL must be a registered client state).
    pub fn from_any(any: &Any) -> Result<Self> {
        let dec = |e: prost::DecodeError| ierr::unpack_any(e.to_string());
        if let Some(r) = any.unpack::<tmpb::ClientState>() {
            return Ok(Self::Tendermint(Box::new(r.map_err(dec)?)));
        }
        if let Some(r) = any.unpack::<sm::ClientState>() {
            return Ok(Self::Solomachine(Box::new(r.map_err(dec)?)));
        }
        if let Some(r) = any.unpack::<LocalhostClientState>() {
            return Ok(Self::Localhost(r.map_err(dec)?));
        }
        Err(ierr::unpack_any(format!(
            "cannot unpack Any into ClientState {}",
            any.type_url
        )))
    }

    /// `ClientType()`.
    #[must_use]
    pub fn client_type(&self) -> &'static str {
        match self {
            Self::Tendermint(_) => TENDERMINT,
            Self::Solomachine(_) => SOLOMACHINE,
            Self::Localhost(_) => LOCALHOST,
        }
    }

    /// Go `%T` of the concrete client state.
    #[must_use]
    pub fn go_type(&self) -> &'static str {
        match self {
            Self::Tendermint(_) => "*tendermint.ClientState",
            Self::Solomachine(_) => "*solomachine.ClientState",
            Self::Localhost(_) => "*localhost.ClientState",
        }
    }

    /// `GetLatestHeight()`.
    #[must_use]
    pub fn latest_height(&self) -> Height {
        match self {
            Self::Tendermint(c) => c.latest_height.unwrap_or_default(),
            Self::Solomachine(c) => Height {
                revision_number: 0,
                revision_height: c.sequence,
            },
            Self::Localhost(c) => c.latest_height.unwrap_or_default(),
        }
    }

    /// `MarshalInterface` form.
    #[must_use]
    pub fn to_any(&self) -> Any {
        match self {
            Self::Tendermint(c) => tmc::client_state_any(c),
            Self::Solomachine(c) => Any::pack(c.as_ref()),
            Self::Localhost(c) => localhost_client_state(c.latest_height.unwrap_or_default()),
        }
    }

    /// `ClientState.Validate`.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Tendermint(c) => tmc::validate(c),
            Self::Solomachine(c) => {
                if c.sequence == 0 {
                    return Err(cerr::invalid_client("sequence cannot be 0"));
                }
                let Some(cons) = c.consensus_state.as_ref() else {
                    return Err(cerr::invalid_consensus("consensus state cannot be nil"));
                };
                smc::validate_consensus_state(cons)
            }
            Self::Localhost(c) => {
                if c.latest_height.unwrap_or_default().revision_height == 0 {
                    return Err(ierr::invalid_height("local revision height cannot be zero"));
                }
                Ok(())
            }
        }
    }
}

/// `GetClientState` (decoded; undecodable state is a Go panic).
pub fn client_state(ctx: &mut Context<'_>, client_id: &str) -> Result<Option<ClientState>> {
    match get_client_state(ctx, client_id)? {
        None => Ok(None),
        Some(any) => ClientState::from_any(&any)
            .map(Some)
            .map_err(|e| sdk::error::go_panic(e.log)),
    }
}

/// `GetClientStatus` for a decoded client.
pub fn client_status(ctx: &mut Context<'_>, client_id: &str, cs: &ClientState) -> Result<Status> {
    if !is_allowed_client(&get_params(ctx)?, cs.client_type()) {
        return Ok(Status::Unauthorized);
    }
    Ok(match cs {
        ClientState::Tendermint(c) => tmc::status(ctx, client_id, c)?,
        ClientState::Solomachine(c) => {
            if c.is_frozen {
                Status::Frozen
            } else {
                Status::Active
            }
        }
        ClientState::Localhost(_) => Status::Active,
    })
}

impl Status {
    /// `Status.String()`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Frozen => "Frozen",
            Self::Expired => "Expired",
            Self::Unknown => "Unknown",
            Self::Unauthorized => "Unauthorized",
        }
    }
}

/// `IsRevisionFormat`: `^.*[^\n-]-{1}[1-9][0-9]*$`.
#[must_use]
pub fn is_revision_format(chain_id: &str) -> bool {
    let Some((head, rev)) = chain_id.rsplit_once('-') else {
        return false;
    };
    let rev_ok = rev
        .as_bytes()
        .first()
        .is_some_and(|b| (b'1'..=b'9').contains(b))
        && rev.bytes().all(|b| b.is_ascii_digit());
    let head_ok = !head.contains('\n') && head.chars().last().is_some_and(|c| c != '-');
    rev_ok && head_ok
}

/// `SetRevisionNumber` (callers check `is_revision_format` first).
#[must_use]
pub fn set_revision_number(chain_id: &str, revision: u64) -> String {
    let mut parts: Vec<String> = chain_id.split('-').map(str::to_owned).collect();
    if let Some(last) = parts.last_mut() {
        *last = revision.to_string();
    }
    parts.join("-")
}

/// Latest height of a packed client state.
pub fn latest_height_of(any: &Any) -> Result<Height> {
    Ok(ClientState::from_any(any)?.latest_height())
}

/// `GenerateClientIdentifier`.
pub fn generate_client_identifier(ctx: &mut Context<'_>, client_type: &str) -> Result<String> {
    let seq = get_next_client_sequence(ctx)?;
    let id = format!("{client_type}-{seq}");
    set_next_client_sequence(ctx, seq.wrapping_add(1))?;
    Ok(id)
}

/// A decoded client message.
#[derive(Debug, Clone)]
pub enum ClientMessage {
    /// 07-tendermint header or misbehaviour.
    Tendermint(tmc::ClientMessage),
    /// 06-solomachine header or misbehaviour.
    Solomachine(smc::ClientMessage),
}

impl ClientMessage {
    /// `UnpackClientMessage`.
    pub fn from_any(any: Option<&Any>) -> Result<Self> {
        let Some(any) = any else {
            return Err(ierr::unpack_any("protobuf Any message cannot be nil"));
        };
        if let Some(r) = tmc::unpack_client_message(any) {
            return r.map(Self::Tendermint);
        }
        if let Some(r) = smc::unpack_client_message(any) {
            return r.map(Self::Solomachine);
        }
        Err(ierr::unpack_any(format!(
            "cannot unpack Any into ClientMessage {}",
            any.type_url
        )))
    }

    /// `ValidateBasic`.
    pub fn validate_basic(&self) -> Result<()> {
        match self {
            Self::Tendermint(m) => tmc::validate_client_message(m),
            Self::Solomachine(m) => smc::validate_client_message(m),
        }
    }

    /// `MustMarshalClientMessage` (for the update event).
    #[must_use]
    pub fn to_any(&self) -> Any {
        match self {
            Self::Tendermint(tmc::ClientMessage::Header(h)) => Any::pack(h.as_ref()),
            Self::Tendermint(tmc::ClientMessage::Misbehaviour(m)) => Any::pack(m.as_ref()),
            Self::Solomachine(m) => m.to_any(),
        }
    }
}

impl ClientMessage {
    /// Go `%T` of the message.
    #[must_use]
    pub fn go_type(&self) -> &'static str {
        match self {
            Self::Tendermint(tmc::ClientMessage::Header(_)) => "*tendermint.Header",
            Self::Tendermint(tmc::ClientMessage::Misbehaviour(_)) => "*tendermint.Misbehaviour",
            Self::Solomachine(m) => m.go_type(),
        }
    }
}

/// The solo machine's `VerifyClientMessage` error for a foreign message.
#[must_use]
pub fn solomachine_foreign_message(msg: &ClientMessage) -> SdkError {
    cerr::invalid_client_type(format!(
        "expected type of solomachine.Header or solomachine.Misbehaviour, got type {}",
        msg.go_type()
    ))
}

/// Type of a packed consensus state (`UnpackConsensusState`).
fn consensus_type(any: Option<&Any>) -> Result<&'static str> {
    let Some(any) = any else {
        return Err(ierr::unpack_any("protobuf Any message cannot be nil"));
    };
    if any.type_url == tmpb::ConsensusState::type_url() {
        Ok(TENDERMINT)
    } else if any.type_url == sm::ConsensusState::type_url() {
        Ok(SOLOMACHINE)
    } else {
        Err(ierr::unpack_any(format!(
            "cannot unpack Any into ConsensusState {}",
            any.type_url
        )))
    }
}

/// `MsgCreateClient.ValidateBasic` (after the signer check).
pub fn validate_create_client(
    client_state: Option<&Any>,
    consensus_state: Option<&Any>,
) -> Result<()> {
    let cs = ClientState::from_any(
        client_state.ok_or_else(|| ierr::unpack_any("protobuf Any message cannot be nil"))?,
    )?;
    cs.validate()?;
    let ty = consensus_type(consensus_state)?;
    if cs.client_type() != ty {
        return Err(cerr::invalid_client_type(
            "client type for client state and consensus state do not match",
        ));
    }
    let any = consensus_state.cloned().unwrap_or_default();
    let dec = |e: prost::DecodeError| ierr::unpack_any(e.to_string());
    match ty {
        TENDERMINT => tmc::validate_consensus_state(
            &any.unpack::<tmpb::ConsensusState>()
                .unwrap_or(Ok(tmpb::ConsensusState::default()))
                .map_err(dec)?,
        ),
        _ => smc::validate_consensus_state(
            &any.unpack::<sm::ConsensusState>()
                .unwrap_or(Ok(sm::ConsensusState::default()))
                .map_err(dec)?,
        ),
    }
}

/// `MsgUpgradeClient.ValidateBasic` type checks.
pub fn validate_upgrade_client(
    client_state: Option<&Any>,
    consensus_state: Option<&Any>,
) -> Result<()> {
    let cs = ClientState::from_any(
        client_state.ok_or_else(|| ierr::unpack_any("protobuf Any message cannot be nil"))?,
    )?;
    let ty = consensus_type(consensus_state)?;
    if cs.client_type() != ty {
        return Err(cerr::invalid_upgrade_client(format!(
            "consensus state's client-type does not match client. expected: {}, got: {ty}",
            cs.client_type()
        )));
    }
    Ok(())
}

fn client_events(
    ty: &str,
    attrs: Vec<(&str, String)>,
) -> Vec<celestia_proto::celestia_core_proto::abci::Event> {
    vec![
        sdk::event::event(ty, attrs),
        sdk::event::event("message", [("module", ATTRIBUTE_VALUE_CATEGORY)]),
    ]
}

/// `%s` of a solo machine `*ConsensusState` given as its gogoproto
/// `Marshal` (`CompactTextString`; `<nil>` for a nil pointer).
fn solomachine_consensus_text(c: Option<&[u8]>) -> String {
    c.map_or_else(
        || "<nil>".to_owned(),
        |c| {
            x_ante::gogotext::compact_text(
                &format!("/{}", sm::ConsensusState::full_name()),
                c,
                sdk::version::app_version(),
            )
            .unwrap_or_default()
        },
    )
}

/// The gogoproto `Marshal` of the consensus state (field 3) of the solo
/// machine client state `client` (`None` for a nil pointer). Unlike prost,
/// it keeps the public key `Any`'s unknown fields (`XXX_unrecognized`).
fn solomachine_client_consensus(client: &Any) -> Option<Vec<u8>> {
    use txdecode::protowire::{BYTES, consume_bytes, consume_field_value, consume_tag};
    let raw = txdecode::gogo_repack(client).value;
    let mut b = raw.as_slice();
    while !b.is_empty() {
        let (num, typ, n) = consume_tag(b);
        let n = usize::try_from(n).ok()?;
        b = &b[n..];
        if num == 3 && typ == BYTES {
            // gogoproto `Marshal` writes a non-nil field once.
            return Some(consume_bytes(b).0.to_vec());
        }
        b = &b[usize::try_from(consume_field_value(num, typ, b)).ok()?..];
    }
    None
}

/// The payloads of every length-delimited field `number` of the encoded
/// messages `parts`, which Go merges into one struct.
fn merged_fields<'a>(parts: &[&'a [u8]], number: i32) -> Vec<&'a [u8]> {
    parts
        .iter()
        .filter_map(|part| txdecode::wire_fields(part))
        .flatten()
        .filter_map(|(n, payload)| payload.filter(|_| n == number))
        .collect()
}

/// Whether the public key `Any` (field 1) of the solo machine consensus
/// state encoded in `parts` has a non-nil `Value` in Go: gogoproto sets an
/// empty slice when field 2 is present with length 0.
fn solomachine_key_value_is_set(parts: &[&[u8]]) -> bool {
    !merged_fields(&merged_fields(parts, 1), 2).is_empty()
}

/// Keeper `CreateClient`.
pub fn create_client(
    ctx: &mut Context<'_>,
    client_state: &Any,
    consensus_state: &Any,
) -> Result<String> {
    let cs = ClientState::from_any(client_state)?;
    if cs.client_type() == LOCALHOST {
        return Err(cerr::invalid_client_type(format!(
            "cannot create client of type: {LOCALHOST}"
        )));
    }
    if !is_allowed_client(&get_params(ctx)?, cs.client_type()) {
        return Err(cerr::invalid_client_type(format!(
            "client state type {} is not registered in the allowlist",
            cs.client_type()
        )));
    }
    let client_id = generate_client_identifier(ctx, cs.client_type())?;
    match &cs {
        ClientState::Tendermint(c) => tmc::initialize(ctx, &client_id, c, consensus_state)?,
        ClientState::Solomachine(c) => {
            // `reflect.DeepEqual` of the decoded structs, which includes
            // the public key `Any`'s unknown fields: compare the gogoproto
            // `Marshal` of both (prost drops those fields). `Marshal` does
            // not write an empty key value, so compare its presence too.
            let in_client = c
                .consensus_state
                .is_some()
                .then(|| solomachine_client_consensus(client_state))
                .flatten();
            let cons = consensus_state
                .unpack::<sm::ConsensusState>()
                .and_then(core::result::Result::ok)
                .map(|_| txdecode::gogo_repack(consensus_state).value);
            let key_value_in_client =
                solomachine_key_value_is_set(&merged_fields(&[&client_state.value], 3));
            let key_value_in_msg = solomachine_key_value_is_set(&[&consensus_state.value]);
            if in_client != cons || key_value_in_client != key_value_in_msg {
                return Err(cerr::invalid_consensus(format!(
                    "consensus state in initial client does not equal initial consensus state. expected: {}, got: {}",
                    solomachine_consensus_text(in_client.as_deref()),
                    solomachine_consensus_text(cons.as_deref())
                )));
            }
            // `setClientState`: gogoproto `Marshal`, unknown fields kept.
            set_client_state(ctx, &client_id, &txdecode::gogo_repack(client_state))?;
        }
        ClientState::Localhost(_) => {
            return Err(cerr::invalid_client_type(
                "cannot create client of type: 09-localhost",
            ));
        }
    }
    let status = client_status(ctx, &client_id, &cs)?;
    if status != Status::Active {
        return Err(cerr::client_not_active(format!(
            "cannot create client ({client_id}) with status {}",
            status.as_str()
        )));
    }
    ctx.events.emit_all(client_events(
        "create_client",
        vec![
            ("client_id", client_id.clone()),
            ("client_type", cs.client_type().to_owned()),
            ("consensus_height", height::to_string(&cs.latest_height())),
        ],
    ));
    Ok(client_id)
}

fn hex_lower(b: &[u8]) -> String {
    use std::fmt::Write as _;
    b.iter()
        .fold(String::with_capacity(b.len() * 2), |mut s, x| {
            let _ = write!(s, "{x:02x}");
            s
        })
}

/// Keeper `UpdateClient` (also handles misbehaviour submissions).
pub fn update_client(ctx: &mut Context<'_>, client_id: &str, msg: &ClientMessage) -> Result<()> {
    let cs = client_state(ctx, client_id)?.ok_or_else(|| {
        cerr::client_not_found(format!("cannot update client with ID {client_id}"))
    })?;
    let status = client_status(ctx, client_id, &cs)?;
    if status != Status::Active {
        return Err(cerr::client_not_active(format!(
            "cannot update client ({client_id}) with status {}",
            status.as_str()
        )));
    }
    match (&cs, msg) {
        (ClientState::Tendermint(c), ClientMessage::Tendermint(m)) => {
            tmc::verify_client_message(ctx, client_id, c, m)?;
            if tmc::check_for_misbehaviour(ctx, client_id, m)? {
                tmc::update_state_on_misbehaviour(ctx, client_id, c)?;
                ctx.events.emit_all(client_events(
                    "client_misbehaviour",
                    vec![
                        ("client_id", client_id.to_owned()),
                        ("client_type", TENDERMINT.to_owned()),
                    ],
                ));
                return Ok(());
            }
            let heights = tmc::update_state(ctx, client_id, c, m)?;
            emit_update_client(ctx, client_id, TENDERMINT, &heights, msg);
            Ok(())
        }
        (ClientState::Localhost(_), _) => Err(cerr::update_client_failed(
            "client message verification is unsupported by the localhost client",
        )),
        // Go's type switch falls through to ErrInvalidClientType.
        (ClientState::Tendermint(_), ClientMessage::Solomachine(_)) => {
            Err(cerr::invalid_client_type(""))
        }
        (ClientState::Solomachine(c), ClientMessage::Solomachine(m)) => {
            smc::verify_client_message(c, m)?;
            match m {
                smc::ClientMessage::Misbehaviour(_) => {
                    let frozen = smc::update_state_on_misbehaviour(c);
                    set_client_state(ctx, client_id, &Any::pack(&frozen))?;
                    ctx.events.emit_all(client_events(
                        "client_misbehaviour",
                        vec![
                            ("client_id", client_id.to_owned()),
                            ("client_type", SOLOMACHINE.to_owned()),
                        ],
                    ));
                }
                smc::ClientMessage::Header(h) => {
                    let (next, heights) = smc::update_state(c, h);
                    set_client_state_with_key(
                        ctx,
                        client_id,
                        &Any::pack(&next),
                        h.new_pk_raw.as_deref(),
                    )?;
                    emit_update_client(ctx, client_id, SOLOMACHINE, &heights, msg);
                }
            }
            Ok(())
        }
        (ClientState::Solomachine(_), ClientMessage::Tendermint(_)) => {
            Err(solomachine_foreign_message(msg))
        }
    }
}

fn emit_update_client(
    ctx: &mut Context<'_>,
    client_id: &str,
    client_type: &str,
    heights: &[Height],
    msg: &ClientMessage,
) {
    let header = hex_lower(&msg.to_any().encode_to_vec());
    ctx.events.emit_all(client_events(
        "update_client",
        vec![
            ("client_id", client_id.to_owned()),
            ("client_type", client_type.to_owned()),
            (
                "consensus_height",
                heights.first().map(height::to_string).unwrap_or_default(),
            ),
            (
                "consensus_heights",
                heights
                    .iter()
                    .map(height::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            ("header", header),
        ],
    ));
}

/// Keeper `ScheduleIBCSoftwareUpgrade`: schedules the x/upgrade plan and
/// stores the upgraded client (custom fields zeroed) at the plan height.
pub fn schedule_ibc_software_upgrade(
    ctx: &mut Context<'_>,
    plan: &celestia_proto::cosmos::upgrade::v1beta1::Plan,
    upgraded: &ClientState,
) -> Result<()> {
    let bz = match upgraded {
        ClientState::Tendermint(c) => tmc::client_state_any(&tmc::zero_custom_fields(c)),
        ClientState::Localhost(_) => upgraded.to_any(),
        ClientState::Solomachine(_) => {
            return Err(sdk::error::go_panic(
                "ZeroCustomFields is not implemented as the solo machine implementation does not support upgrades",
            ));
        }
    }
    .encode_to_vec();
    x_upgrade::schedule_upgrade(ctx, plan)?;
    ctx.set(x_upgrade::STORE_KEY, upgraded_client_key(plan.height), bz)?;
    ctx.events.emit_all(client_events(
        "schedule_ibc_software_upgrade",
        vec![
            ("title", plan.name.clone()),
            ("upgrade_plan_height", plan.height.to_string()),
        ],
    ));
    Ok(())
}

/// Keeper `UpgradeClient`.
pub fn upgrade_client(
    ctx: &mut Context<'_>,
    client_id: &str,
    upgraded_client: &Any,
    upgraded_cons: &Any,
    proof_client: &[u8],
    proof_cons: &[u8],
) -> Result<()> {
    let cs = client_state(ctx, client_id)?.ok_or_else(|| {
        cerr::client_not_found(format!("cannot update client with ID {client_id}"))
    })?;
    let status = client_status(ctx, client_id, &cs)?;
    if status != Status::Active {
        return Err(cerr::client_not_active(format!(
            "cannot upgrade client ({client_id}) with status {}",
            status.as_str()
        )));
    }
    let res = match &cs {
        ClientState::Tendermint(c) => tmc::verify_upgrade_and_update_state(
            ctx,
            client_id,
            c,
            upgraded_client,
            upgraded_cons,
            proof_client,
            proof_cons,
        ),
        ClientState::Solomachine(_) => Err(cerr::invalid_upgrade_client(
            "cannot upgrade solomachine client",
        )),
        ClientState::Localhost(_) => Err(cerr::invalid_upgrade_client(
            "cannot upgrade localhost client",
        )),
    };
    res.map_err(|e| e.wrap(format!("cannot upgrade client with ID {client_id}")))?;
    let up = ClientState::from_any(upgraded_client)?;
    ctx.events.emit_all(client_events(
        "upgrade_client",
        vec![
            ("client_id", client_id.to_owned()),
            ("client_type", up.client_type().to_owned()),
            ("consensus_height", height::to_string(&up.latest_height())),
        ],
    ));
    Ok(())
}

/// `RecoverClient`'s check that the substitute is ahead of the subject.
fn check_recovery_heights(subject: &ClientState, substitute: &ClientState) -> Result<()> {
    let (sh, uh) = (subject.latest_height(), substitute.latest_height());
    if height::gte(&sh, &uh) {
        return Err(cerr::invalid_height(format!(
            "subject client state latest height is greater or equal to substitute client state latest height ({} >= {})",
            height::to_string(&sh),
            height::to_string(&uh)
        )));
    }
    Ok(())
}

/// Keeper `RecoverClient`.
pub fn recover_client(ctx: &mut Context<'_>, subject_id: &str, substitute_id: &str) -> Result<()> {
    let subject = client_state(ctx, subject_id)?
        .ok_or_else(|| cerr::client_not_found(format!("subject client with ID {subject_id}")))?;
    if client_status(ctx, subject_id, &subject)? == Status::Active {
        return Err(cerr::invalid_recovery_client(
            "cannot recover Active subject client",
        ));
    }
    let substitute = client_state(ctx, substitute_id)?.ok_or_else(|| {
        cerr::client_not_found(format!("substitute client with ID {substitute_id}"))
    })?;
    check_recovery_heights(&subject, &substitute)?;
    let status = client_status(ctx, substitute_id, &substitute)?;
    if status != Status::Active {
        return Err(cerr::client_not_active(format!(
            "substitute client is not Active, status is {}",
            status.as_str()
        )));
    }
    let res = match &subject {
        ClientState::Tendermint(c) => tmc::check_substitute_and_update_state(
            ctx,
            subject_id,
            c,
            substitute_id,
            &substitute.to_any(),
        ),
        ClientState::Solomachine(c) => {
            let (sub, ty) = match &substitute {
                ClientState::Solomachine(s) => (Some(s.as_ref()), "*solomachine.ClientState"),
                ClientState::Tendermint(_) => (None, "*tendermint.ClientState"),
                ClientState::Localhost(_) => (None, "*localhost.ClientState"),
            };
            // Go copies the substitute's consensus state, key `Any` included.
            let substitute_key = stored_solomachine_key(ctx, substitute_id)?;
            smc::check_substitute_and_update_state(c, sub, ty).and_then(|next| {
                set_client_state_with_key(
                    ctx,
                    subject_id,
                    &Any::pack(&next),
                    substitute_key.as_deref(),
                )
            })
        }
        ClientState::Localhost(_) => Err(cerr::update_client_failed(
            "cannot update localhost client with a proposal",
        )),
    };
    res.map_err(|e| e.wrap("failed to validate substitute client"))?;
    ctx.events.emit_all(client_events(
        "recover_client",
        vec![
            ("subject_client_id", subject_id.to_owned()),
            ("client_type", substitute.client_type().to_owned()),
        ],
    ));
    Ok(())
}

/// `ClientState.GetTimestampAtHeight`.
pub fn get_timestamp_at_height(
    ctx: &mut Context<'_>,
    client_id: &str,
    cs: &ClientState,
    h: &Height,
) -> Result<u64> {
    match cs {
        ClientState::Tendermint(_) => tmc::get_timestamp_at_height(ctx, client_id, h),
        ClientState::Solomachine(c) => Ok(c.consensus_state.as_ref().map_or(0, |c| c.timestamp)),
        #[expect(
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation,
            reason = "Go uses uint64(ctx.BlockTime().UnixNano()); block times fall in 1970 to 2262"
        )]
        ClientState::Localhost(_) => Ok(tmc::block_time(ctx) as u64),
    }
}

/// `SentinelProof` of the 09-localhost client.
pub const LOCALHOST_SENTINEL_PROOF: &[u8] = &[0x01];

/// `ClientState.VerifyMembership` / `VerifyNonMembership` (`value = None`).
/// For 09-localhost the store is the IBC store itself.
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors ibc-go's ClientState.VerifyMembership arguments"
)]
pub fn verify_membership(
    ctx: &mut Context<'_>,
    client_id: &str,
    cs: &ClientState,
    h: &Height,
    delay_time: u64,
    delay_block: u64,
    proof: &[u8],
    path: &MerklePath,
    value: Option<&[u8]>,
) -> Result<()> {
    match cs {
        ClientState::Tendermint(c) => tmc::verify_membership(
            ctx,
            client_id,
            c,
            h,
            delay_time,
            delay_block,
            proof,
            path,
            value,
        ),
        ClientState::Solomachine(c) => {
            if proof.is_empty() {
                return Err(crate::errors::solomachine::invalid_proof(
                    "proof cannot be empty",
                ));
            }
            let next = smc::verify_membership(c, proof, path, value)?;
            set_client_state(ctx, client_id, &Any::pack(&next))
        }
        ClientState::Localhost(_) => {
            if proof != LOCALHOST_SENTINEL_PROOF {
                return Err(crate::errors::commitment::invalid_proof(format!(
                    "expected {}, got {}",
                    gostr::from_go_bytes(LOCALHOST_SENTINEL_PROOF),
                    gostr::from_go_bytes(proof)
                )));
            }
            if path.key_path.len() != 2 {
                return Err(crate::errors::host::invalid_path(format!(
                    "path must be of length 2: [{}]",
                    path.key_path.join(" ")
                )));
            }
            // `fmt` of the `MerklePath` value: its `String` method is on
            // the pointer, so Go prints the struct form.
            let shown = format!("{{[{}]}}", path.key_path.join(" "));
            let key = path.key_path[1].as_bytes();
            match value {
                Some(v) => match ctx.get(crate::STORE_KEY, key)? {
                    None => Err(cerr::failed_membership_verification(format!(
                        "value not found for path {shown}"
                    ))),
                    Some(bz) if bz != v => Err(cerr::failed_membership_verification(format!(
                        "value provided does not equal value stored at path: {shown}"
                    ))),
                    Some(_) => Ok(()),
                },
                None => {
                    if ctx.has(crate::STORE_KEY, key)? {
                        Err(cerr::failed_non_membership_verification(format!(
                            "value found for path {shown}"
                        )))
                    } else {
                        Ok(())
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_id_revision() {
        assert_eq!(parse_chain_id("rs-devnet-1").unwrap(), 1);
        assert_eq!(parse_chain_id("celestia").unwrap(), 0);
        assert_eq!(parse_chain_id("mocha-4").unwrap(), 4);
        assert_eq!(parse_chain_id("chain-0").unwrap(), 0);
        assert_eq!(parse_chain_id("chain-01").unwrap(), 0);
        assert_eq!(parse_chain_id("chain--1").unwrap(), 0);
        assert_eq!(parse_chain_id("-1").unwrap(), 0);
        assert_eq!(parse_chain_id("a\nb-1").unwrap(), 0);
        assert_eq!(parse_chain_id("c-1x").unwrap(), 0);
        assert!(parse_chain_id("c-99999999999999999999999").is_err());
    }

    /// Go `ParseChainID` panics when the revision overflows `uint64`
    /// (`ErrPanic`, code 111222), not a registered error.
    #[test]
    fn chain_id_revision_overflow_is_go_panic() {
        let e = sdk::error::recover(|| parse_chain_id("a-99999999999999999999")).unwrap_err();
        assert!(e.is_panic(), "{e:?}");
        assert_eq!(
            e.log,
            "regex allowed non-number value as last split element for chainID: a-99999999999999999999"
        );
    }

    #[test]
    fn params() {
        let p = Params {
            allowed_clients: vec![SOLOMACHINE.into(), TENDERMINT.into()],
        };
        assert!(validate_params(&p).is_ok());
        assert!(is_allowed_client(&p, TENDERMINT));
        assert!(!is_allowed_client(&p, LOCALHOST));
        let all = Params {
            allowed_clients: vec!["*".into()],
        };
        assert!(is_allowed_client(&all, LOCALHOST));
        assert!(!is_allowed_client(&all, " "));
        assert!(
            validate_params(&Params {
                allowed_clients: vec!["*".into(), "x".into()]
            })
            .is_err()
        );
        assert!(
            validate_params(&Params {
                allowed_clients: vec!["x".into(), "x".into()]
            })
            .is_err()
        );
    }

    #[test]
    fn concrete_client_state_go_types() {
        assert_eq!(
            ClientState::Tendermint(Box::default()).go_type(),
            "*tendermint.ClientState"
        );
        assert_eq!(
            ClientState::Solomachine(Box::default()).go_type(),
            "*solomachine.ClientState"
        );
        assert_eq!(
            ClientState::Localhost(LocalhostClientState::default()).go_type(),
            "*localhost.ClientState"
        );
    }

    /// ibc-go v8.7.2 `RecoverClient` names both latest heights; a passed
    /// `MsgRecoverClient` proposal stores the text as `failed_reason`
    /// (fuzz-exec `ibc-upgrades` seed 93031, h=521, #884).
    #[test]
    fn recovery_height_error_names_both_heights() {
        let solo = |sequence| {
            ClientState::Solomachine(Box::new(sm::ClientState {
                sequence,
                ..Default::default()
            }))
        };
        let error = check_recovery_heights(&solo(1001), &solo(1001))
            .expect_err("equal heights are rejected");
        assert_eq!(
            error.log,
            "subject client state latest height is greater or equal to substitute client \
             state latest height (0-1001 >= 0-1001): invalid height"
        );
        assert!(check_recovery_heights(&solo(1000), &solo(1001)).is_ok());
    }

    fn localhost_ctx_ms() -> sdk::MultiStore {
        let mut ms = sdk::MultiStore::new();
        ms.mount(crate::STORE_KEY, sdk::Kind::Iavl).unwrap();
        ms
    }

    /// ibc-go v8.7.2 09-localhost prints the proofs and the `MerklePath`
    /// (a value, so `fmt`'s struct form, not `String`); a passed proposal
    /// carrying a handshake message stores the text as `failed_reason`
    /// (#886).
    #[test]
    fn localhost_verification_errors_print_go_values() {
        let mut ms = localhost_ctx_ms();
        let mut ctx = Context::new(&mut ms, sdk::Header::default(), sdk::ExecMode::Finalize);
        let cs = ClientState::Localhost(LocalhostClientState::default());
        let h = Height::default();
        let path = MerklePath {
            key_path: vec!["ibc".into(), "connections/connection-0".into()],
        };
        let mut run = |proof: &[u8], value: Option<&[u8]>| {
            verify_membership(&mut ctx, "09-localhost", &cs, &h, 0, 0, proof, &path, value)
                .expect_err("verification fails")
                .log
        };
        assert!(run(b"\x02", Some(b"v")).starts_with("expected \x01, got \x02: "));
        assert!(
            run(LOCALHOST_SENTINEL_PROOF, Some(b"v"))
                .starts_with("value not found for path {[ibc connections/connection-0]}: ")
        );
        ctx.set(crate::STORE_KEY, b"connections/connection-0", b"w")
            .unwrap();
        let mut run = |value: Option<&[u8]>| {
            verify_membership(
                &mut ctx,
                "09-localhost",
                &cs,
                &h,
                0,
                0,
                LOCALHOST_SENTINEL_PROOF,
                &path,
                value,
            )
            .expect_err("verification fails")
            .log
        };
        assert!(run(Some(b"v")).starts_with(
            "value provided does not equal value stored at path: {[ibc connections/connection-0]}: "
        ));
        assert!(run(None).starts_with("value found for path {[ibc connections/connection-0]}: "));
    }

    /// ibc-go v8.7.2 06-solomachine `Initialize` prints both consensus
    /// states (`CompactTextString`) when they differ (#886).
    #[test]
    fn solomachine_initialize_prints_both_consensus_states() {
        let mut ms = localhost_ctx_ms();
        let mut ctx = Context::new(&mut ms, sdk::Header::default(), sdk::ExecMode::Finalize);
        set_params(
            &mut ctx,
            &Params {
                allowed_clients: vec!["*".into()],
            },
        )
        .unwrap();
        set_next_client_sequence(&mut ctx, 0).unwrap();
        let cons = |diversifier: &str| sm::ConsensusState {
            diversifier: diversifier.into(),
            timestamp: 7,
            ..Default::default()
        };
        let client = Any::pack(&sm::ClientState {
            sequence: 1,
            consensus_state: Some(cons("a")),
            ..Default::default()
        });
        let error = create_client(&mut ctx, &client, &Any::pack(&cons("b")))
            .expect_err("the consensus states differ");
        assert!(
            error.log.starts_with(
                "consensus state in initial client does not equal initial consensus state. \
                 expected: diversifier:\"a\" timestamp:7 , got: diversifier:\"b\" timestamp:7 : "
            ),
            "{}",
            error.log
        );
    }

    /// A solo machine client state (nightly fuzz-exec, deliver
    /// `ibc-upgrades` seed 103025): its consensus state's public key `Any`
    /// carries the unknown field `1024:255` (`80 40 ff 01`).
    const SM_CLIENT_WITH_UNKNOWN: &str = "08011a570a4a8040ff010a1f2f636f736d6f732e63727970746f2e\
        736563703235366b312e5075624b657912230a2102a49b55e52b0bf35862bf9bac86c462531fa1d9340228c5f2\
        7839c47d937963b5120774657374696e67180a";
    /// The same consensus state without the unknown field.
    const SM_CONSENSUS: &str = "0a460a1f2f636f736d6f732e63727970746f2e736563703235366b312e5075\
        624b657912230a2102a49b55e52b0bf35862bf9bac86c462531fa1d9340228c5f27839c47d937963b5120774\
        657374696e67180a";

    fn sm_create_ctx(ms: &mut sdk::MultiStore) -> Context<'_> {
        let mut ctx = Context::new(ms, sdk::Header::default(), sdk::ExecMode::Finalize);
        set_params(
            &mut ctx,
            &Params {
                allowed_clients: vec!["*".into()],
            },
        )
        .unwrap();
        set_next_client_sequence(&mut ctx, 0).unwrap();
        ctx
    }

    fn sm_any<M: Name>(hex_value: &str) -> Any {
        Any {
            type_url: M::type_url(),
            value: hex::decode(hex_value).unwrap(),
        }
    }

    /// `Initialize` compares with `reflect.DeepEqual`, which includes the
    /// public key `Any`'s `XXX_unrecognized`: a client whose key carries an
    /// unknown field the message's consensus state lacks fails, and the
    /// error prints the field.
    #[test]
    fn solomachine_initialize_compares_public_key_unknown_fields() {
        let mut ms = localhost_ctx_ms();
        let mut ctx = sm_create_ctx(&mut ms);
        let client = sm_any::<sm::ClientState>(SM_CLIENT_WITH_UNKNOWN);
        let consensus = sm_any::<sm::ConsensusState>(SM_CONSENSUS);
        let error = create_client(&mut ctx, &client, &consensus)
            .expect_err("the public keys' unknown fields differ");
        assert!(
            error
                .log
                .contains(" 1024:255 > diversifier:\"testing\" timestamp:10 , got: "),
            "{}",
            error.log
        );
    }

    /// When both copies carry the same unknown field Go accepts the client
    /// and stores it with the field, which gogoproto `Marshal` writes after
    /// the `Any`'s known fields.
    #[test]
    fn solomachine_initialize_stores_public_key_unknown_fields() {
        let mut ms = localhost_ctx_ms();
        let mut ctx = sm_create_ctx(&mut ms);
        let client = sm_any::<sm::ClientState>(SM_CLIENT_WITH_UNKNOWN);
        let raw = hex::decode(SM_CLIENT_WITH_UNKNOWN).unwrap();
        // Field 3 (consensus_state): tag 0x1a, length 0x57.
        let consensus = Any {
            type_url: sm::ConsensusState::type_url(),
            value: raw[4..].to_vec(),
        };
        let id = create_client(&mut ctx, &client, &consensus).expect("the states are equal");
        let stored = sm_any::<sm::ClientState>(
            "08011a570a4a0a1f2f636f736d6f732e63727970746f2e736563703235366b312e5075624b657912230a\
             2102a49b55e52b0bf35862bf9bac86c462531fa1d9340228c5f27839c47d937963b58040ff0112077465\
             7374696e67180a",
        );
        assert_eq!(get_client_state(&mut ctx, &id).unwrap(), Some(stored));
    }

    /// Go re-marshals the stored client state on every later write (a
    /// proof verification's sequence bump, a header update, a freeze, a
    /// recovery), keeping the key `Any`'s `XXX_unrecognized`; Rust decoded
    /// it with prost and dropped it (#1011).
    #[test]
    fn solomachine_later_writes_keep_public_key_unknown_fields() {
        let mut ms = localhost_ctx_ms();
        let mut ctx = sm_create_ctx(&mut ms);
        let client = sm_any::<sm::ClientState>(SM_CLIENT_WITH_UNKNOWN);
        let raw = hex::decode(SM_CLIENT_WITH_UNKNOWN).unwrap();
        let consensus = Any {
            type_url: sm::ConsensusState::type_url(),
            value: raw[4..].to_vec(),
        };
        let id = create_client(&mut ctx, &client, &consensus).expect("the states are equal");
        let Some(ClientState::Solomachine(mut cs)) = client_state(&mut ctx, &id).unwrap() else {
            panic!("a solo machine client");
        };
        cs.sequence += 1;
        let before = ctx.gas.consumed();
        set_client_state(&mut ctx, &id, &Any::pack(cs.as_ref())).unwrap();
        let used = ctx.gas.consumed() - before;
        let stored = sm_any::<sm::ClientState>(
            "08021a570a4a0a1f2f636f736d6f732e63727970746f2e736563703235366b312e5075624b657912230a\
             2102a49b55e52b0bf35862bf9bac86c462531fa1d9340228c5f27839c47d937963b58040ff0112077465\
             7374696e67180a",
        );
        assert_eq!(
            get_client_state(&mut ctx, &id).unwrap(),
            Some(stored.clone())
        );
        // Gas is Go's: the write alone, no read for the stored key.
        let before = ctx.gas.consumed();
        ctx.set(
            crate::STORE_KEY,
            host::full_client_state_key(&id),
            stored.encode_to_vec(),
        )
        .unwrap();
        assert_eq!(ctx.gas.consumed() - before, used);
    }

    #[test]
    fn upgrade_validation_names_expected_and_actual_client_types() {
        let client = Any::pack(&tmpb::ClientState::default());
        let consensus = Any::pack(&sm::ConsensusState::default());
        let error = validate_upgrade_client(Some(&client), Some(&consensus))
            .expect_err("the client and consensus types differ");
        assert!(error.log.starts_with(
            "consensus state's client-type does not match client. expected: 07-tendermint, got: 06-solomachine"
        ));
    }

    /// `reflect.DeepEqual` tells an empty `Any.Value` (field 2 present with
    /// length 0) from a nil one (field 2 absent), also after the router
    /// normalized the message.
    #[test]
    fn solomachine_initialize_compares_empty_and_absent_public_key_values() {
        const KEY_TYPE: &[u8] = b"/cosmos.crypto.multisig.LegacyAminoPubKey";
        let field = |number: u8, value: &[u8]| {
            let mut out = vec![number << 3 | 2, u8::try_from(value.len()).unwrap()];
            out.extend_from_slice(value);
            out
        };
        // ConsensusState { public_key: 1, timestamp: 3 }
        let consensus = |value: &[u8]| {
            let key = [field(1, KEY_TYPE), value.to_vec()].concat();
            [field(1, &key), vec![0x18, 7]].concat()
        };
        let absent = consensus(&[]);
        let empty = consensus(&[0x12, 0]);
        for (in_client, in_msg) in [
            (&absent, &absent),
            (&empty, &empty),
            (&empty, &absent),
            (&absent, &empty),
        ] {
            let msg = celestia_proto::ibc::core::client::v1::MsgCreateClient {
                client_state: Some(Any {
                    type_url: sm::ClientState::type_url(),
                    value: [vec![0x08, 1], field(3, in_client)].concat(),
                }),
                consensus_state: Some(Any {
                    type_url: sm::ConsensusState::type_url(),
                    value: in_msg.clone(),
                }),
                ..Default::default()
            };
            let routed = txdecode::prost_compatible(&Any::pack(&msg)).unwrap();
            let routed: celestia_proto::ibc::core::client::v1::MsgCreateClient =
                routed.unpack().unwrap().unwrap();
            for msg in [msg, routed] {
                let mut ms = localhost_ctx_ms();
                let mut ctx = sm_create_ctx(&mut ms);
                let created = create_client(
                    &mut ctx,
                    &msg.client_state.unwrap(),
                    &msg.consensus_state.unwrap(),
                );
                assert_eq!(created.is_ok(), in_client == in_msg, "{created:?}");
            }
        }
    }
}
