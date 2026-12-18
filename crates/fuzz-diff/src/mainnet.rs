//! Mainnet-shaped genesis state (MILESTONES F1.6, `docs/mainnet-shaped-state.md`).
//!
//! The differential harnesses start from a recorded devnet `InitChain`
//! (one validator, a few accounts). `FUZZ_MAINNET=<scale>` replaces its app
//! state with one shaped like Celestia Mainnet before both apps see it:
//! Mainnet's validator count, per-validator stake and delegation, unbonding
//! and redelegation counts (`fixtures/mainnet-shape.json`), jailed and
//! tombstoned validators, IBC clients / connections / channels with packet
//! state and channel capabilities, IBC vouchers and escrow, vesting
//! accounts, finished governance proposals, a fractional community pool and
//! fractional delegation shares on slashed validators. Accounts,
//! delegations and unbonding delegations are multiplied by the scale; the
//! other counts are Mainnet's. Every address, key and amount comes from a
//! seeded generator, so a run is reproducible from its seed and holds no
//! data of real accounts.
//!
//! All validators enter genesis unbonded, as a `gentx` validator does, and
//! the staking module bonds the top ones in `InitChain` (running the
//! distribution and slashing hooks in both apps). The devnet `gentx`
//! validators become ordinary genesis validators, since staking and genutil
//! cannot both return validator updates. The request's validator list is
//! cleared so the apps choose the set (CometBFT accepts an empty genesis
//! validator list).

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Context as _;
use celestia_proto::celestia_core_proto::abci;
use serde_json::{Value, json};

/// One Mainnet validator row of `fixtures/mainnet-shape.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatorRow {
    /// The validator's tokens (utia).
    pub tokens: u128,
    /// Delegations to it.
    pub delegations: usize,
    /// Unbonding delegations from it.
    pub unbonding: usize,
    /// Redelegations with it as the source.
    pub redelegations: usize,
    /// Jailed: it does not bond at genesis.
    pub jailed: bool,
}

/// The counts the generated state has.
#[derive(Clone, Debug, PartialEq)]
pub struct Shape {
    /// One row per validator, by tokens.
    pub validators: Vec<ValidatorRow>,
    /// Accounts (at least the delegators and the vesting accounts).
    pub accounts: usize,
    /// IBC Tendermint clients.
    pub ibc_clients: usize,
    /// IBC connections.
    pub ibc_connections: usize,
    /// IBC transfer channels.
    pub ibc_channels: usize,
    /// Finished governance proposals.
    pub gov_proposals: usize,
    /// IBC voucher denominations held by accounts.
    pub voucher_denoms: usize,
    /// Vesting accounts.
    pub vesting_accounts: usize,
}

/// What a patch added, for the run log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Validators in genesis (gentx validators and Mainnet rows).
    pub validators: usize,
    /// Of which jailed.
    pub jailed_validators: usize,
    /// Delegations.
    pub delegations: usize,
    /// Unbonding delegations.
    pub unbonding_delegations: usize,
    /// Their entries.
    pub unbonding_entries: usize,
    /// Redelegations.
    pub redelegations: usize,
    /// Accounts added.
    pub accounts: usize,
    /// Of which vesting accounts.
    pub vesting_accounts: usize,
    /// IBC clients added.
    pub ibc_clients: usize,
    /// IBC connections added.
    pub ibc_connections: usize,
    /// IBC channels added.
    pub ibc_channels: usize,
    /// Governance proposals added.
    pub gov_proposals: usize,
    /// Gentxs turned into genesis validators.
    pub gentxs_converted: usize,
    /// Size of the patched app state JSON.
    pub app_state_bytes: usize,
    /// The operator addresses of the converted gentx validators (the
    /// recording's own validators, which sign every recorded block).
    pub gentx_validators: Vec<String>,
}

impl std::fmt::Display for Summary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "mainnet-shaped state: {} validators ({} jailed), {} delegations, {} unbonding delegations ({} entries), {} redelegations, {} accounts ({} vesting), {} IBC clients, {} connections, {} channels, {} proposals, {} gentxs converted, {} app state bytes",
            self.validators,
            self.jailed_validators,
            self.delegations,
            self.unbonding_delegations,
            self.unbonding_entries,
            self.redelegations,
            self.accounts,
            self.vesting_accounts,
            self.ibc_clients,
            self.ibc_connections,
            self.ibc_channels,
            self.gov_proposals,
            self.gentxs_converted,
            self.app_state_bytes
        )
    }
}

/// Vesting accounts on Mainnet were not counted (no query lists them);
/// this is an estimate, see the design note.
const VESTING_ACCOUNTS: usize = 500;
/// Mainnet's unbonding period: queued entries complete within it.
const UNBONDING_SECONDS: i64 = 21 * 86_400;
/// Mainnet's community pool, in utia (order of magnitude).
const COMMUNITY_POOL_UTIA: u128 = 30_000_000_000_000;
const ATTO: u128 = 1_000_000_000_000_000_000;
const DENOM: &str = "utia";

#[derive(serde::Deserialize)]
struct Fixture {
    counts: FixtureCounts,
    validators: Vec<(String, usize, usize, usize, bool, u8)>,
}

#[derive(serde::Deserialize)]
struct FixtureCounts {
    accounts: usize,
    ibc_clients: usize,
    ibc_connections: usize,
    ibc_channels: usize,
    gov_proposals: usize,
    supply_denoms: usize,
}

impl Shape {
    /// The full Mainnet counts of the fixture.
    pub fn mainnet() -> anyhow::Result<Self> {
        let f: Fixture = serde_json::from_str(include_str!("../fixtures/mainnet-shape.json"))?;
        let validators = f
            .validators
            .into_iter()
            .map(
                |(tokens, delegations, unbonding, redelegations, jailed, _)| {
                    Ok(ValidatorRow {
                        tokens: tokens.parse().context("validator tokens")?,
                        delegations,
                        unbonding,
                        redelegations,
                        jailed,
                    })
                },
            )
            .collect::<anyhow::Result<_>>()?;
        Ok(Self {
            validators,
            accounts: f.counts.accounts,
            ibc_clients: f.counts.ibc_clients,
            ibc_connections: f.counts.ibc_connections,
            ibc_channels: f.counts.ibc_channels,
            gov_proposals: f.counts.gov_proposals,
            voucher_denoms: f.counts.supply_denoms.saturating_sub(1),
            vesting_accounts: VESTING_ACCOUNTS,
        })
    }

