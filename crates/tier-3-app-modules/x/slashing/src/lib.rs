//! `x/slashing` (celestiaorg/cosmos-sdk v0.52.12).
//!
//! Store layout: `0x00` params, `0x01 || len || consAddr` signing info,
//! `0x03 || len || consAddr` consensus pubkey (`Any`), `0x12 || len ||
//! consAddr || chunk (u64 LE)` missed-block bitmap chunks (bits-and-blooms
//! `bitset` binary encoding, 1024 bits per chunk).

use celestia_proto::Any;
use celestia_proto::cosmos::crypto::{ed25519, secp256k1};
use celestia_proto::cosmos::slashing::v1beta1 as pb;
use math::LegacyDec;
use prost::Message;
use protobuf_wkt::{Duration, Timestamp};
use sdk::error::sdk as errs;
use sdk::event::event;
use sdk::{Context, Result, SdkError};
use x_staking::addr::{PubKey, cons_from_string, cons_to_string};

/// Store key.
pub const STORE_KEY: &str = "slashing";
/// Module name (error codespace).
pub const MODULE_NAME: &str = "slashing";
/// Consensus version.
pub const CONSENSUS_VERSION: u64 = 4;
/// Bits per missed-block bitmap chunk.
pub const MISSED_BLOCK_BITMAP_CHUNK_SIZE: i64 = 1024;

const PARAMS: &[u8] = &[0x00];
const SIGNING_INFO: u8 = 0x01;
const ADDR_PUBKEY: u8 = 0x03;
const MISSED_BLOCK_BITMAP: u8 = 0x12;
const NEXT_MIGRATE_MISSED_BLOCKS: &[u8] = &[0xff];

/// `comet.BlockIDFlagAbsent`.
pub const BLOCK_ID_FLAG_ABSENT: i32 = 1;

macro_rules! slashing_errors {
    ($($name:ident = $code:expr, $desc:expr;)*) => {
        /// `x/slashing/types/errors.go`.
        pub mod errors {
            use sdk::SdkError;
            $(
                #[doc = $desc]
                #[must_use]
                pub fn $name() -> SdkError {
                    SdkError::new(crate::MODULE_NAME, $code, $desc)
                }
            )*
        }
    };
}

slashing_errors! {
    no_validator_for_address = 2, "address is not associated with any known validator";
    bad_validator_addr = 3, "validator does not exist for that address";
    validator_jailed = 4, "validator still jailed; cannot be unjailed";
    validator_not_jailed = 5, "validator not jailed; cannot be unjailed";
    missing_self_delegation = 6, "validator has no self-delegation; cannot be unjailed";
    self_delegation_too_low_to_unjail = 7, "validator's self delegation less than minimum; cannot be unjailed";
    no_signing_info_found = 8, "no validator signing info found";
    validator_tombstoned = 9, "validator already tombstoned";
}

fn lp_key(prefix: u8, addr: &[u8]) -> Vec<u8> {
    let mut k = vec![prefix];
    k.extend_from_slice(&sdk::codec::length_prefixed(addr));
    k
}

/// `ValidatorSigningInfoKey`.
#[must_use]
pub fn signing_info_key(cons: &[u8]) -> Vec<u8> {
    lp_key(SIGNING_INFO, cons)
}

/// `AddrPubkeyRelationKey`.
#[must_use]
pub fn addr_pubkey_key(addr: &[u8]) -> Vec<u8> {
    lp_key(ADDR_PUBKEY, addr)
}

/// `ValidatorMissedBlockBitmapPrefixKey`.
#[must_use]
pub fn missed_bitmap_prefix(cons: &[u8]) -> Vec<u8> {
    lp_key(MISSED_BLOCK_BITMAP, cons)
}

/// `ValidatorMissedBlockBitmapKey` (chunk index little-endian).
#[must_use]
pub fn missed_bitmap_key(cons: &[u8], chunk: i64) -> Vec<u8> {
    let mut k = missed_bitmap_prefix(cons);
    #[expect(
        clippy::cast_sign_loss,
        reason = "mirrors Go's uint64(chunk) in the key; chunk indices are never negative"
    )]
    k.extend_from_slice(&(chunk as u64).to_le_bytes());
    k
}

fn math_err(e: math::MathError) -> SdkError {
    sdk::error::go_panic(e.to_string())
}

fn decode<M: Message + Default>(b: &[u8]) -> Result<M> {
    M::decode(b).map_err(|e| errs::json_unmarshal(e.to_string()))
}

// ---- params ----

/// Slashing params.
#[derive(Debug, Clone, PartialEq)]
pub struct Params {
    /// Signed blocks window.
    pub signed_blocks_window: i64,
    /// Minimum fraction of signed blocks per window.
    pub min_signed_per_window: LegacyDec,
    /// Jail duration for downtime.
    pub downtime_jail_duration: Duration,
    /// Double-sign slash fraction.
    pub slash_fraction_double_sign: LegacyDec,
    /// Downtime slash fraction.
    pub slash_fraction_downtime: LegacyDec,
}

