//! cosmos-sdk v0.46 `x/crisis` `MsgVerifyInvariant` of celestia-app v1 to
//! v3 (`types/msgs.go` `ValidateBasic`, `keeper/msg_server.go`
//! `VerifyInvariant`) and the invariants the module manager registers
//! (bank, distribution, gov and staking `keeper/invariants.go`).
//!
//! The constant fee moves to the fee collector, then the named invariant
//! runs in a cache context. That context keeps the transaction's gas
//! meter (v0.46 `CacheContext`), so every read and write an invariant
//! makes costs gas, and its writes and events are dropped. A broken
//! invariant `panic`s in the message server; `runTx` recovers it, so the
//! transaction fails with a recovered panic and the chain goes on.

use celestia_proto::Any;
use celestia_proto::cosmos::base::v1beta1::Coin as PbCoin;
use celestia_proto::cosmos::crisis::v1beta1::{MsgVerifyInvariant, MsgVerifyInvariantResponse};
use math::{Int, LegacyDec};
use prost::{Message, Name};
use sdk::coins::{Coin, Coins};
use sdk::dec_coins::DecCoins;
use sdk::error::sdk as errs;
use sdk::{Context, Result, SdkError};
use x_staking::types::{BondStatus, Delegation, UnbondingDelegation, Validator};

use std::fmt::Write as _;

use super::msgs;

/// The invariant routes the module manager registers (bank,
/// distribution, gov and staking `RegisterInvariants`).
const ROUTES: &[&str] = &[
    "bank/nonnegative-outstanding",
    "bank/total-supply",
    "distribution/nonnegative-outstanding",
    "distribution/can-withdraw",
    "distribution/reference-count",
    "distribution/module-account",
    "gov/module-account",
    "staking/module-accounts",
    "staking/nonnegative-power",
    "staking/positive-delegation",
    "staking/delegator-shares",
];

/// x/bank store prefixes (`types/key.go`).
const BANK_SUPPLY: u8 = 0x00;
const BANK_BALANCES: u8 = 0x02;
/// x/distribution store prefixes (`types/keys.go`).
const DISTR_OUTSTANDING: u8 = 0x02;
const DISTR_HISTORICAL: u8 = 0x05;
const DISTR_SLASH_EVENT: u8 = 0x08;
/// x/gov `DepositsKeyPrefix`.
const GOV_DEPOSITS: u8 = 0x10;

fn decode(msg: &Any) -> Result<MsgVerifyInvariant> {
    MsgVerifyInvariant::decode(msg.value.as_slice()).map_err(|e| errs::tx_decode(e.to_string()))
}

/// `MsgVerifyInvariant.ValidateBasic`.
fn validate(m: &MsgVerifyInvariant) -> Result<()> {
    msgs::acc_address(&m.sender, "sender").map(|_| ())
}

/// `Keeper.VerifyInvariant` (v0.46).
fn verify_invariant(
    ctx: &mut Context<'_>,
    m: &MsgVerifyInvariant,
) -> Result<MsgVerifyInvariantResponse> {
    let (denom, amount) = x_params::v046::get_coin(ctx, "crisis", "ConstantFee")?;
    // `sdk.NewCoins` drops a zero coin.
    let fee = Coins::from_proto(&[PbCoin { denom, amount }])?;
    let sender = sdk::address::acc_from_bech32_go(&m.sender).map_err(sdk::error::internal)?;
    x_bank::send_from_account_to_module(ctx, &sender, x_auth::FEE_COLLECTOR, &fee)?;
    let route = format!("{}/{}", m.invariant_module_name, m.invariant_route);
    if !ROUTES.contains(&route.as_str()) {
        // `ErrUnknownInvariant` (crisis code 3).
        return Err(SdkError::new("crisis", 3, "unknown invariant"));
    }
    // `ctx.CacheContext()`: the same gas meter, a new event manager.
    let cp = ctx.branch();
    let outer = std::mem::take(&mut ctx.events);
    let res = run(ctx, &route);
    ctx.events = outer;
    ctx.discard(cp);
    if let Some(msg) = res? {
        // `panic(res)`: recovered by `runTx`.
        return Err(sdk::error::go_panic(msg));
    }
    ctx.events.emit(sdk::event::event(
        "invariant",
        [("route", m.invariant_route.clone())],
    ));
    ctx.events.emit(sdk::event::event(
        "message",
        [
            ("module", "crisis".to_owned()),
            ("sender", m.sender.clone()),
        ],
    ));
    Ok(MsgVerifyInvariantResponse {})
}

