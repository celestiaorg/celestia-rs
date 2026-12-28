//! `x/bank` (celestiaorg/cosmos-sdk v0.52.12).
//!
//! Store layout (collections):
//! - `0x00 || denom` supply (`math.Int` decimal string),
//! - `0x01 || denom` denom metadata,
//! - `0x02 || len(addr) addr || denom` balances (`math.Int` decimal string),
//! - `0x03 || denom 0x00 || len(addr) addr` reverse index (empty value),
//! - `0x04 || denom` send-enabled (`BoolValue`),
//! - `0x05` params.

pub mod msgs;
pub mod vesting_msgs;

use celestia_proto::cosmos::bank::v1beta1::{GenesisState, Metadata, Params};
use cosmos_sdk_store::bank::{self, BALANCES, DENOM_METADATA, PARAMS, SEND_ENABLED, SUPPLY, Write};
use prost::Message;
use sdk::coins::{Amount, Coin, Coins, math_err};
use sdk::error::sdk as errs;
use sdk::event::event;
use sdk::{Context, Result};
use x_auth::{Account, Address};

/// Store key.
pub const STORE_KEY: &str = "bank";
/// Module name.
pub const MODULE_NAME: &str = "bank";
/// Consensus version.
pub const CONSENSUS_VERSION: u64 = 4;

/// Store key for the balance of an address in a denomination.
#[must_use]
pub fn balance_key(addr: &[u8], denom: &str) -> Vec<u8> {
    bank::balance_key(
        &sdk::codec::length_prefixed(addr),
        &gostr::to_go_bytes(denom),
    )
}

fn denom_key(prefix: u8, denom: &str) -> Vec<u8> {
    bank::denom_key(prefix, &gostr::to_go_bytes(denom))
}

fn parse_int(b: &[u8]) -> Result<Amount> {
    let s = std::str::from_utf8(b).map_err(|e| errs::logic(e.to_string()))?;
    Amount::parse(s).map_err(math_err)
}

/// `BalanceValueCodec`: a balance is its amount, or a whole `Coin` if it was
/// last written before cosmos-sdk v0.46.
fn parse_balance(b: &[u8]) -> Result<Amount> {
    use cosmos_sdk_coins::bank::{BalanceCodec, BalanceError};

    BalanceCodec::Compatible
        .decode(b)
        .map_err(|error| match error {
            BalanceError::Amount(error) => math_err(error),
            other => errs::logic(other.to_string()),
        })
}

/// Params.
pub fn get_params(ctx: &mut Context<'_>) -> Result<Params> {
    // cosmos-sdk v0.46 (app versions 1 to 3) keeps the params in the
    // x/params subspace `bank`, which only its InitGenesis writes.
    if ctx.is_sdk_v046() {
        #[expect(
            deprecated,
            reason = "v0.46 params still carry the deprecated send_enabled list"
        )]
        return Ok(Params {
            send_enabled: x_params::v046::get_send_enabled(ctx, "bank", "SendEnabled")?
                .into_iter()
                .map(|e| celestia_proto::cosmos::bank::v1beta1::SendEnabled {
                    denom: e.denom,
                    enabled: e.enabled,
                })
                .collect(),
            default_send_enabled: x_params::v046::get_bool(ctx, "bank", "DefaultSendEnabled")?,
        });
    }
    ctx.get(STORE_KEY, PARAMS)?
        .map(|b| Params::decode(b.as_slice()).map_err(|e| errs::unpack_any(e.to_string())))
        .transpose()
        .map(Option::unwrap_or_default)
}

/// Sets params. Like Go's `SetParams`, the deprecated `send_enabled` list is
/// moved into the dedicated send-enabled entries and cleared.
pub fn set_params(ctx: &mut Context<'_>, mut p: Params) -> Result<()> {
    if ctx.is_sdk_v046() {
        // Subspace `bank` (written by the v0.46 InitGenesis).
        return Ok(());
    }
    #[expect(
        deprecated,
        reason = "moves the deprecated send_enabled entries into their own store, as Go does"
    )]
    let legacy = std::mem::take(&mut p.send_enabled);
    for se in legacy {
        set_send_enabled(ctx, &se.denom, se.enabled)?;
    }
    ctx.set(STORE_KEY, PARAMS.to_vec(), p.encode_to_vec())
}

/// `SetSendEnabled` (`BoolValue` proto).
pub fn set_send_enabled(ctx: &mut Context<'_>, denom: &str, enabled: bool) -> Result<()> {
    let v = bank::send_enabled_value(enabled).to_vec();
    ctx.set(STORE_KEY, denom_key(SEND_ENABLED, denom), v)
}