impl Params {
    /// From a stored/wire proto (`bytes` LegacyDec fields).
    pub fn from_wire(p: &pb::Params) -> Result<Self> {
        let d = |b: &[u8]| LegacyDec::unmarshal(b).map_err(math_err);
        Ok(Self {
            signed_blocks_window: p.signed_blocks_window,
            min_signed_per_window: d(&p.min_signed_per_window)?,
            downtime_jail_duration: p.downtime_jail_duration.unwrap_or_default(),
            slash_fraction_double_sign: d(&p.slash_fraction_double_sign)?,
            slash_fraction_downtime: d(&p.slash_fraction_downtime)?,
        })
    }

    /// Store encoding.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        pb::Params {
            signed_blocks_window: self.signed_blocks_window,
            min_signed_per_window: self.min_signed_per_window.marshal(),
            downtime_jail_duration: Some(self.downtime_jail_duration),
            slash_fraction_double_sign: self.slash_fraction_double_sign.marshal(),
            slash_fraction_downtime: self.slash_fraction_downtime.marshal(),
        }
        .encode_to_vec()
    }

    /// `Params.Validate` (unregistered errors in Go).
    pub fn validate(&self) -> Result<()> {
        self.validate_inner([false; 3])
    }

    /// `Params.Validate` while retaining nil LegacyDec fields from the wire.
    fn validate_wire(&self, wire: &pb::Params) -> Result<()> {
        self.validate_inner([
            wire.min_signed_per_window.is_empty(),
            wire.slash_fraction_double_sign.is_empty(),
            wire.slash_fraction_downtime.is_empty(),
        ])
    }

    fn validate_inner(&self, nil: [bool; 3]) -> Result<()> {
        let e = |s: String| Err(sdk::error::internal(s));
        if self.signed_blocks_window <= 0 {
            return e(format!(
                "signed blocks window must be positive: {}",
                self.signed_blocks_window
            ));
        }
        let one = LegacyDec::one();
        if nil[0] {
            return e("min signed per window cannot be nil: <nil>".into());
        }
        if self.min_signed_per_window.is_negative() {
            return e(format!(
                "min signed per window cannot be negative: {}",
                self.min_signed_per_window
            ));
        }
        if self.min_signed_per_window > one {
            return e(format!(
                "min signed per window too large: {}",
                self.min_signed_per_window
            ));
        }
        let jail = sdk::time::duration_nanos(&self.downtime_jail_duration);
        if jail <= 0 {
            // `%s` of a `time.Duration` (security.md 69).
            return e(format!(
                "downtime jail duration must be positive: {}",
                sdk::time::go_duration_string(jail)
            ));
        }
        if nil[1] {
            return e("double sign slash fraction cannot be nil: <nil>".into());
        }
        if self.slash_fraction_double_sign.is_negative() {
            return e(format!(
                "double sign slash fraction cannot be negative: {}",
                self.slash_fraction_double_sign
            ));
        }
        if self.slash_fraction_double_sign > one {
            return e(format!(
                "double sign slash fraction too large: {}",
                self.slash_fraction_double_sign
            ));
        }
        if nil[2] {
            return e("downtime slash fraction cannot be nil: <nil>".into());
        }
        if self.slash_fraction_downtime.is_negative() {
            return e(format!(
                "downtime slash fraction cannot be negative: {}",
                self.slash_fraction_downtime
            ));
        }
        if self.slash_fraction_downtime > one {
            return e(format!(
                "downtime slash fraction too large: {}",
                self.slash_fraction_downtime
            ));
        }
        Ok(())
    }

    /// `MinSignedPerWindow`.
    pub fn min_signed_per_window_blocks(&self) -> Result<i64> {
        self.min_signed_per_window
            .checked_mul_int64(self.signed_blocks_window)
            .and_then(|d| d.round_int64())
            .map_err(math_err)
    }
}

/// `GetParams` (zero params when unset).
pub fn get_params(ctx: &mut Context<'_>) -> Result<Params> {
    // cosmos-sdk v0.46 (app versions 1 to 3) keeps the params in the
    // x/params subspace `slashing`, which only its InitGenesis writes.
    if ctx.is_sdk_v046() {
        use x_params::v046::{get_dec, get_i64};
        let jail = get_i64(ctx, "slashing", "DowntimeJailDuration")?;
        return Ok(Params {
            signed_blocks_window: get_i64(ctx, "slashing", "SignedBlocksWindow")?,
            min_signed_per_window: get_dec(ctx, "slashing", "MinSignedPerWindow")?,
            downtime_jail_duration: Duration {
                seconds: jail / 1_000_000_000,
                nanos: i32::try_from(jail % 1_000_000_000)
                    .map_err(|e| errs::logic(e.to_string()))?,
            },
            slash_fraction_double_sign: get_dec(ctx, "slashing", "SlashFractionDoubleSign")?,
            slash_fraction_downtime: get_dec(ctx, "slashing", "SlashFractionDowntime")?,
        });
    }
    let b = ctx.get(STORE_KEY, PARAMS)?.unwrap_or_default();
    Params::from_wire(&decode(&b)?)
}

/// `SetParams`.
pub fn set_params(ctx: &mut Context<'_>, p: &Params) -> Result<()> {
    if ctx.is_sdk_v046() {
        // Subspace `slashing` (written by the v0.46 InitGenesis).
        return Ok(());
    }
    ctx.set(STORE_KEY, PARAMS.to_vec(), p.encode())
}

