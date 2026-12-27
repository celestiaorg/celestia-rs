//! Property tests for `Int`, `Uint` and `LegacyDec`.
//!
//! Each operation is compared with exact big-integer arithmetic. Rounding
//! rules are stated as inequalities on the exact value (for example "the
//! result is the nearest unit, ties to even"), not by doing the division
//! the crate does. Agreement with Go on fixed vectors is the job of
//! `conformance.rs`; these tests cover the whole value range, the bounds
//! and the rounding edges.

#![expect(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap or expect is a test failure"
)]

use math::{Int, LegacyDec, MathError, Uint};
use num_bigint::{BigInt, BigUint, Sign};
use num_traits::{One, Signed, ToPrimitive, Zero};
use proptest::prelude::*;

/// 10^18: one whole unit of a `LegacyDec`.
fn unit() -> BigInt {
    BigInt::from(1_000_000_000_000_000_000u64)
}

fn two_pow(bits: usize) -> BigInt {
    BigInt::one() << bits
}

/// The largest magnitude of an `Int` or `Uint`: 2^256 - 1.
fn int_max() -> BigInt {
    two_pow(256) - 1
}

/// The largest magnitude of a `LegacyDec` in units of 10^-18.
fn dec_max() -> BigInt {
    two_pow(256) * unit() - 1
}

fn signed(strategy: impl Strategy<Value = BigInt>) -> impl Strategy<Value = BigInt> {
    (strategy, any::<bool>()).prop_map(|(v, neg)| if neg { -v } else { v })
}

/// A magnitude below 2^`bits`, of any size, with extra weight on small
/// values and on the values next to the bound.
fn magnitude(max: BigInt) -> impl Strategy<Value = BigInt> {
    let bytes = usize::try_from(max.bits().div_ceil(8)).unwrap();
    prop_oneof![
        2 => (0u64..1000).prop_map(BigInt::from),
        2 => any::<u64>().prop_map(BigInt::from),
        4 => proptest::collection::vec(any::<u8>(), 0..=bytes)
            .prop_map(|bytes| BigInt::from_bytes_be(Sign::Plus, &bytes)),
        2 => (0u64..4).prop_map({
            let max = max.clone();
            move |below| &max - BigInt::from(below)
        }),
    ]
    .prop_map(move |v| if v > max { v % (&max + 1) } else { v })
}

/// A big integer that can be outside the `Int` range.
fn wide() -> impl Strategy<Value = BigInt> {
    signed(magnitude(two_pow(270)))
}

fn int() -> impl Strategy<Value = Int> {
    signed(magnitude(int_max())).prop_map(|v| Int::from_bigint(v).expect("in range"))
}

fn uint() -> impl Strategy<Value = Uint> {
    magnitude(int_max())
        .prop_map(|v| Uint::from_biguint(v.to_biguint().unwrap()).expect("in range"))
}

/// A decimal of any size, or one with few digits (amounts, rates).
fn dec() -> impl Strategy<Value = LegacyDec> {
    prop_oneof![
        3 => signed(magnitude(dec_max())),
        2 => signed(magnitude(two_pow(120))),
        2 => (any::<i64>(), 0u32..=18).prop_map(|(v, zeros)| BigInt::from(v) * BigInt::from(10u64.pow(zeros))),
        // Exactly half way between two integers: the tie of the rounding.
        1 => (-1000i64..1000).prop_map(|whole| BigInt::from(whole) * unit() + unit() / 2),
    ]
    .prop_map(|scaled| LegacyDec::from_scaled(scaled).expect("in range"))
}

/// `Ok` when the exact result fits, the overflow error otherwise.
fn int_result(exact: &BigInt) -> Result<BigInt, MathError> {
    if exact.magnitude() <= int_max().magnitude() {
        Ok(exact.clone())
    } else {
        Err(MathError::IntOverflow)
    }
}

fn dec_result(exact: &BigInt) -> Result<BigInt, MathError> {
    if exact.magnitude() <= dec_max().magnitude() {
        Ok(exact.clone())
    } else {
        Err(MathError::IntOverflow)
    }
}

