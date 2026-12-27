//! `x/auth` (celestiaorg/cosmos-sdk v0.52.12).
//!
//! Store layout (collections):
//! - `0x00` params (`Item`),
//! - `0x01 || addr` accounts (`IndexedMap`, value = `Any`-packed account),
//! - `0x02` global account number (`Sequence`, big-endian u64),
//! - `"accountNumber" || u64` unique index → raw address.

use celestia_proto::Any;
use celestia_proto::cosmos::auth::v1beta1::{BaseAccount, GenesisState, ModuleAccount, Params};
use celestia_proto::cosmos::vesting::v1beta1 as vpb;
use prost::{Message, Name};
use sdk::error::sdk as errs;
use sdk::{Context, MultiStore, Result};

pub mod vesting;

/// Store key.
pub const STORE_KEY: &str = "acc";
/// Module name.
pub const MODULE_NAME: &str = "auth";
/// Consensus version.
pub const CONSENSUS_VERSION: u64 = 5;

const PARAMS_KEY: &[u8] = &[0x00];
const ACCOUNTS_PREFIX: u8 = 0x01;
const ACCOUNT_NUMBER_KEY: &[u8] = &[0x02];
const ACCOUNT_BY_NUMBER_PREFIX: &[u8] = b"accountNumber";
/// cosmos-sdk v0.46 `GlobalAccountNumberKey`.
const GLOBAL_ACCOUNT_NUMBER_V046: &[u8] = b"globalAccountNumber";

/// Fee collector module account name.
pub const FEE_COLLECTOR: &str = "fee_collector";
/// Permission: may mint.
pub const MINTER: &str = "minter";
/// Permission: may burn.
pub const BURNER: &str = "burner";
/// Permission: may stake.
pub const STAKING: &str = "staking";

/// celestia-app `maccPerms`.
pub const MODULE_ACCOUNT_PERMS: &[(&str, &[&str])] = &[
    (FEE_COLLECTOR, &[]),
    ("distribution", &[]),
    ("gov", &[BURNER]),
    ("mint", &[MINTER]),
    ("bonded_tokens_pool", &[BURNER, STAKING]),
    ("not_bonded_tokens_pool", &[BURNER, STAKING]),
    ("transfer", &[MINTER, BURNER]),
    ("interchainaccounts", &[]),
    ("hyperlane", &[]),
    ("warp", &[MINTER, BURNER]),
    ("forwarding", &[]),
    ("fibre", &[]),
];

/// The module accounts (`maccPerms`) of the current app version:
/// celestia-app v9.0.8 (app version 9) has no `fibre` account (ADR 0004),
/// so its address is neither a module account nor blocked there; v4.1.0 to
/// v6.4.10 have no `forwarding` account either.
pub fn module_account_perms()
-> impl Iterator<Item = &'static (&'static str, &'static [&'static str])> {
    let release = sdk::version::release(0);
    let no_fibre = !release.has_fibre();
    let no_forwarding = !release.has_forwarding();
    MODULE_ACCOUNT_PERMS.iter().filter(move |(n, _)| match *n {
        "fibre" => !no_fibre,
        "forwarding" => !no_forwarding,
        _ => true,
    })
}

/// A 20-byte (or 32-byte for some module-derived) account address.
pub type Address = Vec<u8>;

/// `authtypes.NewModuleAddress(name)` = `sha256(name)[:20]`.
#[must_use]
pub fn module_address(name: &str) -> Address {
    hash::sha256(name.as_bytes())[..20].to_vec()
}

/// Bech32 (such as `celestia1…`) form of an address.
pub fn bech32(addr: &[u8]) -> Result<String> {
    encoding::bech32::encode(sdk::address::prefixes().acc, addr)
        .map_err(|e| errs::invalid_address(e.to_string()))
}