// ---- signing info ----

/// `ValidatorSigningInfo`.
#[derive(Debug, Clone, PartialEq)]
pub struct SigningInfo {
    /// Consensus address (bech32).
    pub address: String,
    /// Start height.
    pub start_height: i64,
    /// Index offset into the signed blocks window.
    pub index_offset: i64,
    /// Jailed until.
    pub jailed_until: Timestamp,
    /// Tombstoned.
    pub tombstoned: bool,
    /// Missed blocks counter.
    pub missed_blocks_counter: i64,
}

impl SigningInfo {
    fn from_proto(p: &pb::ValidatorSigningInfo) -> Self {
        Self {
            address: p.address.clone(),
            start_height: p.start_height,
            index_offset: p.index_offset,
            jailed_until: p.jailed_until.unwrap_or_else(sdk::time::go_zero),
            tombstoned: p.tombstoned,
            missed_blocks_counter: p.missed_blocks_counter,
        }
    }

    fn encode(&self) -> Vec<u8> {
        pb::ValidatorSigningInfo {
            address: self.address.clone(),
            start_height: self.start_height,
            index_offset: self.index_offset,
            jailed_until: Some(self.jailed_until),
            tombstoned: self.tombstoned,
            missed_blocks_counter: self.missed_blocks_counter,
        }
        .encode_to_vec()
    }
}

/// `GetValidatorSigningInfo` (`None` for `ErrNoSigningInfoFound`).
pub fn get_signing_info(ctx: &mut Context<'_>, cons: &[u8]) -> Result<Option<SigningInfo>> {
    ctx.get(STORE_KEY, &signing_info_key(cons))?
        .map(|b| Ok(SigningInfo::from_proto(&decode(&b)?)))
        .transpose()
}

/// `SetValidatorSigningInfo`.
pub fn set_signing_info(ctx: &mut Context<'_>, cons: &[u8], info: &SigningInfo) -> Result<()> {
    ctx.set(STORE_KEY, signing_info_key(cons), info.encode())
}

// ---- missed blocks bitmap ----

const CHUNK_WORDS: usize = 16;

/// Decodes a bitset chunk (`bitset.UnmarshalBinary`).
fn decode_chunk(b: &[u8]) -> Result<[u64; CHUNK_WORDS]> {
    let mut words = [0u64; CHUNK_WORDS];
    let len = b
        .get(..8)
        .and_then(|x| x.try_into().ok())
        .map(u64::from_be_bytes)
        .ok_or_else(|| errs::logic("failed to decode bitmap chunk"))?;
    let n = usize::try_from(len.div_ceil(64)).unwrap_or(usize::MAX);
    for (i, w) in words.iter_mut().enumerate().take(n.min(CHUNK_WORDS)) {
        *w = b
            .get(8 + 8 * i..16 + 8 * i)
            .and_then(|x| x.try_into().ok())
            .map(u64::from_be_bytes)
            .ok_or_else(|| errs::logic("failed to decode bitmap chunk"))?;
    }
    Ok(words)
}

/// Encodes a 1024-bit chunk (`bitset.MarshalBinary`).
fn encode_chunk(words: &[u64; CHUNK_WORDS]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + 8 * CHUNK_WORDS);
    out.extend_from_slice(&(MISSED_BLOCK_BITMAP_CHUNK_SIZE as u64).to_be_bytes());
    for w in words {
        out.extend_from_slice(&w.to_be_bytes());
    }
    out
}

fn bit_pos(index: i64) -> (i64, usize, u32) {
    let chunk = index / MISSED_BLOCK_BITMAP_CHUNK_SIZE;
    let bit = usize::try_from(index % MISSED_BLOCK_BITMAP_CHUNK_SIZE).unwrap_or(0);
    (chunk, bit / 64, u32::try_from(bit % 64).unwrap_or(0))
}

/// `GetMissedBlockBitmapValue`.
pub fn get_missed_block(ctx: &mut Context<'_>, cons: &[u8], index: i64) -> Result<bool> {
    let (chunk, word, bit) = bit_pos(index);
    let words = match ctx.get(STORE_KEY, &missed_bitmap_key(cons, chunk))? {
        Some(b) => decode_chunk(&b)?,
        None => [0; CHUNK_WORDS],
    };
    Ok(words[word] >> bit & 1 == 1)
}

/// `SetMissedBlockBitmapValue`.
pub fn set_missed_block(
    ctx: &mut Context<'_>,
    cons: &[u8],
    index: i64,
    missed: bool,
) -> Result<()> {
    let (chunk, word, bit) = bit_pos(index);
    let key = missed_bitmap_key(cons, chunk);
    let mut words = match ctx.get(STORE_KEY, &key)? {
        Some(b) => decode_chunk(&b)?,
        None => [0; CHUNK_WORDS],
    };
    if missed {
        words[word] |= 1 << bit;
    } else {
        words[word] &= !(1 << bit);
    }
    ctx.set(STORE_KEY, key, encode_chunk(&words))
}

