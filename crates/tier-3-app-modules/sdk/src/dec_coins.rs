//! `sdk.DecCoin` / `sdk.DecCoins` (`types/dec_coin.go`).
//!
//! Operations that panic in Go return an error here.

use std::collections::BTreeMap;
use std::fmt;

use celestia_proto::cosmos::base::v1beta1 as pb;
use math::LegacyDec;

use crate::coins::{Amount, Coin, Coins, add_panic, is_valid_denom};
use crate::error::{Result, SdkError};

fn panic_err(msg: impl Into<String>) -> SdkError {
    crate::error::go_panic(msg)
}

fn m<T>(r: math::Result<T>) -> Result<T> {
    r.map_err(|e| panic_err(e.to_string()))
}

/// One decimal coin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecCoin {
    /// Denomination.
    pub denom: String,
    /// Amount.
    pub amount: LegacyDec,
}

impl DecCoin {
    /// Creates a coin.
    pub fn new(denom: impl Into<String>, amount: LegacyDec) -> Self {
        Self {
            denom: denom.into(),
            amount,
        }
    }

    /// Zero amount.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.amount.is_zero()
    }
}

impl fmt::Display for DecCoin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.amount, self.denom)
    }
}

/// Decimal coins (sorted by denom, as produced by the Go operations).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecCoins(pub Vec<DecCoin>);

impl DecCoins {
    /// Empty set.
    #[must_use]
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// `NewDecCoinsFromCoins` (input sanitized like `NewCoins`).
    pub fn from_coins(coins: &Coins) -> Result<Self> {
        let sanitized = Coins::sanitized(coins.0.clone())?;
        Ok(Self(
            sanitized
                .0
                .iter()
                .map(|c| DecCoin::new(c.denom.clone(), LegacyDec::from_int(&c.amount)))
                .collect(),
        ))
    }

    /// Decodes from proto as stored (`LegacyDec.Marshal` amounts).
    pub fn from_proto(cs: &[pb::DecCoin]) -> Result<Self> {
        cs.iter()
            .map(|c| {
                Ok(DecCoin::new(
                    c.denom.clone(),
                    m(LegacyDec::unmarshal(c.amount.as_bytes()))?,
                ))
            })
            .collect::<Result<_>>()
            .map(Self)
    }

    /// Decodes from proto3-JSON-decoded protos (decimal-string amounts).
    pub fn from_json_proto(cs: &[pb::DecCoin]) -> Result<Self> {
        cs.iter()
            .map(|c| {
                Ok(DecCoin::new(
                    c.denom.clone(),
                    LegacyDec::from_str_go(&c.amount)
                        .map_err(|e| crate::error::sdk::json_unmarshal(e.to_string()))?,
                ))
            })
            .collect::<Result<_>>()
            .map(Self)
    }

    /// Encodes for storage (`LegacyDec.Marshal` amounts).
    #[must_use]
    pub fn to_proto(&self) -> Vec<pb::DecCoin> {
        self.0
            .iter()
            .map(|c| pb::DecCoin {
                denom: c.denom.clone(),
                amount: String::from_utf8_lossy(&c.amount.marshal()).into_owned(),
            })
            .collect()
    }