    /// The shape with accounts, delegations, unbonding delegations and
    /// vesting accounts multiplied by `f` (validators, redelegations, IBC
    /// and governance stay at their Mainnet counts). A validator with
    /// tokens keeps at least one delegation.
    #[must_use]
    pub fn scaled(&self, f: f64) -> Self {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "scales small counts by a positive factor; rounding to usize is the intent"
        )]
        let scale = |n: usize| (n as f64 * f).round() as usize;
        let mut out = self.clone();
        if (f - 1.0).abs() < f64::EPSILON {
            return out;
        }
        for v in &mut out.validators {
            v.delegations = scale(v.delegations);
            if v.tokens > 0 {
                v.delegations = v.delegations.max(1);
            }
            v.unbonding = scale(v.unbonding);
        }
        out.accounts = scale(self.accounts);
        out.vesting_accounts = scale(self.vesting_accounts).max(1);
        out
    }
}

fn parse_scale(v: Option<&str>) -> anyhow::Result<Option<f64>> {
    let Some(v) = v else {
        return Ok(None);
    };
    let f: f64 = v
        .parse()
        .with_context(|| format!("FUZZ_MAINNET={v}: expected a scale in (0, 1]"))?;
    anyhow::ensure!(
        f > 0.0 && f <= 1.0,
        "FUZZ_MAINNET={v}: expected a scale in (0, 1]"
    );
    Ok(Some(f))
}

/// `FUZZ_MAINNET=<scale>`: the mainnet-shaped mode and its scale.
pub fn scale_from_env() -> anyhow::Result<Option<f64>> {
    parse_scale(std::env::var("FUZZ_MAINNET").ok().as_deref())
}

/// The shape `FUZZ_MAINNET` selects, if any.
pub fn shape_from_env() -> anyhow::Result<Option<Shape>> {
    scale_from_env()?
        .map(|f| Ok(Shape::mainnet()?.scaled(f)))
        .transpose()
}

/// SplitMix64: a small seeded generator that does not change with
/// dependency updates.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x6d61_696e_6e65_7431)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (`n > 0`).
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn index(&mut self, n: usize) -> usize {
        usize::try_from(self.below(n as u64)).unwrap_or_default()
    }

    /// True with probability `p` percent.
    fn percent(&mut self, p: u64) -> bool {
        self.below(100) < p
    }

    /// A heavy-tailed amount: `10^e * m` with `e` in `lo..hi`.
    fn amount(&mut self, lo: u32, hi: u32) -> u128 {
        let e = lo + u32::try_from(self.below(u64::from(hi - lo))).unwrap_or_default();
        10u128.pow(e) * u128::from(1 + self.below(9))
    }

    /// A fraction in `(0, 1]` for weights, heavy-tailed.
    fn weight(&mut self) -> f64 {
        #[expect(
            clippy::cast_precision_loss,
            reason = "the value is below 2^30 + 1, which f64 holds exactly"
        )]
        let u = (self.below(1 << 30) + 1) as f64 / f64::from(1u32 << 30);
        1.0 / u.powf(0.9)
    }
}

fn derive(seed: u64, kind: &str, i: usize, len: usize) -> Vec<u8> {
    hash::sha256(format!("fuzz-diff mainnet-shape {seed} {kind} {i}").as_bytes())[..len].to_vec()
}

fn bech32(prefix: &str, bytes: &[u8]) -> anyhow::Result<String> {
    encoding::bech32::encode(prefix, bytes).map_err(|e| anyhow::anyhow!("bech32: {e:?}"))
}

fn module_address(name: &str) -> anyhow::Result<String> {
    bech32("celestia", &hash::sha256(name.as_bytes())[..20])
}

/// RFC 3339 UTC time of a Unix second (Howard Hinnant's civil date).
fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// A `LegacyDec` JSON string of an atto amount.
fn dec(atto: u128) -> String {
    format!("{}.{:018}", atto / ATTO, atto % ATTO)
}

fn coins(c: &BTreeMap<String, u128>) -> Value {
    Value::Array(
        c.iter()
            .filter(|(_, a)| **a > 0)
            .map(|(d, a)| json!({"denom": d, "amount": a.to_string()}))
            .collect(),
    )
}

fn utia(a: u128) -> Value {
    json!([{"denom": DENOM, "amount": a.to_string()}])
}

fn arr<'a>(v: &'a mut Value, path: &[&str]) -> anyhow::Result<&'a mut Vec<Value>> {
    let mut cur = v;
    for p in path {
        cur = cur
            .get_mut(*p)
            .with_context(|| format!("app state has no {}", path.join(".")))?;
    }
    cur.as_array_mut()
        .with_context(|| format!("{} is not an array", path.join(".")))
}

fn max_account_number(accounts: &[Value]) -> u64 {
    fn walk(v: &Value, max: &mut Option<u64>) {
        match v {
            Value::Object(o) => {
                for (k, x) in o {
                    if k == "account_number" {
                        if let Some(n) = x.as_str().and_then(|s| s.parse().ok()) {
                            *max = Some(max.map_or(n, |m: u64| m.max(n)));
                        }
                    } else {
                        walk(x, max);
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, max)),
            _ => {}
        }
    }
    let mut max = None;
    for a in accounts {
        walk(a, &mut max);
    }
    max.map_or(0, |m| m + 1)
}

/// Splits `total` into `n` positive parts with heavy-tailed weights; the
/// first part takes the rounding remainder. `n <= total`.
fn split(rng: &mut Rng, total: u128, n: usize) -> Vec<u128> {
    if n == 0 {
        return Vec::new();
    }
    let w: Vec<f64> = (0..n).map(|_| rng.weight()).collect();
    let sum: f64 = w.iter().sum();
    let n128 = n as u128;
    let spare = total - n128;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "splits token totals by float weights; the floor of a positive share fits in u128"
    )]
    let mut parts: Vec<u128> = w
        .iter()
        .map(|x| 1 + ((spare as f64) * (x / sum)).floor() as u128)
        .collect();
    let used: u128 = parts.iter().sum();
    if used > total {
        // f64 rounding over-assigned: take the excess from the largest.
        let excess = used - total;
        if let Some(m) = parts.iter_mut().max() {
            *m -= excess;
        }
    } else {
        parts[0] += total - used;
    }
    parts
}

struct Builder<'a> {
    seed: u64,
    rng: Rng,
    now: i64,
    shape: &'a Shape,
    balances: BTreeMap<String, BTreeMap<String, u128>>,
    summary: Summary,
}