/// `GetBalance`.
pub fn get_balance(ctx: &mut Context<'_>, addr: &[u8], denom: &str) -> Result<Coin> {
    let amount = ctx
        .get(STORE_KEY, &balance_key(addr, denom))?
        .map(|b| parse_balance(&b))
        .transpose()?
        .unwrap_or_else(Amount::zero);
    Ok(Coin::with_amount(denom, amount))
}

/// `GetAllBalances` (denom order).
pub fn get_all_balances(ctx: &mut Context<'_>, addr: &[u8]) -> Result<Coins> {
    let prefix = bank::balance_prefix(&sdk::codec::length_prefixed(addr));
    let mut it = ctx.prefix_iter(STORE_KEY, &prefix)?;
    let mut out = Vec::new();
    while let Some((k, v)) = it.next(ctx)? {
        let denom = gostr::from_go_bytes(&k[prefix.len()..]).into_owned();
        out.push(Coin::with_amount(denom, parse_balance(&v)?));
    }
    Ok(Coins(out))
}

// Apply the shared write order through the original metered context.
fn apply_balance_write(ctx: &mut Context<'_>, write: Write) -> Result<()> {
    match write {
        Write::Set(key, value) => ctx.set(STORE_KEY, key, value),
        Write::Remove(key) => ctx.delete(STORE_KEY, &key),
        Write::InsertIfMissing(key, value) => {
            if !ctx.has(STORE_KEY, &key)? {
                ctx.set(STORE_KEY, key, value)?;
            }
            Ok(())
        }
    }
}

// Genesis sets the reference separately from the balance.
fn set_denom_index(ctx: &mut Context<'_>, addr: &[u8], denom: &str) -> Result<()> {
    let op = bank::reference(
        ctx.sdk_version(),
        &sdk::codec::length_prefixed(addr),
        &gostr::to_go_bytes(denom),
    );
    apply_balance_write(ctx, op)
}

/// `setBalance`: zero balances are removed (with their index entry).
pub fn set_balance(ctx: &mut Context<'_>, addr: &[u8], coin: &Coin) -> Result<()> {
    if !coin.is_valid() {
        return Err(errs::invalid_coins("").wrap(coin.to_string()));
    }
    let amount = (!coin.is_zero()).then(|| coin.amount.to_string().into_bytes());
    for write in bank::balance_writes(
        ctx.sdk_version(),
        &sdk::codec::length_prefixed(addr),
        &gostr::to_go_bytes(&coin.denom),
        amount,
    ) {
        apply_balance_write(ctx, write)?;
    }
    Ok(())
}

/// `GetSupply`.
pub fn get_supply(ctx: &mut Context<'_>, denom: &str) -> Result<Coin> {
    let amount = ctx
        .get(STORE_KEY, &denom_key(SUPPLY, denom))?
        .map(|b| parse_int(&b))
        .transpose()?
        .unwrap_or_else(Amount::zero);
    Ok(Coin::with_amount(denom, amount))
}

/// `setSupply` (zero supply is removed).
pub fn set_supply(ctx: &mut Context<'_>, coin: &Coin) -> Result<()> {
    let k = denom_key(SUPPLY, &coin.denom);
    if coin.is_zero() {
        ctx.delete(STORE_KEY, &k)
    } else {
        ctx.set(STORE_KEY, k, coin.amount.to_string().into_bytes())
    }
}

/// `SetDenomMetaData`.
pub fn set_denom_metadata(ctx: &mut Context<'_>, m: &Metadata) -> Result<()> {
    ctx.set(
        STORE_KEY,
        denom_key(DENOM_METADATA, &m.base),
        m.encode_to_vec(),
    )
}

/// `LockedCoins`: the vesting coins not delegated, for vesting accounts.
pub fn locked_coins(ctx: &mut Context<'_>, addr: &[u8]) -> Result<Coins> {
    let now = ctx.header.time;
    match x_auth::get_account(ctx, addr)? {
        Some(acc) => Ok(x_auth::vesting::locked_coins(&acc, &now)?.unwrap_or_default()),
        None => Ok(Coins::new()),
    }
}

/// `SpendableCoins`: balances minus locked coins (empty if negative).
pub fn spendable_coins(ctx: &mut Context<'_>, addr: &[u8]) -> Result<Coins> {
    let total = get_all_balances(ctx, addr)?;
    let locked = locked_coins(ctx, addr)?;
    let (spendable, neg) = x_auth::vesting::safe_sub(&total, &locked)?;
    Ok(if neg { Coins::new() } else { spendable })
}

