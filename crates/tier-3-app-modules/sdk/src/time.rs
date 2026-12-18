//! Go `time.Time` / `time.Duration` helpers over protobuf `Timestamp` /
//! `Duration`, and the SDK's sortable time encoding (`sdk.FormatTimeBytes`,
//! also the `collections`/`sdk.TimeKey` key codec).
//!
//! Instants are handled as `i128` nanoseconds since the Unix epoch, which
//! covers Go's whole `time.Time` range without overflow.

use std::fmt::Write as _;

use protobuf_wkt::{Duration, Timestamp};

/// Go `sdk.SortableTimeFormat`.
pub const SORTABLE_TIME_FORMAT: &str = "2006-01-02T15:04:05.000000000";
/// Length of [`format_time_bytes`] output for years 0..=9999.
pub const SORTABLE_TIME_LEN: usize = 29;

const NANOS_PER_SEC: i128 = 1_000_000_000;

/// Nanoseconds since the Unix epoch.
#[must_use]
pub fn to_nanos(ts: &Timestamp) -> i128 {
    i128::from(ts.seconds) * NANOS_PER_SEC + i128::from(ts.nanos)
}

/// Inverse of [`to_nanos`] (normalized: `0 <= nanos < 1e9`).
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    reason = "callers pass nanos built from i64 seconds, so seconds fit i64; nanos is below 1e9"
)]
pub fn from_nanos(n: i128) -> Timestamp {
    Timestamp {
        seconds: n.div_euclid(NANOS_PER_SEC) as i64,
        nanos: n.rem_euclid(NANOS_PER_SEC) as i32,
    }
}

/// Duration in nanoseconds (Go `time.Duration` is `int64` nanoseconds; a
/// gogoproto `stdduration` is decoded into it with overflow checking).
#[must_use]
pub fn duration_nanos(d: &Duration) -> i128 {
    i128::from(d.seconds) * NANOS_PER_SEC + i128::from(d.nanos)
}

/// Go `Duration` from nanoseconds.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    reason = "the input is i64 nanos, so seconds fit i64 and the remainder is below 1e9"
)]
pub fn duration_from_nanos(n: i64) -> Duration {
    let n = i128::from(n);
    // Go's Duration proto encoding keeps seconds and nanos with the same sign.
    Duration {
        seconds: (n / NANOS_PER_SEC) as i64,
        nanos: (n % NANOS_PER_SEC) as i32,
    }
}

/// Go `t.Add(d)`.
#[must_use]
pub fn add(ts: &Timestamp, d_nanos: i128) -> Timestamp {
    from_nanos(to_nanos(ts) + d_nanos)
}

/// Go `a.Sub(b)` in nanoseconds: saturates to the `time.Duration` range.
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    reason = "the value is clamped to the i64 range before the cast"
)]
pub fn sub(a: &Timestamp, b: &Timestamp) -> i64 {
    (to_nanos(a) - to_nanos(b)).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// Go `t.IsZero()` (`0001-01-01T00:00:00Z`).
#[must_use]
pub fn is_zero(ts: &Timestamp) -> bool {
    ts.seconds == GO_ZERO_UNIX_SECONDS && ts.nanos == 0
}

/// Unix seconds of Go's zero `time.Time`.
pub const GO_ZERO_UNIX_SECONDS: i64 = -62_135_596_800;

/// Go's zero `time.Time` as a protobuf timestamp (what gogoproto `stdtime`
/// decodes an absent non-nullable timestamp field into).
#[must_use]
pub fn go_zero() -> Timestamp {
    Timestamp {
        seconds: GO_ZERO_UNIX_SECONDS,
        nanos: 0,
    }
}

// Howard Hinnant's civil-date algorithms.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Hinnant's civil_from_days: month and day are small and never negative"
)]
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Broken-down UTC time: (year, month, day, hour, minute, second, nanos).
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rem_euclid values are non-negative and below 1e9 or 86400; seconds come from i64"
)]
pub fn to_civil(ts: &Timestamp) -> (i64, u32, u32, u32, u32, u32, u32) {
    let n = to_nanos(ts);
    let secs = n.div_euclid(NANOS_PER_SEC) as i64;
    let nanos = n.rem_euclid(NANOS_PER_SEC) as u32;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400) as u32;
    let (y, m, d) = civil_from_days(days);
    (y, m, d, sod / 3600, (sod % 3600) / 60, sod % 60, nanos)
}

