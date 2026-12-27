//! Message service router (`baseapp.MsgServiceRouter`).
//!
//! Maps `Any` type URLs to module handlers. A message whose type has no
//! handler fails `runTx` with `ErrUnknownRequest`, exactly as in Go — so
//! unported handlers surface as visible result-code differences in the
//! differential harness rather than silent state divergence.

use celestia_proto::Any;
use prost::{Message, Name};
use sdk::error::sdk as errs;
use sdk::{Context, Result};

fn decode<M: Message + Default>(msg: &Any) -> Result<M> {
    M::decode(msg.value.as_slice()).map_err(|e| errs::tx_decode(e.to_string()))
}

macro_rules! routes {
    (
        $( $ty:ty => $handler:path ),* $(,)?
        ; wire: $( $wty:ty => $whandler:path ),* $(,)?
    ) => {
        /// Whether a handler is registered for `type_url`.
        #[must_use]
        pub fn has_handler(type_url: &str) -> bool {
            // celestia-app v9.0.8 (no `fibre` build tag, hyperlane-cosmos
            // v1.1.0) registers no msg service for the types v10 added:
            // `MsgServiceRouter.HandlerByTypeURL` is nil at app version 9
            // (e.g. authz `MsgGrant` of a `GenericAuthorization` for one:
            // "<type> doesn't exist.", ADR 0004).
            if sdk::version::release(0).v9_registry()
                && txdecode::added_in_v10(type_url)
            {
                return false;
            }
            // celestia-app v4.1.0 to v6.4.10 register no x/forwarding or
            // x/zkism msg service.
            if txdecode::absent_from_release(type_url) {
                return false;
            }
            $( if type_url == <$ty>::type_url() { return true; } )*
            $( if type_url == <$wty>::type_url() { return true; } )*
            crate::hyperlane::has_handler(type_url) || crate::ibc::has_handler(type_url)
        }

        /// Executes `msg`, returning its packed response.
        pub fn route(ctx: &mut Context<'_>, msg: &Any) -> Result<Any> {
            let compatible = txdecode::prost_compatible(msg);
            let msg = compatible.as_ref().unwrap_or(msg);
            $(
                if msg.type_url == <$ty>::type_url() {
                    let m: $ty = decode(msg)?;
                    // baseapp's registered handler: ValidateBasic, then the
                    // circuit breaker (x/circuit), then the msg server.
                    validate_basic(msg)?;
                    if !x_circuit::is_allowed(ctx, &msg.type_url)? {
                        return Err(sdk::address::undefined(format!(
                            "circuit breaker disables execution of this message: {}",
                            msg.type_url
                        )));
                    }
                    let resp = $handler(ctx, &m)?;
                    return Ok(Any::pack(&resp));
                }
            )*
            // Handlers that also read the message's wire form (gogoproto
            // state prost does not keep, e.g. nil customtype pointers).
            $(
                if msg.type_url == <$wty>::type_url() {
                    let m: $wty = decode(msg)?;
                    validate_basic(msg)?;
                    if !x_circuit::is_allowed(ctx, &msg.type_url)? {
                        return Err(sdk::address::undefined(format!(
                            "circuit breaker disables execution of this message: {}",
                            msg.type_url
                        )));
                    }
                    let resp = $whandler(ctx, &m, &msg.value)?;
                    return Ok(Any::pack(&resp));
                }
            )*
            if crate::hyperlane::has_handler(&msg.type_url) {
                // Same baseapp wrapper: hyperlane msgs have no ValidateBasic,
                // so the circuit breaker check comes first.
                if !x_circuit::is_allowed(ctx, &msg.type_url)? {
                    return Err(sdk::address::undefined(format!(
                        "circuit breaker disables execution of this message: {}",
                        msg.type_url
                    )));
                }
            }
            if let Some(r) = crate::hyperlane::route(ctx, msg) {
                return r;
            }
            if let Some(r) = crate::ibc::route(ctx, msg) {
                return r;
            }
            Err(errs::unknown_request(format!("no message handler found for {}", msg.type_url)))
        }
    };
}

