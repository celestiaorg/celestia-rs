//! `Timestamp` JSON as pbjson-types 0.7.0 wrote and read it through Chrono
//! 0.4: `DateTime::<Utc>::to_rfc3339` on output and
//! `DateTime::parse_from_rfc3339` on input. Both are ported here step for
//! step, including Chrono's range limits, leap-second handling, check
//! order and error messages, so nothing a node emits or accepts changes.

use crate::Timestamp;
use serde::Serialize;
use serde::de::Visitor;
use std::fmt::Write;

/// First day Chrono can represent (-262143-01-01), in days since 1970-01-01.
const MIN_DAY: i64 = -96_465_292;
/// Last day Chrono can represent (+262142-12-31), in days since 1970-01-01.
const MAX_DAY: i64 = 95_026_236;

const NANOS_PER_SEC: u32 = 1_000_000_000;

/// Chrono's `ParseError` messages.
const OUT_OF_RANGE: &str = "input is out of range";
const INVALID: &str = "input contains invalid characters";
const TOO_SHORT: &str = "premature end of input";
const TOO_LONG: &str = "trailing input";

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Proleptic Gregorian `(year, month, day)` of a day since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// `DateTime::<Utc>::from_timestamp(seconds, nanos).to_rfc3339()`, or the
/// error pbjson-types returned when that conversion failed.
fn to_rfc3339(ts: Timestamp) -> Result<String, &'static str> {
    let Timestamp { seconds, nanos } = ts;
    let nanos: u32 = nanos
        .try_into()
        .map_err(|_| "out of range integral type conversion attempted")?;
    const INVALID_DATETIME: &str = "invalid or out-of-range datetime";

    let days = seconds.div_euclid(86_400);
    let secs_of_day = seconds.rem_euclid(86_400) as u32;
    if !(MIN_DAY..=MAX_DAY).contains(&days) {
        return Err(INVALID_DATETIME);
    }
    // Chrono keeps a leap second as nanos in 1e9..2e9 on second 59.
    if nanos >= 2 * NANOS_PER_SEC || (nanos >= NANOS_PER_SEC && secs_of_day % 60 != 59) {
        return Err(INVALID_DATETIME);
    }

    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let min = secs_of_day / 60 % 60;
    let mut sec = secs_of_day % 60;
    let mut nano = nanos;
    if nano >= NANOS_PER_SEC {
        sec += 1;
        nano -= NANOS_PER_SEC;
    }

    let mut out = String::with_capacity(32);
    // `write!` into a `String` cannot fail.
    if (0..=9999).contains(&year) {
        let _ = write!(out, "{year:04}");
    } else {
        let _ = write!(out, "{year:+05}");
    }
    let _ = write!(out, "-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}");
    if nano == 0 {
    } else if nano % 1_000_000 == 0 {
        let _ = write!(out, ".{:03}", nano / 1_000_000);
    } else if nano % 1_000 == 0 {
        let _ = write!(out, ".{:06}", nano / 1_000);
    } else {
        let _ = write!(out, ".{nano:09}");
    }
    out.push_str("+00:00");
    Ok(out)
}

/// The digit at `bytes[index]`, as Chrono's RFC 3339 parser reads it.
fn digit(bytes: &[u8], index: usize) -> Result<u8, &'static str> {
    if bytes[index].is_ascii_digit() {
        Ok(bytes[index] - b'0')
    } else {
        Err(INVALID)
    }
}

/// Chrono's `scan::nanosecond`: 1 to 9 digits scaled to nanoseconds;
/// further digits are skipped.
fn nanosecond(s: &str) -> Result<(&str, u32), &'static str> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return Err(TOO_SHORT);
    }
    let mut value = 0u32;
    let mut consumed = 0;
    for &b in bytes.iter().take(9) {
        if !b.is_ascii_digit() {
            break;
        }
        value = value * 10 + u32::from(b - b'0');
        consumed += 1;
    }
    if consumed == 0 {
        return Err(INVALID);
    }
    const SCALE: [u32; 10] = [
        0,
        100_000_000,
        10_000_000,
        1_000_000,
        100_000,
        10_000,
        1_000,
        100,
        10,
        1,
    ];
    let value = value * SCALE[consumed];
    let rest = s[consumed..].trim_start_matches(|c: char| c.is_ascii_digit());
    Ok((rest, value))
}