/// `subUnlockedCoins`.
pub fn sub_unlocked_coins(ctx: &mut Context<'_>, addr: &[u8], amt: &Coins) -> Result<()> {
    if !amt.is_valid() {
        return Err(errs::invalid_coins("").wrap(amt.to_string()));
    }
    let locked = locked_coins(ctx, addr)?;
    if ctx.is_sdk_v046() {
        return sub_unlocked_coins_v046(ctx, addr, amt, &locked);
    }
    for coin in amt {
        let balance = get_balance(ctx, addr, &coin.denom)?;
        let locked_amt = locked.amount_of(&coin.denom);
        let spendable = balance.amount.checked_sub(&locked_amt).map_err(math_err)?;
        if spendable.is_negative() {
            return Err(errs::insufficient_funds(format!(
                "locked amount exceeds account balance funds: {locked_amt}{} > {balance}",
                coin.denom
            )));
        }
        let new_amt = spendable.checked_sub(&coin.amount).map_err(math_err)?;
        if new_amt.is_negative() {
            return Err(errs::insufficient_funds(format!(
                "spendable balance {spendable}{} is smaller than {coin}",
                coin.denom
            )));
        }
        let new_balance = balance.amount.checked_sub(&coin.amount).map_err(math_err)?;
        set_balance(
            ctx,
            addr,
            &Coin::with_amount(coin.denom.clone(), new_balance),
        )?;
    }
    ctx.events.emit(event(
        "coin_spent",
        [
            ("spender", x_auth::bech32(addr)?),
            ("amount", amt.to_string()),
        ],
    ));
    Ok(())
}

/// cosmos-sdk v0.46 `subUnlockedCoins` after `LockedCoins`: the
/// spendable coin is `balance.Sub(locked)` (a Go panic when negative) and
/// the error names it.
fn sub_unlocked_coins_v046(
    ctx: &mut Context<'_>,
    addr: &[u8],
    amt: &Coins,
    locked: &Coins,
) -> Result<()> {
    for coin in amt {
        let balance = get_balance(ctx, addr, &coin.denom)?;
        let spendable = balance
            .amount
            .checked_sub(&locked.amount_of(&coin.denom))
            .map_err(math_err)?;
        if spendable.is_negative() {
            return Err(sdk::error::go_panic(format!(
                "negative coin amount: {spendable}"
            )));
        }
        if spendable < coin.amount {
            return Err(errs::insufficient_funds(format!(
                "{} is smaller than {coin}",
                Coin::with_amount(coin.denom.clone(), spendable)
            )));
        }
        let new_balance = balance.amount.checked_sub(&coin.amount).map_err(math_err)?;
        set_balance(
            ctx,
            addr,
            &Coin::with_amount(coin.denom.clone(), new_balance),
        )?;
    }
    ctx.events.emit(event(
        "coin_spent",
        [
            ("spender", x_auth::bech32(addr)?),
            ("amount", amt.to_string()),
        ],
    ));
    Ok(())
}

/// `addCoins`.
pub fn add_coins(ctx: &mut Context<'_>, addr: &[u8], amt: &Coins) -> Result<()> {
    if !amt.is_valid() {
        return Err(errs::invalid_coins("").wrap(amt.to_string()));
    }
    for coin in amt {
        let balance = get_balance(ctx, addr, &coin.denom)?;
        let new = balance
            .amount
            .checked_add(&coin.amount)
            .map_err(sdk::coins::add_panic)?;
        set_balance(ctx, addr, &Coin::with_amount(coin.denom.clone(), new))?;
    }
    ctx.events.emit(event(
        "coin_received",
        [
            ("receiver", x_auth::bech32(addr)?),
            ("amount", amt.to_string()),
        ],
    ));
    Ok(())
}

/// `SendCoins`.
pub fn send_coins(ctx: &mut Context<'_>, from: &[u8], to: &[u8], amt: &Coins) -> Result<()> {
    use cosmos_sdk_coins::bank::{self, SendStep};
    use sdk::version::SdkVersion;

    let sdk = ctx.sdk_version();
    bank::send_coins(sdk, |step| match step {
        SendStep::Validate => {
            if !amt.is_valid() {
                return Err(errs::invalid_coins("").wrap(amt.to_string()));
            }
            Ok(())
        }
        SendStep::BlockBeforeSend | SendStep::TrackBeforeSend => Err(errs::invalid_request(
            "bank hooks require the Osmosis keeper",
        )),
        SendStep::Debit => sub_unlocked_coins(ctx, from, amt),
        SendStep::Restrict => {
            if matches!(sdk, SdkVersion::Celestia(_)) {
                sdk::frozen::check_send(ctx, from, to)?;
            }
            Ok(())
        }
        SendStep::Credit => add_coins(ctx, to, amt),
        SendStep::EnsureAccount => ensure_account(ctx, to),
        SendStep::Events => send_events(ctx, from, to, amt),
    })
}