/// `DeleteMissedBlockBitmap`.
pub fn delete_missed_block_bitmap(ctx: &mut Context<'_>, cons: &[u8]) -> Result<()> {
    let mut it = ctx.prefix_iter(STORE_KEY, &missed_bitmap_prefix(cons))?;
    while let Some((k, _)) = it.next(ctx)? {
        ctx.delete(STORE_KEY, &k)?;
    }
    Ok(())
}

// ---- pubkeys ----

fn pubkey_any(pk: &PubKey) -> Any {
    match pk {
        PubKey::Ed25519(k) => Any::pack(&ed25519::PubKey { key: k.clone() }),
        PubKey::Secp256k1(k) => Any::pack(&secp256k1::PubKey { key: k.clone() }),
    }
}

/// `AddPubkey`.
pub fn add_pubkey(ctx: &mut Context<'_>, pk: &PubKey) -> Result<()> {
    let bz = pubkey_any(pk).encode_to_vec();
    ctx.set(STORE_KEY, addr_pubkey_key(&pk.address()?), bz)
}

// ---- infractions ----

/// `HandleValidatorSignature`.
pub fn handle_validator_signature(
    ctx: &mut Context<'_>,
    cons: &[u8],
    power: i64,
    block_id_flag: i32,
) -> Result<()> {
    let height = ctx.header.height;
    let v = x_staking::store::get_validator_by_cons_addr(ctx, cons)?
        .ok_or_else(x_staking::errors::no_validator_found)?;
    if v.jailed {
        return Ok(());
    }
    let mut info = get_signing_info(ctx, cons)?.ok_or_else(errors::no_signing_info_found)?;
    let window = get_params(ctx)?.signed_blocks_window;
    if window == 0 {
        return Err(sdk::error::go_panic("integer divide by zero"));
    }
    // Go `int64` arithmetic wraps (`MinInt64 % -1` is 0 in Go).
    let index = info.index_offset.wrapping_rem(window);
    info.index_offset = info.index_offset.wrapping_add(1);
    let previous = get_missed_block(ctx, cons, index)
        .map_err(|e| e.wrap("failed to get the validator's bitmap value"))?;
    let missed = block_id_flag == BLOCK_ID_FLAG_ABSENT;
    if !previous && missed {
        set_missed_block(ctx, cons, index, true)?;
        info.missed_blocks_counter = info.missed_blocks_counter.wrapping_add(1);
    } else if previous && !missed {
        set_missed_block(ctx, cons, index, false)?;
        info.missed_blocks_counter = info.missed_blocks_counter.wrapping_sub(1);
    }
    let min_signed = get_params(ctx)?.min_signed_per_window_blocks()?;
    let cons_str = cons_to_string(cons)?;
    if missed {
        ctx.events.emit(event(
            "liveness",
            [
                ("address", cons_str.clone()),
                ("missed_blocks", info.missed_blocks_counter.to_string()),
                ("height", height.to_string()),
            ],
        ));
    }
    // Go: `int64` sums that wrap; a window near `MaxInt64` (any positive
    // window passes validation) gives a negative minimum height (#1105).
    let min_height = info.start_height.wrapping_add(window);
    let max_missed = window.wrapping_sub(min_signed);
    if height > min_height && info.missed_blocks_counter > max_missed {
        let v = x_staking::store::get_validator_by_cons_addr(ctx, cons)?
            .ok_or_else(x_staking::errors::no_validator_found)?;
        if !v.jailed {
            let distribution_height = height.wrapping_sub(1).wrapping_sub(1);
            let fraction = get_params(ctx)?.slash_fraction_downtime;
            let burned = x_staking::slash(ctx, cons, distribution_height, power, &fraction)?;
            ctx.events.emit(event(
                "slash",
                [
                    ("address", cons_str.clone()),
                    ("power", power.to_string()),
                    ("reason", "missing_signature".to_owned()),
                    ("jailed", cons_str.clone()),
                    ("burned_coins", burned.to_string()),
                ],
            ));
            // Go ignores the error of `sk.Jail` here.
            let _ = x_staking::jail(ctx, cons);
            let jail = get_params(ctx)?.downtime_jail_duration;
            info.jailed_until = sdk::time::add_duration(&ctx.header.time, &jail);
            info.missed_blocks_counter = 0;
            info.index_offset = 0;
            delete_missed_block_bitmap(ctx, cons)?;
        }
    }
    set_signing_info(ctx, cons, &info)
}

// ---- cosmos-sdk v0.46 (app versions 1 to 3) ----

/// cosmos-sdk v0.46 `ValidatorMissedBlockBitArrayKeyPrefix`.
const V046_MISSED_BLOCK_BIT_ARRAY: u8 = 0x02;

/// cosmos-sdk v0.46 `ValidatorMissedBlockBitArrayKey`: one key per index
/// of the signed blocks window (index little-endian).
#[must_use]
pub fn v046_missed_block_key(cons: &[u8], index: i64) -> Vec<u8> {
    let mut k = lp_key(V046_MISSED_BLOCK_BIT_ARRAY, cons);
    #[expect(
        clippy::cast_sign_loss,
        reason = "mirrors Go's uint64(index) in the key; indices are never negative"
    )]
    k.extend_from_slice(&(index as u64).to_le_bytes());
    k
}