use celestia_proto::celestia::blob::v1 as blob;
use celestia_proto::celestia::fibre::v1 as fibre;
use celestia_proto::celestia::forwarding::v1 as forwarding;
use celestia_proto::celestia::minfee::v1 as minfee;
use celestia_proto::celestia::signal::v1 as signal;
use celestia_proto::celestia::valaddr::v1 as valaddr;
use celestia_proto::celestia::zkism::v1 as zkism;
use celestia_proto::cosmos::auth::v1beta1 as auth;
use celestia_proto::cosmos::authz::v1beta1 as authz;
use celestia_proto::cosmos::bank::v1beta1 as bank;
use celestia_proto::cosmos::circuit::v1 as circuit;
use celestia_proto::cosmos::consensus::v1 as consensus;
use celestia_proto::cosmos::distribution::v1beta1 as distr;
use celestia_proto::cosmos::evidence::v1beta1 as evidence;
use celestia_proto::cosmos::feegrant::v1beta1 as feegrant;
use celestia_proto::cosmos::gov::v1 as gov;
use celestia_proto::cosmos::gov::v1beta1 as govb;
use celestia_proto::cosmos::slashing::v1beta1 as slashing;
use celestia_proto::cosmos::staking::v1beta1 as staking;
use celestia_proto::cosmos::upgrade::v1beta1 as upgrade;
use celestia_proto::cosmos::vesting::v1beta1 as vesting;

routes! {
    auth::MsgUpdateParams => handle_auth_update_params,
    bank::MsgSend => x_bank::msgs::handle_send,
    bank::MsgMultiSend => x_bank::msgs::handle_multi_send,
    bank::MsgUpdateParams => x_bank::msgs::handle_update_params,
    bank::MsgSetSendEnabled => x_bank::msgs::handle_set_send_enabled,
    staking::MsgCreateValidator => x_staking::handle_create_validator,
    staking::MsgDelegate => x_staking::handle_delegate,
    staking::MsgBeginRedelegate => x_staking::handle_begin_redelegate,
    staking::MsgUndelegate => x_staking::handle_undelegate,
    staking::MsgCancelUnbondingDelegation => x_staking::handle_cancel_unbonding_delegation,
    staking::MsgUpdateParams => x_staking::handle_update_params,
    distr::MsgSetWithdrawAddress => x_distribution::handle_set_withdraw_address,
    distr::MsgWithdrawDelegatorReward => x_distribution::handle_withdraw_delegator_reward,
    distr::MsgWithdrawValidatorCommission => x_distribution::handle_withdraw_validator_commission,
    distr::MsgFundCommunityPool => x_distribution::handle_fund_community_pool,
    distr::MsgCommunityPoolSpend => x_distribution::handle_community_pool_spend,
    distr::MsgUpdateParams => x_distribution::handle_update_params,
    distr::MsgDepositValidatorRewardsPool => x_distribution::handle_deposit_validator_rewards_pool,
    slashing::MsgUnjail => x_slashing::handle_unjail,
    slashing::MsgUpdateParams => x_slashing::handle_update_params,
    blob::MsgPayForBlobs => x_blob::pay_for_blobs,
    blob::MsgUpdateBlobParams => x_blob::handle_update_blob_params,
    minfee::MsgUpdateMinfeeParams => x_minfee::handle_update_minfee_params,
    circuit::MsgAuthorizeCircuitBreaker => x_circuit::handle_authorize_circuit_breaker,
    circuit::MsgTripCircuitBreaker => x_circuit::handle_trip_circuit_breaker,
    circuit::MsgResetCircuitBreaker => x_circuit::handle_reset_circuit_breaker,
    signal::MsgSignalVersion => crate::modules::handle_signal_version,
    signal::MsgTryUpgrade => crate::modules::handle_try_upgrade,
    gov::MsgSubmitProposal => handle_submit_proposal,
    gov::MsgExecLegacyContent => x_gov::msgs::exec_legacy_content,
    gov::MsgVote => x_gov::msgs::vote,
    gov::MsgVoteWeighted => x_gov::msgs::vote_weighted,
    gov::MsgDeposit => x_gov::msgs::deposit,
    gov::MsgUpdateParams => x_gov::msgs::update_params,
    gov::MsgCancelProposal => x_gov::msgs::cancel_proposal,
    govb::MsgSubmitProposal => handle_legacy_submit_proposal,
    govb::MsgVote => x_gov::msgs::legacy_vote,
    govb::MsgVoteWeighted => x_gov::msgs::legacy_vote_weighted,
    govb::MsgDeposit => x_gov::msgs::legacy_deposit,
    upgrade::MsgSoftwareUpgrade => x_upgrade::handle_software_upgrade,
    upgrade::MsgCancelUpgrade => x_upgrade::handle_cancel_upgrade,
    authz::MsgGrant => handle_authz_grant,
    authz::MsgExec => handle_authz_exec,
    authz::MsgRevoke => x_authz::handle_revoke,
    authz::MsgPruneExpiredGrants => x_authz::handle_prune_expired_grants,
    feegrant::MsgGrantAllowance => x_feegrant::handle_grant_allowance,
    feegrant::MsgRevokeAllowance => x_feegrant::handle_revoke_allowance,
    feegrant::MsgPruneAllowances => x_feegrant::handle_prune_allowances,
    vesting::MsgCreateVestingAccount => x_bank::vesting_msgs::handle_create_vesting_account,
    vesting::MsgCreatePermanentLockedAccount => x_bank::vesting_msgs::handle_create_permanent_locked_account,
    vesting::MsgCreatePeriodicVestingAccount => x_bank::vesting_msgs::handle_create_periodic_vesting_account,
    evidence::MsgSubmitEvidence => x_evidence::handle_submit_evidence,
    consensus::MsgUpdateParams => x_consensus::handle_update_params,
    fibre::MsgDepositToEscrow => x_fibre::msgs::deposit_to_escrow,
    fibre::MsgRequestWithdrawal => x_fibre::msgs::request_withdrawal,
    fibre::MsgPayForFibre => x_fibre::msgs::pay_for_fibre,
    fibre::MsgPaymentPromiseTimeout => x_fibre::msgs::payment_promise_timeout,
    fibre::MsgUpdateFibreParams => x_fibre::msgs::update_fibre_params,
    valaddr::MsgSetFibreProviderInfo => handle_set_fibre_provider_info,
    zkism::MsgCreateInterchainSecurityModule => crate::hyperlane::zkism_create,
    zkism::MsgUpdateInterchainSecurityModule => x_zkism::msgs::update_ism,
    zkism::MsgSubmitMessages => x_zkism::msgs::submit_messages,
    forwarding::MsgForward => crate::hyperlane::forwarding_forward;
    wire:
    staking::MsgEditValidator => x_staking::handle_edit_validator_wire,
}