fn ensure_account(ctx: &mut Context<'_>, to: &[u8]) -> Result<()> {
    if !x_auth::has_account(ctx, to)? {
        let acc = x_auth::new_account_with_address(ctx, to)?;
        x_auth::set_account(ctx, &acc)?;
    }
    Ok(())
}

fn send_events(ctx: &mut Context<'_>, from: &[u8], to: &[u8], amt: &Coins) -> Result<()> {
    let from_s = x_auth::bech32(from)?;
    ctx.events.emit(event(
        "transfer",
        [
            ("recipient", x_auth::bech32(to)?),
            ("sender", from_s.clone()),
            ("amount", amt.to_string()),
        ],
    ));
    ctx.events.emit(event("message", [("sender", from_s)]));
    Ok(())
}

fn module_addr(name: &str) -> Result<Address> {
    if x_auth::module_permissions(name).is_none() {
        return Err(errs::unknown_address(format!(
            "module account {name} does not exist"
        )));
    }
    Ok(x_auth::module_address(name))
}

/// The module accounts of celestia-app v3.13.0 `maccPerms`, which runs
/// app versions 1 to 3 (cosmos-sdk v0.46).
const V046_MODULE_ACCOUNTS: [&str; 8] = [
    x_auth::FEE_COLLECTOR,
    "distribution",
    "gov",
    "mint",
    "bonded_tokens_pool",
    "not_bonded_tokens_pool",
    "transfer",
    "interchainaccounts",
];

/// `BlockedAddr`: all module accounts except gov. Under cosmos-sdk
/// v0.46 (app versions 1 to 3) the bank keeper's blocked set is
/// `app.ModuleAccountAddrs()`: every v3.13.0 module account, gov
/// included.
#[must_use]
pub fn is_blocked(addr: &[u8]) -> bool {
    if sdk::version::is_sdk_v046(0) {
        return V046_MODULE_ACCOUNTS
            .iter()
            .any(|name| x_auth::module_address(name) == addr);
    }
    if sdk::version::release(0).double_hashes_blocked_addresses() {
        // celestia-app v4.1.0 to v6.4.10: `NewModuleAddress` of each module
        // address's bech32 string; deleting gov's plain address removes
        // nothing.
        return x_auth::module_account_perms().any(|(name, _)| {
            x_auth::bech32(&x_auth::module_address(name))
                .is_ok_and(|b| x_auth::module_address(&b) == addr)
        });
    }
    x_auth::module_account_perms()
        .any(|(name, _)| *name != "gov" && x_auth::module_address(name) == addr)
}

/// `SendCoinsFromModuleToAccount`.
pub fn send_from_module_to_account(
    ctx: &mut Context<'_>,
    module: &str,
    to: &[u8],
    amt: &Coins,
) -> Result<()> {
    let from = module_addr(module)?;
    if is_blocked(to) {
        return Err(errs::unauthorized(format!(
            "{} is not allowed to receive funds",
            x_auth::bech32(to)?
        )));
    }
    send_coins(ctx, &from, to, amt)
}

/// `GetModuleAccount(..).GetAddress()`.
pub fn module_account_addr(ctx: &mut Context<'_>, module: &str) -> Result<Address> {
    let acc = x_auth::get_module_account(ctx, module)?
        .ok_or_else(|| errs::unknown_address(format!("module account {module} does not exist")))?;
    x_auth::Account::Module(acc).address()
}

/// `SendCoinsFromModuleToModule`.
pub fn send_from_module_to_module(
    ctx: &mut Context<'_>,
    from: &str,
    to: &str,
    amt: &Coins,
) -> Result<()> {
    let from = module_addr(from)?;
    let to = module_account_addr(ctx, to)?;
    send_coins(ctx, &from, &to, amt)
}

/// `SendCoinsFromAccountToModule`.
pub fn send_from_account_to_module(
    ctx: &mut Context<'_>,
    from: &[u8],
    module: &str,
    amt: &Coins,
) -> Result<()> {
    let to = module_account_addr(ctx, module)?;
    send_coins(ctx, from, &to, amt)
}

fn require_perm(ctx: &mut Context<'_>, module: &str, perm: &str) -> Result<Address> {
    let acc = x_auth::get_module_account(ctx, module)?
        .ok_or_else(|| errs::unknown_address(format!("module account {module} does not exist")))?;
    if !acc.permissions.iter().any(|p| p == perm) {
        return Err(errs::unauthorized(format!(
            "module account {module} does not have permissions to {} tokens",
            if perm == x_auth::MINTER {
                "mint"
            } else {
                "burn"
            }
        )));
    }
    x_auth::Account::Module(acc).address()
}