/// cosmos-sdk v0.46 `GetValidatorMissedBlockBitArray` (a
/// `gogotypes.BoolValue`; absent is not missed).
fn v046_missed_block(ctx: &mut Context<'_>, cons: &[u8], index: i64) -> Result<bool> {
    Ok(ctx
        .get(STORE_KEY, &v046_missed_block_key(cons, index))?
        .map(|b| decode::<protobuf_wkt::BoolValue>(&b))
        .transpose()?
        .is_some_and(|v| v.value))
}

/// cosmos-sdk v0.46 `SetValidatorMissedBlockBitArray` (`false` encodes
/// as an empty value).
fn v046_set_missed_block(
    ctx: &mut Context<'_>,
    cons: &[u8],
    index: i64,
    missed: bool,
) -> Result<()> {
    let v = protobuf_wkt::BoolValue { value: missed }.encode_to_vec();
    ctx.set(STORE_KEY, v046_missed_block_key(cons, index), v)
}

/// A cosmos-sdk v0.46 slashing parameter (`k.paramspace.Get`: one
/// metered read per call, as Go reads them).
fn v046_window(ctx: &mut Context<'_>) -> Result<i64> {
    x_params::v046::get_i64(ctx, "slashing", "SignedBlocksWindow")
}

fn v046_slash_fraction_downtime(ctx: &mut Context<'_>) -> Result<LegacyDec> {
    x_params::v046::get_dec(ctx, "slashing", "SlashFractionDowntime")
}

/// cosmos-sdk v0.46 `MinSignedPerWindow`: reads `MinSignedPerWindow`,
/// then `SignedBlocksWindow`.
fn v046_min_signed_per_window(ctx: &mut Context<'_>) -> Result<i64> {
    let min = x_params::v046::get_dec(ctx, "slashing", "MinSignedPerWindow")?;
    let window = v046_window(ctx)?;
    min.checked_mul_int64(window)
        .and_then(|d| d.round_int64())
        .map_err(math_err)
}

/// cosmos-sdk v0.46 `clearValidatorMissedBlockBitArray`: deletes every
/// per-index key of `cons`.
fn v046_clear_missed_blocks(ctx: &mut Context<'_>, cons: &[u8]) -> Result<()> {
    let prefix = lp_key(V046_MISSED_BLOCK_BIT_ARRAY, cons);
    let mut it = ctx.prefix_iter(STORE_KEY, &prefix)?;
    while let Some((k, _)) = it.next(ctx)? {
        ctx.delete(STORE_KEY, &k)?;
    }
    Ok(())
}

/// cosmos-sdk v0.46 `HandleValidatorSignature`: unlike v0.50 it requires
/// the validator's pubkey rather than the validator, does not skip a
/// jailed validator, and stores one key per missed index. The store reads
/// follow Go's order (each parameter getter is its own metered read;
/// the BeginBlocker's gas lands on the block context's meter).
fn v046_handle_validator_signature(
    ctx: &mut Context<'_>,
    cons: &[u8],
    power: i64,
    signed: bool,
) -> Result<()> {
    let height = ctx.header.height;
    let cons_str = cons_to_string(cons)?;
    // `GetPubkey`: a read; an absent relation fails to unmarshal (panic).
    if ctx.get(STORE_KEY, &addr_pubkey_key(cons))?.is_none() {
        return Err(errs::logic(format!(
            "Validator consensus-address {cons_str} not found"
        )));
    }
    let mut info = get_signing_info(ctx, cons)?.ok_or_else(|| {
        errs::logic(format!(
            "Expected signing info for validator {cons_str} but not found"
        ))
    })?;
    let window = v046_window(ctx)?;
    if window == 0 {
        return Err(errs::logic("integer divide by zero"));
    }
    // Go `int64` arithmetic wraps (`MinInt64 % -1` is 0 in Go).
    let index = info.index_offset.wrapping_rem(window);
    info.index_offset = info.index_offset.wrapping_add(1);
    let previous = v046_missed_block(ctx, cons, index)?;
    let missed = !signed;
    if !previous && missed {
        v046_set_missed_block(ctx, cons, index, true)?;
        info.missed_blocks_counter = info.missed_blocks_counter.wrapping_add(1);
    } else if previous && !missed {
        v046_set_missed_block(ctx, cons, index, false)?;
        info.missed_blocks_counter = info.missed_blocks_counter.wrapping_sub(1);
    }
    let min_signed = v046_min_signed_per_window(ctx)?;
    if missed {
        ctx.events.emit(event(
            "liveness",
            [
                ("address", cons_str.clone()),
                ("missed_blocks", info.missed_blocks_counter.to_string()),
                ("height", height.to_string()),
            ],
        ));
    }
    // Go `int64` arithmetic wraps (#1105).
    let min_height = info.start_height.wrapping_add(v046_window(ctx)?);
    let max_missed = v046_window(ctx)?.wrapping_sub(min_signed);
    if height > min_height && info.missed_blocks_counter > max_missed {
        let v = x_staking::store::get_validator_by_cons_addr(ctx, cons)?;
        // A missing or jailed validator is only logged in Go.
        if v.is_some_and(|v| !v.jailed) {
            // `height - ValidatorUpdateDelay - 1`.
            let distribution_height = height.wrapping_sub(1).wrapping_sub(1);
            let fraction = v046_slash_fraction_downtime(ctx)?;
            let burned = x_staking::slash(ctx, cons, distribution_height, power, &fraction)?;
            ctx.events.emit(event(
                "slash",
                [
                    ("address", cons_str.clone()),
                    ("power", power.to_string()),
                    ("reason", "missing_signature".to_owned()),
                    ("jailed", cons_str.clone()),
                    ("burned_coins", burned.to_string()),
                ],
            ));
            // `sk.Jail`: `mustGetValidatorByConsAddr`, then `jailValidator`
            // (a Go panic for an already jailed validator).
            x_staking::jail(ctx, cons)?;
            let jail = x_params::v046::get_i64(ctx, "slashing", "DowntimeJailDuration")?;
            let jail = Duration {
                seconds: jail / 1_000_000_000,
                nanos: i32::try_from(jail % 1_000_000_000)
                    .map_err(|e| errs::logic(e.to_string()))?,
            };
            info.jailed_until = sdk::time::add_duration(&ctx.header.time, &jail);
            info.missed_blocks_counter = 0;
            info.index_offset = 0;
            v046_clear_missed_blocks(ctx, cons)?;
            // The log line's `SlashFractionDowntime(ctx).String()` argument
            // is evaluated (a metered read) whatever the log level.
            v046_slash_fraction_downtime(ctx)?;
        }
    }
    set_signing_info(ctx, cons, &info)
}