impl Builder<'_> {
    fn credit(&mut self, addr: &str, denom: &str, amount: u128) {
        *self
            .balances
            .entry(addr.to_owned())
            .or_default()
            .entry(denom.to_owned())
            .or_default() += amount;
    }

    fn debit(&mut self, addr: &str, denom: &str, amount: u128) -> anyhow::Result<()> {
        let b = self
            .balances
            .get_mut(addr)
            .and_then(|c| c.get_mut(denom))
            .with_context(|| format!("{addr} has no {denom}"))?;
        *b = b
            .checked_sub(amount)
            .with_context(|| format!("{addr} holds less than {amount}{denom}"))?;
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per validator field the mainnet-like genesis sets"
    )]
    fn validator(
        &mut self,
        operator: &str,
        cons_key: &[u8],
        moniker: &str,
        tokens: u128,
        shares_atto: u128,
        jailed: bool,
        commission: Option<Value>,
    ) -> Value {
        let rate = 5 + self.rng.below(16);
        let update = self.now - i64::try_from(self.rng.below(700 * 86_400)).unwrap_or(0);
        json!({
            "operator_address": operator,
            "consensus_pubkey": {
                "@type": "/cosmos.crypto.ed25519.PubKey",
                "key": encoding::base64::encode_standard(cons_key),
            },
            "jailed": jailed,
            "status": "BOND_STATUS_UNBONDED",
            "tokens": tokens.to_string(),
            "delegator_shares": dec(shares_atto),
            "description": {
                "moniker": moniker,
                "identity": "",
                "website": "",
                "security_contact": "",
                "details": "",
            },
            "unbonding_height": "0",
            "unbonding_time": "1970-01-01T00:00:00Z",
            "commission": commission.unwrap_or_else(|| json!({
                "commission_rates": {
                    "rate": dec(u128::from(rate) * ATTO / 100),
                    "max_rate": dec(u128::from(rate + 5) * ATTO / 100),
                    "max_change_rate": dec(ATTO / 100),
                },
                "update_time": rfc3339(update),
            })),
            "min_self_delegation": "1",
            "unbonding_on_hold_ref_count": "0",
            "unbonding_ids": [],
        })
    }
}