fn push_year(out: &mut String, y: i64) {
    // Go appendInt(b, year, 4).
    if y < 0 {
        out.push('-');
    }
    let _ = write!(out, "{:04}", y.unsigned_abs());
}

/// Go `sdk.FormatTimeBytes`: `t.UTC().Round(0).Format(SortableTimeFormat)`.
#[must_use]
pub fn format_time_bytes(ts: &Timestamp) -> Vec<u8> {
    let (y, mo, d, h, mi, s, ns) = to_civil(ts);
    let mut out = String::with_capacity(SORTABLE_TIME_LEN);
    push_year(&mut out, y);
    let _ = write!(out, "-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{ns:09}");
    out.into_bytes()
}

/// Go `time.Format(time.RFC3339Nano)` in UTC (trailing fractional zeros
/// trimmed, `Z` suffix): the `String`-free formatting used in events and
/// logs.
#[must_use]
pub fn format_rfc3339_nano(ts: &Timestamp) -> String {
    let (y, mo, d, h, mi, s, ns) = to_civil(ts);
    let mut out = String::new();
    push_year(&mut out, y);
    let _ = write!(out, "-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}");
    if ns != 0 {
        let frac = format!("{ns:09}");
        out.push('.');
        out.push_str(frac.trim_end_matches('0'));
    }
    out.push('Z');
    out
}

/// Go `time.Time.String()` of a UTC time (`%v` / `%s`):
/// `2006-01-02 15:04:05.999999999 +0000 UTC`.
#[must_use]
pub fn go_time_string(ts: &Timestamp) -> String {
    let s = format_rfc3339_nano(ts);
    let body = s.strip_suffix('Z').unwrap_or(&s).replacen('T', " ", 1);
    format!("{body} +0000 UTC")
}

/// Go `time.Duration(n).String()` (`72h3m0.5s`, `1.5ms`, `0s`); `n` is
/// clamped to the `int64` range.
#[must_use]
pub fn go_duration_string(n: i128) -> String {
    let dur = i64::try_from(n).unwrap_or(if n < 0 { i64::MIN } else { i64::MAX });
    let mut rem = dur.unsigned_abs();
    let mut out = String::new();
    if rem < 1_000_000_000 {
        if rem == 0 {
            return "0s".to_owned();
        }
        let (prec, unit) = if rem < 1_000 {
            (0, "ns")
        } else if rem < 1_000_000 {
            (3, "\u{b5}s")
        } else {
            (6, "ms")
        };
        let (frac, rest) = fmt_frac(rem, prec);
        let _ = write!(out, "{rest}{frac}{unit}");
    } else {
        let (frac, secs) = fmt_frac(rem, 9);
        rem = secs;
        let sec = format!("{}{frac}s", rem % 60);
        rem /= 60;
        if rem > 0 {
            let m = format!("{}m", rem % 60);
            rem /= 60;
            if rem > 0 {
                let _ = write!(out, "{rem}h");
            }
            out.push_str(&m);
        }
        out.push_str(&sec);
    }
    if dur < 0 {
        out.insert(0, '-');
    }
    out
}

/// Go `fmtFrac`: the fractional digits of `v / 10^prec` without trailing
/// zeros (with a leading '.' when non-empty) and the integer part.
fn fmt_frac(mut v: u64, prec: u32) -> (String, u64) {
    let mut digits = Vec::new();
    let mut print = false;
    for _ in 0..prec {
        let digit = v % 10;
        print = print || digit != 0;
        if print {
            digits.push(char::from(b'0' + u8::try_from(digit).unwrap_or(0)));
        }
        v /= 10;
    }
    let mut s = String::new();
    if print {
        s.push('.');
        s.extend(digits.iter().rev());
    }
    (s, v)
}