/// Parses a bech32 account address.
pub fn parse_bech32(s: &str) -> Result<Address> {
    let (hrp, bytes) = encoding::bech32::decode_and_convert(s).map_err(errs::invalid_address)?;
    let prefix = sdk::address::prefixes().acc;
    if hrp != prefix {
        return Err(errs::invalid_address(format!(
            "invalid Bech32 prefix; expected {prefix}, got {hrp}"
        )));
    }
    if bytes.is_empty() {
        return Err(errs::invalid_address("addresses cannot be empty"));
    }
    // `sdk.VerifyAddressFormat`: `address.MaxAddrLen`.
    if bytes.len() > 255 {
        return Err(errs::invalid_address(format!(
            "address max length is 255, got {}: unknown address",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Any account type stored by `x/auth`.
#[derive(Debug, Clone, PartialEq)]
pub enum Account {
    /// `BaseAccount`.
    Base(BaseAccount),
    /// `ModuleAccount`.
    Module(ModuleAccount),
    /// `ContinuousVestingAccount`.
    ContinuousVesting(vpb::ContinuousVestingAccount),
    /// `DelayedVestingAccount`.
    DelayedVesting(vpb::DelayedVestingAccount),
    /// `PeriodicVestingAccount`.
    PeriodicVesting(vpb::PeriodicVestingAccount),
    /// `PermanentLockedAccount`.
    PermanentLocked(vpb::PermanentLockedAccount),
    /// ICS-27 `InterchainAccount` (created by the ICA host).
    Interchain(celestia_proto::ibc::applications::interchain_accounts::v1::InterchainAccount),
}

fn decode<M: Message + Default>(b: &[u8]) -> Result<M> {
    M::decode(b).map_err(|e| errs::unpack_any(e.to_string()))
}

impl Account {
    /// Decodes an `Any`-packed account.
    pub fn from_any(any: &Any) -> Result<Self> {
        let v = any.value.as_slice();
        Ok(match any.type_url.as_str() {
            u if u == BaseAccount::type_url() => Self::Base(decode(v)?),
            u if u == ModuleAccount::type_url() => Self::Module(decode(v)?),
            u if u == vpb::ContinuousVestingAccount::type_url() => {
                Self::ContinuousVesting(decode(v)?)
            }
            u if u == vpb::DelayedVestingAccount::type_url() => Self::DelayedVesting(decode(v)?),
            u if u == vpb::PeriodicVestingAccount::type_url() => Self::PeriodicVesting(decode(v)?),
            u if u == vpb::PermanentLockedAccount::type_url() => Self::PermanentLocked(decode(v)?),
            u if u
                == celestia_proto::ibc::applications::interchain_accounts::v1::InterchainAccount::type_url() =>
            {
                Self::Interchain(decode(v)?)
            }
            other => return Err(errs::unpack_any(format!("unknown account type {other}"))),
        })
    }

    /// Packs into `Any` (`codec.CollInterfaceValue`).
    #[must_use]
    pub fn to_any(&self) -> Any {
        match self {
            Self::Base(a) => Any::pack(a),
            Self::Module(a) => Any::pack(a),
            Self::ContinuousVesting(a) => Any::pack(a),
            Self::DelayedVesting(a) => Any::pack(a),
            Self::PeriodicVesting(a) => Any::pack(a),
            Self::PermanentLocked(a) => Any::pack(a),
            Self::Interchain(a) => Any::pack(a),
        }
    }

    /// The embedded base account.
    #[must_use]
    pub fn base(&self) -> Option<&BaseAccount> {
        match self {
            Self::Base(a) => Some(a),
            Self::Module(a) => a.base_account.as_ref(),
            Self::ContinuousVesting(a) => a.base_vesting_account.as_ref()?.base_account.as_ref(),
            Self::DelayedVesting(a) => a.base_vesting_account.as_ref()?.base_account.as_ref(),
            Self::PeriodicVesting(a) => a.base_vesting_account.as_ref()?.base_account.as_ref(),
            Self::PermanentLocked(a) => a.base_vesting_account.as_ref()?.base_account.as_ref(),
            Self::Interchain(a) => a.base_account.as_ref(),
        }
    }

    /// Mutable embedded base account (created empty if absent).
    pub fn base_mut(&mut self) -> &mut BaseAccount {
        match self {
            Self::Base(a) => a,
            Self::Module(a) => a.base_account.get_or_insert_with(Default::default),
            Self::ContinuousVesting(a) => a
                .base_vesting_account
                .get_or_insert_with(Default::default)
                .base_account
                .get_or_insert_with(Default::default),
            Self::DelayedVesting(a) => a
                .base_vesting_account
                .get_or_insert_with(Default::default)
                .base_account
                .get_or_insert_with(Default::default),
            Self::PeriodicVesting(a) => a
                .base_vesting_account
                .get_or_insert_with(Default::default)
                .base_account
                .get_or_insert_with(Default::default),
            Self::PermanentLocked(a) => a
                .base_vesting_account
                .get_or_insert_with(Default::default)
                .base_account
                .get_or_insert_with(Default::default),
            Self::Interchain(a) => a.base_account.get_or_insert_with(Default::default),
        }
    }

    /// Bech32 address string.
    #[must_use]
    pub fn address_str(&self) -> &str {
        self.base().map_or("", |b| b.address.as_str())
    }

    /// Raw address bytes.
    pub fn address(&self) -> Result<Address> {
        parse_bech32(self.address_str())
    }

    /// Account number.
    #[must_use]
    pub fn account_number(&self) -> u64 {
        self.base().map_or(0, |b| b.account_number)
    }

    /// Sequence.
    #[must_use]
    pub fn sequence(&self) -> u64 {
        self.base().map_or(0, |b| b.sequence)
    }

    /// Public key (`Any`), if set.
    #[must_use]
    pub fn pub_key(&self) -> Option<&Any> {
        self.base().and_then(|b| b.pub_key.as_ref())
    }

    /// Module account view.
    #[must_use]
    pub fn as_module(&self) -> Option<&ModuleAccount> {
        match self {
            Self::Module(m) => Some(m),
            _ => None,
        }
    }
}

fn account_key(addr: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + addr.len());
    k.push(ACCOUNTS_PREFIX);
    k.extend_from_slice(addr);
    k
}

fn number_key(n: u64) -> Vec<u8> {
    let mut k = ACCOUNT_BY_NUMBER_PREFIX.to_vec();
    k.extend_from_slice(&n.to_be_bytes());
    k
}

/// Params.
pub fn get_params(ctx: &mut Context<'_>) -> Result<Params> {
    // cosmos-sdk v0.46 (app versions 1 to 3) keeps the params in the
    // x/params subspace `auth`, which only its InitGenesis writes.
    if ctx.is_sdk_v046() {
        use x_params::v046::get_u64;
        return Ok(Params {
            max_memo_characters: get_u64(ctx, MODULE_NAME, "MaxMemoCharacters")?,
            tx_sig_limit: get_u64(ctx, MODULE_NAME, "TxSigLimit")?,
            tx_size_cost_per_byte: get_u64(ctx, MODULE_NAME, "TxSizeCostPerByte")?,
            sig_verify_cost_ed25519: get_u64(ctx, MODULE_NAME, "SigVerifyCostED25519")?,
            sig_verify_cost_secp256k1: get_u64(ctx, MODULE_NAME, "SigVerifyCostSecp256k1")?,
        });
    }
    Ok(ctx
        .get(STORE_KEY, PARAMS_KEY)?
        .map(|b| decode(&b))
        .transpose()?
        .unwrap_or_default())
}

/// Sets params.
pub fn set_params(ctx: &mut Context<'_>, p: &Params) -> Result<()> {
    if ctx.is_sdk_v046() {
        // Subspace `auth` (written by the v0.46 InitGenesis).
        return Ok(());
    }
    ctx.set(STORE_KEY, PARAMS_KEY.to_vec(), p.encode_to_vec())
}

/// `GetAccount`.
pub fn get_account(ctx: &mut Context<'_>, addr: &[u8]) -> Result<Option<Account>> {
    let Some(bytes) = ctx.get(STORE_KEY, &account_key(addr))? else {
        return Ok(None);
    };
    Ok(Some(map_get_account(ctx, &bytes)?))
}

/// `collections.Map.Get` of the stored account `bytes`, as the callers in
/// `x/auth/keeper/account.go` use it: `Get` wraps the `UnmarshalInterface`
/// error of `codec.CollInterfaceValue.Decode`, and `GetAccount`,
/// `SetAccount` and `RemoveAccount` panic with it.
fn map_get_account(ctx: &Context<'_>, bytes: &[u8]) -> Result<Account> {
    let acc = decode_account(bytes)?;
    // cosmos-sdk v0.46 (app versions 1 to 3) unpacks without limits (no
    // `statefulUnpacker`).
    if !ctx.is_sdk_v046()
        && let Err(reason) = unpack_account_limits(&acc)
    {
        return Err(sdk::error::go_panic(format!(
            "collections: encoding error: value decode: {reason}"
        )));
    }
    Ok(acc)
}

/// Go `MaxUnpackAnyRecursionDepth` (`codec/types/interface_registry.go`).
const UNPACK_ANY_DEPTH_MAX: u32 = 10;
/// Go `MaxUnpackAnySubCalls`.
const UNPACK_ANY_CALLS_MAX: u32 = 100;

/// The limits of `interfaceRegistry.UnpackAny` on a stored account: the
/// account's `Any` takes the first of [`UNPACK_ANY_DEPTH_MAX`] levels and
/// the first of [`UNPACK_ANY_CALLS_MAX`] calls, and
/// `BaseAccount.UnpackInterfaces` unpacks the key below it. The tx decoder
/// starts at the key, so it accepts a key one level deeper and one member
/// wider than a stored account can hold.
fn unpack_account_limits(acc: &Account) -> core::result::Result<(), &'static str> {
    let mut calls = UNPACK_ANY_CALLS_MAX - 1;
    match acc.pub_key() {
        Some(key) => unpack_pub_key_limits(key, UNPACK_ANY_DEPTH_MAX - 1, &mut calls),
        None => Ok(()),
    }
}

/// `statefulUnpacker.UnpackAny` of a public key: the depth and call checks
/// come before the empty type URL return, and only a threshold key
/// (`LegacyAminoPubKey.UnpackInterfaces`) holds further keys. The recursion
/// is bounded by `depth`. A key that the tx decoder or genesis accepted
/// has a registered type and a value that decodes, so those errors of Go
/// have no case here.
fn unpack_pub_key_limits(
    key: &Any,
    depth: u32,
    calls: &mut u32,
) -> core::result::Result<(), &'static str> {
    use celestia_proto::cosmos::crypto::multisig::LegacyAminoPubKey;
    if depth == 0 {
        return Err("max depth exceeded");
    }
    if *calls == 0 {
        return Err("call limit exceeded");
    }
    if key.type_url.is_empty() {
        return Ok(());
    }
    *calls -= 1;
    if key.type_url != LegacyAminoPubKey::type_url() {
        return Ok(());
    }
    let Ok(threshold_key) = LegacyAminoPubKey::decode(key.value.as_slice()) else {
        return Ok(());
    };
    for member in &threshold_key.public_keys {
        unpack_pub_key_limits(member, depth - 1, calls)?;
    }
    Ok(())
}

/// Reads the account at a committed height, independently of working state.
/// Go has no such read. The `Any` limits of [`get_account`] are not
/// applied: committed state holds no account past them, because the
/// transaction or the genesis file that would set such a key fails.
pub fn get_account_at_version(
    ms: &MultiStore,
    height: i64,
    addr: &[u8],
) -> Result<Option<Account>> {
    let store = ms
        .root()
        .get_store(STORE_KEY)
        .map_err(|error| errs::io(error.to_string()))?;
    let snapshot = store
        .tree()
        .get_immutable(height)
        .map_err(|error| errs::io(error.to_string()))?;
    snapshot
        .get(&account_key(addr))
        .map_err(|error| errs::io(error.to_string()))?
        .as_deref()
        .map(decode_account)
        .transpose()
}

fn decode_account(bytes: &[u8]) -> Result<Account> {
    Account::from_any(&decode::<Any>(bytes)?)
}

/// `HasAccount`.
pub fn has_account(ctx: &mut Context<'_>, addr: &[u8]) -> Result<bool> {
    ctx.has(STORE_KEY, &account_key(addr))
}

/// `SetAccount` (`IndexedMap.Set` with the unique account-number index).
pub fn set_account(ctx: &mut Context<'_>, acc: &Account) -> Result<()> {
    let addr = acc.address()?;
    let pk = account_key(&addr);
    if ctx.is_sdk_v046() {
        // cosmos-sdk v0.46 (celestiaorg fork): the account, then its
        // number's entry; no lookup of the old value.
        ctx.set(STORE_KEY, pk, acc.to_any().encode_to_vec())?;
        return ctx.set(STORE_KEY, number_key(acc.account_number()), addr);
    }
    // Unique.Reference: lazily load the old value and drop its index entry.
    if let Some(old) = ctx.get(STORE_KEY, &pk)? {
        let old = map_get_account(ctx, &old)?;
        ctx.delete(STORE_KEY, &number_key(old.account_number()))?;
    }
    let nk = number_key(acc.account_number());
    if ctx.has(STORE_KEY, &nk)? {
        return Err(errs::conflict(format!(
            "index uniqueness constrain violation: {}",
            acc.account_number()
        )));
    }
    ctx.set(STORE_KEY, nk, addr)?;
    ctx.set(STORE_KEY, pk, acc.to_any().encode_to_vec())
}

/// `RemoveAccount`.
pub fn remove_account(ctx: &mut Context<'_>, acc: &Account) -> Result<()> {
    let addr = acc.address()?;
    let pk = account_key(&addr);
    if ctx.is_sdk_v046() {
        // cosmos-sdk v0.46: both keys of the given account.
        ctx.delete(STORE_KEY, &pk)?;
        return ctx.delete(STORE_KEY, &number_key(acc.account_number()));
    }
    if let Some(old) = ctx.get(STORE_KEY, &pk)? {
        let old = map_get_account(ctx, &old)?;
        ctx.delete(STORE_KEY, &number_key(old.account_number()))?;
    }
    ctx.delete(STORE_KEY, &pk)
}

/// `NextAccountNumber` (`Sequence.Next` via `Item.Get` + `Set`).
pub fn next_account_number(ctx: &mut Context<'_>) -> Result<u64> {
    if ctx.is_sdk_v046() {
        // cosmos-sdk v0.46: `globalAccountNumber` holds a
        // `gogotypes.UInt64Value`.
        let n = ctx
            .get(STORE_KEY, GLOBAL_ACCOUNT_NUMBER_V046)?
            .map(|b| protobuf_wkt::UInt64Value::decode(b.as_slice()).map(|v| v.value))
            .transpose()
            .map_err(|e| errs::logic(e.to_string()))?
            .unwrap_or(0);
        let next = protobuf_wkt::UInt64Value {
            value: n
                .checked_add(1)
                .ok_or_else(|| errs::logic("account number overflow"))?,
        }
        .encode_to_vec();
        ctx.set(STORE_KEY, GLOBAL_ACCOUNT_NUMBER_V046.to_vec(), next)?;
        return Ok(n);
    }
    let n = ctx
        .get(STORE_KEY, ACCOUNT_NUMBER_KEY)?
        .map(|b| sdk::codec::decode_u64(&b).ok_or_else(|| errs::logic("bad account number")))
        .transpose()?
        .unwrap_or(0);
    ctx.set(
        STORE_KEY,
        ACCOUNT_NUMBER_KEY.to_vec(),
        (n + 1).to_be_bytes().to_vec(),
    )?;
    Ok(n)
}

/// `NewAccountWithAddress`: a `BaseAccount` with the next account number
/// (not stored).
pub fn new_account_with_address(ctx: &mut Context<'_>, addr: &[u8]) -> Result<Account> {
    let number = next_account_number(ctx)?;
    Ok(Account::Base(BaseAccount {
        address: bech32(addr)?,
        pub_key: None,
        account_number: number,
        sequence: 0,
    }))
}

/// Permissions of a known module account.
#[must_use]
pub fn module_permissions(name: &str) -> Option<&'static [&'static str]> {
    module_account_perms()
        .find(|(n, _)| *n == name)
        .map(|(_, p)| *p)
}

/// `GetModuleAccount`: loads or creates (and stores) the module account.
pub fn get_module_account(ctx: &mut Context<'_>, name: &str) -> Result<Option<ModuleAccount>> {
    let Some(perms) = module_permissions(name) else {
        return Ok(None);
    };
    let addr = module_address(name);
    if let Some(acc) = get_account(ctx, &addr)? {
        return match acc {
            Account::Module(m) => Ok(Some(m)),
            // `panic("account is not a module account")`: reachable for
            // the fibre address between the v10 switch and its upgrade
            // handler (v9 does not block it, security.md 72).
            _ => Err(sdk::error::go_panic("account is not a module account")),
        };
    }
    let number = next_account_number(ctx)?;
    let macc = ModuleAccount {
        base_account: Some(BaseAccount {
            address: bech32(&addr)?,
            pub_key: None,
            account_number: number,
            sequence: 0,
        }),
        name: name.to_owned(),
        permissions: perms.iter().map(|p| (*p).to_owned()).collect(),
    };
    set_account(ctx, &Account::Module(macc.clone()))?;
    Ok(Some(macc))
}

/// All accounts in address order.
pub fn all_accounts(ctx: &mut Context<'_>) -> Result<Vec<Account>> {
    let mut it = ctx.prefix_iter(STORE_KEY, &[ACCOUNTS_PREFIX])?;
    let mut out = Vec::new();
    while let Some((_, v)) = it.next(ctx)? {
        let acc = decode_account(&v)?;
        // `IterateAccounts` panics with the error of `Walk`, whose
        // iterator does not wrap the decode error as `Map.Get` does.
        if !ctx.is_sdk_v046()
            && let Err(reason) = unpack_account_limits(&acc)
        {
            return Err(sdk::error::go_panic(reason));
        }
        out.push(acc);
    }
    Ok(out)
}

/// `ExportGenesis`: params and every account (address order).
pub fn export_genesis(ctx: &mut Context<'_>) -> Result<GenesisState> {
    Ok(GenesisState {
        params: Some(get_params(ctx)?),
        accounts: all_accounts(ctx)?.iter().map(Account::to_any).collect(),
    })
}

/// `SanitizeGenesisAccounts`: fix duplicate account numbers with the lowest
/// unused values, then sort by account number (stable).
#[must_use]
pub fn sanitize_genesis_accounts(mut accs: Vec<Account>) -> Vec<Account> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut seen = BTreeSet::new();
    let mut dups: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (i, a) in accs.iter().enumerate() {
        if !seen.insert(a.account_number()) {
            dups.entry(a.account_number()).or_default().push(i);
        }
    }
    let mut global = 0u64;
    for idxs in dups.values() {
        for &i in idxs {
            while seen.contains(&global) {
                global += 1;
            }
            accs[i].base_mut().account_number = global;
            seen.insert(global);
        }
    }
    accs.sort_by_key(Account::account_number);
    accs
}