/// Adds the mainnet-shaped state to an InitChain app state.
pub fn patch_app_state(
    app_state: &[u8],
    genesis_unix: i64,
    shape: &Shape,
    seed: u64,
) -> anyhow::Result<(Vec<u8>, Summary)> {
    let mut g: Value = serde_json::from_slice(app_state).context("InitChain app state")?;
    let mut b = Builder {
        seed,
        rng: Rng::new(seed),
        now: genesis_unix,
        shape,
        balances: BTreeMap::new(),
        summary: Summary::default(),
    };
    for bal in arr(&mut g, &["bank", "balances"])?.clone() {
        let addr = bal["address"]
            .as_str()
            .context("balance address")?
            .to_owned();
        for c in bal["coins"].as_array().context("balance coins")? {
            let amount: u128 = c["amount"].as_str().context("coin amount")?.parse()?;
            b.credit(&addr, c["denom"].as_str().context("coin denom")?, amount);
        }
    }
    let first_number = max_account_number(arr(&mut g, &["auth", "accounts"])?);
    let not_bonded = module_address("not_bonded_tokens_pool")?;

    // Validators: the devnet gentx validators, then the Mainnet rows.
    let mut validators = Vec::new();
    let mut delegations = Vec::new();
    let mut operators: Vec<(String, u128, u128)> = Vec::new(); // (valoper, tokens, shares)
    let gentxs = std::mem::take(arr(&mut g, &["genutil", "gen_txs"])?);
    for tx in &gentxs {
        let m = &tx["body"]["messages"][0];
        anyhow::ensure!(
            m["@type"] == "/cosmos.staking.v1beta1.MsgCreateValidator",
            "gentx without MsgCreateValidator"
        );
        let op = m["validator_address"].as_str().context("gentx validator")?;
        let (_, raw) = encoding::bech32::decode(op).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let del = bech32("celestia", &raw)?;
        let amount: u128 = m["value"]["amount"]
            .as_str()
            .context("gentx value")?
            .parse()?;
        b.debit(&del, DENOM, amount)?;
        b.credit(&not_bonded, DENOM, amount);
        let key =
            encoding::base64::decode_standard(m["pubkey"]["key"].as_str().context("gentx pubkey")?)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let commission = json!({
            "commission_rates": m["commission"],
            "update_time": rfc3339(genesis_unix),
        });
        let mut v = b.validator(op, &key, "", amount, amount * ATTO, false, Some(commission));
        v["description"] = m["description"].clone();
        v["min_self_delegation"] = m["min_self_delegation"].clone();
        validators.push(v);
        delegations.push(json!({
            "delegator_address": del,
            "validator_address": op,
            "shares": dec(amount * ATTO),
        }));
        // What delivering the gentx did to its signer: the fee went to the
        // fee collector, the sequence moved on and the key was set (the
        // recorded transactions of the validator depend on the sequence).
        let signer = &tx["auth_info"]["signer_infos"][0];
        let seq: u64 = signer["sequence"].as_str().unwrap_or("0").parse()?;
        for c in tx["auth_info"]["fee"]["amount"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let denom = c["denom"].as_str().context("gentx fee denom")?;
            let fee: u128 = c["amount"].as_str().context("gentx fee")?.parse()?;
            b.debit(&del, denom, fee)?;
            b.credit(&module_address("fee_collector")?, denom, fee);
        }
        for a in arr(&mut g, &["auth", "accounts"])?.iter_mut() {
            if a["address"] == del.as_str() {
                a["sequence"] = json!((seq + 1).to_string());
                a["pub_key"] = signer["public_key"].clone();
            }
        }
        b.summary.gentxs_converted += 1;
        b.summary.gentx_validators.push(op.to_owned());
    }

    // Accounts: the delegator pool first, vesting accounts last.
    let total_dels: usize = shape.validators.iter().map(|v| v.delegations).sum();
    let max_dels = shape
        .validators
        .iter()
        .map(|v| v.delegations)
        .max()
        .unwrap_or(0);
    let pool = (total_dels * 55 / 100).max(max_dels).max(1);
    let n_accounts = shape.accounts.max(pool + shape.vesting_accounts);
    let addrs: Vec<String> = (0..n_accounts)
        .map(|i| bech32("celestia", &derive(seed, "account", i, 20)))
        .collect::<anyhow::Result<_>>()?;
    let mut by_validator: Vec<Vec<usize>> = Vec::new();
    for (vi, row) in shape.validators.iter().enumerate() {
        let raw = derive(seed, "operator", vi, 20);
        let op = bech32("celestiavaloper", &raw)?;
        let self_del = bech32("celestia", &raw)?;
        let cons = derive(seed, "consensus", vi, 32);
        let n = row
            .delegations
            .min(usize::try_from(row.tokens).unwrap_or(usize::MAX));
        // Distinct delegators; the operator's self-delegation first.
        let mut picked = BTreeSet::new();
        let mut order = Vec::with_capacity(n);
        while order.len() + 1 < n {
            let i = b.rng.index(pool);
            if picked.insert(i) {
                order.push(i);
            }
        }
        let slashed = row.tokens > 0 && b.rng.percent(15);
        let parts = split(&mut b.rng, row.tokens, n);
        let mut shares_total = 0u128;
        for (j, part) in parts.iter().enumerate() {
            let atto = if slashed {
                // A past slash left a non-unit exchange rate and
                // fractional shares.
                part * ATTO / 95 * 100 + u128::from(b.rng.below(ATTO as u64))
            } else {
                part * ATTO
            };
            shares_total += atto;
            let del = if j == 0 {
                self_del.clone()
            } else {
                addrs[order[j - 1]].clone()
            };
            delegations.push(json!({
                "delegator_address": del,
                "validator_address": op,
                "shares": dec(atto),
            }));
        }
        if n > 0 {
            let free = b.rng.amount(6, 10);
            b.credit(&self_del, DENOM, free);
        }
        b.credit(&not_bonded, DENOM, row.tokens);
        let moniker = format!("mainnet-shape-{vi}");
        let v = b.validator(
            &op,
            &cons,
            &moniker,
            row.tokens,
            shares_total,
            row.jailed,
            None,
        );
        validators.push(v);
        b.summary.jailed_validators += usize::from(row.jailed);
        operators.push((op, row.tokens, shares_total));
        by_validator.push(order);
    }
    b.summary.validators = validators.len();
    b.summary.delegations = delegations.len();

    // Unbonding delegations: from the validator's own delegators where it
    // has enough, completing across one unbonding period.
    let mut ubds = Vec::new();
    for (vi, row) in shape.validators.iter().enumerate() {
        let mut used = BTreeSet::new();
        for _ in 0..row.unbonding {
            let del = loop {
                let d = if !by_validator[vi].is_empty() && b.rng.percent(70) {
                    by_validator[vi][b.rng.index(by_validator[vi].len())]
                } else {
                    b.rng.index(pool)
                };
                if used.insert(d) {
                    break d;
                }
            };
            let entries = 1 + usize::from(b.rng.percent(20)) + usize::from(b.rng.percent(5));
            let mut es = Vec::new();
            let mut times: Vec<i64> = (0..entries)
                .map(|_| {
                    genesis_unix
                        + 1
                        + i64::try_from(b.rng.below(UNBONDING_SECONDS as u64)).unwrap_or(0)
                })
                .collect();
            times.sort_unstable();
            for t in times {
                let bal = b.rng.amount(3, 11);
                b.credit(&not_bonded, DENOM, bal);
                es.push(json!({
                    "creation_height": "0",
                    "completion_time": rfc3339(t),
                    "initial_balance": bal.to_string(),
                    "balance": bal.to_string(),
                    "unbonding_id": "0",
                    "unbonding_on_hold_ref_count": "0",
                }));
            }
            b.summary.unbonding_entries += es.len();
            ubds.push(json!({
                "delegator_address": addrs[del],
                "validator_address": operators[vi].0,
                "entries": es,
            }));
        }
    }
    b.summary.unbonding_delegations = ubds.len();

    // Redelegations: Mainnet's per-source counts, to a bonded destination
    // the delegator holds shares in.
    let bonded_dst: Vec<usize> = (0..shape.validators.len())
        .filter(|&i| !shape.validators[i].jailed && by_validator[i].len() > 1)
        .collect();
    let mut reds = Vec::new();
    let mut red_keys = BTreeSet::new();
    for (src, row) in shape.validators.iter().enumerate() {
        let mut made = 0;
        let mut tries = 0;
        while made < row.redelegations && tries < 1000 && !bonded_dst.is_empty() {
            tries += 1;
            let dst = bonded_dst[b.rng.index(bonded_dst.len())];
            if dst == src {
                continue;
            }
            let del = by_validator[dst][b.rng.index(by_validator[dst].len())];
            if !red_keys.insert((del, src, dst)) {
                continue;
            }
            let bal = b.rng.amount(3, 9);
            let t = genesis_unix
                + 1
                + i64::try_from(b.rng.below(UNBONDING_SECONDS as u64)).unwrap_or(0);
            reds.push(json!({
                "delegator_address": addrs[del],
                "validator_src_address": operators[src].0,
                "validator_dst_address": operators[dst].0,
                "entries": [{
                    "creation_height": "0",
                    "completion_time": rfc3339(t),
                    "initial_balance": bal.to_string(),
                    "shares_dst": dec(bal * ATTO),
                    "unbonding_id": "0",
                    "unbonding_on_hold_ref_count": "0",
                }],
            }));
            made += 1;
        }
    }
    b.summary.redelegations = reds.len();
    {
        let staking = &mut g["staking"];
        staking["validators"] = Value::Array(validators);
        staking["delegations"] = Value::Array(delegations);
        staking["unbonding_delegations"] = Value::Array(ubds);
        staking["redelegations"] = Value::Array(reds);
        staking["exported"] = Value::Bool(false);
    }

    // Slashing: signing infos of the jailed validators, some tombstoned.
    let mut infos = Vec::new();
    for (vi, row) in shape.validators.iter().enumerate() {
        if !row.jailed {
            continue;
        }
        let cons = derive(seed, "consensus", vi, 32);
        let addr = bech32("celestiavalcons", &hash::sha256(&cons)[..20])?;
        let tombstoned = b.rng.percent(10);
        let until = if tombstoned {
            "9999-12-31T23:59:59.999999999Z".to_owned()
        } else {
            rfc3339(genesis_unix - i64::try_from(b.rng.below(400 * 86_400)).unwrap_or(0))
        };
        infos.push(json!({
            "address": addr,
            "validator_signing_info": {
                "address": addr,
                "start_height": "0",
                "index_offset": b.rng.below(1_000_000).to_string(),
                "jailed_until": until,
                "tombstoned": tombstoned,
                "missed_blocks_counter": "0",
            },
        }));
    }
    arr(&mut g, &["slashing", "signing_infos"])?.extend(infos);

    // Accounts and balances; the last ones are vesting accounts.
    let vesting_from = n_accounts - shape.vesting_accounts;
    let mut auth_accounts = Vec::with_capacity(n_accounts + shape.validators.len());
    for (i, addr) in addrs.iter().enumerate() {
        let number = (first_number + i as u64).to_string();
        let seq = if b.rng.percent(60) {
            b.rng.below(500)
        } else {
            0
        };
        let base = json!({
            "address": addr,
            "pub_key": null,
            "account_number": number,
            "sequence": seq.to_string(),
        });
        let free = b.rng.amount(0, 11);
        if i < vesting_from {
            b.credit(addr, DENOM, free);
            auth_accounts.push({
                let mut a = base;
                a["@type"] = json!("/cosmos.auth.v1beta1.BaseAccount");
                a
            });
            continue;
        }
        let original = b.rng.amount(8, 13);
        b.credit(addr, DENOM, original + free);
        let start = genesis_unix - i64::try_from(b.rng.below(3 * 365 * 86_400)).unwrap_or(0);
        let end = start + 86_400 * (30 + i64::try_from(b.rng.below(4 * 365)).unwrap_or(0));
        let bva = |end: i64| {
            json!({
                "base_account": base.clone(),
                "original_vesting": utia(original),
                "delegated_free": [],
                "delegated_vesting": [],
                "end_time": end.to_string(),
            })
        };
        auth_accounts.push(match i % 3 {
            0 => json!({
                "@type": "/cosmos.vesting.v1beta1.ContinuousVestingAccount",
                "base_vesting_account": bva(end),
                "start_time": start.to_string(),
            }),
            1 => json!({
                "@type": "/cosmos.vesting.v1beta1.DelayedVestingAccount",
                "base_vesting_account": bva(end),
            }),
            _ => {
                let periods = 4u128;
                let each = original / periods;
                let last = original - each * (periods - 1);
                let len = (end - start) / 4;
                let ps: Vec<Value> = (0..periods)
                    .map(|p| {
                        json!({
                            "length": len.to_string(),
                            "amount": utia(if p + 1 == periods { last } else { each }),
                        })
                    })
                    .collect();
                json!({
                    "@type": "/cosmos.vesting.v1beta1.PeriodicVestingAccount",
                    "base_vesting_account": bva(start + len * 4),
                    "start_time": start.to_string(),
                    "vesting_periods": ps,
                })
            }
        });
        b.summary.vesting_accounts += 1;
    }
    // Operator accounts (their self-delegations' owners).
    for vi in 0..shape.validators.len() {
        let raw = derive(seed, "operator", vi, 20);
        auth_accounts.push(json!({
            "@type": "/cosmos.auth.v1beta1.BaseAccount",
            "address": bech32("celestia", &raw)?,
            "pub_key": null,
            "account_number": (first_number + (n_accounts + vi) as u64).to_string(),
            "sequence": b.rng.below(2_000).to_string(),
        }));
    }
    b.summary.accounts = auth_accounts.len();
    arr(&mut g, &["auth", "accounts"])?.extend(auth_accounts);

    ibc(&mut b, &mut g, &addrs)?;
    gov(&mut b, &mut g, &addrs)?;

    // Distribution: a community pool with a fractional remainder, funded
    // with its truncated amount.
    let pool_atto = (COMMUNITY_POOL_UTIA + b.rng.amount(6, 12)) * ATTO + u128::from(b.rng.next());
    g["distribution"]["fee_pool"]["community_pool"] =
        json!([{"denom": DENOM, "amount": dec(pool_atto)}]);
    let distribution = module_address("distribution")?;
    b.credit(&distribution, DENOM, pool_atto / ATTO);

    // Bank: balances by address and the supply they add up to.
    let mut supply: BTreeMap<String, u128> = BTreeMap::new();
    let mut balances = Vec::with_capacity(b.balances.len());
    for (addr, c) in &b.balances {
        for (d, a) in c {
            *supply.entry(d.clone()).or_default() += a;
        }
        if c.values().any(|a| *a > 0) {
            balances.push(json!({"address": addr, "coins": coins(c)}));
        }
    }
    g["bank"]["balances"] = Value::Array(balances);
    g["bank"]["supply"] = coins(&supply);

    let out = serde_json::to_vec(&g)?;
    b.summary.app_state_bytes = out.len();
    Ok((out, b.summary))
}