/// Runs the invariant of `route`: `Some(message)` when it is broken.
fn run(ctx: &mut Context<'_>, route: &str) -> Result<Option<String>> {
    match route {
        "bank/nonnegative-outstanding" => bank_nonnegative_balances(ctx),
        "bank/total-supply" => bank_total_supply(ctx),
        "distribution/nonnegative-outstanding" => distr_nonnegative_outstanding(ctx),
        "distribution/can-withdraw" => distr_can_withdraw(ctx),
        "distribution/reference-count" => distr_reference_count(ctx),
        "distribution/module-account" => distr_module_account(ctx),
        "gov/module-account" => gov_module_account(ctx),
        "staking/module-accounts" => staking_module_accounts(ctx),
        "staking/nonnegative-power" => staking_nonnegative_power(ctx),
        "staking/positive-delegation" => staking_positive_delegations(ctx),
        "staking/delegator-shares" => staking_delegator_shares(ctx),
        _ => Err(errs::logic(format!("unregistered invariant {route}"))),
    }
}

/// `sdk.FormatInvariant`.
fn format_invariant(module: &str, name: &str, msg: &str) -> String {
    format!("{module}: {name} invariant\n{msg}\n")
}

/// `broken` as an invariant result.
fn verdict(broken: bool, f: impl FnOnce() -> String) -> Option<String> {
    broken.then(f)
}

/// `UnmarshalBalanceCompat`: the `math.Int` text, else a legacy `Coin`;
/// a failure is the `Int` error, which `IterateAllBalances` panics with.
fn balance_compat(v: &[u8], denom: String) -> Result<Coin> {
    match Int::unmarshal(v) {
        Ok(amount) => Ok(Coin::with_amount(denom, amount)),
        Err(e) => match PbCoin::decode(v) {
            Ok(c) => {
                let amount = Int::unmarshal(c.amount.as_bytes())
                    .map_err(|e| sdk::error::go_panic(e.to_string()))?;
                Ok(Coin::with_amount(c.denom, amount))
            }
            Err(_) => Err(sdk::error::go_panic(e.to_string())),
        },
    }
}

/// `IterateAllBalances`, calling `f` with each address and balance.
fn iterate_all_balances(
    ctx: &mut Context<'_>,
    mut f: impl FnMut(&[u8], Coin) -> Result<()>,
) -> Result<()> {
    let mut it = ctx.prefix_iter(x_bank::STORE_KEY, &[BANK_BALANCES])?;
    while let Some((k, v)) = it.next(ctx)? {
        // `AddressAndDenomFromBalancesStore` (a bad key panics).
        let key = &k[1..];
        let bound = key.first().map(|b| usize::from(*b));
        let Some(bound) = bound.filter(|b| key.len() > *b) else {
            return Err(sdk::error::go_panic("invalid key"));
        };
        let addr = &key[1..=bound];
        let denom = gostr::from_go_bytes(&key[bound + 1..]).into_owned();
        f(addr, balance_compat(&v, denom)?)?;
    }
    Ok(())
}

/// `Coins.IsEqual` (v0.46): equal lengths with a denom mismatch panic.
fn coins_equal(a: &Coins, b: &Coins) -> Result<bool> {
    if a.0.len() != b.0.len() {
        return Ok(false);
    }
    for (x, y) in a.iter().zip(b.iter()) {
        if x.denom != y.denom {
            return Err(sdk::error::go_panic(format!(
                "invalid coin denominations; {}, {}",
                x.denom, y.denom
            )));
        }
        if x.amount != y.amount {
            return Ok(false);
        }
    }
    Ok(true)
}

/// bank `NonnegativeBalanceInvariant`.
fn bank_nonnegative_balances(ctx: &mut Context<'_>) -> Result<Option<String>> {
    let (mut count, mut msg) = (0u64, String::new());
    iterate_all_balances(ctx, |addr, balance| {
        if balance.amount.is_negative() {
            count += 1;
            let _ = writeln!(
                msg,
                "\t{} has a negative balance of {balance}",
                x_auth::bech32(addr)?
            );
        }
        Ok(())
    })?;
    Ok(verdict(count != 0, || {
        format_invariant(
            "bank",
            "nonnegative-outstanding",
            &format!("amount of negative balances found {count}\n{msg}"),
        )
    }))
}