fn digits(b: &[u8]) -> Option<u32> {
    if b.is_empty() || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    b.iter().try_fold(0u32, |acc, c| {
        acc.checked_mul(10)?.checked_add(u32::from(c - b'0'))
    })
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Go `sdk.ParseTimeBytes` (`time.Parse(SortableTimeFormat, …).UTC()`) for
/// four-digit years.
#[must_use]
#[allow(
    clippy::many_single_char_names,
    reason = "one-letter names for the date and time fields, as in Go's time package"
)]
pub fn parse_time_bytes(b: &[u8]) -> Option<Timestamp> {
    if b.len() != SORTABLE_TIME_LEN
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'.'
    {
        return None;
    }
    let y = i64::from(digits(&b[0..4])?);
    let mo = digits(&b[5..7])?;
    let d = digits(&b[8..10])?;
    let h = digits(&b[11..13])?;
    let mi = digits(&b[14..16])?;
    let s = digits(&b[17..19])?;
    let ns = digits(&b[20..29])?;
    if !(1..=12).contains(&mo) || d < 1 || d > days_in_month(y, mo) || h > 23 || mi > 59 || s > 59 {
        return None;
    }
    let secs = days_from_civil(y, mo, d) * 86_400
        + i64::from(h) * 3600
        + i64::from(mi) * 60
        + i64::from(s);
    Some(from_nanos(
        i128::from(secs) * NANOS_PER_SEC + i128::from(ns),
    ))
}

/// Go `t.Add(d)` for a protobuf duration.
#[must_use]
pub fn add_duration(ts: &Timestamp, d: &Duration) -> Timestamp {
    add(ts, duration_nanos(d))
}

/// Orders two instants.
#[must_use]
pub fn cmp(a: &Timestamp, b: &Timestamp) -> std::cmp::Ordering {
    to_nanos(a).cmp(&to_nanos(b))
}

/// Go `a.Before(b)`.
#[must_use]
pub fn before(a: &Timestamp, b: &Timestamp) -> bool {
    to_nanos(a) < to_nanos(b)
}

/// Go `a.After(b)`.
#[must_use]
pub fn after(a: &Timestamp, b: &Timestamp) -> bool {
    to_nanos(a) > to_nanos(b)
}

/// Go `time.Unix(0, 0).UTC()`.
#[must_use]
pub fn unix_epoch() -> Timestamp {
    Timestamp::default()
}

/// Go `t.UTC().Format(time.RFC3339)` (no fractional seconds).
#[must_use]
pub fn format_rfc3339(ts: &Timestamp) -> String {
    let (y, mo, d, h, mi, s, _) = to_civil(ts);
    let mut out = String::new();
    push_year(&mut out, y);
    let _ = write!(out, "-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z");
    out
}