const PROOF_SPECS: &str = r#"[{"leaf_spec":{"hash":"SHA256","prehash_key":"NO_HASH","prehash_value":"SHA256","length":"VAR_PROTO","prefix":"AA=="},"inner_spec":{"child_order":[0,1],"child_size":33,"min_prefix_length":4,"max_prefix_length":12,"empty_child":null,"hash":"SHA256"},"max_depth":0,"min_depth":0,"prehash_key_before_comparison":false},{"leaf_spec":{"hash":"SHA256","prehash_key":"NO_HASH","prehash_value":"SHA256","length":"VAR_PROTO","prefix":"AA=="},"inner_spec":{"child_order":[0,1],"child_size":32,"min_prefix_length":1,"max_prefix_length":1,"empty_child":null,"hash":"SHA256"},"max_depth":0,"min_depth":0,"prehash_key_before_comparison":false}]"#;

fn height(n: u64) -> Value {
    json!({"revision_number": "1", "revision_height": n.to_string()})
}

/// IBC clients, connections and transfer channels with packet state,
/// channel capabilities, vouchers and escrow.
fn ibc(b: &mut Builder<'_>, g: &mut Value, addrs: &[String]) -> anyhow::Result<()> {
    let shape = b.shape;
    let specs: Value = serde_json::from_str(PROOF_SPECS)?;
    let mut clients = Vec::new();
    let mut consensus = Vec::new();
    for i in 0..shape.ibc_clients {
        let latest = 1_000_000 + b.rng.below(20_000_000);
        // A third of Mainnet's clients are active; the rest expired.
        let age = if b.rng.percent(33) {
            b.rng.below(10 * 86_400)
        } else {
            30 * 86_400 + b.rng.below(700 * 86_400)
        };
        let last_time = b.now - i64::try_from(age).unwrap_or(0);
        clients.push(json!({
            "client_id": format!("07-tendermint-{i}"),
            "client_state": {
                "@type": "/ibc.lightclients.tendermint.v1.ClientState",
                "chain_id": format!("counterparty-{i}"),
                "trust_level": {"numerator": "1", "denominator": "3"},
                "trusting_period": "1209600s",
                "unbonding_period": "1814400s",
                "max_clock_drift": "20s",
                "frozen_height": {"revision_number": "0", "revision_height": "0"},
                "latest_height": height(latest),
                "proof_specs": specs,
                "upgrade_path": ["upgrade", "upgradedIBCState"],
                "allow_update_after_expiry": true,
                "allow_update_after_misbehaviour": true,
            },
        }));
        let n = 1 + b.rng.index(3);
        let states: Vec<Value> = (0..n)
            .map(|k| {
                let back = (n - 1 - k) as u64;
                json!({
                    "height": height(latest - back * 100),
                    "consensus_state": {
                        "@type": "/ibc.lightclients.tendermint.v1.ConsensusState",
                        "timestamp": rfc3339(last_time - i64::try_from(back * 600).unwrap_or(0)),
                        "root": {"hash": encoding::base64::encode_standard(&derive(b.seed, "root", i * 4 + k, 32))},
                        "next_validators_hash": hex::encode_upper(derive(b.seed, "nvh", i, 32)),
                    },
                })
            })
            .collect();
        consensus.push(json!({
            "client_id": format!("07-tendermint-{i}"),
            "consensus_states": states,
        }));
    }
    let ibc = &mut g["ibc"];
    arr(ibc, &["client_genesis", "clients"])?.extend(clients);
    arr(ibc, &["client_genesis", "clients_consensus"])?.extend(consensus);
    ibc["client_genesis"]["next_client_sequence"] = json!(shape.ibc_clients.to_string());

    let mut conns = Vec::new();
    let mut paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut open = Vec::new();
    for i in 0..shape.ibc_connections {
        let client = format!("07-tendermint-{}", i % shape.ibc_clients.max(1));
        let state = if b.rng.percent(90) {
            open.push(i);
            "STATE_OPEN"
        } else {
            ["STATE_INIT", "STATE_TRYOPEN"][b.rng.index(2)]
        };
        let id = format!("connection-{i}");
        paths.entry(client.clone()).or_default().push(id.clone());
        conns.push(json!({
            "id": id,
            "client_id": client,
            "versions": [{"identifier": "1", "features": ["ORDER_ORDERED", "ORDER_UNORDERED"]}],
            "state": state,
            "counterparty": {
                "client_id": format!("07-tendermint-{}", b.rng.below(300)),
                "connection_id": format!("connection-{}", b.rng.below(300)),
                "prefix": {"key_prefix": "aWJj"},
            },
            "delay_period": "0",
        }));
    }
    arr(ibc, &["connection_genesis", "connections"])?.extend(conns);
    arr(ibc, &["connection_genesis", "client_connection_paths"])?.extend(
        paths
            .into_iter()
            .map(|(c, p)| json!({"client_id": c, "paths": p})),
    );
    ibc["connection_genesis"]["next_connection_sequence"] =
        json!(shape.ibc_connections.to_string());

    let mut channels = Vec::new();
    let (mut sends, mut recvs, mut acks) = (Vec::new(), Vec::new(), Vec::new());
    let (mut commitments, mut acknowledgements, mut receipts) =
        (Vec::new(), Vec::new(), Vec::new());
    let mut owners = Vec::new();
    let mut open_channels = Vec::new();
    for i in 0..shape.ibc_channels {
        let id = format!("channel-{i}");
        let conn = if open.is_empty() {
            0
        } else {
            open[b.rng.index(open.len())]
        };
        let state = match b.rng.below(100) {
            0..85 => "STATE_OPEN",
            85..92 => "STATE_INIT",
            92..96 => "STATE_TRYOPEN",
            _ => "STATE_CLOSED",
        };
        if state == "STATE_OPEN" {
            open_channels.push(i);
        }
        channels.push(json!({
            "state": state,
            "ordering": "ORDER_UNORDERED",
            "counterparty": {"port_id": "transfer", "channel_id": format!("channel-{}", b.rng.below(2_000))},
            "connection_hops": [format!("connection-{conn}")],
            "version": "ics20-1",
            "port_id": "transfer",
            "channel_id": id,
            "upgrade_sequence": "0",
        }));
        let active = state == "STATE_OPEN" && b.rng.percent(40);
        let next_send = if active { 1 + b.rng.below(50_000) } else { 1 };
        let next_recv = if active { 1 + b.rng.below(50_000) } else { 1 };
        let seq =
            |s: u64| json!({"port_id": "transfer", "channel_id": id, "sequence": s.to_string()});
        sends.push(seq(next_send));
        recvs.push(seq(next_recv));
        acks.push(seq(1));
        let packet = |s: u64, kind: &str, data: &str| json!({"port_id": "transfer", "channel_id": id, "sequence": s.to_string(), "data": data, "_k": kind});
        if next_send > 1 {
            // In-flight packets awaiting acknowledgement or timeout.
            for k in 0..b.rng.below(3) {
                let s = next_send - 1 - k.min(next_send - 2);
                commitments.push(packet(
                    s,
                    "c",
                    &encoding::base64::encode_standard(&derive(
                        b.seed,
                        &id,
                        usize::try_from(s).unwrap_or(0),
                        32,
                    )),
                ));
            }
        }
        if next_recv > 1 {
            for k in 0..b.rng.below(3) {
                let s = next_recv - 1 - k.min(next_recv - 2);
                acknowledgements.push(packet(
                    s,
                    "a",
                    &encoding::base64::encode_standard(&derive(
                        b.seed,
                        "ack",
                        usize::try_from(s).unwrap_or(0),
                        32,
                    )),
                ));
                receipts.push(packet(s, "r", "AQ=="));
            }
        }
        let cap = format!("capabilities/ports/transfer/channels/{id}");
        owners.push(json!({
            "index": (3 + i).to_string(),
            "index_owners": {"owners": [
                {"module": "ibc", "name": cap},
                {"module": "transfer", "name": cap},
            ]},
        }));
    }
    let dedup = |v: Vec<Value>| -> Vec<Value> {
        let mut seen = BTreeSet::new();
        v.into_iter()
            .filter(|p| seen.insert((p["channel_id"].to_string(), p["sequence"].to_string())))
            .map(|mut p| {
                if let Some(o) = p.as_object_mut() {
                    o.remove("_k");
                }
                p
            })
            .collect()
    };
    let ch = &mut ibc["channel_genesis"];
    arr(ch, &["channels"])?.extend(channels);
    arr(ch, &["send_sequences"])?.extend(sends);
    arr(ch, &["recv_sequences"])?.extend(recvs);
    arr(ch, &["ack_sequences"])?.extend(acks);
    arr(ch, &["commitments"])?.extend(dedup(commitments));
    arr(ch, &["acknowledgements"])?.extend(dedup(acknowledgements));
    arr(ch, &["receipts"])?.extend(dedup(receipts));
    ch["next_channel_sequence"] = json!(shape.ibc_channels.to_string());

    // Capabilities: the two ports the apps bind at genesis, then one per
    // channel, so the transfer module owns its channels.
    if shape.ibc_channels > 0 {
        let cap = &mut g["capability"];
        anyhow::ensure!(
            cap["owners"].as_array().is_some_and(Vec::is_empty),
            "the base genesis already has capabilities"
        );
        let port = |i: usize, module: &str, port: &str| {
            json!({"index": i.to_string(), "index_owners": {"owners": [
                {"module": "ibc", "name": format!("ports/{port}")},
                {"module": module, "name": format!("ports/{port}")},
            ]}})
        };
        let mut all = vec![
            port(1, "transfer", "transfer"),
            port(2, "icahost", "icahost"),
        ];
        all.extend(owners);
        cap["owners"] = Value::Array(all);
        cap["index"] = json!((3 + shape.ibc_channels).to_string());
    }

    // Vouchers held by accounts, and escrowed utia on open channels.
    let mut traces = Vec::new();
    for k in 0..shape.voucher_denoms {
        let channel = open_channels
            .get(b.rng.index(open_channels.len().max(1)))
            .copied()
            .unwrap_or(0);
        let base = format!(
            "u{}",
            ["atom", "osmo", "ntrn", "strd", "usdc", "inj"][k % 6]
        );
        let path = format!("transfer/channel-{channel}");
        let denom = format!(
            "ibc/{}",
            hex::encode_upper(hash::sha256(format!("{path}/{base}").as_bytes()))
        );
        traces.push(json!({"path": path, "base_denom": base}));
        for _ in 0..(1 + addrs.len() / 50).min(2_000) {
            let a = addrs[b.rng.index(addrs.len())].clone();
            let amt = b.rng.amount(2, 10);
            b.credit(&a, &denom, amt);
        }
    }
    let mut escrowed = 0u128;
    for &c in open_channels.iter().take(40) {
        let amt = b.rng.amount(6, 12);
        let mut pre = b"ics20-1".to_vec();
        pre.push(0);
        pre.extend_from_slice(format!("transfer/channel-{c}").as_bytes());
        let escrow = bech32("celestia", &hash::sha256(&pre)[..20])?;
        b.credit(&escrow, DENOM, amt);
        escrowed += amt;
    }
    let t = &mut g["transfer"];
    if let Some(d) = t.get_mut("denom_traces").and_then(Value::as_array_mut) {
        d.extend(traces);
    }
    if escrowed > 0 {
        t["total_escrowed"] = utia(escrowed);
    }
    b.summary.ibc_clients = shape.ibc_clients;
    b.summary.ibc_connections = shape.ibc_connections;
    b.summary.ibc_channels = shape.ibc_channels;
    Ok(())
}