/// The app's message router as gov sees it (`baseapp.MessageRouter`).
#[derive(Debug, Clone, Copy, Default)]
pub struct AppRouter;

impl sdk::router::MsgRouter for AppRouter {
    fn has_handler(&self, type_url: &str) -> bool {
        has_handler(type_url)
    }

    fn validate_basic(&self, msg: &Any) -> Result<()> {
        validate_basic(msg)
    }

    fn handle(&self, ctx: &mut Context<'_>, msg: &Any) -> Result<Any> {
        route(ctx, msg)
    }

    fn msg_text(&self, msg: &Any) -> String {
        x_ante::gogotext::compact_text(&msg.type_url, &msg.value, sdk::version::app_version())
            .unwrap_or_else(|| msg.type_url.clone())
    }

    fn validate_legacy_content(&self, content: &Any) -> Result<()> {
        validate_legacy_ibc_content(content)
    }
}

/// ibc-go v8.7.2 `ClientUpdateProposal.ValidateBasic` and
/// `UpgradeProposal.ValidateBasic`, after `ValidateAbstract`.
fn validate_legacy_ibc_content(content: &Any) -> Result<()> {
    use celestia_proto::ibc::core::client::v1::{ClientUpdateProposal, UpgradeProposal};
    use x_ibc::client::ClientState;
    use x_ibc::errors::client as cerr;
    use x_ibc::lightclients::tendermint as tm;

    if content.type_url == ClientUpdateProposal::type_url() {
        let c: ClientUpdateProposal = decode(content)?;
        if c.subject_client_id == c.substitute_client_id {
            return Err(cerr::invalid_substitute(
                "subject and substitute client identifiers are equal",
            ));
        }
        parse_client_identifier(&c.subject_client_id)?;
        return parse_client_identifier(&c.substitute_client_id);
    }
    if content.type_url == UpgradeProposal::type_url() {
        let c: UpgradeProposal = decode(content)?;
        x_gov::msgs::validate_plan(&c.plan.unwrap_or_default())?;
        let invalid =
            |log: &str| sdk::SdkError::new("client", 28, "invalid upgrade proposal").wrap(log);
        let Some(any) = c.upgraded_client_state.as_ref() else {
            return Err(invalid("upgraded client state cannot be nil"));
        };
        let cs = ClientState::from_any(any)
            .map_err(|e| e.wrap("failed to unpack upgraded client state"))?;
        // `reflect.DeepEqual(clientState, clientState.ZeroCustomFields())`.
        let zeroed = match &cs {
            ClientState::Tendermint(c) => {
                tm::normalize_client_state((**c).clone())
                    == tm::normalize_client_state(tm::zero_custom_fields(c))
            }
            // 09-localhost returns the same client state.
            ClientState::Localhost(_) => true,
            ClientState::Solomachine(_) => {
                return Err(sdk::error::go_panic(
                    "ZeroCustomFields is not implemented as the solo machine implementation does not support upgrades",
                ));
            }
        };
        if !zeroed {
            return Err(invalid("upgraded client state is not zeroed out"));
        }
    }
    Ok(())
}