/// Go `time.Parse(time.RFC3339Nano, s)` (Go 1.26 `time/format.go`): the
/// instant as `(t.Unix(), t.Nanosecond())`, `None` where Go errors.
///
/// `Parse` tries the strict `parseRFC3339` first and falls back to the
/// layout parser, which accepts everything the strict one does (with the
/// same result) and more: a one-digit hour, `,` as the fraction separator,
/// any number of fraction digits (truncated to nanoseconds), zone offsets
/// up to `24:60`. This is the layout parser for the chunks of
/// `2006-01-02T15:04:05.999999999Z07:00`.
#[must_use]
#[allow(
    clippy::many_single_char_names,
    reason = "mirrors Go's time layout parser, which uses the same short names"
)]
pub fn parse_rfc3339_nano(s: &[u8]) -> Option<(i64, i32)> {
    fn digit(v: &[u8], i: usize) -> bool {
        v.get(i).is_some_and(u8::is_ascii_digit)
    }
    // `getnum`: one or two digits (exactly two when `fixed`).
    fn getnum(v: &[u8], fixed: bool) -> Option<(i64, &[u8])> {
        if !digit(v, 0) {
            return None;
        }
        if !digit(v, 1) {
            return (!fixed).then(|| (i64::from(v[0] - b'0'), &v[1..]));
        }
        Some((
            i64::from(v[0] - b'0') * 10 + i64::from(v[1] - b'0'),
            &v[2..],
        ))
    }
    fn skip(v: &[u8], c: u8) -> Option<&[u8]> {
        (v.first() == Some(&c)).then(|| &v[1..])
    }
    let comma_or_period = |c: u8| c == b'.' || c == b',';
    // stdLongYear: four digits, the first a digit (`atoi` of all four).
    if s.len() < 4 || !s[..4].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let year = s[..4]
        .iter()
        .fold(0i64, |a, c| a * 10 + i64::from(c - b'0'));
    let v = skip(&s[4..], b'-')?;
    let (month, v) = getnum(v, true)?;
    if !(1..=12).contains(&month) {
        return None;
    }
    let v = skip(v, b'-')?;
    let (day, v) = getnum(v, true)?;
    let v = skip(v, b'T')?;
    let (hour, v) = getnum(v, false)?;
    if hour >= 24 {
        return None;
    }
    let v = skip(v, b':')?;
    let (min, v) = getnum(v, true)?;
    if min >= 60 {
        return None;
    }
    let v = skip(v, b':')?;
    let (sec, mut v) = getnum(v, true)?;
    if sec >= 60 {
        return None;
    }
    // stdFracSecond9: any number of digits after `.` or `,`;
    // `parseNanoseconds` reads at most nine.
    let mut nsec = 0i64;
    if v.len() >= 2 && comma_or_period(v[0]) && v[1].is_ascii_digit() {
        let mut i = 0;
        while i + 1 < v.len() && v[i + 1].is_ascii_digit() {
            i += 1;
        }
        let n = (1 + i).min(10);
        nsec = v[1..n]
            .iter()
            .fold(0i64, |a, c| a * 10 + i64::from(c - b'0'));
        for _ in 0..10 - n {
            nsec *= 10;
        }
        v = &v[1 + i..];
    }
    // stdISO8601ColonTZ.
    let mut offset = 0i64;
    if v.first() == Some(&b'Z') {
        v = &v[1..];
    } else {
        if v.len() < 6 || v[3] != b':' {
            return None;
        }
        let (hr, _) = getnum(&v[1..3], true)?;
        let (mm, _) = getnum(&v[4..6], true)?;
        if hr > 24 || mm > 60 {
            return None;
        }
        offset = (hr * 60 + mm) * 60;
        match v[0] {
            b'+' => {}
            b'-' => offset = -offset,
            _ => return None,
        }
        v = &v[6..];
    }
    if !v.is_empty() {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "month and day have at most two digits; day < 1 is checked on the i64 value"
    )]
    let (m, d) = (month as u32, day as u32);
    if day < 1 || d > days_in_month(year, m) {
        return None;
    }
    let secs = days_from_civil(year, m, d) * 86_400 + hour * 3600 + min * 60 + sec - offset;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "nsec is truncated to nanoseconds, so it is below 1e9"
    )]
    Some((secs, nsec as i32))
}

/// Go's `time.quote`.
fn time_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        if (c as u32) >= 0x80 || c < ' ' {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                let _ = core::fmt::Write::write_fmt(&mut out, format_args!("\\x{b:02x}"));
            }
        } else {
            if c == '"' || c == '\\' {
                out.push('\\');
            }
            out.push(c);
        }
    }
    out.push('"');
    out
}