/// Finished governance proposals (no deposits or votes remain).
fn gov(b: &mut Builder<'_>, g: &mut Value, addrs: &[String]) -> anyhow::Result<()> {
    let n = b.shape.gov_proposals;
    let mut props = Vec::new();
    for i in 0..n {
        let id = i + 1;
        let submit = b.now - i64::try_from((n - i) as u64 * 60 * 86_400).unwrap_or(0);
        let passed = b.rng.percent(70);
        let yes = b.rng.amount(12, 14);
        let no = b.rng.amount(8, 13);
        props.push(json!({
            "id": id.to_string(),
            "messages": [],
            "status": if passed { "PROPOSAL_STATUS_PASSED" } else { "PROPOSAL_STATUS_REJECTED" },
            "final_tally_result": {
                "yes_count": if passed { yes } else { no }.to_string(),
                "abstain_count": b.rng.amount(6, 12).to_string(),
                "no_count": if passed { no } else { yes }.to_string(),
                "no_with_veto_count": b.rng.amount(3, 10).to_string(),
            },
            "submit_time": rfc3339(submit),
            "deposit_end_time": rfc3339(submit + 7 * 86_400),
            "total_deposit": utia(10_000_000_000),
            "voting_start_time": rfc3339(submit + 86_400),
            "voting_end_time": rfc3339(submit + 8 * 86_400),
            "metadata": "",
            "title": format!("mainnet-shape proposal {id}"),
            "summary": format!("mainnet-shape finished proposal {id}"),
            "proposer": addrs[b.rng.index(addrs.len())],
            "expedited": false,
            "failed_reason": "",
        }));
    }
    let gov = &mut g["gov"];
    arr(gov, &["proposals"])?.extend(props);
    gov["starting_proposal_id"] = json!((n + 1).to_string());
    b.summary.gov_proposals = n;
    Ok(())
}