/// `MintCoins`.
pub fn mint_coins(ctx: &mut Context<'_>, module: &str, amt: &Coins) -> Result<()> {
    let addr = require_perm(ctx, module, x_auth::MINTER)?;
    add_coins(ctx, &addr, amt)?;
    for c in amt {
        let s = get_supply(ctx, &c.denom)?;
        let n = s
            .amount
            .checked_add(&c.amount)
            .map_err(sdk::coins::add_panic)?;
        set_supply(ctx, &Coin::with_amount(c.denom.clone(), n))?;
    }
    ctx.events.emit(event(
        "coinbase",
        [
            ("minter", x_auth::bech32(&addr)?),
            ("amount", amt.to_string()),
        ],
    ));
    Ok(())
}

/// `BurnCoins`.
pub fn burn_coins(ctx: &mut Context<'_>, module: &str, amt: &Coins) -> Result<()> {
    let addr = require_perm(ctx, module, x_auth::BURNER)?;
    sub_unlocked_coins(ctx, &addr, amt)?;
    for c in amt {
        let s = get_supply(ctx, &c.denom)?;
        let n = s.amount.checked_sub(&c.amount).map_err(math_err)?;
        set_supply(ctx, &Coin::with_amount(c.denom.clone(), n))?;
    }
    ctx.events.emit(event(
        "burn",
        [
            ("burner", x_auth::bech32(&addr)?),
            ("amount", amt.to_string()),
        ],
    ));
    Ok(())
}

fn tracked_account(ctx: &mut Context<'_>, addr: &[u8]) -> Result<Account> {
    x_auth::get_account(ctx, addr)?.ok_or_else(|| {
        errs::unknown_address(format!(
            "account {} does not exist",
            x_auth::bech32(addr).unwrap_or_default()
        ))
    })
}

/// `trackDelegation`: vesting accounts record the delegated vesting and
/// free amounts.
fn track_delegation(
    ctx: &mut Context<'_>,
    addr: &[u8],
    balance: &Coins,
    amt: &Coins,
) -> Result<()> {
    let mut acc = tracked_account(ctx, addr)?;
    if x_auth::vesting::is_vesting(&acc) {
        let now = ctx.header.time;
        x_auth::vesting::track_delegation(&mut acc, &now, balance, amt)?;
        x_auth::set_account(ctx, &acc)?;
    }
    Ok(())
}

/// `trackUndelegation`.
fn track_undelegation(ctx: &mut Context<'_>, addr: &[u8], amt: &Coins) -> Result<()> {
    let mut acc = tracked_account(ctx, addr)?;
    if x_auth::vesting::is_vesting(&acc) {
        x_auth::vesting::track_undelegation(&mut acc, amt)?;
        x_auth::set_account(ctx, &acc)?;
    }
    Ok(())
}

/// `DelegateCoins`.
pub fn delegate_coins(
    ctx: &mut Context<'_>,
    del: &[u8],
    module_addr: &[u8],
    amt: &Coins,
) -> Result<()> {
    if x_auth::get_account(ctx, module_addr)?.is_none() {
        return Err(errs::unknown_address(format!(
            "module account {} does not exist",
            x_auth::bech32(module_addr)?
        )));
    }
    if !amt.is_valid() {
        return Err(errs::invalid_coins("").wrap(amt.to_string()));
    }
    let mut balances = Coins::new();
    for coin in amt {
        let balance = get_balance(ctx, del, &coin.denom)?;
        if balance.amount < coin.amount {
            return Err(errs::insufficient_funds(format!(
                "failed to delegate; {balance} is smaller than {amt}"
            )));
        }
        balances = balances.add(&Coins(vec![balance.clone()]))?;
        let rest = balance.amount.checked_sub(&coin.amount).map_err(math_err)?;
        set_balance(ctx, del, &Coin::with_amount(coin.denom.clone(), rest))?;
    }
    track_delegation(ctx, del, &balances, amt).map_err(|e| e.wrap("failed to track delegation"))?;
    ctx.events.emit(event(
        "coin_spent",
        [
            ("spender", x_auth::bech32(del)?),
            ("amount", amt.to_string()),
        ],
    ));
    add_coins(ctx, module_addr, amt)
}

/// `UndelegateCoins`.
pub fn undelegate_coins(
    ctx: &mut Context<'_>,
    module_addr: &[u8],
    del: &[u8],
    amt: &Coins,
) -> Result<()> {
    if x_auth::get_account(ctx, module_addr)?.is_none() {
        return Err(errs::unknown_address(format!(
            "module account {} does not exist",
            x_auth::bech32(module_addr)?
        )));
    }
    if !amt.is_valid() {
        return Err(errs::invalid_coins("").wrap(amt.to_string()));
    }
    sub_unlocked_coins(ctx, module_addr, amt)?;
    track_undelegation(ctx, del, amt).map_err(|e| e.wrap("failed to track undelegation"))?;
    add_coins(ctx, del, amt)
}