/// Go's `time.ParseDuration` (nanoseconds).
#[allow(
    clippy::too_many_lines,
    clippy::many_single_char_names,
    reason = "mirrors Go's time.ParseDuration step by step, with its short names"
)]
pub fn parse_duration(orig: &str) -> Result<i64, String> {
    const LIMIT: u64 = 1 << 63;
    let invalid = || format!("time: invalid duration {}", time_quote(orig));
    let mut s = orig;
    let mut neg = false;
    if let Some(c) = s.chars().next()
        && (c == '-' || c == '+')
    {
        neg = c == '-';
        s = &s[1..];
    }
    if s == "0" {
        return Ok(0);
    }
    if s.is_empty() {
        return Err(invalid());
    }
    let mut d: u64 = 0;
    while !s.is_empty() {
        let b0 = s.as_bytes()[0];
        if !(b0 == b'.' || b0.is_ascii_digit()) {
            return Err(invalid());
        }
        // leadingInt
        let pl = s.len();
        let mut v: u64 = 0;
        let mut i = 0;
        let bytes = s.as_bytes();
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            if v > LIMIT / 10 {
                return Err(invalid());
            }
            v = v * 10 + u64::from(bytes[i] - b'0');
            if v > LIMIT {
                return Err(invalid());
            }
            i += 1;
        }
        s = &s[i..];
        let pre = pl != s.len();
        let mut post = false;
        let mut f: u64 = 0;
        let mut scale = 1f64;
        if s.as_bytes().first() == Some(&b'.') {
            s = &s[1..];
            let pl = s.len();
            let bytes = s.as_bytes();
            let mut i = 0;
            let mut overflow = false;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                if !overflow {
                    if f > (LIMIT - 1) / 10 {
                        overflow = true;
                    } else {
                        let y = f * 10 + u64::from(bytes[i] - b'0');
                        if y > LIMIT {
                            overflow = true;
                        } else {
                            f = y;
                            scale *= 10.0;
                        }
                    }
                }
                i += 1;
            }
            s = &s[i..];
            post = pl != s.len();
        }
        if !pre && !post {
            return Err(invalid());
        }
        let i = s
            .bytes()
            .position(|c| c == b'.' || c.is_ascii_digit())
            .unwrap_or(s.len());
        if i == 0 {
            return Err(format!(
                "time: missing unit in duration {}",
                time_quote(orig)
            ));
        }
        let u = &s[..i];
        s = &s[i..];
        let unit: u64 = match u {
            "ns" => 1,
            "us" | "\u{b5}s" | "\u{3bc}s" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            _ => {
                return Err(format!(
                    "time: unknown unit {} in duration {}",
                    time_quote(u),
                    time_quote(orig)
                ));
            }
        };
        if v > LIMIT / unit {
            return Err(invalid());
        }
        v *= unit;
        if f > 0 {
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "Go adds the fraction with the same float64 math; checked below"
            )]
            let add = (f as f64 * (unit as f64 / scale)) as u64;
            v = v.wrapping_add(add);
            if v > LIMIT {
                return Err(invalid());
            }
        }
        d = d.wrapping_add(v);
        if d > LIMIT {
            return Err(invalid());
        }
    }
    if neg {
        #[allow(
            clippy::cast_possible_wrap,
            reason = "d is at most 1 << 63; the wrapping negation gives i64::MIN like Go"
        )]
        return Ok((d as i64).wrapping_neg());
    }
    if d > LIMIT - 1 {
        return Err(invalid());
    }
    #[allow(
        clippy::cast_possible_wrap,
        reason = "d is below 1 << 63 after the check above"
    )]
    Ok(d as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sortable_format_matches_go() {
        // 2026-10-13T05:29:15.701265606Z (devnet fibre floor).
        let ts = Timestamp {
            seconds: 1_791_869_355,
            nanos: 701_265_606,
        };
        assert_eq!(
            format_time_bytes(&ts),
            b"2026-10-13T05:29:15.701265606".to_vec()
        );
        assert_eq!(parse_time_bytes(&format_time_bytes(&ts)), Some(ts));
        assert_eq!(
            format_time_bytes(&go_zero()),
            b"0001-01-01T00:00:00.000000000".to_vec()
        );
        assert_eq!(
            format_time_bytes(&Timestamp::default()),
            b"1970-01-01T00:00:00.000000000".to_vec()
        );
        assert_eq!(parse_time_bytes(b"2026-02-30T00:00:00.000000000"), None);
    }

    #[test]
    fn arithmetic() {
        let a = Timestamp {
            seconds: 10,
            nanos: 900_000_000,
        };
        let b = add(&a, 200_000_000);
        assert_eq!(
            b,
            Timestamp {
                seconds: 11,
                nanos: 100_000_000
            }
        );
        assert_eq!(sub(&b, &a), 200_000_000);
        assert_eq!(add(&a, -11 * NANOS_PER_SEC).seconds, -1);
        assert_eq!(
            sub(
                &go_zero(),
                &Timestamp {
                    seconds: i64::MAX / 2,
                    nanos: 0
                }
            ),
            i64::MIN
        );
        assert_eq!(format_rfc3339_nano(&a), "1970-01-01T00:00:10.9Z");
        assert_eq!(
            format_rfc3339_nano(&Timestamp::default()),
            "1970-01-01T00:00:00Z"
        );
        assert_eq!(
            duration_nanos(&duration_from_nanos(-1_500_000_000)),
            -1_500_000_000
        );
    }
}
