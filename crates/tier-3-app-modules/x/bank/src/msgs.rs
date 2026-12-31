//! `x/bank` message server.

use celestia_proto::cosmos::bank::v1beta1::{
    Input, MsgMultiSend, MsgMultiSendResponse, MsgSend, MsgSendResponse, Output,
};
use sdk::coins::Coins;
use sdk::error::sdk as errs;
use sdk::event::event;
use sdk::{Context, Result, SdkError};

use crate::{STORE_KEY, add_coins, get_params, is_blocked, send_coins, sub_unlocked_coins};

/// `x/bank` codespace errors.
pub mod errors {
    use sdk::SdkError;
    /// `ErrNoInputs`.
    #[must_use]
    pub fn no_inputs() -> SdkError {
        SdkError::new("bank", 2, "no inputs to send transaction")
    }
    /// `ErrNoOutputs`.
    #[must_use]
    pub fn no_outputs() -> SdkError {
        SdkError::new("bank", 3, "no outputs to send transaction")
    }
    /// `ErrInputOutputMismatch`.
    #[must_use]
    pub fn input_output_mismatch() -> SdkError {
        SdkError::new("bank", 4, "sum inputs != sum outputs")
    }
    /// `ErrSendDisabled`.
    #[must_use]
    pub fn send_disabled(denom: &str) -> SdkError {
        SdkError::new(
            "bank",
            5,
            format!("{denom} transfers are currently disabled: send transactions are disabled"),
        )
    }
    /// `ErrMultipleSenders`.
    #[must_use]
    pub fn multiple_senders() -> SdkError {
        SdkError::new("bank", 9, "multiple senders not allowed")
    }
}

/// `AddressCodec().StringToBytes`, failing as the msg server does
/// (`ErrInvalidAddress.Wrapf("invalid %s address: %s", err)`).
fn parse_addr(s: &str, what: &str) -> Result<Vec<u8>> {
    sdk::address::acc_codec_to_bytes(s)
        .map_err(|e| errs::invalid_address(format!("invalid {what} address: {}", e.log)))
}

fn all_positive(c: &Coins) -> bool {
    !c.is_empty() && c.iter().all(|c| c.amount.is_positive())
}

/// `IsSendEnabledCoins`.
pub fn is_send_enabled_coins(ctx: &mut Context<'_>, coins: &Coins) -> Result<()> {
    let disabled = cosmos_sdk_coins::bank::first_disabled(
        ctx,
        coins.iter().map(|c| c.denom.as_str()),
        |ctx| get_params(ctx).map(|p| p.default_send_enabled),
        |ctx, denom| {
            let key = crate::denom_key(crate::SEND_ENABLED, denom);
            // Go charges Has even on a miss. Get is only metered for a
            // present entry, including the empty encoding of false.
            if !ctx.has(STORE_KEY, &key)? {
                return Ok(None);
            }
            let enabled = ctx
                .get(STORE_KEY, &key)?
                .is_some_and(|v| v.last() == Some(&1));
            Ok(Some(enabled))
        },
    )?;
    if let Some(denom) = disabled {
        return Err(errors::send_disabled(denom));
    }
    Ok(())
}

/// `MsgSend`.
pub fn handle_send(ctx: &mut Context<'_>, msg: &MsgSend) -> Result<MsgSendResponse> {
    let from = parse_addr(&msg.from_address, "from")?;
    let to = parse_addr(&msg.to_address, "to")?;
    let amount = valid_raw_coins(&msg.amount)?;
    is_send_enabled_coins(ctx, &amount)?;
    if is_blocked(&to) {
        return Err(errs::unauthorized(format!(
            "{} is not allowed to receive funds",
            msg.to_address
        )));
    }
    send_coins(ctx, &from, &to, &amount)?;
    Ok(MsgSendResponse {})
}

/// `if !coins.IsValid() || !coins.IsAllPositive()` on the coins as Go
/// decoded them: a nil amount `Validate` reaches panics (`Sign` of a nil
/// `big.Int`), the error carries `Coins.String()` of the raw coins.
pub(crate) fn valid_raw_coins(
    coins: &[celestia_proto::cosmos::base::v1beta1::Coin],
) -> Result<Coins> {
    if !sdk::coins::raw_coins_is_valid(coins)? || coins.is_empty() {
        return Err(errs::invalid_coins("").wrap(sdk::coins::raw_coins_string(coins)));
    }
    let c = Coins::from_proto(coins)?;
    if !all_positive(&c) {
        return Err(errs::invalid_coins("").wrap(sdk::coins::raw_coins_string(coins)));
    }
    Ok(c)
}

fn validate_input(i: &Input) -> Result<Coins> {
    sdk::address::acc_from_bech32_go(&i.address)
        .map_err(|e| errs::invalid_address(format!("invalid input address: {e}")))?;
    valid_raw_coins(&i.coins)
}

fn validate_output(o: &Output) -> Result<Coins> {
    sdk::address::acc_from_bech32_go(&o.address)
        .map_err(|e| errs::invalid_address(format!("invalid output address: {e}")))?;
    valid_raw_coins(&o.coins)
}