    /// True when empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `IsZero`: every amount is zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.0.iter().all(DecCoin::is_zero)
    }

    /// `IsAnyNegative`.
    #[must_use]
    pub fn is_any_negative(&self) -> bool {
        self.0.iter().any(|c| c.amount.is_negative())
    }

    /// `AmountOf`.
    #[must_use]
    pub fn amount_of(&self, denom: &str) -> LegacyDec {
        self.0
            .iter()
            .find(|c| c.denom == denom)
            .map_or_else(LegacyDec::zero, |c| c.amount.clone())
    }

    /// `Add` (`safeAdd`): merges two sorted sets, dropping zero results.
    pub fn add(&self, other: &Self) -> Result<Self> {
        let (a, b) = (&self.0, &other.0);
        let (mut i, mut j) = (0, 0);
        let mut sum = Vec::new();
        loop {
            if i == a.len() {
                sum.extend(b[j..].iter().filter(|c| !c.is_zero()).cloned());
                return Ok(Self(sum));
            }
            if j == b.len() {
                sum.extend(a[i..].iter().filter(|c| !c.is_zero()).cloned());
                return Ok(Self(sum));
            }
            let (ca, cb) = (&a[i], &b[j]);
            match ca.denom.cmp(&cb.denom) {
                std::cmp::Ordering::Less => {
                    if !ca.is_zero() {
                        sum.push(ca.clone());
                    }
                    i += 1;
                }
                std::cmp::Ordering::Equal => {
                    let res = DecCoin::new(ca.denom.clone(), m(ca.amount.checked_add(&cb.amount))?);
                    if !res.is_zero() {
                        sum.push(res);
                    }
                    i += 1;
                    j += 1;
                }
                std::cmp::Ordering::Greater => {
                    if !cb.is_zero() {
                        sum.push(cb.clone());
                    }
                    j += 1;
                }
            }
        }
    }

    /// `SafeSub`: the difference and whether any amount is negative.
    pub fn safe_sub(&self, other: &Self) -> Result<(Self, bool)> {
        let neg = Self(
            other
                .0
                .iter()
                .map(|c| DecCoin::new(c.denom.clone(), c.amount.neg()))
                .collect(),
        );
        let diff = self.add(&neg)?;
        let has_neg = diff.is_any_negative();
        Ok((diff, has_neg))
    }

    /// `Sub` (errors where Go panics on a negative result).
    pub fn sub(&self, other: &Self) -> Result<Self> {
        let (diff, neg) = self.safe_sub(other)?;
        if neg {
            return Err(panic_err("negative coin amount"));
        }
        Ok(diff)
    }

    fn map_nonzero(&self, f: impl Fn(&LegacyDec) -> math::Result<LegacyDec>) -> Result<Self> {
        let mut res = Self::new();
        for c in &self.0 {
            let p = DecCoin::new(c.denom.clone(), m(f(&c.amount))?);
            if !p.is_zero() {
                res = res.add(&Self(vec![p]))?;
            }
        }
        Ok(res)
    }

    /// `MulDec`.
    pub fn mul_dec(&self, d: &LegacyDec) -> Result<Self> {
        self.map_nonzero(|a| a.checked_mul(d))
    }

    /// `MulDecTruncate`.
    pub fn mul_dec_truncate(&self, d: &LegacyDec) -> Result<Self> {
        if d.is_zero() {
            return Ok(Self::new());
        }
        self.map_nonzero(|a| a.checked_mul_truncate(d))
    }

    /// `QuoDecTruncate`.
    pub fn quo_dec_truncate(&self, d: &LegacyDec) -> Result<Self> {
        if d.is_zero() {
            return Err(panic_err("invalid zero decimal"));
        }
        self.map_nonzero(|a| a.checked_quo_truncate(d))
    }

    /// `Intersect`: per-denom minimum with `other`, zeros removed.
    #[must_use]
    pub fn intersect(&self, other: &Self) -> Self {
        // Stored SDK sets are ordered. Keep the first match available for
        // repeated left denominations, including when its amount is zero.
        let ordered = |a: &DecCoin, b: &DecCoin| a.denom <= b.denom;
        let sorted = self.0.is_sorted_by(ordered) && other.0.is_sorted_by(ordered);
        let mut first = BTreeMap::new();
        if !sorted {
            for coin in &other.0 {
                first.entry(&coin.denom).or_insert(&coin.amount);
            }
        }

        let mut right = other.0.as_slice();
        let mut result = Vec::new();
        let zero = LegacyDec::zero();
        for coin in &self.0 {
            let amount = if sorted {
                while let Some((head, rest)) = right.split_first() {
                    if head.denom >= coin.denom {
                        break;
                    }
                    right = rest;
                }
                right
                    .first()
                    .filter(|c| c.denom == coin.denom)
                    .map(|c| &c.amount)
            } else {
                first.get(&coin.denom).copied()
            };
            // A missing match still contributes zero to the minimum.
            let minimum = LegacyDec::min_dec(&coin.amount, amount.unwrap_or(&zero));
            if !minimum.is_zero() {
                result.push(DecCoin::new(coin.denom.clone(), minimum));
            }
        }
        Self(result)
    }

    /// `TruncateDecimal`: integral coins and the decimal change.
    pub fn truncate_decimal(&self) -> Result<(Coins, Self)> {
        let mut truncated = Coins::new();
        let mut change = Self::new();
        let mut append = |denom: &str, whole: Amount, fraction: LegacyDec| {
            if !whole.is_zero() {
                truncated.0.push(Coin::with_amount(denom, whole));
            }
            if !fraction.is_zero() {
                change.0.push(DecCoin::new(denom, fraction));
            }
        };

        // A canonical set needs no sorting or repeated singleton merges.
        // Otherwise combine each component *after* truncation, in input
        // order, so duplicates retain the same carries and overflow errors.
        let unique_ordered = self.0.is_sorted_by(|a, b| a.denom < b.denom);
        let mut sums: BTreeMap<&str, (Amount, LegacyDec)> = BTreeMap::new();
        for coin in &self.0 {
            let whole = coin.amount.truncate_int();
            let fraction = m(coin.amount.checked_sub(&LegacyDec::from_int(&whole)))?;
            if unique_ordered {
                append(&coin.denom, whole, fraction);
            } else {
                let (units, remainder) = sums.entry(&coin.denom).or_default();
                *units = units.checked_add(&whole).map_err(add_panic)?;
                *remainder = m(remainder.checked_add(&fraction))?;
            }
        }
        for (denom, (whole, fraction)) in sums {
            append(denom, whole, fraction);
        }
        Ok((truncated, change))
    }

    /// `Validate` (as a bool).
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.0
            .iter()
            .all(|c| is_valid_denom(&c.denom) && c.amount.is_positive())
            && self.0.windows(2).all(|w| w[0].denom < w[1].denom)
    }
}