/// ibc-go v8.7.2 `ParseClientIdentifier`.
fn parse_client_identifier(id: &str) -> Result<()> {
    if id == "09-localhost" {
        return Ok(());
    }
    // `IsClientIDFormat`: `^\w+([\w-]+\w)?-[0-9]{1,20}$` (ibc-go v8; v6,
    // which app versions 1 to 3 use, has another one: `legacy/gov.rs`).
    // Go's `\w` is `[0-9A-Za-z_]`. The client type holds word characters
    // and hyphens, and it starts and ends with a word character.
    let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let format = id.rsplit_once('-').is_some_and(|(head, n)| {
        let head = head.as_bytes();
        !n.is_empty()
            && n.len() <= 20
            && n.bytes().all(|b| b.is_ascii_digit())
            && head.first().is_some_and(word)
            && head.last().is_some_and(word)
            && head.iter().all(|b| word(b) || *b == b'-')
    });
    if !format {
        return Err(x_ibc::errors::host::invalid_id(format!(
            "invalid client identifier {id} is not in format: `{{client-type}}-{{N}}`"
        )));
    }
    let (head, n) = id.rsplit_once('-').unwrap_or_default();
    if head.trim().is_empty() {
        return Err(x_ibc::errors::host::invalid_id(
            "client identifier must be in format: `{client-type}-{N}` and client type cannot be blank",
        ));
    }
    if n.parse::<u64>().is_err() {
        // `errorsmod.Wrap` of a `strconv.NumError` (unregistered: undefined/1).
        return Err(sdk::SdkError::new(
            "undefined",
            1,
            format!(
                "failed to parse client identifier sequence: strconv.ParseUint: parsing \"{n}\": value out of range"
            ),
        ));
    }
    Ok(())
}

/// x/auth `UpdateParams` (cosmos-sdk v0.52.12 / v0.52.8
/// `x/auth/keeper/msg_server.go`): plain `fmt.Errorf` errors
/// (`undefined` / 1), then `Params.Validate`, then the store.
fn handle_auth_update_params(
    ctx: &mut Context<'_>,
    msg: &auth::MsgUpdateParams,
) -> Result<auth::MsgUpdateParamsResponse> {
    let authority = x_staking::msgs::gov_authority()?;
    if authority != msg.authority {
        return Err(sdk::error::internal(format!(
            "expected gov account as only signer for proposal message; invalid authority; expected {authority}, got {}",
            msg.authority
        )));
    }
    // Non-nullable: absent is the zero value.
    let p = msg.params.unwrap_or_default();
    let checks = [
        (p.tx_sig_limit, "invalid tx signature limit"),
        (
            p.sig_verify_cost_ed25519,
            "invalid ED25519 signature verification cost",
        ),
        (
            p.sig_verify_cost_secp256k1,
            "invalid SECK256k1 signature verification cost",
        ),
        (p.max_memo_characters, "invalid max memo characters"),
        (p.tx_size_cost_per_byte, "invalid tx size cost per byte"),
    ];
    for (v, what) in checks {
        if v == 0 {
            return Err(sdk::error::internal(format!("{what}: {v}")));
        }
    }
    x_auth::set_params(ctx, &p)?;
    Ok(auth::MsgUpdateParamsResponse {})
}