/// bank `TotalSupply`.
fn bank_total_supply(ctx: &mut Context<'_>) -> Result<Option<String>> {
    // `GetPaginatedTotalSupply` with `query.MaxLimit`: every supply entry.
    let mut supply = Coins::new();
    let mut it = ctx.prefix_iter(x_bank::STORE_KEY, &[BANK_SUPPLY])?;
    while let Some((k, v)) = it.next(ctx)? {
        let Ok(amount) = Int::unmarshal(&v) else {
            // The query error: not broken.
            return Ok(None);
        };
        let denom = gostr::from_go_bytes(&k[1..]).into_owned();
        // `sdk.NewCoin` panics on an invalid coin.
        if !sdk::coins::is_valid_denom(&denom) {
            return Err(sdk::error::go_panic(format!("invalid denom: {denom}")));
        }
        if amount.is_negative() {
            return Err(sdk::error::go_panic(format!(
                "negative coin amount: {amount}"
            )));
        }
        supply = supply.add(&Coins(vec![Coin::with_amount(denom, amount)]))?;
    }
    let mut expected = Coins::new();
    iterate_all_balances(ctx, |_, balance| {
        expected = expected.add(&Coins(vec![balance]))?;
        Ok(())
    })?;
    let broken = !coins_equal(&expected, &supply)?;
    Ok(verdict(broken, || {
        format_invariant(
            "bank",
            "total supply",
            &format!("\tsum of accounts coins: {expected}\n\tsupply.Total:          {supply}\n"),
        )
    }))
}

/// `IterateValidatorOutstandingRewards`, calling `f` with each validator
/// and its rewards.
fn iterate_outstanding(
    ctx: &mut Context<'_>,
    mut f: impl FnMut(&[u8], DecCoins) -> Result<()>,
) -> Result<()> {
    use celestia_proto::cosmos::distribution::v1beta1::ValidatorOutstandingRewards;
    let mut it = ctx.prefix_iter(x_distribution::STORE_KEY, &[DISTR_OUTSTANDING])?;
    while let Some((k, v)) = it.next(ctx)? {
        let r = ValidatorOutstandingRewards::decode(v.as_slice())
            .map_err(|e| sdk::error::go_panic(e.to_string()))?;
        // `GetValidatorOutstandingRewardsAddress`: the length-prefixed key.
        let addr = k.get(2..).unwrap_or_default();
        f(addr, DecCoins::from_proto(&r.rewards)?)?;
    }
    Ok(())
}

/// distribution `NonNegativeOutstandingInvariant`.
fn distr_nonnegative_outstanding(ctx: &mut Context<'_>) -> Result<Option<String>> {
    let (mut count, mut msg) = (0u64, String::new());
    iterate_outstanding(ctx, |addr, rewards| {
        if rewards.is_any_negative() {
            count += 1;
            let _ = writeln!(
                msg,
                "\t{} has negative outstanding coins: {rewards}",
                x_staking::addr::val_to_string(addr)?
            );
        }
        Ok(())
    })?;
    Ok(verdict(count != 0, || {
        format_invariant(
            "distribution",
            "nonnegative outstanding",
            &format!("found {count} validators with negative outstanding rewards\n{msg}"),
        )
    }))
}

/// `GetAllSDKDelegations` / `GetAllDelegations`.
fn all_delegations(ctx: &mut Context<'_>) -> Result<Vec<Delegation>> {
    x_staking::store::get_all_delegations(ctx)
}

/// An error a Go keeper call returns (`_, _ =` ignores it), as opposed to
/// a panic or running out of gas, which unwind past every caller.
fn returned_error(e: &SdkError) -> bool {
    !(e.is_panic() || (e.codespace == "sdk" && e.code == 11))
}