impl fmt::Display for DecCoins {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts: Vec<String> = self.0.iter().map(ToString::to_string).collect();
        f.write_str(&parts.join(","))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> LegacyDec {
        LegacyDec::from_str_go(s).unwrap()
    }

    // The ordered walk and fallback both use the first matching amount.
    #[test]
    fn intersection_preserves_first_match_and_left_order() {
        let a = DecCoins(vec![
            DecCoin::new("aaa", d("-1")),
            DecCoin::new("bbb", d("9")),
            DecCoin::new("bbb", d("1")),
            DecCoin::new("ddd", d("5")),
        ]);
        let b = DecCoins(vec![
            DecCoin::new("bbb", d("2")),
            DecCoin::new("bbb", d("7")),
            DecCoin::new("ccc", d("4")),
            DecCoin::new("ddd", d("0")),
            DecCoin::new("ddd", d("9")),
        ]);
        let expected = DecCoins(vec![
            DecCoin::new("aaa", d("-1")),
            DecCoin::new("bbb", d("2")),
            DecCoin::new("bbb", d("1")),
        ]);
        assert_eq!(a.intersect(&b), expected);
        let mut unsorted = b.clone();
        unsorted.0.rotate_right(2);
        assert_eq!(a.intersect(&unsorted), expected);
        let mut reversed = a;
        reversed.0.reverse();
        let mut want = expected;
        want.0.reverse();
        assert_eq!(reversed.intersect(&b), want);
    }

    // Two fractional parts can sum to more than one without becoming a payout.
    #[test]
    fn truncation_splits_each_coin_before_combining() {
        let input = DecCoins(vec![
            DecCoin::new("zzz", d("1.75")),
            DecCoin::new("aaa", d("2.25")),
            DecCoin::new("bbb", d("1")),
            DecCoin::new("zzz", d("2.75")),
            DecCoin::new("aaa", d("-1.25")),
            DecCoin::new("bbb", d("-1")),
        ]);
        let (paid, dust) = input.truncate_decimal().unwrap();
        assert_eq!(paid.to_string(), "1aaa,3zzz");
        assert_eq!(dust, DecCoins(vec![DecCoin::new("zzz", d("1.5"))]));
    }

    // Adding a later negative amount must not mask an earlier overflow.
    #[test]
    fn truncation_stops_at_overflow_before_cancellation() {
        let input = DecCoins(vec![
            DecCoin::new("utia", LegacyDec::max_value()),
            DecCoin::new("utia", d("1")),
            DecCoin::new("utia", d("-1")),
        ]);
        let max = Coin::with_amount("utia", LegacyDec::max_value().truncate_int());
        let one = Coin::new("utia", 1);
        let expected = Coins(vec![max]).add(&Coins(vec![one])).unwrap_err();
        assert_eq!(input.truncate_decimal().unwrap_err(), expected);
    }

    // A long ordered input retains both components of every other coin.
    #[test]
    fn ordered_rewards_skip_missing_and_zero_parts() {
        let input = DecCoins(
            (0..4096)
                .map(|i| DecCoin::new(format!("denom{i:04}"), d("1.5")))
                .collect(),
        );
        let caps = DecCoins(input.0.iter().step_by(2).cloned().collect());
        let capped = input.intersect(&caps);
        assert_eq!(capped, caps);
        let (whole, fraction) = capped.truncate_decimal().unwrap();
        assert_eq!(whole.0.len(), 2048);
        assert_eq!(fraction.0.len(), 2048);
        assert_eq!(whole.0[2047], Coin::new("denom4094", 1));
        assert_eq!(fraction.0[0], DecCoin::new("denom0000", d("0.5")));
    }

    // Check stored atomics and the Go rounding and subtraction rules.
    #[test]
    fn arithmetic_matches_go() {
        let a = DecCoins(vec![DecCoin::new("utia", d("10.5"))]);
        let b = DecCoins(vec![
            DecCoin::new("atom", d("1")),
            DecCoin::new("utia", d("0.5")),
        ]);
        assert_eq!(
            a.add(&b).unwrap().to_string(),
            "1.000000000000000000atom,11.000000000000000000utia"
        );
        assert!(a.sub(&b).is_err());
        let (t, ch) = a.truncate_decimal().unwrap();
        assert_eq!(t.to_string(), "10utia");
        assert_eq!(ch.to_string(), "0.500000000000000000utia");
        assert_eq!(a.intersect(&b).to_string(), "0.500000000000000000utia");
        assert_eq!(
            a.mul_dec_truncate(&d("0.98")).unwrap().to_string(),
            "10.290000000000000000utia"
        );
        assert_eq!(a.to_proto()[0].amount, "10500000000000000000");
    }
}