/// `InitGenesis`.
pub fn init_genesis(ctx: &mut Context<'_>, genesis: &serde_json::Value) -> Result<()> {
    let gs: GenesisState =
        serde_json::from_value(genesis.clone()).map_err(|e| errs::json_unmarshal(e.to_string()))?;
    set_params(ctx, &gs.params.unwrap_or_default())?;
    let accounts = gs
        .accounts
        .iter()
        .map(Account::from_any)
        .collect::<Result<Vec<_>>>()?;
    // `MustUnmarshalJSON` ends with `UnpackInterfaces`: each account is
    // unpacked with the `Any` limits of a stored account, and the error
    // is a panic. cosmos-sdk v0.46 has no limits.
    if !ctx.is_sdk_v046() {
        for acc in &accounts {
            if let Err(reason) = unpack_account_limits(acc) {
                return Err(sdk::error::go_panic(reason));
            }
        }
    }
    let mut last: Option<u64> = None;
    for acc in sanitize_genesis_accounts(accounts) {
        let n = acc.account_number();
        while last.is_none_or(|l| l < n) {
            last = Some(next_account_number(ctx)?);
        }
        set_account(ctx, &acc)?;
    }
    get_module_account(ctx, FEE_COLLECTOR)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdk::{ExecMode, Header, Kind, MultiStore};

    fn with_ctx(f: impl FnOnce(&mut Context<'_>) -> Result<()>) -> Result<()> {
        let mut ms = MultiStore::new();
        ms.mount(STORE_KEY, Kind::Iavl)?;
        let mut ctx = Context::new(&mut ms, Header::default(), ExecMode::Finalize);
        f(&mut ctx)
    }

    /// A stored `BaseAccount` at `addr` whose key is a secp256k1 key under
    /// `depth` threshold keys, each with `width` members.
    fn store_nested_key(
        ctx: &mut Context<'_>,
        addr: &[u8],
        depth: usize,
        width: usize,
    ) -> Result<()> {
        use celestia_proto::cosmos::crypto::multisig::LegacyAminoPubKey;
        let leaf = Any {
            type_url: "/cosmos.crypto.secp256k1.PubKey".into(),
            value: [&[0x0a, 0x21, 0x02][..], &[7u8; 32]].concat(),
        };
        let mut key = leaf.clone();
        for _ in 0..depth {
            let mut public_keys = vec![leaf.clone(); width - 1];
            public_keys.push(key);
            key = Any::pack(&LegacyAminoPubKey {
                threshold: 1,
                public_keys,
            });
        }
        let acc = Account::Base(BaseAccount {
            address: sdk::address::to_bech32(sdk::address::ACC_PREFIX, addr),
            pub_key: Some(key),
            account_number: 4,
            sequence: 0,
        });
        ctx.set(STORE_KEY, account_key(addr), acc.to_any().encode_to_vec())
    }

    // Go (celestia-app v9.0.8, v10.6.0 and v11.0.3, recorded by
    // celestia-rattle `tests/multisig_depth.py`): a transaction that sets
    // a key 9 threshold keys deep, or one of 99 members, fails with code
    // 111222 and these texts when the next decorator reads the account.
    // The tx decoder accepts both keys: there the key's `Any` is the first
    // level, in a stored account it is the second.
    #[test]
    fn stored_account_key_is_bound_by_the_any_limits() -> Result<()> {
        with_ctx(|ctx| {
            let addr = [9u8; 20];
            for (depth, width) in [(8, 1), (1, 98)] {
                store_nested_key(ctx, &addr, depth, width)?;
                assert!(get_account(ctx, &addr)?.is_some(), "{depth} {width}");
            }
            for (depth, width, reason) in
                [(9, 1, "max depth exceeded"), (1, 99, "call limit exceeded")]
            {
                store_nested_key(ctx, &addr, depth, width)?;
                let err = get_account(ctx, &addr).expect_err("Go panics");
                assert!(err.is_panic(), "{err:?}");
                assert_eq!(
                    err.log,
                    format!("collections: encoding error: value decode: {reason}")
                );
            }
            // cosmos-sdk v0.46 (app versions 1 to 3) has no limits.
            let _v046 = sdk::version::SdkV046Scope::enter(1);
            assert!(get_account(ctx, &addr)?.is_some());
            Ok(())
        })
    }

    // Go (cosmossdk.io/collections v0.4.0, cosmos-sdk v0.52.8
    // `x/auth/keeper/account.go`): `SetAccount` and `RemoveAccount` read
    // the old value with `Map.Get` for the account number index
    // (`Unique.Reference`, `Unique.Unreference`), and `IterateAccounts`
    // decodes each value in `Walk`. All three decode with the same `Any`
    // limits as `GetAccount` and panic with the error; the iterator does
    // not wrap it. No transaction and no genesis file can commit such an
    // account, so this keeps the port equal to Go but has no known input.
    #[test]
    fn every_read_of_a_stored_account_is_bound_by_the_any_limits() -> Result<()> {
        with_ctx(|ctx| {
            let addr = [9u8; 20];
            let acc = new_account_with_address(ctx, &addr)?;
            for (depth, width, reason) in
                [(9, 1, "max depth exceeded"), (1, 99, "call limit exceeded")]
            {
                let wrapped = format!("collections: encoding error: value decode: {reason}");
                store_nested_key(ctx, &addr, depth, width)?;
                let err = set_account(ctx, &acc).expect_err("Go panics");
                assert!(err.is_panic(), "{err:?}");
                assert_eq!(err.log, wrapped);
                let err = remove_account(ctx, &acc).expect_err("Go panics");
                assert!(err.is_panic(), "{err:?}");
                assert_eq!(err.log, wrapped);
                let err = all_accounts(ctx).expect_err("Go panics");
                assert!(err.is_panic(), "{err:?}");
                assert_eq!(err.log, reason);
            }
            // A key within the limits is read as before.
            store_nested_key(ctx, &addr, 8, 1)?;
            assert_eq!(all_accounts(ctx)?.len(), 1);
            set_account(ctx, &acc)?;
            remove_account(ctx, &acc)?;
            assert!(get_account(ctx, &addr)?.is_none());
            // cosmos-sdk v0.46 (app versions 1 to 3) has no limits.
            store_nested_key(ctx, &addr, 9, 1)?;
            let _v046 = sdk::version::SdkV046Scope::enter(1);
            assert_eq!(all_accounts(ctx)?.len(), 1);
            Ok(())
        })
    }

    // Go (cosmos-sdk v0.52.8): `AppModule.InitGenesis` decodes the module's
    // genesis with `MustUnmarshalJSON`, and `ProtoCodec.UnmarshalJSON`
    // ends with `types.UnpackInterfaces`. `GenesisState.UnpackInterfaces`
    // unpacks each account with the same `Any` limits as a stored account
    // and the decode panics with the error. Read in the Go source, not run.
    #[test]
    fn genesis_account_key_is_bound_by_the_any_limits() -> Result<()> {
        use celestia_proto::cosmos::crypto::multisig::LegacyAminoPubKey;
        let genesis = |depth: usize| {
            let mut key = serde_json::json!(
                {"@type": "/cosmos.crypto.secp256k1.PubKey", "key": "A".repeat(44)}
            );
            for _ in 0..depth {
                key = serde_json::json!({
                    "@type": LegacyAminoPubKey::type_url(), "threshold": 1, "public_keys": [key],
                });
            }
            serde_json::json!({"params": {}, "accounts": [{
                "@type": "/cosmos.auth.v1beta1.BaseAccount",
                "address": sdk::address::to_bech32(sdk::address::ACC_PREFIX, &[9u8; 20]),
                "pub_key": key, "account_number": "0", "sequence": "0",
            }]})
        };
        with_ctx(|ctx| init_genesis(ctx, &genesis(8)))?;
        with_ctx(|ctx| {
            let err = init_genesis(ctx, &genesis(9)).expect_err("Go panics");
            assert!(err.is_panic(), "{err:?}");
            assert_eq!(err.log, "max depth exceeded");
            Ok(())
        })
    }

    // Found by `fuzz-diff deliver` across the v9 -> v10 upgrade
    // (security.md 72): a base account at the fibre address (v9 does not
    // block it) makes `GetModuleAccount` panic until the v10 handler
    // replaces it (queries between the switch and that handler).
    #[test]
    fn module_address_holding_a_base_account_panics() -> Result<()> {
        with_ctx(|ctx| {
            let addr = module_address("fibre");
            let acc = new_account_with_address(ctx, &addr)?;
            set_account(ctx, &acc)?;
            let e = get_module_account(ctx, "fibre").unwrap_err();
            assert_eq!(
                (e.codespace, e.code, &*e.log),
                ("undefined", 111_222, "account is not a module account")
            );
            Ok(())
        })
    }

    #[test]
    fn module_address_is_truncated_sha256() {
        // authtypes.NewModuleAddress("fee_collector")
        assert_eq!(
            bech32(&module_address(FEE_COLLECTOR)).unwrap(),
            "celestia17xpfvakm2amg962yls6f84z3kell8c5lpnjs3s"
        );
    }

    #[test]
    fn module_account_created_once_with_index() -> Result<()> {
        with_ctx(|ctx| {
            let m = get_module_account(ctx, FEE_COLLECTOR)?.unwrap();
            assert_eq!(m.base_account.as_ref().unwrap().account_number, 0);
            let again = get_module_account(ctx, FEE_COLLECTOR)?.unwrap();
            assert_eq!(m, again);
            assert_eq!(
                ctx.get(STORE_KEY, &number_key(0))?,
                Some(module_address(FEE_COLLECTOR))
            );
            assert_eq!(next_account_number(ctx)?, 1);
            assert!(get_module_account(ctx, "nope")?.is_none());
            Ok(())
        })
    }

    #[test]
    fn duplicate_numbers_are_sanitized() {
        let mk = |a: &str, n| {
            Account::Base(BaseAccount {
                address: a.into(),
                pub_key: None,
                account_number: n,
                sequence: 0,
            })
        };
        let out = sanitize_genesis_accounts(vec![mk("a", 0), mk("b", 0), mk("c", 0)]);
        let nums: Vec<_> = out.iter().map(Account::account_number).collect();
        assert_eq!(nums, vec![0, 1, 2]);
        assert_eq!(out[1].address_str(), "b");
    }
}