fn scaled(result: Result<LegacyDec, MathError>) -> Result<BigInt, MathError> {
    result.map(|d| d.as_scaled().clone())
}

fn value(result: Result<Int, MathError>) -> Result<BigInt, MathError> {
    result.map(Int::into_bigint)
}

/// True when `r` is the integer nearest to `num / den`, ties to even.
fn is_nearest_even(r: &BigInt, num: &BigInt, den: &BigInt) -> bool {
    // |r * den - num| * 2 <= |den|, and on a tie r is even.
    let twice_error: BigInt = (r * den - num).abs() * 2;
    match twice_error.cmp(&den.abs()) {
        core::cmp::Ordering::Less => true,
        core::cmp::Ordering::Equal => (r % BigInt::from(2)).is_zero(),
        core::cmp::Ordering::Greater => false,
    }
}

/// True when `r` is `num / den` rounded toward zero.
fn is_truncation(r: &BigInt, num: &BigInt, den: &BigInt) -> bool {
    let rest = num - r * den;
    rest.abs() < den.abs() && (rest.is_zero() || rest.sign() == num.sign())
}

/// True when `r` is the smallest integer not below `num / den`.
fn is_ceiling(r: &BigInt, num: &BigInt, den: &BigInt) -> bool {
    // r - 1 < num / den <= r. Multiply by `den`; a negative `den` turns the
    // inequalities around.
    let (low, high) = ((r - 1) * den, r * den);
    if den.is_positive() {
        low < *num && *num <= high
    } else {
        low > *num && *num >= high
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// `Int` holds exactly the integers of magnitude below 2^256.
    /// Addition, subtraction and multiplication give the exact result or
    /// the overflow error. Division truncates toward zero. `mod` gives the
    /// least non-negative remainder.
    #[test]
    fn int_arithmetic_is_exact_and_bounded(a in int(), b in int(), raw in any::<i64>(), w in wide()) {
        let (x, y) = (a.as_bigint(), b.as_bigint());
        prop_assert_eq!(value(a.checked_add(&b)), int_result(&(x + y)));
        prop_assert_eq!(value(a.checked_sub(&b)), int_result(&(x - y)));
        prop_assert_eq!(value(a.checked_mul(&b)), int_result(&(x * y)));

        if b.is_zero() {
            prop_assert_eq!(a.checked_quo(&b), Err(MathError::DivideByZero));
            prop_assert_eq!(a.checked_mod(&b), Err(MathError::DivideByZero));
        } else {
            let q = a.checked_quo(&b).unwrap();
            prop_assert!(is_truncation(q.as_bigint(), x, y), "{} / {} = {}", x, y, q);
            let m = a.checked_mod(&b).unwrap().into_bigint();
            prop_assert!(!m.is_negative() && m < y.abs());
            prop_assert!(((x - &m) % y).is_zero());
        }

        // The `i64` variants are the same operations.
        let r = Int::from_i64(raw);
        prop_assert_eq!(a.checked_add_raw(raw), a.checked_add(&r));
        prop_assert_eq!(a.checked_sub_raw(raw), a.checked_sub(&r));
        prop_assert_eq!(a.checked_mul_raw(raw), a.checked_mul(&r));
        prop_assert_eq!(a.checked_quo_raw(raw), a.checked_quo(&r));
        prop_assert_eq!(a.checked_mod_raw(raw), a.checked_mod(&r));

        prop_assert_eq!(a.neg().into_bigint(), -x);
        prop_assert_eq!(a.abs().into_bigint(), x.abs());
        prop_assert_eq!(a.sign(), i32::from(x.is_positive()) - i32::from(x.is_negative()));
        prop_assert_eq!((a.is_zero(), a.is_negative(), a.is_positive()), (x.is_zero(), x.is_negative(), x.is_positive()));
        prop_assert_eq!(a.to_i64(), x.to_i64());
        prop_assert_eq!(a.to_u64(), x.to_u64());
        prop_assert_eq!((a.is_i64(), a.is_u64()), (x.to_i64().is_some(), x.to_u64().is_some()));
        prop_assert_eq!(a.cmp(&b), x.cmp(y));

        // The range is the same for every way to make an `Int`.
        let fits = w.magnitude() <= int_max().magnitude();
        prop_assert_eq!(Int::from_bigint(w.clone()).is_ok(), fits);
        prop_assert_eq!(Int::parse(&w.to_string()).is_ok(), fits);
        prop_assert_eq!(Int::unmarshal(w.to_string().as_bytes()).is_ok(), fits);
        prop_assert_eq!(
            Int::unmarshal_overflow_bits(w.to_string().as_bytes()),
            (!fits).then(|| w.bits())
        );
    }

    /// An `Int` round-trips through its text, its protobuf bytes and its
    /// JSON string. Go integer literals (hex, octal, binary, `_` between
    /// digits) parse to the same value. Other text is rejected.
    #[test]
    fn int_text_round_trips(a in int(), junk in "[ .,eEgG/:~]", at in any::<prop::sample::Index>()) {
        let x = a.as_bigint();
        let text = a.to_string();
        prop_assert_eq!(&text, &x.to_string());
        prop_assert_eq!(Int::parse(&text), Ok(a.clone()));
        prop_assert_eq!(a.marshal(), text.as_bytes());
        prop_assert_eq!(Int::unmarshal(&a.marshal()), Ok(a.clone()));
        prop_assert_eq!(a.to_json(), format!("\"{text}\""));
        prop_assert_eq!(Int::from_json(a.to_json().as_bytes()), Ok(a.clone()));
        prop_assert_eq!(serde_json::to_string(&a).unwrap(), a.to_json());
        prop_assert_eq!(serde_json::from_str::<Int>(&a.to_json()).unwrap(), a.clone());
        prop_assert_eq!(Int::unmarshal(b""), Ok(Int::zero()));

        let sign = if x.is_negative() { "-" } else { "" };
        let magnitude = x.magnitude();
        for literal in [
            format!("{sign}0x{magnitude:x}"),
            format!("{sign}0X{magnitude:X}"),
            format!("{sign}0o{magnitude:o}"),
            format!("{sign}0{magnitude:o}"),
            format!("{sign}0b{magnitude:b}"),
            format!("+{magnitude}"),
        ] {
            if sign == "-" && literal.starts_with('+') {
                continue;
            }
            prop_assert_eq!(Int::parse(&literal), Ok(a.clone()), "{}", &literal);
            prop_assert_eq!(math::parse_big_int_text(literal.as_bytes()), Some(x.clone()));
        }
        // A `_` is allowed between two digits (and after a base prefix).
        let digits = format!("{magnitude:x}");
        let grouped: Vec<String> = digits.as_bytes().chunks(3).map(|c| String::from_utf8(c.to_vec()).unwrap()).collect();
        prop_assert_eq!(Int::parse(&format!("{sign}0x_{}", grouped.join("_"))), Ok(a.clone()));
        let trailing = format!("{sign}0x{}_", grouped.join("_"));
        prop_assert!(Int::parse(&trailing).is_err());
        let doubled = format!("{sign}0x{}", grouped.join("__"));
        prop_assert!(Int::parse(&doubled).is_err() || grouped.len() == 1);

        // Any other byte anywhere makes the text invalid.
        let mut broken = text.clone();
        broken.insert_str(at.index(text.len() + 1), &junk);
        prop_assert_eq!(Int::parse(&broken), Err(MathError::InvalidInt(broken.clone())));
        prop_assert!(Int::unmarshal(broken.as_bytes()).is_err());
    }

    /// `Uint` holds exactly the integers from 0 to 2^256 - 1. Its
    /// operations are exact, or fail when the result leaves that range.
    #[test]
    fn uint_arithmetic_is_exact_and_bounded(a in uint(), b in uint(), w in wide()) {
        let (x, y) = (a.as_biguint(), b.as_biguint());
        let max: BigUint = int_max().to_biguint().unwrap();
        let bounded = |exact: BigUint| if exact <= max { Ok(exact) } else { Err(MathError::IntOverflow) };
        let got = |result: Result<Uint, MathError>| result.map(|u| u.as_biguint().clone());
        prop_assert_eq!(got(a.checked_add(&b)), bounded(x + y));
        prop_assert_eq!(got(a.checked_mul(&b)), bounded(x * y));
        if x >= y {
            prop_assert_eq!(got(a.checked_sub(&b)), Ok(x - y));
        } else {
            prop_assert_eq!(a.checked_sub(&b), Err(MathError::NegativeUint));
        }
        if y.is_zero() {
            prop_assert_eq!(a.checked_quo(&b), Err(MathError::DivideByZero));
            prop_assert_eq!(a.checked_mod(&b), Err(MathError::DivideByZero));
        } else {
            let q = got(a.checked_quo(&b)).unwrap();
            let m = got(a.checked_mod(&b)).unwrap();
            prop_assert!(&m < y);
            prop_assert_eq!(&(q * y + m), x);
        }
        prop_assert_eq!(a.to_u64(), x.to_u64());
        prop_assert_eq!(a.cmp(&b), x.cmp(y));

        // Text, protobuf bytes and JSON.
        let text = a.to_string();
        prop_assert_eq!(&text, &x.to_string());
        prop_assert_eq!(Uint::parse(&text), Ok(a.clone()));
        prop_assert_eq!(Uint::unmarshal(&a.marshal()), Ok(a.clone()));
        prop_assert_eq!(Uint::from_json(a.to_json().as_bytes()), Ok(a.clone()));
        prop_assert_eq!(serde_json::from_str::<Uint>(&serde_json::to_string(&a).unwrap()).unwrap(), a.clone());
        prop_assert_eq!(Uint::unmarshal(b""), Ok(Uint::zero()));

        // The range.
        let expected = if w.is_negative() {
            Err(MathError::NegativeUint)
        } else if w > int_max() {
            Err(MathError::IntOutOfRange)
        } else {
            Ok(w.to_biguint().unwrap())
        };
        prop_assert_eq!(got(Uint::parse(&w.to_string())), expected.clone());
        prop_assert_eq!(got(Uint::unmarshal(w.to_string().as_bytes())), expected);
    }

    /// `relative_pow(x, n, b)` is `x^n` in fixed point with base unit `b`.
    /// For a whole multiple `k * b` no rounding happens: the result is
    /// `k^n * b`. For `x <= b` the result never exceeds `b`.
    #[test]
    fn relative_pow_is_fixed_point_power(
        k in 0u64..12,
        n in 0u64..14,
        b in prop_oneof![Just(1u64), Just(10), Just(1_000_000_000), Just(1_000_000_000_000_000_000), 1u64..1_000_000],
        fraction in any::<prop::sample::Index>(),
    ) {
        let base = Uint::from_u64(b);
        let x = Uint::from_biguint(BigUint::from(k) * b).unwrap();
        let power = Uint::relative_pow(&x, &Uint::from_u64(n), &base).unwrap();
        let expected = if k == 0 && n == 0 {
            // Go returns one (not the base unit) for 0^0.
            BigUint::one()
        } else {
            num_traits::pow(BigUint::from(k), usize::try_from(n).unwrap()) * b
        };
        prop_assert_eq!(power.as_biguint(), &expected);

        // A value in (0, b]: its powers stay in [0, b] and do not grow.
        let x = Uint::from_u64(1 + fraction.index(usize::try_from(b).unwrap()) as u64);
        let mut previous = base.clone();
        for n in 1..6u64 {
            let power = Uint::relative_pow(&x, &Uint::from_u64(n), &base).unwrap();
            prop_assert!(power <= base);
            // Each step rounds to the nearest unit, so allow one unit.
            prop_assert!(power <= previous.checked_add(&Uint::one()).unwrap());
            previous = power;
        }
        prop_assert_eq!(Uint::relative_pow(&x, &Uint::one(), &base), Ok(x.clone()));
        prop_assert_eq!(Uint::relative_pow(&x, &Uint::zero(), &base), Ok(base));
    }

    /// A decimal prints with exactly 18 fraction digits and parses back.
    /// Its protobuf form is the integer count of 10^-18 units. A decimal
    /// string with up to 18 fraction digits parses to its exact value, and
    /// more digits are rejected.
    #[test]
    fn dec_text_round_trips(
        d in dec(),
        negative in any::<bool>(),
        int_digits in "[0-9]{1,30}",
        fraction in proptest::option::of("[0-9]{1,24}"),
    ) {
        let v = d.as_scaled();
        let text = d.to_string();
        let (int_part, fraction_part) = text.split_once('.').expect("a decimal point");
        prop_assert_eq!(fraction_part.len(), 18);
        prop_assert!(fraction_part.bytes().all(|b| b.is_ascii_digit()));
        let whole: BigInt = int_part.parse().unwrap();
        let fraction_units: BigInt = fraction_part.parse().unwrap();
        let magnitude = whole.abs() * unit() + fraction_units;
        prop_assert_eq!(&magnitude, &v.abs());
        prop_assert_eq!(text.starts_with('-'), v.is_negative());
        prop_assert_eq!(LegacyDec::from_str_go(&text), Ok(d.clone()));
        prop_assert_eq!(text.parse::<LegacyDec>(), Ok(d.clone()));

        prop_assert_eq!(d.marshal(), v.to_string().into_bytes());
        prop_assert_eq!(LegacyDec::unmarshal(&d.marshal()), Ok(d.clone()));
        prop_assert_eq!(LegacyDec::unmarshal(b""), Ok(LegacyDec::zero()));
        prop_assert_eq!(d.to_json(), format!("\"{text}\""));
        prop_assert_eq!(LegacyDec::from_json(d.to_json().as_bytes()), Ok(d.clone()));
        prop_assert_eq!(serde_json::from_str::<LegacyDec>(&serde_json::to_string(&d).unwrap()).unwrap(), d.clone());
        // The protobuf form of the JSON string.
        prop_assert_eq!(math::legacy_dec_json_to_proto_bytes(&text), Ok(d.marshal()));

        // Parsing a written decimal.
        let sign = if negative { "-" } else { "" };
        let written = match &fraction {
            Some(fraction) => format!("{sign}{int_digits}.{fraction}"),
            None => format!("{sign}{int_digits}"),
        };
        let fraction = fraction.unwrap_or_default();
        let parsed = LegacyDec::from_str_go(&written);
        if fraction.len() > 18 {
            let value = written.strip_prefix('-').unwrap_or(&written).to_owned();
            let excess_places = fraction.len() - 18;
            prop_assert_eq!(parsed, Err(MathError::ExcessPrecision { value, excess_places }));
        } else {
            let mut units: BigInt = format!("{int_digits}{fraction:0<18}").parse().unwrap();
            if negative {
                units = -units;
            }
            prop_assert_eq!(scaled(parsed), Ok(units));
        }
        for malformed in [
            format!("{sign}{int_digits}."),
            format!("{sign}.{int_digits}"),
            format!("{written}.1.1"),
            format!("{written} "),
        ] {
            prop_assert!(LegacyDec::from_str_go(&malformed).is_err(), "{}", &malformed);
        }
    }

    /// A decimal holds the multiples of 10^-18 of magnitude below
    /// 2^256. Every way to make one has that range.
    #[test]
    fn dec_range_is_enforced(w in signed(magnitude(two_pow(330))), i in any::<i64>(), prec in -2i64..22) {
        let fits = w.magnitude() <= dec_max().magnitude();
        prop_assert_eq!(LegacyDec::from_scaled(w.clone()).is_ok(), fits);
        prop_assert_eq!(LegacyDec::unmarshal(w.to_string().as_bytes()).is_ok(), fits);
        prop_assert_eq!(LegacyDec::from_bigint_with_prec(&w, 18).is_ok(), fits);
        prop_assert_eq!(LegacyDec::max_value().as_scaled().clone(), dec_max());

        // `new_with_prec(i, p)` is `i / 10^p`, for a precision of 0 to 18.
        let result = LegacyDec::new_with_prec(i, prec);
        if (0..=18).contains(&prec) {
            let zeros = u32::try_from(18 - prec).unwrap();
            prop_assert_eq!(scaled(result), Ok(BigInt::from(i) * BigInt::from(10u64.pow(zeros))));
            prop_assert_eq!(
                scaled(LegacyDec::from_int_with_prec(&Int::from_i64(i), prec)),
                Ok(BigInt::from(i) * BigInt::from(10u64.pow(zeros)))
            );
        } else {
            prop_assert_eq!(result, Err(MathError::InvalidPrecision(prec)));
        }
        prop_assert_eq!(LegacyDec::new(i).as_scaled().clone(), BigInt::from(i) * unit());
        prop_assert_eq!(LegacyDec::from(i), LegacyDec::new(i));
    }

    /// Decimal addition and subtraction are exact. Multiplication rounds
    /// the exact product to the nearest 10^-18, ties to even; the truncate
    /// and round-up forms round toward zero and toward positive infinity.
    /// Each one fails exactly when the result leaves the range.
    #[test]
    fn dec_add_and_mul_round_as_specified(a in dec(), b in dec(), i in int(), raw in any::<i64>()) {
        let (x, y) = (a.as_scaled(), b.as_scaled());
        prop_assert_eq!(scaled(a.checked_add(&b)), dec_result(&(x + y)));
        prop_assert_eq!(scaled(a.checked_sub(&b)), dec_result(&(x - y)));

        // The exact product has 36 fraction digits: x * y / 10^18 units.
        let product = x * y;
        let check = |result: Result<LegacyDec, MathError>, rounds: fn(&BigInt, &BigInt, &BigInt) -> bool, name: &str| {
            match result {
                Ok(r) => {
                    prop_assert!(rounds(r.as_scaled(), &product, &unit()), "{}: {} * {} = {}", name, &a, &b, &r);
                    Ok(())
                }
                Err(err) => {
                    prop_assert_eq!(err, MathError::IntOverflow);
                    // Out of range even after rounding toward zero.
                    prop_assert!((&product / unit()).magnitude() >= dec_max().magnitude(), "{} overflows", name);
                    Ok(())
                }
            }
        };
        check(a.checked_mul(&b), is_nearest_even, "mul")?;
        check(a.checked_mul_truncate(&b), is_truncation, "mul_truncate")?;
        check(a.checked_mul_round_up(&b), is_ceiling, "mul_round_up")?;
        // A product well inside the range never fails.
        if product.bits() < 300 {
            prop_assert!(a.checked_mul(&b).is_ok() && a.checked_mul_truncate(&b).is_ok() && a.checked_mul_round_up(&b).is_ok());
        }
        // Multiplication does not depend on the order.
        prop_assert_eq!(a.checked_mul(&b), b.checked_mul(&a));

        // By an integer: exact.
        prop_assert_eq!(scaled(a.checked_mul_int(&i)), dec_result(&(x * i.as_bigint())));
        prop_assert_eq!(scaled(a.checked_mul_int64(raw)), dec_result(&(x * raw)));
        prop_assert_eq!(LegacyDec::from_int(&i).as_scaled().clone(), i.as_bigint() * unit());
        prop_assert_eq!(i.to_legacy_dec(), LegacyDec::from_int(&i));
        prop_assert_eq!(LegacyDec::from(&i), LegacyDec::from_int(&i));

        prop_assert_eq!(a.neg().as_scaled().clone(), -x);
        prop_assert_eq!(a.abs().as_scaled().clone(), x.abs());
        prop_assert_eq!(a.cmp(&b), x.cmp(y));
        prop_assert_eq!(LegacyDec::min_dec(&a, &b).as_scaled().clone(), x.min(y).clone());
        prop_assert_eq!(LegacyDec::max_dec(&a, &b).as_scaled().clone(), x.max(y).clone());
    }

    /// Decimal division. `quo_truncate` rounds the exact quotient toward
    /// zero. `quo` is within half a unit (plus the 10^-36 it truncates
    /// first) of the exact quotient, and exact when the quotient is.
    /// `quo_round_up` rounds toward positive infinity for operands of the
    /// same sign. Division by an integer truncates.
    #[test]
    fn dec_division_rounds_as_specified(a in dec(), b in dec(), i in int(), raw in any::<i64>()) {
        let (x, y) = (a.as_scaled(), b.as_scaled());
        if b.is_zero() {
            prop_assert_eq!(a.checked_quo(&b), Err(MathError::DivideByZero));
            prop_assert_eq!(a.checked_quo_truncate(&b), Err(MathError::DivideByZero));
            prop_assert_eq!(a.checked_quo_round_up(&b), Err(MathError::DivideByZero));
        } else {
            // The exact quotient is x * 10^18 / y units.
            let num = x * unit();
            let truncated = &num / y;
            let in_range = truncated.magnitude() < dec_max().magnitude();

            match a.checked_quo_truncate(&b) {
                Ok(q) => prop_assert!(is_truncation(q.as_scaled(), &num, y)),
                Err(err) => prop_assert!(err == MathError::IntOverflow && !in_range),
            }
            match a.checked_quo(&b) {
                Ok(q) => {
                    // 2 * |q * y - num| <= |y| * (1 + 2 / 10^18).
                    let error = (q.as_scaled() * y - &num).abs() * 2 * unit();
                    prop_assert!(error <= y.abs() * (unit() + 2), "{} / {} = {}", &a, &b, &q);
                    if (&num % y).is_zero() {
                        prop_assert_eq!(q.as_scaled(), &truncated);
                    }
                }
                Err(err) => prop_assert!(err == MathError::IntOverflow && !in_range),
            }
            match a.checked_quo_round_up(&b) {
                Ok(q) => {
                    let exact = (&num % y).is_zero();
                    let positive = x.sign() == y.sign() || x.is_zero();
                    if positive || exact || truncated.is_zero() {
                        prop_assert!(is_ceiling(q.as_scaled(), &num, y), "{} / {} = {}", &a, &b, &q);
                    } else {
                        // As Go does: a negative, inexact quotient of
                        // magnitude one unit or more is one unit above its
                        // ceiling.
                        prop_assert!(is_ceiling(&(q.as_scaled() - 1), &num, y), "{} / {} = {}", &a, &b, &q);
                    }
                }
                Err(err) => prop_assert!(err == MathError::IntOverflow && !in_range),
            }
            if in_range {
                prop_assert!(a.checked_quo_truncate(&b).is_ok());
            }
        }

        for (divisor, result) in [
            (i.as_bigint().clone(), a.checked_quo_int(&i)),
            (BigInt::from(raw), a.checked_quo_int64(raw)),
        ] {
            if divisor.is_zero() {
                prop_assert_eq!(result, Err(MathError::DivideByZero));
            } else {
                prop_assert!(is_truncation(result.unwrap().as_scaled(), x, &divisor));
            }
        }
    }

    /// Rounding a decimal to an integer: `ceil` toward positive infinity,
    /// `truncate` toward zero, `round` to the nearest integer with ties to
    /// even. The `i64` forms fail exactly when the integer does not fit.
    #[test]
    fn dec_to_integer_rounding(d in dec()) {
        let v = d.as_scaled();
        let one = BigInt::one();

        let truncated = d.truncate_int().into_bigint();
        prop_assert!(is_truncation(&truncated, v, &unit()));
        prop_assert_eq!(d.truncate_dec().as_scaled().clone(), &truncated * unit());
        prop_assert_eq!(d.truncate_int64().ok(), truncated.to_i64());
        prop_assert_eq!(d.is_integer(), (v % unit()).is_zero());
        prop_assert_eq!(d.is_integer(), d.truncate_dec() == d);

        // The ceiling is at most 2^256, one more than the largest `Int`.
        match d.ceil() {
            Ok(c) => {
                prop_assert!(c.is_integer());
                prop_assert!(is_ceiling(&(c.as_scaled() / unit()), v, &unit()));
            }
            Err(err) => {
                prop_assert_eq!(err, MathError::IntOverflow);
                prop_assert!(*v > (two_pow(256) - &one) * unit());
            }
        }

        let nearest = if is_nearest_even(&truncated, v, &unit()) {
            truncated.clone()
        } else if v.is_negative() {
            &truncated - &one
        } else {
            &truncated + &one
        };
        prop_assert!(is_nearest_even(&nearest, v, &unit()));
        match d.round_int() {
            Ok(r) => prop_assert_eq!(r.as_bigint(), &nearest),
            Err(err) => {
                prop_assert_eq!(err, MathError::IntOutOfRange);
                prop_assert!(nearest.magnitude() > int_max().magnitude());
            }
        }
        prop_assert_eq!(d.round_int64().ok(), nearest.to_i64());
        prop_assert_eq!(
            (d.is_zero(), d.is_negative(), d.is_positive()),
            (v.is_zero(), v.is_negative(), v.is_positive())
        );
    }

    /// A power is exact when every intermediate product is a multiple of
    /// 10^-18: for `m / 10^p` to the `n` with `n * p <= 18`.
    #[test]
    fn dec_power_is_exact_when_representable(
        m in -2000i64..2000,
        // `places * n <= 18`.
        (places, n) in (0u32..=6).prop_flat_map(|places| {
            let max_power = if places == 0 { 9 } else { (18 / u64::from(places)).min(9) };
            (Just(places), 0..=max_power)
        }),
    ) {
        let d = LegacyDec::new_with_prec(m, i64::from(places)).unwrap();
        // (m / 10^p)^n = m^n / 10^(p * n) = m^n * 10^(18 - p * n) units.
        let n_usize = usize::try_from(n).unwrap();
        let zeros = 18 - places as usize * n_usize;
        let expected = num_traits::pow(BigInt::from(m), n_usize) * num_traits::pow(BigInt::from(10), zeros);
        prop_assert_eq!(scaled(d.checked_power(n)), Ok(expected));
        prop_assert_eq!(d.checked_power(1), Ok(d.clone()));
        prop_assert_eq!(d.checked_power(0), Ok(LegacyDec::one()));
    }

    /// The square root is within two units (2 * 10^-18) of the exact root,
    /// and exact for the square of a decimal with at most 9 fraction
    /// digits. The root of a negative number is the negated root of its
    /// magnitude.
    #[test]
    fn dec_sqrt_is_close(
        units in prop_oneof![1u128..1_000_000, any::<u64>().prop_map(u128::from), any::<u128>().prop_map(|v| v >> 20)],
        root_units in 1u64..4_000_000_000,
        negative in any::<bool>(),
    ) {
        let x = BigInt::from(units);
        let d = LegacyDec::from_scaled(x.clone()).unwrap();
        let r = d.approx_sqrt().unwrap();
        prop_assert!(!r.is_negative());
        // (r - 2)^2 <= x * 10^18 <= (r + 2)^2 in squared units.
        let target = &x * unit();
        let low: BigInt = (r.as_scaled() - BigInt::from(2)).max(BigInt::zero());
        let high: BigInt = r.as_scaled() + BigInt::from(2);
        prop_assert!(&low * &low <= target && target <= &high * &high, "sqrt({}) = {}", &d, &r);

        // A perfect square: (k * 10^-9)^2.
        let k = BigInt::from(root_units);
        let square = LegacyDec::from_scaled(&k * &k).unwrap();
        prop_assert_eq!(square.approx_sqrt().unwrap().as_scaled().clone(), k * BigInt::from(1_000_000_000u64));

        if negative {
            prop_assert_eq!(d.neg().approx_sqrt(), Ok(r.neg()));
        }
        prop_assert_eq!(d.approx_root(1), Ok(d.clone()));
        prop_assert_eq!(d.approx_root(0), Ok(LegacyDec::one()));
        prop_assert_eq!(d.approx_root(2), Ok(r));
    }
}