/// Chrono's `scan::timezone_offset` as RFC 3339 parsing calls it: `Z`,
/// or a sign (`+`, `-` or U+2212) then `HH:MM`. Returns seconds east.
fn timezone_offset(mut s: &str) -> Result<(&str, i32), &'static str> {
    if let Some(b'Z' | b'z') = s.as_bytes().first() {
        return Ok((&s[1..], 0));
    }
    let negative = match s.chars().next() {
        Some('+') => {
            s = &s[1..];
            false
        }
        Some('-') => {
            s = &s[1..];
            true
        }
        Some('\u{2212}') => {
            s = &s['\u{2212}'.len_utf8()..];
            true
        }
        Some(_) => return Err(INVALID),
        None => return Err(TOO_SHORT),
    };

    let b = s.as_bytes();
    if b.len() < 2 {
        return Err(TOO_SHORT);
    }
    let hours = match (b[0], b[1]) {
        (h1 @ b'0'..=b'9', h2 @ b'0'..=b'9') => i32::from((h1 - b'0') * 10 + (h2 - b'0')),
        _ => return Err(INVALID),
    };
    s = &s[2..];

    match s.as_bytes().first() {
        Some(b':') => s = &s[1..],
        Some(_) => return Err(INVALID),
        None => return Err(TOO_SHORT),
    }

    let b = s.as_bytes();
    if b.len() < 2 {
        return Err(TOO_SHORT);
    }
    let minutes = match (b[0], b[1]) {
        (m1 @ b'0'..=b'5', m2 @ b'0'..=b'9') => i32::from((m1 - b'0') * 10 + (m2 - b'0')),
        (b'6'..=b'9', b'0'..=b'9') => return Err(OUT_OF_RANGE),
        _ => return Err(INVALID),
    };
    s = &s[2..];

    let seconds = hours * 3600 + minutes * 60;
    Ok((s, if negative { -seconds } else { seconds }))
}

/// `DateTime::parse_from_rfc3339(s)` converted to UTC, as a `Timestamp`
/// the way pbjson-types built it (`timestamp()`, `timestamp_subsec_nanos()`).
fn parse_rfc3339(s: &str) -> Result<Timestamp, &'static str> {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return Err(TOO_SHORT);
    }

    let year = i64::from(digit(bytes, 0)?) * 1000
        + i64::from(digit(bytes, 1)?) * 100
        + i64::from(digit(bytes, 2)?) * 10
        + i64::from(digit(bytes, 3)?);
    if bytes[4] != b'-' {
        return Err(INVALID);
    }
    let month = u32::from(digit(bytes, 5)? * 10 + digit(bytes, 6)?);
    if bytes[7] != b'-' {
        return Err(INVALID);
    }
    let day = u32::from(digit(bytes, 8)? * 10 + digit(bytes, 9)?);
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return Err(OUT_OF_RANGE);
    }

    if !matches!(bytes[10], b't' | b'T' | b' ') {
        return Err(INVALID);
    }
    let hour = u32::from(digit(bytes, 11)? * 10 + digit(bytes, 12)?);
    if bytes[13] != b':' {
        return Err(INVALID);
    }
    let min = u32::from(digit(bytes, 14)? * 10 + digit(bytes, 15)?);
    if bytes[16] != b':' {
        return Err(INVALID);
    }
    let sec = u32::from(digit(bytes, 17)? * 10 + digit(bytes, 18)?);
    // RFC 3339 allows a leap second; Chrono keeps it as second 59 plus 1e9 nanos.
    let (sec, extra_nanos) = if sec == 60 {
        (59, NANOS_PER_SEC)
    } else {
        (sec, 0)
    };

    let (rest, nano) = if bytes.get(19) == Some(&b'.') {
        let (rest, nanosecond) = nanosecond(&s[20..])?;
        (rest, extra_nanos + nanosecond)
    } else {
        (&s[19..], extra_nanos)
    };

    if hour >= 24
        || min >= 60
        || sec >= 60
        || (nano >= NANOS_PER_SEC && sec != 59)
        || nano >= 2 * NANOS_PER_SEC
    {
        return Err(OUT_OF_RANGE);
    }

    let (rest, offset) = timezone_offset(rest)?;
    if !rest.is_empty() {
        return Err(TOO_LONG);
    }
    if offset <= -86_400 || offset >= 86_400 {
        return Err(OUT_OF_RANGE);
    }

    let local =
        days_from_civil(year, month, day) * 86_400 + i64::from(hour * 3600 + min * 60 + sec);
    Ok(Timestamp {
        seconds: local - i64::from(offset),
        nanos: nano as i32,
    })
}

impl Serialize for Timestamp {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let t = to_rfc3339(*self).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(t.as_str())
    }
}

struct TimestampVisitor;

impl<'de> Visitor<'de> for TimestampVisitor {
    type Value = Timestamp;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a date string")
    }

    fn visit_str<E>(self, s: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        parse_rfc3339(s).map_err(serde::de::Error::custom)
    }
}

impl<'de> serde::Deserialize<'de> for Timestamp {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_str(TimestampVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde::de::value::{BorrowedStrDeserializer, Error};

    /// pbjson-types' own test, without Chrono.
    #[test]
    fn test_date() {
        let encoded = "2016-11-08T21:07:09+05:00";
        let deserializer = BorrowedStrDeserializer::<'_, Error>::new(encoded);
        let a: Timestamp = Timestamp::deserialize(deserializer).unwrap();
        assert_eq!(a.seconds, 1_478_621_229);
        assert_eq!(a.nanos, 0);

        let encoded = serde_json::to_string(&a).unwrap();
        assert_eq!(encoded, "\"2016-11-08T16:07:09+00:00\"");
    }

    #[test]
    fn civil_round_trip() {
        for days in (MIN_DAY..=MAX_DAY)
            .step_by(9_973)
            .chain([MIN_DAY, -1, 0, 1, MAX_DAY])
        {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil_from_days(MIN_DAY), (-262_143, 1, 1));
        assert_eq!(civil_from_days(MAX_DAY), (262_142, 12, 31));
    }
}