/// distribution `CanWithdrawInvariant` (in its own cache context, which
/// the one of `VerifyInvariant` already gives).
fn distr_can_withdraw(ctx: &mut Context<'_>) -> Result<Option<String>> {
    // validator -> delegators, in delegation (key) order.
    let mut by_val: std::collections::BTreeMap<String, Vec<Vec<u8>>> =
        std::collections::BTreeMap::new();
    for d in all_delegations(ctx)? {
        let del = x_auth::parse_bech32(&d.delegator_address).map_err(|e| go_panic_of(&e))?;
        by_val.entry(d.validator_address).or_default().push(del);
    }
    let mut remaining = DecCoins::new();
    let mut it = ctx.prefix_iter(x_staking::STORE_KEY, &[x_staking::keys::VALIDATORS])?;
    while let Some((_, v)) = it.next(ctx)? {
        let val = Validator::decode(&v)?;
        let op = val.operator()?;
        if let Err(e) = x_distribution::keeper::withdraw_validator_commission(ctx, &op)
            && !returned_error(&e)
        {
            return Err(e);
        }
        for del in by_val.get(&val.operator_address).into_iter().flatten() {
            // `panic(err)`.
            if let Err(e) = withdraw_delegation_rewards(ctx, del, &op) {
                return Err(if returned_error(&e) {
                    go_panic_of(&e)
                } else {
                    e
                });
            }
        }
        remaining = x_distribution::store::get_outstanding(ctx, &op)?;
        if first_negative(&remaining) {
            break;
        }
    }
    Ok(verdict(first_negative(&remaining), || {
        format_invariant(
            "distribution",
            "can withdraw",
            &format!("remaining coins: {remaining}\n"),
        )
    }))
}

/// distribution `Keeper.WithdrawDelegationRewards` (v0.46).
fn withdraw_delegation_rewards(ctx: &mut Context<'_>, del: &[u8], val: &[u8]) -> Result<()> {
    let v = x_staking::store::get_validator(ctx, val)?
        .ok_or_else(x_distribution::errors::no_validator_dist_info)?;
    let d = x_staking::store::get_delegation(ctx, del, val)?
        .ok_or_else(x_distribution::errors::empty_delegation_dist_info)?;
    x_distribution::keeper::withdraw_delegation_rewards(ctx, &v, &d, true)?;
    x_distribution::keeper::initialize_delegation(ctx, val, del)
}

/// `len(remaining) > 0 && remaining[0].Amount.IsNegative()`.
fn first_negative(c: &DecCoins) -> bool {
    c.0.first().is_some_and(|c| c.amount.is_negative())
}

/// A returned error as Go's `panic(err)` recovers it.
fn go_panic_of(e: &SdkError) -> SdkError {
    sdk::error::go_panic(e.log.clone())
}

/// distribution `ReferenceCountInvariant`.
fn distr_reference_count(ctx: &mut Context<'_>) -> Result<Option<String>> {
    use celestia_proto::cosmos::distribution::v1beta1::ValidatorHistoricalRewards;
    let mut vals = 0u64;
    let mut it = ctx.prefix_iter(x_staking::STORE_KEY, &[x_staking::keys::VALIDATORS])?;
    while let Some((_, v)) = it.next(ctx)? {
        Validator::decode(&v)?;
        vals += 1;
    }
    let dels = all_delegations(ctx)?.len() as u64;
    let mut slashes = 0u64;
    let mut it = ctx.prefix_iter(x_distribution::STORE_KEY, &[DISTR_SLASH_EVENT])?;
    while it.next(ctx)?.is_some() {
        slashes += 1;
    }
    // `GetValidatorHistoricalReferenceCount`.
    let mut count = 0u64;
    let mut it = ctx.prefix_iter(x_distribution::STORE_KEY, &[DISTR_HISTORICAL])?;
    while let Some((_, v)) = it.next(ctx)? {
        let h = ValidatorHistoricalRewards::decode(v.as_slice())
            .map_err(|e| sdk::error::go_panic(e.to_string()))?;
        count = count.wrapping_add(u64::from(h.reference_count));
    }
    let expected = vals.wrapping_add(dels).wrapping_add(slashes);
    Ok(verdict(count != expected, || {
        format_invariant(
            "distribution",
            "reference count",
            &format!(
                "expected historical reference count: {expected} = {vals} validators + {dels} delegations + {slashes} slashes\n\
                 total validator historical reference count: {count}\n"
            ),
        )
    }))
}

/// distribution `ModuleAccountInvariant`.
fn distr_module_account(ctx: &mut Context<'_>) -> Result<Option<String>> {
    let mut expected = DecCoins::new();
    iterate_outstanding(ctx, |_, rewards| {
        expected = expected.add(&rewards)?;
        Ok(())
    })?;
    let pool = x_distribution::store::get_fee_pool(ctx)?;
    let (expected_int, _) = expected.add(&pool)?.truncate_decimal()?;
    let addr = x_bank::module_account_addr(ctx, x_distribution::MODULE_NAME)?;
    let balances = x_bank::get_all_balances(ctx, &addr)?;
    let broken = !coins_equal(&balances, &expected_int)?;
    Ok(verdict(broken, || {
        format_invariant(
            "distribution",
            "ModuleAccount coins",
            &format!(
                "\texpected ModuleAccount coins:     {expected_int}\n\
                 \tdistribution ModuleAccount coins: {balances}\n"
            ),
        )
    }))
}