/// cosmos-sdk v0.46 `BeginBlocker`: every vote of the last commit, signed
/// unless its flag is absent.
fn v046_begin_block(ctx: &mut Context<'_>) -> Result<()> {
    for vote in ctx.vote_infos.clone() {
        let (addr, power) = vote
            .validator
            .as_ref()
            .map_or((Vec::new(), 0), |v| (v.address.clone(), v.power));
        v046_handle_validator_signature(
            ctx,
            &addr,
            power,
            vote.block_id_flag != BLOCK_ID_FLAG_ABSENT,
        )?;
    }
    Ok(())
}

/// slashing v0.46 missed-block bit array prefix (and v0.50 bitmap prefix).
const LEGACY_MISSED_BLOCKS_PREFIX: u8 = 0x02;
/// `Migrate3to4` and `RemoveLegacyValidatorMissedBlocks` handle at most 10
/// signing infos per call.
const MISSED_BLOCKS_MIGRATION_LIMIT: usize = 10;

/// `migrations/v4.Migrate(ctx, store, index, 10)` of celestiaorg cosmos-sdk
/// v1.29.4-sdk-v0.50.14: from `index` (a signing-info key without its
/// 0x01 prefix, or the start), each signing info's v0.46 missed-block
/// entries are deleted; after 10 the next key goes to the cursor 0xFF, and
/// when the walk ends first the cursor is deleted.
///
/// The iterator runs over the store prefixed with 0x01, so each key is
/// `len || address`, but `ValidatorSigningInfoAddress` drops two bytes
/// (`key[2:]`): the address loses its first byte, and the deleted prefix
/// (`0x02 || len(short) || short`) matches no v0.46 entry, whose length
/// byte is the full address length.
pub fn remove_legacy_missed_blocks(ctx: &mut Context<'_>, index: Option<&[u8]>) -> Result<()> {
    // The signing infos to walk and the next one, whose key becomes the
    // cursor; the iterator starts at `index`.
    let first = [&[0x01][..], index.unwrap_or_default()].concat();
    let end = sdk::context::prefix_end(&[0x01]);
    let mut keys = Vec::new();
    {
        let mut it = ctx.range_iter(STORE_KEY, Some(&first), end.as_deref())?;
        while keys.len() <= MISSED_BLOCKS_MIGRATION_LIMIT {
            let Some((k, _)) = it.next(ctx)? else { break };
            keys.push(k[1..].to_vec());
        }
    }
    for (i, key) in keys.iter().enumerate() {
        if i >= MISSED_BLOCKS_MIGRATION_LIMIT {
            return ctx.set(STORE_KEY, NEXT_MIGRATE_MISSED_BLOCKS.to_vec(), key.clone());
        }
        if key.len() < 3 {
            return Err(errs::logic(format!(
                "key length should be at least 3; got {}",
                key.len()
            )));
        }
        let short = &key[2..];
        let len = u8::try_from(short.len()).map_err(|_| errs::logic("address too long"))?;
        let prefix = [&[LEGACY_MISSED_BLOCKS_PREFIX, len][..], short].concat();
        let mut doomed = Vec::new();
        {
            let mut it = ctx.prefix_iter(STORE_KEY, &prefix)?;
            while let Some((k, _)) = it.next(ctx)? {
                doomed.push(k);
            }
        }
        for k in doomed {
            ctx.delete(STORE_KEY, &k)?;
        }
    }
    ctx.delete(STORE_KEY, NEXT_MIGRATE_MISSED_BLOCKS)
}