/// `types.ValidateInputOutputs`.
pub fn validate_input_outputs(input: &Input, outputs: &[Output]) -> Result<()> {
    let total_in = validate_input(input)?;
    let mut total_out = Coins::new();
    for o in outputs {
        total_out = total_out.add(&validate_output(o)?)?;
    }
    if total_in != total_out {
        return Err(errors::input_output_mismatch());
    }
    Ok(())
}

/// `InputOutputCoins`.
pub fn input_output_coins(ctx: &mut Context<'_>, input: &Input, outputs: &[Output]) -> Result<()> {
    validate_input_outputs(input, outputs)?;
    send_validated(ctx, input, outputs)
}

/// Validation and send flags precede all keeper mutations. The SDK
/// determines whether recipient accounts are created before the debit.
fn send_validated(ctx: &mut Context<'_>, input: &Input, outputs: &[Output]) -> Result<()> {
    use cosmos_sdk_coins::bank::{MultiSendStep, RecipientText, multi_send};
    use sdk::version::SdkVersion;

    let sender = x_auth::parse_bech32(&input.address)?;
    let sdk = ctx.sdk_version();
    multi_send(sdk, outputs, |step| {
        match step {
            MultiSendStep::BeforeSend(_) => {
                // This adapter only supports the Celestia and upstream keepers.
                return Err(errs::logic("Osmosis bank hooks unavailable"));
            }
            MultiSendStep::Debit => {
                sub_unlocked_coins(ctx, &sender, &Coins::from_proto(&input.coins)?)?;
            }
            MultiSendStep::Message => {
                ctx.events
                    .emit(event("message", [("sender", input.address.clone())]));
            }
            MultiSendStep::Restrict(out) => {
                if matches!(sdk, SdkVersion::Celestia(_)) && sdk::frozen::active(ctx) {
                    sdk::frozen::check_send(ctx, &sender, &x_auth::parse_bech32(&out.address)?)?;
                }
            }
            MultiSendStep::EnsureAccount(out) => {
                let addr = x_auth::parse_bech32(&out.address)?;
                crate::ensure_account(ctx, &addr)?;
            }
            MultiSendStep::Transfer(out, spelling) => {
                let addr = x_auth::parse_bech32(&out.address)?;
                let coins = Coins::from_proto(&out.coins)?;
                add_coins(ctx, &addr, &coins)?;
                let recipient = match spelling {
                    RecipientText::Original => out.address.clone(),
                    RecipientText::Canonical => x_auth::bech32(&addr)?,
                };
                ctx.events.emit(event(
                    "transfer",
                    [
                        ("recipient", recipient),
                        ("sender", input.address.clone()),
                        ("amount", coins.to_string()),
                    ],
                ));
            }
        }
        Ok(())
    })
}

/// `MsgMultiSend`.
pub fn handle_multi_send(
    ctx: &mut Context<'_>,
    msg: &MsgMultiSend,
) -> Result<MsgMultiSendResponse> {
    if msg.inputs.is_empty() {
        return Err(errors::no_inputs());
    }
    if msg.inputs.len() != 1 {
        return Err(errors::multiple_senders());
    }
    if msg.outputs.is_empty() {
        return Err(errors::no_outputs());
    }
    validate_input_outputs(&msg.inputs[0], &msg.outputs)?;
    for i in &msg.inputs {
        is_send_enabled_coins(ctx, &Coins::from_proto(&i.coins)?)?;
    }
    for o in &msg.outputs {
        let a = x_auth::parse_bech32(&o.address)?;
        if is_blocked(&a) {
            return Err(errs::unauthorized(format!(
                "{} is not allowed to receive funds",
                o.address
            )));
        }
    }
    send_validated(ctx, &msg.inputs[0], &msg.outputs)?;
    Ok(MsgMultiSendResponse {})
}

/// Keeps `SdkError` in the public signature set used by the router.
pub type HandlerResult<T> = core::result::Result<T, SdkError>;

/// `govtypes.ErrInvalidSigner` (codespace `gov`, code 13).
fn gov_invalid_signer() -> SdkError {
    SdkError::new(
        "gov",
        13,
        "expected gov account as only signer for proposal message",
    )
}

fn check_authority(authority: &str) -> Result<()> {
    let gov = x_auth::bech32(&x_auth::module_address("gov"))?;
    if gov != authority {
        return Err(gov_invalid_signer().wrap(format!(
            "invalid authority; expected {gov}, got {authority}"
        )));
    }
    Ok(())
}