/// gov `ModuleAccountInvariant`.
fn gov_module_account(ctx: &mut Context<'_>) -> Result<Option<String>> {
    use celestia_proto::cosmos::gov::v1::Deposit;
    let mut expected = Coins::new();
    let mut it = ctx.prefix_iter(x_gov::STORE_KEY, &[GOV_DEPOSITS])?;
    while let Some((_, v)) = it.next(ctx)? {
        let d = Deposit::decode(v.as_slice()).map_err(|e| sdk::error::go_panic(e.to_string()))?;
        expected = expected.add(&Coins::from_proto(&d.amount)?)?;
    }
    let addr = x_bank::module_account_addr(ctx, x_gov::MODULE_NAME)?;
    let balances = x_bank::get_all_balances(ctx, &addr)?;
    // `IsAllGTE`.
    let broken = !expected.is_empty()
        && (balances.is_empty()
            || expected
                .iter()
                .any(|c| c.amount > balances.amount_of(&c.denom)));
    Ok(verdict(broken, || {
        format_invariant(
            "gov",
            "deposits",
            &format!(
                "\tgov ModuleAccount coins: {balances}\n\tsum of deposit amounts:  {expected}\n"
            ),
        )
    }))
}

/// staking `ModuleAccountInvariants`.
fn staking_module_accounts(ctx: &mut Context<'_>) -> Result<Option<String>> {
    let add = |a: &Int, b: &Int| {
        a.checked_add(b)
            .map_err(|e| sdk::error::go_panic(e.to_string()))
    };
    let bonded_pool = x_bank::module_account_addr(ctx, x_staking::BONDED_POOL)?;
    let not_bonded_pool = x_bank::module_account_addr(ctx, x_staking::NOT_BONDED_POOL)?;
    let denom = x_staking::store::bond_denom(ctx)?;
    let (mut bonded, mut not_bonded) = (Int::zero(), Int::zero());
    let mut it = ctx.prefix_iter(x_staking::STORE_KEY, &[x_staking::keys::VALIDATORS])?;
    while let Some((_, v)) = it.next(ctx)? {
        let val = Validator::decode(&v)?;
        match val.status {
            BondStatus::Bonded => bonded = add(&bonded, &val.tokens)?,
            BondStatus::Unbonding | BondStatus::Unbonded => {
                not_bonded = add(&not_bonded, &val.tokens)?;
            }
            BondStatus::Unspecified => {
                return Err(sdk::error::go_panic("invalid validator status"));
            }
        }
    }
    let mut it = ctx.prefix_iter(
        x_staking::STORE_KEY,
        &[x_staking::keys::UNBONDING_DELEGATION],
    )?;
    while let Some((_, v)) = it.next(ctx)? {
        for e in UnbondingDelegation::decode(&v)?.entries {
            not_bonded = add(&not_bonded, &e.balance)?;
        }
    }
    let pool_bonded = x_bank::get_balance(ctx, &bonded_pool, &denom)?;
    let pool_not_bonded = x_bank::get_balance(ctx, &not_bonded_pool, &denom)?;
    let broken = pool_bonded.amount != bonded || pool_not_bonded.amount != not_bonded;
    // Go formats the message (and adds the totals) whether or not it is broken.
    let pools = add(&pool_bonded.amount, &pool_not_bonded.amount)?;
    let sum = add(&bonded, &not_bonded)?;
    if !broken {
        return Ok(None);
    }
    Ok(Some(format_invariant(
        "staking",
        "bonded and not bonded module account coins",
        &format!(
            "\tPool's bonded tokens: {pool_bonded}\n\
             \tsum of bonded tokens: {bonded}\n\
             not bonded token invariance:\n\
             \tPool's not bonded tokens: {pool_not_bonded}\n\
             \tsum of not bonded tokens: {not_bonded}\n\
             module accounts total (bonded + not bonded):\n\
             \tModule Accounts' tokens: {}\n\
             \tsum tokens:              {sum}\n",
            Coin::with_amount(denom.clone(), pools)
        ),
    )))
}