/// Patches a recorded `InitChain` in place: its app state, and an empty
/// validator list so the apps' own genesis set is accepted.
pub fn patch_init_chain(
    ic: &mut abci::RequestInitChain,
    shape: &Shape,
    seed: u64,
) -> anyhow::Result<Summary> {
    let now = ic.time.as_ref().map_or(0, |t| t.seconds);
    let (state, summary) = patch_app_state(&ic.app_state_bytes, now, shape, seed)?;
    ic.app_state_bytes = state;
    ic.validators.clear();
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn empty_init_chain() -> abci::RequestInitChain {
        use abci_server::record::{Direction, parse};
        use celestia_proto::celestia_core_proto::abci::{Request, request};
        use prost::Message as _;
        let data =
            std::fs::read(devnet_conformance::scenario_dir("empty").join("abci.rec")).unwrap();
        parse(&data)
            .unwrap()
            .into_iter()
            .filter(|r| r.dir == Direction::Request)
            .find_map(|r| match Request::decode(r.bytes.as_slice()).ok()?.value {
                Some(request::Value::InitChain(ic)) => Some(ic),
                _ => None,
            })
            .unwrap()
    }

    fn small() -> Shape {
        Shape::mainnet().unwrap().scaled(0.002)
    }

    fn patched(seed: u64) -> (serde_json::Value, Summary) {
        let ic = empty_init_chain();
        let (bytes, summary) =
            patch_app_state(&ic.app_state_bytes, 1_760_000_000, &small(), seed).unwrap();
        (serde_json::from_slice(&bytes).unwrap(), summary)
    }

    fn amount(v: &serde_json::Value) -> u128 {
        v.as_str().unwrap().parse().unwrap()
    }

    #[test]
    fn the_fixture_counts_match_its_validator_rows() {
        let s = Shape::mainnet().unwrap();
        assert_eq!(s.validators.len(), 302);
        assert_eq!(
            s.validators.iter().map(|v| v.delegations).sum::<usize>(),
            310_592
        );
        assert_eq!(
            s.validators.iter().map(|v| v.unbonding).sum::<usize>(),
            17_394
        );
        assert_eq!(
            s.validators.iter().map(|v| v.redelegations).sum::<usize>(),
            73
        );
        assert_eq!(s.validators.iter().filter(|v| !v.jailed).count(), 99);
        assert_eq!(s.accounts, 1_710_966);
        assert_eq!(
            (
                s.ibc_clients,
                s.ibc_connections,
                s.ibc_channels,
                s.gov_proposals
            ),
            (183, 124, 711, 7)
        );
    }

    #[test]
    fn scaling_keeps_validators_ibc_and_governance() {
        let full = Shape::mainnet().unwrap();
        let s = full.scaled(0.01);
        assert_eq!(s.validators.len(), full.validators.len());
        assert_eq!(s.ibc_channels, full.ibc_channels);
        assert_eq!(s.gov_proposals, full.gov_proposals);
        assert_eq!(s.accounts, 17_110);
        let dels: usize = s.validators.iter().map(|v| v.delegations).sum();
        assert!((3_000..=3_500).contains(&dels), "{dels}");
        // Every validator with tokens keeps at least its self-delegation.
        assert!(
            s.validators
                .iter()
                .all(|v| v.tokens == 0 || v.delegations >= 1)
        );
        assert_eq!(full.scaled(1.0), full);
    }

    #[test]
    fn the_patch_is_reproducible_from_its_seed() {
        let ic = empty_init_chain();
        let a = patch_app_state(&ic.app_state_bytes, 1_760_000_000, &small(), 7).unwrap();
        let b = patch_app_state(&ic.app_state_bytes, 1_760_000_000, &small(), 7).unwrap();
        let c = patch_app_state(&ic.app_state_bytes, 1_760_000_000, &small(), 8).unwrap();
        assert_eq!(a, b);
        assert_ne!(a.0, c.0);
    }

    #[test]
    fn the_patched_state_has_the_shape() {
        let shape = small();
        let (g, s) = patched(1);
        // The devnet gentx validator becomes a genesis validator.
        assert!(g["genutil"]["gen_txs"].as_array().unwrap().is_empty());
        assert_eq!(s.gentxs_converted, 1);
        // The gentx signer's account looks as if the gentx was delivered.
        let signer = g["auth"]["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["address"] == "celestia1sn4ar00k4tn9rh82nnxxqjra4t5rap7dpf5mmr")
            .unwrap();
        assert_eq!(signer["sequence"], "1");
        assert_eq!(
            signer["pub_key"]["@type"],
            "/cosmos.crypto.secp256k1.PubKey"
        );
        assert_eq!(
            s.gentx_validators,
            ["celestiavaloper1sn4ar00k4tn9rh82nnxxqjra4t5rap7dykkzd9"]
        );
        let vals = g["staking"]["validators"].as_array().unwrap();
        assert_eq!(vals.len(), shape.validators.len() + 1);
        assert_eq!(s.validators, vals.len());
        assert!(vals.iter().all(|v| v["status"] == "BOND_STATUS_UNBONDED"));
        assert_eq!(
            vals.iter().filter(|v| v["jailed"] == true).count(),
            shape.validators.iter().filter(|v| v.jailed).count()
        );
        let dels = g["staking"]["delegations"].as_array().unwrap();
        assert_eq!(dels.len(), s.delegations);
        assert!(
            dels.len() + 10
                >= shape
                    .validators
                    .iter()
                    .map(|v| v.delegations)
                    .sum::<usize>()
        );
        let pairs: BTreeSet<_> = dels
            .iter()
            .map(|d| {
                (
                    d["delegator_address"].to_string(),
                    d["validator_address"].to_string(),
                )
            })
            .collect();
        assert_eq!(pairs.len(), dels.len(), "duplicate delegation");
        let ubds = g["staking"]["unbonding_delegations"].as_array().unwrap();
        assert_eq!(ubds.len(), s.unbonding_delegations);
        assert!(s.unbonding_entries >= ubds.len());
        assert_eq!(
            g["staking"]["redelegations"].as_array().unwrap().len(),
            s.redelegations
        );
        assert_eq!(s.redelegations, 73);
        let ibc = &g["ibc"];
        assert_eq!(
            ibc["client_genesis"]["clients"].as_array().unwrap().len(),
            183
        );
        assert_eq!(
            ibc["connection_genesis"]["connections"]
                .as_array()
                .unwrap()
                .len(),
            124
        );
        assert_eq!(
            ibc["channel_genesis"]["channels"].as_array().unwrap().len(),
            711
        );
        assert_eq!(g["gov"]["proposals"].as_array().unwrap().len(), 7);
        assert_eq!(g["gov"]["starting_proposal_id"], "8");
        assert!(g["auth"]["accounts"].as_array().unwrap().len() >= shape.accounts);
        assert_eq!(s.vesting_accounts, shape.vesting_accounts);
    }

    #[test]
    fn the_patched_state_balances_its_pools_and_supply() {
        let (g, _) = patched(3);
        let mut sums: BTreeMap<String, u128> = BTreeMap::new();
        let mut by_addr: BTreeMap<String, u128> = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for b in g["bank"]["balances"].as_array().unwrap() {
            let addr = b["address"].as_str().unwrap().to_owned();
            assert!(seen.insert(addr.clone()), "duplicate balance {addr}");
            for c in b["coins"].as_array().unwrap() {
                *sums.entry(c["denom"].as_str().unwrap().into()).or_default() +=
                    amount(&c["amount"]);
                if c["denom"] == "utia" {
                    by_addr.insert(addr.clone(), amount(&c["amount"]));
                }
            }
        }
        let supply: BTreeMap<String, u128> = g["bank"]["supply"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["denom"].as_str().unwrap().into(), amount(&c["amount"])))
            .collect();
        assert_eq!(sums, supply);
        assert!(supply.len() >= 10);
        // All genesis validators are unbonded: their tokens and the
        // unbonding entries sit in the not-bonded pool.
        let tokens: u128 = g["staking"]["validators"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| amount(&v["tokens"]))
            .sum();
        let ubd: u128 = g["staking"]["unbonding_delegations"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|u| u["entries"].as_array().unwrap())
            .map(|e| amount(&e["balance"]))
            .sum();
        let pool = |name: &str| {
            let h = hash::sha256(name.as_bytes());
            let a = encoding::bech32::encode("celestia", &h[..20]).unwrap();
            by_addr.get(&a).copied().unwrap_or_default()
        };
        assert_eq!(pool("not_bonded_tokens_pool"), tokens + ubd);
        assert_eq!(pool("bonded_tokens_pool"), 0);
        // Delegation shares add up to each validator's delegator shares.
        let mut shares: BTreeMap<String, u128> = BTreeMap::new();
        for d in g["staking"]["delegations"].as_array().unwrap() {
            *shares
                .entry(d["validator_address"].as_str().unwrap().into())
                .or_default() += dec_atto(&d["shares"]);
        }
        for v in g["staking"]["validators"].as_array().unwrap() {
            let op = v["operator_address"].as_str().unwrap();
            assert_eq!(
                shares.get(op).copied().unwrap_or_default(),
                dec_atto(&v["delegator_shares"]),
                "{op}"
            );
        }
        // The community pool is funded with its truncated amount.
        let community = g["distribution"]["fee_pool"]["community_pool"]
            .as_array()
            .unwrap();
        assert_eq!(community.len(), 1);
        assert_eq!(
            pool("distribution"),
            dec_atto(&community[0]["amount"]) / ATTO
        );
    }

    fn dec_atto(v: &serde_json::Value) -> u128 {
        let s = v.as_str().unwrap();
        let (i, f) = s.split_once('.').unwrap();
        assert_eq!(f.len(), 18, "{s}");
        i.parse::<u128>().unwrap() * ATTO + f.parse::<u128>().unwrap()
    }

    #[test]
    fn the_init_chain_patch_lets_the_app_choose_its_validators() {
        let mut ic = empty_init_chain();
        ic.validators.push(abci::ValidatorUpdate::default());
        let s = patch_init_chain(&mut ic, &small(), 1).unwrap();
        assert!(ic.validators.is_empty());
        assert_eq!(s.app_state_bytes, ic.app_state_bytes.len());
    }

    #[test]
    fn the_rust_app_bonds_the_unjailed_mainnet_validators() {
        let mut ic = empty_init_chain();
        patch_init_chain(&mut ic, &small(), 1).unwrap();
        let mut app = app::App::new();
        let res = app.init_chain(ic).unwrap();
        // 95 unjailed Mainnet validators have at least one power unit, plus
        // the devnet validator.
        assert_eq!(res.validators.len(), 96);
        assert!(res.validators.iter().all(|u| u.power > 0));
    }

    #[test]
    fn the_scale_comes_from_the_environment_value() {
        assert_eq!(parse_scale(None).unwrap(), None);
        assert_eq!(parse_scale(Some("1")).unwrap(), Some(1.0));
        assert_eq!(parse_scale(Some("0.05")).unwrap(), Some(0.05));
        assert!(parse_scale(Some("0")).is_err());
        assert!(parse_scale(Some("2")).is_err());
        assert!(parse_scale(Some("x")).is_err());
    }
}