/// `BeginBlocker`.
pub fn begin_block(ctx: &mut Context<'_>) -> Result<()> {
    if ctx.is_sdk_v046() {
        return v046_begin_block(ctx);
    }
    for vote in ctx.vote_infos.clone() {
        let (addr, power) = vote
            .validator
            .as_ref()
            .map_or((Vec::new(), 0), |v| (v.address.clone(), v.power));
        handle_validator_signature(ctx, &addr, power, vote.block_id_flag)?;
    }
    // `RemoveLegacyValidatorMissedBlocks`: the v4 migration continues from
    // its cursor (a chain that never ran the v0.46 to v0.50 upgrade has none).
    match ctx.get(STORE_KEY, NEXT_MIGRATE_MISSED_BLOCKS)? {
        Some(index) => remove_legacy_missed_blocks(ctx, Some(&index)),
        None => Ok(()),
    }
}

// ---- hooks ----

/// Slashing staking hooks.
#[derive(Debug, Clone, Copy, Default)]
pub struct Hooks;

impl x_staking::StakingHooks for Hooks {
    fn after_validator_bonded(
        &self,
        ctx: &mut Context<'_>,
        cons: &[u8],
        _val: &[u8],
    ) -> Result<()> {
        let height = ctx.header.height;
        let info = match get_signing_info(ctx, cons)? {
            Some(mut i) => {
                i.start_height = height;
                i
            }
            None => SigningInfo {
                address: cons_to_string(cons)?,
                start_height: height,
                index_offset: 0,
                jailed_until: sdk::time::unix_epoch(),
                tombstoned: false,
                missed_blocks_counter: 0,
            },
        };
        set_signing_info(ctx, cons, &info)
    }

    fn after_validator_removed(
        &self,
        ctx: &mut Context<'_>,
        cons: &[u8],
        _val: &[u8],
    ) -> Result<()> {
        ctx.delete(STORE_KEY, &addr_pubkey_key(cons))
    }

    fn after_validator_created(&self, ctx: &mut Context<'_>, val: &[u8]) -> Result<()> {
        let v = x_staking::store::validator(ctx, val)?;
        add_pubkey(ctx, &v.pubkey()?)
    }
}

// ---- genesis ----

fn normalize_dec_bytes(v: &mut serde_json::Value, field: &str) -> Result<()> {
    if let Some(s) = v.get(field).and_then(serde_json::Value::as_str) {
        let b = math::legacy_dec_json_to_proto_bytes(s)
            .map_err(|e| errs::json_unmarshal(e.to_string()))?;
        v[field] = serde_json::Value::String(encoding::base64::encode_standard(&b));
    }
    Ok(())
}

/// Rewrites the `LegacyDec` `bytes` params fields of proto3 JSON (decimal
/// strings in Go's JSON) into base64 of their wire text.
pub fn normalize_params_json(params: &mut serde_json::Value) -> Result<()> {
    for f in [
        "min_signed_per_window",
        "slash_fraction_double_sign",
        "slash_fraction_downtime",
    ] {
        normalize_dec_bytes(params, f)?;
    }
    Ok(())
}

/// `ExportGenesis`: params, signing infos (address order) and each
/// validator's missed blocks. Like Go's `IterateMissedBlockBitmap`, the
/// missed-block index counts bits across the stored chunks in key order.
pub fn export_genesis(ctx: &mut Context<'_>) -> Result<pb::GenesisState> {
    let params = decode::<pb::Params>(&ctx.get(STORE_KEY, PARAMS)?.unwrap_or_default())?;
    let mut infos = Vec::new();
    let mut it = ctx.prefix_iter(STORE_KEY, &[SIGNING_INFO])?;
    while let Some((k, v)) = it.next(ctx)? {
        let cons = k.get(2..).unwrap_or_default().to_vec();
        infos.push((cons, decode::<pb::ValidatorSigningInfo>(&v)?));
    }
    let mut signing_infos = Vec::new();
    let mut missed_blocks = Vec::new();
    for (cons, info) in infos {
        let address = cons_to_string(&cons)?;
        let mut missed = Vec::new();
        let mut index = 0i64;
        let mut it = ctx.prefix_iter(STORE_KEY, &missed_bitmap_prefix(&cons))?;
        while let Some((_, v)) = it.next(ctx)? {
            let words = decode_chunk(&v)?;
            for i in 0..MISSED_BLOCK_BITMAP_CHUNK_SIZE {
                let bit = usize::try_from(i).unwrap_or(0);
                if words[bit / 64] >> (bit % 64) & 1 == 1 {
                    missed.push(pb::MissedBlock {
                        index,
                        missed: true,
                    });
                }
                index += 1;
            }
        }
        signing_infos.push(pb::SigningInfo {
            address: address.clone(),
            validator_signing_info: Some(info),
        });
        missed_blocks.push(pb::ValidatorMissedBlocks {
            address,
            missed_blocks: missed,
        });
    }
    Ok(pb::GenesisState {
        params: Some(params),
        signing_infos,
        missed_blocks,
    })
}