/// Go `%v` of a byte slice.
fn go_bytes(b: &[u8]) -> String {
    let items: Vec<String> = b.iter().map(u8::to_string).collect();
    format!("[{}]", items.join(" "))
}

/// staking `NonNegativePowerInvariant`.
fn staking_nonnegative_power(ctx: &mut Context<'_>) -> Result<Option<String>> {
    let (mut broken, mut msg) = (false, String::new());
    let prefix = [x_staking::keys::VALIDATORS_BY_POWER_INDEX];
    let end = [x_staking::keys::VALIDATORS_BY_POWER_INDEX + 1];
    let mut it = ctx.reverse_iterator(x_staking::STORE_KEY, Some(&prefix), Some(&end))?;
    while let Some((k, op)) = it.next(ctx)? {
        let Some(val) = x_staking::store::get_validator(ctx, &op)? else {
            return Err(sdk::error::go_panic(format!(
                "validator record not found for address: {}\n",
                hex::encode_upper(&op)
            )));
        };
        // `GetValidatorsByPowerIndexKey` with `sdk.DefaultPowerReduction`.
        let power_key =
            x_staking::keys::power_index(val.potential_consensus_power()?, &val.operator()?);
        if k != power_key {
            broken = true;
            let _ = write!(
                msg,
                "power store invariance:\n\tvalidator.Power: {}\n\tkey should be: {}\n\tkey in store: {}\n",
                val.consensus_power()?,
                go_bytes(&power_key),
                go_bytes(&k)
            );
        }
        if val.tokens.is_negative() {
            // `%v` of the validator (its YAML `String`) is not ported.
            return Err(super::not_ported(errs::unknown_request(
                "the cosmos-sdk v0.46 nonnegative-power message of a validator with negative tokens",
            )));
        }
    }
    Ok(verdict(broken, || {
        format_invariant(
            "staking",
            "nonnegative power",
            &format!("found invalid validator powers\n{msg}"),
        )
    }))
}

/// staking `PositiveDelegationInvariant`.
fn staking_positive_delegations(ctx: &mut Context<'_>) -> Result<Option<String>> {
    for d in all_delegations(ctx)? {
        if d.shares.is_negative() || d.shares.is_zero() {
            // `%+v` of the delegation (its YAML `String`) is not ported.
            return Err(super::not_ported(errs::unknown_request(
                "the cosmos-sdk v0.46 positive-delegation message of a delegation without positive shares",
            )));
        }
    }
    Ok(None)
}

/// staking `DelegatorSharesInvariant`.
fn staking_delegator_shares(ctx: &mut Context<'_>) -> Result<Option<String>> {
    let validators = x_staking::store::get_all_validators(ctx)?;
    let mut shares: std::collections::BTreeMap<String, LegacyDec> = validators
        .iter()
        .map(|v| (v.operator_address.clone(), LegacyDec::zero()))
        .collect();
    for d in all_delegations(ctx)? {
        let s = shares
            .entry(d.validator_address.clone())
            .or_insert_with(LegacyDec::zero);
        *s = s
            .checked_add(&d.shares)
            .map_err(|e| sdk::error::go_panic(e.to_string()))?;
    }
    let (mut broken, mut msg) = (false, String::new());
    for v in &validators {
        let calculated = &shares[&v.operator_address];
        if *calculated != v.delegator_shares {
            broken = true;
            let _ = write!(
                msg,
                "broken delegator shares invariance:\n\tvalidator.DelegatorShares: {}\n\tsum of Delegator.Shares: {calculated}\n",
                v.delegator_shares
            );
        }
    }
    Ok(verdict(broken, || {
        format_invariant("staking", "delegator shares", &msg)
    }))
}

/// `ValidateBasic`; `None` for any other message.
#[must_use]
pub fn validate_basic(msg: &Any) -> Option<Result<()>> {
    (msg.type_url == MsgVerifyInvariant::type_url()).then(|| decode(msg).and_then(|m| validate(&m)))
}

/// Executes `MsgVerifyInvariant`; `None` for any other message.
pub fn route(ctx: &mut Context<'_>, msg: &Any) -> Option<Result<Any>> {
    (msg.type_url == MsgVerifyInvariant::type_url()).then(|| {
        let m = decode(msg)?;
        verify_invariant(ctx, &m).map(|r| Any::pack(&r))
    })
}