fn staking_module_addr(ctx: &mut Context<'_>, module: &str) -> Result<Address> {
    let acc = x_auth::get_module_account(ctx, module)?
        .ok_or_else(|| errs::unknown_address(format!("module account {module} does not exist")))?;
    if !acc.permissions.iter().any(|p| p == x_auth::STAKING) {
        return Err(errs::unauthorized(format!(
            "module account {module} does not have permissions to receive delegated coins"
        )));
    }
    x_auth::Account::Module(acc).address()
}

/// `DelegateCoinsFromAccountToModule`.
pub fn delegate_coins_from_account_to_module(
    ctx: &mut Context<'_>,
    from: &[u8],
    module: &str,
    amt: &Coins,
) -> Result<()> {
    let to = staking_module_addr(ctx, module)?;
    delegate_coins(ctx, from, &to, amt)
}

/// `UndelegateCoinsFromModuleToAccount`.
pub fn undelegate_coins_from_module_to_account(
    ctx: &mut Context<'_>,
    module: &str,
    to: &[u8],
    amt: &Coins,
) -> Result<()> {
    let from = staking_module_addr(ctx, module)?;
    undelegate_coins(ctx, &from, to, amt)
}

/// `InitGenesis`.
pub fn init_genesis(ctx: &mut Context<'_>, genesis: &serde_json::Value) -> Result<()> {
    let gs: GenesisState =
        serde_json::from_value(genesis.clone()).map_err(|e| errs::json_unmarshal(e.to_string()))?;
    set_params(ctx, gs.params.clone().unwrap_or_default())?;
    for se in &gs.send_enabled {
        set_send_enabled(ctx, &se.denom, se.enabled)?;
    }
    let mut balances = gs
        .balances
        .iter()
        .map(|b| Ok((x_auth::parse_bech32(&b.address).unwrap_or_default(), b)))
        .collect::<Result<Vec<_>>>()?;
    balances.sort_by(|a, b| a.0.cmp(&b.0));
    let mut total = Coins::new();
    for (_, b) in balances {
        let addr = x_auth::parse_bech32(&b.address)?;
        let coins = Coins::from_proto(&b.coins)?;
        for c in &coins {
            set_denom_index(ctx, &addr, &c.denom)?;
            ctx.set(
                STORE_KEY,
                balance_key(&addr, &c.denom),
                c.amount.to_string().into_bytes(),
            )?;
        }
        total = total.add(&coins)?;
    }
    let supply = Coins::from_proto(&gs.supply)?;
    if !supply.is_empty() && supply != total {
        return Err(errs::logic(format!(
            "genesis supply is incorrect, expected {supply}, got {total}"
        )));
    }
    for c in &total {
        set_supply(ctx, c)?;
    }
    for m in &gs.denom_metadata {
        set_denom_metadata(ctx, m)?;
    }
    Ok(())
}