/// `msgServer.UpdateParams`.
pub fn handle_update_params(
    ctx: &mut Context<'_>,
    msg: &celestia_proto::cosmos::bank::v1beta1::MsgUpdateParams,
) -> Result<celestia_proto::cosmos::bank::v1beta1::MsgUpdateParamsResponse> {
    check_authority(&msg.authority)?;
    let params = msg.params.clone().unwrap_or_default();
    #[expect(
        deprecated,
        reason = "Go rejects a set send_enabled field, so the deprecated field must be read"
    )]
    if !params.send_enabled.is_empty() {
        return Err(sdk::address::undefined(
            "use of send_enabled in params is no longer supported",
        ));
    }
    crate::set_params(ctx, params)?;
    Ok(celestia_proto::cosmos::bank::v1beta1::MsgUpdateParamsResponse {})
}

/// `msgServer.SetSendEnabled` (errors quote denoms with Go's `%q`).
pub fn handle_set_send_enabled(
    ctx: &mut Context<'_>,
    msg: &celestia_proto::cosmos::bank::v1beta1::MsgSetSendEnabled,
) -> Result<celestia_proto::cosmos::bank::v1beta1::MsgSetSendEnabledResponse> {
    check_authority(&msg.authority)?;
    let mut seen = std::collections::BTreeSet::new();
    for se in &msg.send_enabled {
        if !seen.insert(se.denom.as_str()) {
            return Err(errs::invalid_request(format!(
                "duplicate denom entries found for {}",
                gostr::quote(&se.denom)
            )));
        }
        if !sdk::coins::is_valid_denom(&se.denom) {
            return Err(errs::invalid_request(format!(
                "invalid SendEnabled denom {}: invalid denom: {}",
                gostr::quote(&se.denom),
                se.denom
            )));
        }
    }
    for denom in &msg.use_default_for {
        if !sdk::coins::is_valid_denom(denom) {
            return Err(errs::invalid_request(format!(
                "invalid UseDefaultFor denom {}: invalid denom: {denom}",
                gostr::quote(denom)
            )));
        }
    }
    for se in &msg.send_enabled {
        crate::set_send_enabled(ctx, &se.denom, se.enabled)?;
    }
    for denom in &msg.use_default_for {
        ctx.delete(STORE_KEY, &crate::denom_key(crate::SEND_ENABLED, denom))?;
    }
    Ok(celestia_proto::cosmos::bank::v1beta1::MsgSetSendEnabledResponse {})
}

#[cfg(test)]
mod tests {
    use celestia_proto::cosmos::base::v1beta1::Coin as PbCoin;

    use super::*;

    /// The Celestia keeper spends once, emits the sender and keeps
    /// both transfer events when two outputs name the same account.
    #[test]
    fn multisend_keeps_debit_first_and_canonical_recipient_text() -> Result<()> {
        use sdk::coins::Coin;
        use sdk::{ExecMode, Header, Kind, MultiStore};

        let mut stores = MultiStore::new();
        stores.mount(STORE_KEY, Kind::Iavl)?;
        stores.mount(x_auth::STORE_KEY, Kind::Iavl)?;
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let from = [1; 20];
        let to = [2; 20];
        let address = x_auth::bech32(&to)?;
        let input = Input {
            address: x_auth::bech32(&from)?,
            coins: vec![Coin::new("utia", 4).to_proto()],
        };
        let output = Output {
            address: address.to_ascii_uppercase(),
            coins: vec![Coin::new("utia", 2).to_proto()],
        };
        crate::set_balance(ctx, &from, &Coin::new("utia", 4))?;
        ctx.events.take();
        input_output_coins(ctx, &input, &[output.clone(), output])?;
        let events = ctx.events.take();
        let kinds: Vec<_> = events.iter().map(|event| event.r#type.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "coin_spent",
                "message",
                "coin_received",
                "transfer",
                "coin_received",
                "transfer"
            ]
        );
        for index in [3, 5] {
            assert_eq!(events[index].attributes[0].value, address);
        }
        assert!(x_auth::has_account(ctx, &to)?);
        assert_eq!(crate::get_balance(ctx, &to, "utia")?, Coin::new("utia", 4));
        Ok(())
    }

    /// cosmos-sdk v0.46 and v0.50 register `ErrSendDisabled` as `send
    /// transactions are disabled`; a passed proposal's bank send stores the
    /// wrapped text as `failed_reason` (#898).
    #[test]
    fn send_disabled_uses_go_s_registered_text() {
        assert_eq!(
            errors::send_disabled("utia").log,
            "utia transfers are currently disabled: send transactions are disabled"
        );
    }

    #[test]
    fn output_sum_overflow_panics_like_go() {
        // `totalOut.Add(out.Coins...)` past 256 bits: math.Int.Add panics.
        let addr = x_auth::bech32(&[1; 20]).unwrap();
        let coin = |a: &str| {
            vec![PbCoin {
                denom: "utia".into(),
                amount: a.into(),
            }]
        };
        let max = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
        let input = Input {
            address: addr.clone(),
            coins: coin("2000"),
        };
        let outputs = vec![
            Output {
                address: addr.clone(),
                coins: coin(max),
            },
            Output {
                address: addr,
                coins: coin("1000"),
            },
        ];
        let e = validate_input_outputs(&input, &outputs).unwrap_err();
        assert!(e.is_panic(), "{e:?}");
    }
}