fn handle_submit_proposal(
    ctx: &mut Context<'_>,
    msg: &gov::MsgSubmitProposal,
) -> Result<gov::MsgSubmitProposalResponse> {
    x_gov::msgs::submit_proposal(ctx, &AppRouter, msg)
}

fn handle_set_fibre_provider_info(
    ctx: &mut Context<'_>,
    msg: &valaddr::MsgSetFibreProviderInfo,
) -> Result<valaddr::MsgSetFibreProviderInfoResponse> {
    x_valaddr::set_fibre_provider_info_msg(ctx, &mut crate::modules::ValaddrStaking, msg)
}

fn handle_authz_grant(
    ctx: &mut Context<'_>,
    msg: &authz::MsgGrant,
) -> Result<authz::MsgGrantResponse> {
    x_authz::handle_grant(ctx, &AppRouter, msg)
}

fn handle_authz_exec(
    ctx: &mut Context<'_>,
    msg: &authz::MsgExec,
) -> Result<authz::MsgExecResponse> {
    x_authz::handle_exec(ctx, &AppRouter, msg)
}

fn handle_legacy_submit_proposal(
    ctx: &mut Context<'_>,
    msg: &govb::MsgSubmitProposal,
) -> Result<govb::MsgSubmitProposalResponse> {
    x_gov::msgs::legacy_submit_proposal(ctx, &AppRouter, msg)
}

