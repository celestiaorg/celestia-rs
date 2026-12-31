//! Go `time.Time` / `time.Duration` helpers over protobuf `Timestamp` /
//! `Duration`, and the SDK's sortable time encoding (`sdk.FormatTimeBytes`,
//! also the `collections`/`sdk.TimeKey` key codec).
//!
//! Instants are handled as `i128` nanoseconds since the Unix epoch, which
//! covers Go's whole `time.Time` range without overflow.

use protobuf_wkt::{Duration, Timestamp};

use cosmos_sdk_types::time as utc;
pub use cosmos_sdk_types::time::{
    GO_ZERO_UNIX_SECONDS, SORTABLE_TIME_FORMAT, SORTABLE_TIME_LEN, go_duration_string,
    parse_duration, parse_rfc3339_nano,
};

const NANOS_PER_SEC: i128 = 1_000_000_000;

/// Nanoseconds since the Unix epoch.
#[must_use]
pub fn to_nanos(ts: &Timestamp) -> i128 {
    utc::unix_nanos(ts.seconds, ts.nanos)
}

/// Inverse of [`to_nanos`] (normalized: `0 <= nanos < 1e9`).
#[must_use]
#[expect(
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
    utc::unix_nanos(d.seconds, d.nanos)
}

/// Go `Duration` from nanoseconds.
#[must_use]
#[expect(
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
#[expect(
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

/// Go's zero `time.Time` as a protobuf timestamp (what gogoproto `stdtime`
/// decodes an absent non-nullable timestamp field into).
#[must_use]
pub fn go_zero() -> Timestamp {
    Timestamp {
        seconds: GO_ZERO_UNIX_SECONDS,
        nanos: 0,
    }
}

/// Broken-down UTC time (year, month, day, hour, minute, second, nanos).
#[must_use]
pub fn to_civil(ts: &Timestamp) -> (i64, u32, u32, u32, u32, u32, u32) {
    utc::to_civil(ts.seconds, ts.nanos)
}

/// Format the sortable SDK timestamp for store keys.
#[must_use]
pub fn format_time_bytes(ts: &Timestamp) -> Vec<u8> {
    utc::sortable(ts.seconds, ts.nanos).into_bytes()
}

/// Format UTC events with Go's RFC 3339 nanoseconds and trimmed zeros.
#[must_use]
pub fn format_rfc3339_nano(ts: &Timestamp) -> String {
    utc::format_rfc3339_nano(ts.seconds, ts.nanos)
}

/// Go's string representation for a UTC time.
#[must_use]
pub fn go_time_string(ts: &Timestamp) -> String {
    utc::go_time_string(ts.seconds, ts.nanos)
}

/// Parse a four-digit-year SDK timestamp from a store key.
#[must_use]
pub fn parse_time_bytes(bytes: &[u8]) -> Option<Timestamp> {
    utc::parse_time_bytes(bytes).map(|(seconds, nanos)| Timestamp { seconds, nanos })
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
    utc::format_rfc3339(ts.seconds, ts.nanos)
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