/// `InitGenesis`.
pub fn init_genesis(ctx: &mut Context<'_>, genesis: &serde_json::Value) -> Result<()> {
    let mut g = genesis.clone();
    if let Some(p) = g.get_mut("params") {
        normalize_params_json(p)?;
    }
    let gs: pb::GenesisState =
        serde_json::from_value(g).map_err(|e| errs::json_unmarshal(e.to_string()))?;
    for v in x_staking::store::get_all_validators(ctx)? {
        add_pubkey(ctx, &v.pubkey()?)?;
    }
    for si in &gs.signing_infos {
        let cons = cons_from_string(&si.address)?;
        let info = SigningInfo::from_proto(&si.validator_signing_info.clone().unwrap_or_default());
        set_signing_info(ctx, &cons, &info)?;
    }
    for mb in &gs.missed_blocks {
        let cons = cons_from_string(&mb.address)?;
        for b in &mb.missed_blocks {
            set_missed_block(ctx, &cons, b.index, b.missed)?;
        }
    }
    set_params(ctx, &Params::from_wire(&gs.params.unwrap_or_default())?)
}

// ---- msgs ----

/// `AttributeValueDoubleSign`.
pub const REASON_DOUBLE_SIGN: &str = "double_sign";

/// `Keeper.SlashWithInfractionReason`: slashes through staking and emits
/// the `slash` event with `reason`.
pub fn slash_with_reason(
    ctx: &mut Context<'_>,
    cons: &[u8],
    fraction: &LegacyDec,
    power: i64,
    distribution_height: i64,
    reason: &str,
) -> Result<()> {
    let burned = x_staking::slash(ctx, cons, distribution_height, power, fraction)?;
    ctx.events.emit(event(
        "slash",
        [
            ("address", cons_to_string(cons)?),
            ("power", power.to_string()),
            ("reason", reason.to_owned()),
            ("burned_coins", burned.to_string()),
        ],
    ));
    Ok(())
}

/// `Keeper.Jail` (the staking error is ignored, as in Go).
pub fn jail(ctx: &mut Context<'_>, cons: &[u8]) -> Result<()> {
    let _ = x_staking::jail(ctx, cons);
    ctx.events
        .emit(event("slash", [("jailed", cons_to_string(cons)?)]));
    Ok(())
}

/// `Keeper.JailUntil`.
pub fn jail_until(ctx: &mut Context<'_>, cons: &[u8], until: &Timestamp) -> Result<()> {
    let mut info = get_signing_info(ctx, cons)?.ok_or_else(|| {
        errors::no_signing_info_found()
            .wrap("cannot jail validator that does not have any signing information")
    })?;
    info.jailed_until = *until;
    set_signing_info(ctx, cons, &info)
}

/// `Keeper.Tombstone`.
pub fn tombstone(ctx: &mut Context<'_>, cons: &[u8]) -> Result<()> {
    let mut info = get_signing_info(ctx, cons)?.ok_or_else(|| {
        errors::no_signing_info_found()
            .wrap("cannot tombstone validator that does not have any signing information")
    })?;
    if info.tombstoned {
        return Err(errors::validator_tombstoned()
            .wrap("cannot tombstone validator that is already tombstoned"));
    }
    info.tombstoned = true;
    set_signing_info(ctx, cons, &info)
}

/// `Unjail`.
pub fn unjail(ctx: &mut Context<'_>, val: &[u8]) -> Result<()> {
    let v = x_staking::store::validator(ctx, val)?;
    let self_del = x_staking::store::get_delegation(ctx, val, val)?
        .ok_or_else(x_staking::errors::no_delegation)?;
    let tokens = v.tokens_from_shares(&self_del.shares)?.truncate_int();
    if tokens < v.min_self_delegation {
        return Err(errors::self_delegation_too_low_to_unjail()
            .wrap(format!("{tokens} less than {}", v.min_self_delegation)));
    }
    if !v.jailed {
        return Err(errors::validator_not_jailed());
    }
    let cons = v.cons_addr()?;
    if let Some(info) = get_signing_info(ctx, &cons)? {
        if info.tombstoned {
            return Err(errors::validator_jailed());
        }
        if sdk::time::before(&ctx.header.time, &info.jailed_until) {
            return Err(errors::validator_jailed());
        }
    }
    x_staking::unjail(ctx, &cons)
}

/// `MsgUnjail`.
pub fn handle_unjail(ctx: &mut Context<'_>, msg: &pb::MsgUnjail) -> Result<pb::MsgUnjailResponse> {
    let val = x_staking::addr::val_from_string(&msg.validator_addr)
        .map_err(|e| errs::invalid_address(format!("validator input address: {}", e.log)))?;
    unjail(ctx, &val)?;
    Ok(pb::MsgUnjailResponse {})
}

/// `MsgUpdateParams`.
pub fn handle_update_params(
    ctx: &mut Context<'_>,
    msg: &pb::MsgUpdateParams,
) -> Result<pb::MsgUpdateParamsResponse> {
    let authority = x_staking::msgs::gov_authority()?;
    if authority != msg.authority {
        return Err(x_staking::errors::gov_invalid_signer().wrap(format!(
            "invalid authority; expected {authority}, got {}",
            msg.authority
        )));
    }
    let wire = msg.params.clone().unwrap_or_default();
    let p = Params::from_wire(&wire)?;
    p.validate_wire(&wire)?;
    set_params(ctx, &p)?;
    Ok(pb::MsgUpdateParamsResponse {})
}

#[cfg(test)]
mod tests;