/// Legacy `ValidateBasic` for messages that still implement it in v0.52.12.
pub fn validate_basic(msg: &Any) -> Result<()> {
    let compatible = txdecode::prost_compatible(msg);
    let msg = compatible.as_ref().unwrap_or(msg);
    if let Some(r) = crate::ibc::validate_basic(msg) {
        return r;
    }
    if msg.type_url == blob::MsgPayForBlobs::type_url() {
        return x_blob::validate_basic(&decode(msg)?);
    }
    if msg.type_url == signal::MsgSignalVersion::type_url() {
        return x_signal::validate_basic_signal_version(&decode(msg)?);
    }
    if msg.type_url == signal::MsgTryUpgrade::type_url() {
        return x_signal::validate_basic_try_upgrade(&decode(msg)?);
    }
    if msg.type_url == fibre::MsgDepositToEscrow::type_url() {
        let m: fibre::MsgDepositToEscrow = decode(msg)?;
        return x_fibre::msgs::validate_basic_escrow(&m.signer, m.amount.as_ref());
    }
    if msg.type_url == fibre::MsgRequestWithdrawal::type_url() {
        let m: fibre::MsgRequestWithdrawal = decode(msg)?;
        return x_fibre::msgs::validate_basic_escrow(&m.signer, m.amount.as_ref());
    }
    if msg.type_url == fibre::MsgPayForFibre::type_url() {
        return x_fibre::msgs::validate_basic_pay_for_fibre(&decode(msg)?);
    }
    if msg.type_url == fibre::MsgPaymentPromiseTimeout::type_url() {
        return x_fibre::msgs::validate_basic_timeout(&decode(msg)?);
    }
    if msg.type_url == fibre::MsgUpdateFibreParams::type_url() {
        return x_fibre::msgs::validate_basic_update_params(&decode(msg)?);
    }
    if msg.type_url == zkism::MsgCreateInterchainSecurityModule::type_url() {
        return x_zkism::msgs::validate_basic_create(&decode(msg)?);
    }
    if msg.type_url == zkism::MsgUpdateInterchainSecurityModule::type_url() {
        return x_zkism::msgs::validate_basic_update(&decode(msg)?);
    }
    if msg.type_url == zkism::MsgSubmitMessages::type_url() {
        return x_zkism::msgs::validate_basic_submit(&decode(msg)?);
    }
    if msg.type_url == forwarding::MsgForward::type_url() {
        return x_forwarding::msgs::validate_basic(&decode(msg)?);
    }
    if msg.type_url == valaddr::MsgSetFibreProviderInfo::type_url() {
        return x_valaddr::validate_basic(&decode(msg)?);
    }
    if msg.type_url == gov::MsgExecLegacyContent::type_url() {
        return x_gov::msgs::validate_basic_exec_legacy_content(&decode(msg)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdk::{ExecMode, Header, Kind, MultiStore};

    /// ibc-go v8.7.2 `IsClientIDFormat` is `^\w+([\w-]+\w)?-[0-9]{1,20}$`
    /// (`modules/core/02-client/types/keys.go`): a client type holds only
    /// word characters and hyphens. Go fails a `ClientUpdateProposal` for
    /// `a.b-1` with `host`/2 (celestia-rattle
    /// `tests/fixtures/go/legacy-content-v{9,10,11}.json`, tx 14).
    #[test]
    fn client_identifier_type_holds_only_word_characters() {
        for id in [
            "07-tendermint-0",
            "a-1",
            "a_b-c-18446744073709551615",
            "09-localhost",
        ] {
            assert!(parse_client_identifier(id).is_ok(), "{id}");
        }
        for id in ["a.b-1", "a b-1", "-a-1", "a--1", "\u{e9}-1", "-1", "a-1\n"] {
            let err = parse_client_identifier(id).expect_err("Go: not in format");
            assert_eq!((err.codespace, err.code), ("host", 2), "{id}");
            assert!(err.log.contains("is not in format"), "{id}: {}", err.log);
        }
    }

    /// ibc-go v8.7.2 `ClientUpdateProposal.ValidateBasic` /
    /// `UpgradeProposal.ValidateBasic` after `ValidateAbstract`, which a
    /// v1beta1 gov `MsgSubmitProposal` runs.
    #[test]
    fn legacy_ibc_content_runs_its_own_validate_basic() {
        use celestia_proto::cosmos::upgrade::v1beta1::Plan;
        use celestia_proto::ibc::core::client::v1::{ClientUpdateProposal, UpgradeProposal};
        use sdk::router::MsgRouter;

        let check = |any: Any| {
            AppRouter
                .validate_legacy_content(&any)
                .map_err(|e| (e.codespace, e.code, e.log))
        };
        let cup = |subject: &str, substitute: &str| Any {
            type_url: ClientUpdateProposal::type_url(),
            value: ClientUpdateProposal {
                title: "t".into(),
                description: "d".into(),
                subject_client_id: subject.into(),
                substitute_client_id: substitute.into(),
            }
            .encode_to_vec(),
        };
        assert_eq!(
            check(cup("07-tendermint-1", "07-tendermint-1")).map_err(|e| (e.0, e.1)),
            Err(("client", 27))
        );
        assert_eq!(
            check(cup("bad", "07-tendermint-1")).map_err(|e| (e.0, e.1)),
            Err(("host", 2))
        );
        assert_eq!(
            check(cup("07-tendermint-1", "07-tendermint-99999999999999999999")),
            Err((
                "undefined",
                1,
                "failed to parse client identifier sequence: strconv.ParseUint: parsing \"99999999999999999999\": value out of range".into()
            ))
        );
        assert!(check(cup("07-tendermint-1", "09-localhost")).is_ok());

        let tm = |trusting_secs| {
            x_ibc::lightclients::tendermint::client_state_any(
                &x_ibc::lightclients::tendermint::normalize_client_state(
                    celestia_proto::ibc::lightclients::tendermint::v1::ClientState {
                        chain_id: "c-1".into(),
                        trusting_period: Some(protobuf_wkt::Duration {
                            seconds: trusting_secs,
                            nanos: 0,
                        }),
                        ..Default::default()
                    },
                ),
            )
        };
        let up = |name: &str, cs: Option<Any>| Any {
            type_url: UpgradeProposal::type_url(),
            value: UpgradeProposal {
                title: "t".into(),
                description: "d".into(),
                plan: Some(Plan {
                    name: name.into(),
                    height: 5,
                    ..Default::default()
                }),
                upgraded_client_state: cs,
            }
            .encode_to_vec(),
        };
        assert_eq!(
            check(up("", Some(tm(0)))).map_err(|e| (e.0, e.1)),
            Err(("sdk", 18))
        );
        assert_eq!(
            check(up("u", None)).map_err(|e| (e.0, e.1)),
            Err(("client", 28))
        );
        assert_eq!(
            check(up("u", Some(tm(9)))).map_err(|e| (e.0, e.1)),
            Err(("client", 28))
        );
        assert!(check(up("u", Some(tm(0)))).is_ok());
    }

    // Found by `fuzz-diff deliver` across the v9 -> v10 upgrade
    // (security.md 68): celestia-app v9.0.8 has no msg service for the
    // types v10 added, so authz `MsgGrant` of a `GenericAuthorization` for
    // one fails (`ErrInvalidType` "... doesn't exist.") at app version 9;
    // Rust stored the grant (app hash split).
    #[test]
    fn v10_types_have_no_handler_at_app_version_9() {
        for url in [
            "/celestia.fibre.v1.MsgDepositToEscrow",
            "/celestia.fibre.v1.MsgPayForFibre",
            "/celestia.valaddr.v1.MsgSetFibreProviderInfo",
            "/hyperlane.warp.v1.MsgCreateNativeSyntheticToken",
        ] {
            sdk::version::set_app_version(9);
            assert!(!has_handler(url), "{url}");
            sdk::version::set_app_version(10);
            assert!(has_handler(url), "{url}");
        }
        sdk::version::set_app_version(9);
        assert!(has_handler("/cosmos.bank.v1beta1.MsgSend"));
        assert!(has_handler("/hyperlane.warp.v1.MsgCreateSyntheticToken"));
        sdk::version::set_app_version(0);
    }

    // Found by `fuzz-diff deliver`: Go v10.4.0 / v9.0.8 route x/auth's
    // MsgUpdateParams (Rust failed it as unroutable before the ante
    // handler: different code, gas and sequence).
    #[test]
    fn auth_update_params_is_routed() {
        let url = auth::MsgUpdateParams::type_url();
        assert!(has_handler(&url));
        let mut m = MultiStore::new();
        m.mount(x_auth::STORE_KEY, Kind::Iavl).unwrap();
        let mut ctx = Context::new(&mut m, Header::default(), ExecMode::Finalize);
        let gov = x_staking::msgs::gov_authority().unwrap();
        let other = "celestia1fnkqcndst4mcynj7psupn6l60flrawltny3q7q";
        let e = handle_auth_update_params(
            &mut ctx,
            &auth::MsgUpdateParams {
                authority: other.into(),
                params: None,
            },
        )
        .unwrap_err();
        assert_eq!((e.codespace, e.code), ("undefined", 1));
        assert_eq!(
            e.log,
            format!(
                "expected gov account as only signer for proposal message; invalid authority; expected {gov}, got {other}"
            )
        );
        let mut p = auth::Params {
            max_memo_characters: 256,
            tx_sig_limit: 7,
            tx_size_cost_per_byte: 10,
            sig_verify_cost_ed25519: 590,
            sig_verify_cost_secp256k1: 0,
        };
        let msg = |p: &auth::Params| auth::MsgUpdateParams {
            authority: gov.clone(),
            params: Some(*p),
        };
        let e = handle_auth_update_params(&mut ctx, &msg(&p)).unwrap_err();
        assert_eq!(e.log, "invalid SECK256k1 signature verification cost: 0");
        let e = handle_auth_update_params(
            &mut ctx,
            &auth::MsgUpdateParams {
                authority: gov.clone(),
                params: None,
            },
        )
        .unwrap_err();
        assert_eq!(e.log, "invalid tx signature limit: 0");
        p.sig_verify_cost_secp256k1 = 1000;
        handle_auth_update_params(&mut ctx, &msg(&p)).unwrap();
        assert_eq!(x_auth::get_params(&mut ctx).unwrap(), p);
    }

    #[test]
    fn fibre_escrow_messages_require_the_bond_denom_from_v12() {
        let signer = sdk::address::to_bech32(sdk::address::ACC_PREFIX, &[1; 20]);
        for (version, denom, quantity, expected_error) in [
            (11, "hyperlane/foo", 1, None),
            (12, "utia", 1, None),
            (
                12,
                "hyperlane/foo",
                1,
                Some("denom must be utia, got hyperlane/foo: invalid coins"),
            ),
            (
                12,
                "hyperlane/foo",
                0,
                Some("amount must be positive: invalid coins"),
            ),
        ] {
            sdk::version::set_app_version(version);
            let amount = Some(sdk::coins::Coin::new(denom, quantity).to_proto());
            for msg in [
                Any::pack(&fibre::MsgDepositToEscrow {
                    signer: signer.clone(),
                    amount: amount.clone(),
                }),
                Any::pack(&fibre::MsgRequestWithdrawal {
                    signer: signer.clone(),
                    amount,
                }),
            ] {
                let error = validate_basic(&msg).err();
                assert_eq!(
                    error
                        .as_ref()
                        .map(|e| (e.codespace, e.code, e.log.as_str())),
                    expected_error.map(|text| ("sdk", 10, text))
                );
            }
        }
        sdk::version::set_app_version(0);
    }

    // Found by `fuzz-diff deliver`: the ICA controller messages have no
    // msg server in celestia-app, but `validateBasicTxMsgs` runs their
    // `ValidateBasic` first (Rust skipped it: `no message handler` instead
    // of the ValidateBasic error).
    #[test]
    fn ica_controller_validate_basic() {
        use celestia_proto::ibc::applications::interchain_accounts::controller::v1 as ctl;
        let e = validate_basic(&Any::pack(&ctl::MsgRegisterInterchainAccount {
            owner: "celestia1fnkqcndst4mcynj7psupn6l60flrawltny3q7q".into(),
            connection_id: String::new(),
            version: "channel-0".into(),
            ordering: 0,
        }))
        .unwrap_err();
        assert_eq!((e.codespace, e.code), ("host", 2));
        assert_eq!(
            e.log,
            "invalid connection ID: identifier cannot be blank: invalid identifier"
        );
        let e = validate_basic(&Any::pack(&ctl::MsgSendTx {
            owner: "o".into(),
            connection_id: "connection-0".into(),
            packet_data: None,
            relative_timeout: 1,
        }))
        .unwrap_err();
        assert_eq!((e.codespace, e.code), ("interchainaccounts", 6));
        assert_eq!(
            e.log,
            "invalid interchain account packet data: packet data type cannot be unspecified: invalid outgoing data"
        );
        let e = validate_basic(&Any::pack(&ctl::MsgRegisterInterchainAccount {
            owner: " ".into(),
            connection_id: "connection-0".into(),
            version: String::new(),
            ordering: 0,
        }))
        .unwrap_err();
        assert_eq!(e.log, "owner address cannot be empty: invalid address");
        assert!(!has_handler(&ctl::MsgRegisterInterchainAccount::type_url()));
    }

    /// celestia-app v4.1.0 routes no x/forwarding or x/zkism message;
    /// app version 9 routes both.
    #[test]
    fn no_forwarding_or_zkism_routes_before_v7() {
        let prev = sdk::version::app_version();
        for (version, routed) in [(4, false), (9, true), (10, true)] {
            sdk::version::set_app_version(version);
            for url in [
                "/celestia.forwarding.v1.MsgForward",
                "/celestia.zkism.v1.MsgSubmitMessages",
            ] {
                assert_eq!(has_handler(url), routed, "v{version} {url}");
            }
        }
        sdk::version::set_app_version(prev);
    }

    /// celestia-app v4.1.0 and v5.0.12 never add the ICA module to the
    /// module manager, so the ICA host msg service is absent; v6.4.x adds
    /// it.
    #[test]
    fn no_ica_host_msg_routes_before_v6() {
        let prev = sdk::version::app_version();
        for (version, routed) in [(4, false), (5, false), (6, true), (9, true), (10, true)] {
            sdk::version::set_app_version(version);
            for url in [
                "/ibc.applications.interchain_accounts.host.v1.MsgUpdateParams",
                "/ibc.applications.interchain_accounts.host.v1.MsgModuleQuerySafe",
            ] {
                assert_eq!(has_handler(url), routed, "v{version} {url}");
            }
        }
        sdk::version::set_app_version(prev);
    }
}