/// `ExportGenesis`: params, balances grouped by address (address order),
/// total supply (denom order), denom metadata and send-enabled entries.
pub fn export_genesis(ctx: &mut Context<'_>) -> Result<GenesisState> {
    use celestia_proto::cosmos::bank::v1beta1::{Balance, SendEnabled};
    use celestia_proto::cosmos::base::v1beta1::Coin as PbCoin;
    let params = get_params(ctx)?;
    let mut balances: Vec<Balance> = Vec::new();
    let mut last: Option<Vec<u8>> = None;
    let mut it = ctx.prefix_iter(STORE_KEY, &[BALANCES])?;
    while let Some((k, v)) = it.next(ctx)? {
        let n = usize::from(*k.get(1).ok_or_else(|| errs::logic("balance key"))?);
        let addr = k
            .get(2..2 + n)
            .ok_or_else(|| errs::logic("balance key"))?
            .to_vec();
        let denom = gostr::from_go_bytes(&k[2 + n..]).into_owned();
        let coin = PbCoin {
            denom,
            amount: parse_balance(&v)?.to_string(),
        };
        if last.as_deref() == Some(addr.as_slice()) {
            if let Some(b) = balances.last_mut() {
                b.coins.push(coin);
            }
        } else {
            balances.push(Balance {
                address: x_auth::bech32(&addr)?,
                coins: vec![coin],
            });
            last = Some(addr);
        }
    }
    let mut supply = Vec::new();
    let mut it = ctx.prefix_iter(STORE_KEY, &[SUPPLY])?;
    while let Some((k, v)) = it.next(ctx)? {
        supply.push(PbCoin {
            denom: gostr::from_go_bytes(&k[1..]).into_owned(),
            amount: parse_int(&v)?.to_string(),
        });
    }
    let mut denom_metadata = Vec::new();
    let mut it = ctx.prefix_iter(STORE_KEY, &[DENOM_METADATA])?;
    while let Some((_, v)) = it.next(ctx)? {
        denom_metadata
            .push(Metadata::decode(v.as_slice()).map_err(|e| errs::unpack_any(e.to_string()))?);
    }
    let mut send_enabled = Vec::new();
    let mut it = ctx.prefix_iter(STORE_KEY, &[SEND_ENABLED])?;
    while let Some((k, v)) = it.next(ctx)? {
        send_enabled.push(SendEnabled {
            denom: gostr::from_go_bytes(&k[1..]).into_owned(),
            enabled: v == bank::send_enabled_value(true),
        });
    }
    Ok(GenesisState {
        params: Some(params),
        balances,
        supply,
        denom_metadata,
        send_enabled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdk::{ExecMode, Header, Kind, MultiStore};

    /// Before cosmos-sdk v0.46 a balance was stored as a whole `Coin`.
    #[test]
    fn reads_balances_stored_as_coins() {
        let mut stores = MultiStore::new();
        stores.mount(STORE_KEY, Kind::Iavl).unwrap();
        let ctx = &mut Context::new(&mut stores, Header::default(), ExecMode::Finalize);
        let addr = [1; 20];
        let coin = Coin::new("utia", 7629);
        let key = balance_key(&addr, &coin.denom);
        ctx.set(STORE_KEY, key.clone(), coin.to_proto().encode_to_vec())
            .unwrap();
        assert_eq!(get_balance(ctx, &addr, "utia").unwrap(), coin);
        assert_eq!(get_all_balances(ctx, &addr).unwrap().0, [coin]);

        ctx.set(STORE_KEY, key, b"\xff".to_vec()).unwrap();
        assert!(get_balance(ctx, &addr, "utia").is_err());
    }

    /// celestia-app v4.1.0 to v6.4.10 `BlockedAddresses` hashes each module
    /// address's bech32 string again (`NewModuleAddress(addr.String())`)
    /// and deletes only gov's plain address: no module account is blocked,
    /// and every double-hashed address is (gov's too). From v7 the module
    /// accounts but gov's are blocked. v4 has no forwarding account.
    #[test]
    fn blocked_addresses_follow_the_release() {
        let prev = sdk::version::app_version();
        let twice = |name: &str| {
            x_auth::module_address(&x_auth::bech32(&x_auth::module_address(name)).unwrap())
        };
        sdk::version::set_app_version(4);
        for name in [
            "fee_collector",
            "distribution",
            "gov",
            "bonded_tokens_pool",
            "warp",
        ] {
            assert!(!is_blocked(&x_auth::module_address(name)), "v4 {name}");
            assert!(is_blocked(&twice(name)), "v4 double-hashed {name}");
        }
        assert!(
            !is_blocked(&twice("forwarding")),
            "v4 has no forwarding account"
        );
        assert!(x_auth::module_account_perms().all(|(n, _)| *n != "forwarding"));
        for v in [9, 10] {
            sdk::version::set_app_version(v);
            assert!(is_blocked(&x_auth::module_address("distribution")), "v{v}");
            assert!(!is_blocked(&x_auth::module_address("gov")), "v{v}");
            assert!(!is_blocked(&twice("distribution")), "v{v}");
            assert!(x_auth::module_account_perms().any(|(n, _)| *n == "forwarding"));
        }
        sdk::version::set_app_version(prev);
    }

    /// cosmos-sdk v0.46 (celestia-app v3.13.0 `app.ModuleAccountAddrs()`):
    /// every `maccPerms` account is blocked, gov included; the accounts of
    /// later releases are ordinary addresses. Outside the v0.46 scope the
    /// set is unchanged (gov excluded).
    #[test]
    fn v046_blocks_every_v1_module_account_including_gov() {
        let gov = x_auth::module_address("gov");
        let v1 = [
            "fee_collector",
            "distribution",
            "gov",
            "mint",
            "bonded_tokens_pool",
            "not_bonded_tokens_pool",
            "transfer",
            "interchainaccounts",
        ];
        let later = ["hyperlane", "warp", "forwarding", "fibre"];
        {
            let _v046 = sdk::version::SdkV046Scope::enter(1);
            for name in v1 {
                assert!(is_blocked(&x_auth::module_address(name)), "{name}");
            }
            for name in later {
                assert!(!is_blocked(&x_auth::module_address(name)), "{name}");
            }
            assert!(!is_blocked(&[7u8; 20]));
        }
        assert!(!is_blocked(&gov));
        assert!(is_blocked(&x_auth::module_address("warp")));
    }

    #[test]
    fn send_creates_account_and_moves_funds() -> Result<()> {
        let mut ms = MultiStore::new();
        ms.mount(STORE_KEY, Kind::Iavl)?;
        ms.mount(x_auth::STORE_KEY, Kind::Iavl)?;
        let mut ctx = Context::new(&mut ms, Header::default(), ExecMode::Finalize);
        let (a, b) = (vec![1u8; 20], vec![2u8; 20]);
        set_balance(&mut ctx, &a, &Coin::new("utia", 10))?;
        send_coins(&mut ctx, &a, &b, &Coins(vec![Coin::new("utia", 10)]))?;
        assert!(get_balance(&mut ctx, &a, "utia")?.is_zero());
        assert_eq!(ctx.get(STORE_KEY, &balance_key(&a, "utia"))?, None);
        assert_eq!(
            get_balance(&mut ctx, &b, "utia")?.amount,
            Amount::from_u64(10)
        );
        assert!(x_auth::has_account(&mut ctx, &b)?);
        let events = ctx.events.take();
        let kinds: Vec<_> = events.iter().map(|e| e.r#type.as_str()).collect();
        assert_eq!(
            kinds,
            ["coin_spent", "coin_received", "transfer", "message"]
        );
        let err = send_coins(&mut ctx, &a, &b, &Coins(vec![Coin::new("utia", 1)])).unwrap_err();
        assert_eq!(err.code, 5);
        Ok(())
    }

    #[test]
    fn frozen_restriction_covers_account_module_and_multisend_routes() -> Result<()> {
        use celestia_proto::cosmos::bank::v1beta1::{Input, Output};
        let from = x_auth::parse_bech32("celestia1g4vjdrx32rq0vd4qckv4d93g05062lsprfdpmy")?;
        let whitehat = &sdk::frozen::network("corto-1").unwrap().whitehat;
        for (executable, version, active) in [
            (10, 11, false),
            (11, 10, false),
            (11, 11, true),
            (11, 12, true),
            (12, 11, false),
            (12, 12, false),
        ] {
            sdk::version::set_app_version(executable);
            for route in [0, 1, 2, 3, 4] {
                let mut ms = MultiStore::new();
                ms.mount(STORE_KEY, Kind::Iavl)?;
                ms.mount(x_auth::STORE_KEY, Kind::Iavl)?;
                let mut ctx = Context::new(
                    &mut ms,
                    Header {
                        chain_id: "corto-1".into(),
                        ..Default::default()
                    },
                    ExecMode::Finalize,
                );
                ctx.consensus_params.version = Some(
                    celestia_proto::celestia_core_proto::tendermint::types::VersionParams {
                        app: version,
                    },
                );
                set_balance(&mut ctx, &from, &Coin::new("utia", 10))?;
                let coins = Coins(vec![Coin::new("utia", 1)]);
                let result = match route {
                    0 => send_coins(&mut ctx, &from, &[7; 20], &coins),
                    1 => send_from_account_to_module(&mut ctx, &from, "gov", &coins),
                    2 => send_from_account_to_module(&mut ctx, &from, "fee_collector", &coins),
                    3 => send_coins(&mut ctx, &from, whitehat, &coins),
                    _ => msgs::input_output_coins(
                        &mut ctx,
                        &Input {
                            address: x_auth::bech32(&from)?,
                            coins: coins.to_proto(),
                        },
                        &[Output {
                            address: x_auth::bech32(&[7; 20])?,
                            coins: coins.to_proto(),
                        }],
                    ),
                };
                let rejected = active && matches!(route, 0 | 1 | 4);
                assert_eq!(
                    result.is_err(),
                    rejected,
                    "route {route}, executable {executable}, consensus {version}"
                );
                if let Err(e) = result {
                    assert_eq!((e.codespace, e.code), ("frozen", 2));
                    // The SDK checks restrictions after debit. The transaction
                    // cache owns rollback. This test observes it before rollback.
                    let left = get_balance(&mut ctx, &from, "utia")?;
                    assert_eq!(left, Coin::new("utia", 9));
                }
            }
        }
        sdk::version::set_app_version(0);
        Ok(())
    }

    #[test]
    fn key_layout_matches_go() {
        let addr = [0x4fu8; 20];
        let k = bank::reverse_key(&sdk::codec::length_prefixed(&addr), b"utia");
        assert_eq!(&k[..6], b"\x03utia\x00");
        assert_eq!(k[6], 20);
        assert_eq!(&balance_key(&addr, "utia")[..2], &[0x02, 20]);
    }
}

#[cfg(test)]
mod balances;

#[cfg(test)]
mod send_settings;
