//! Timestamp JSON vectors recorded from pbjson-types 0.7.0 with Chrono
//! 0.4.45, the implementation this crate replaces. Each `SER` row is a
//! `Timestamp` and what `serde_json::to_string` gave (or its error);
//! each `DE` row is a JSON string and the `(seconds, nanos)` it parsed to
//! (or the error message, without serde_json's position suffix).
//!
//! Beyond these rows, the two implementations were compared on about six
//! million generated and mutated inputs with no difference.

#![expect(
    clippy::unreadable_literal,
    clippy::type_complexity,
    reason = "recorded values, kept as the recorder printed them"
)]

use protobuf_wkt::Timestamp;

const SER: &[(i64, i32, Result<&str, &str>)] = &[
    (0, 0, Ok("\"1970-01-01T00:00:00+00:00\"")),
    (1478639229, 0, Ok("\"2016-11-08T21:07:09+00:00\"")),
    (
        1478639229,
        123000000,
        Ok("\"2016-11-08T21:07:09.123+00:00\""),
    ),
    (
        1478639229,
        123456000,
        Ok("\"2016-11-08T21:07:09.123456+00:00\""),
    ),
    (
        1478639229,
        123456789,
        Ok("\"2016-11-08T21:07:09.123456789+00:00\""),
    ),
    (1478639229, 1, Ok("\"2016-11-08T21:07:09.000000001+00:00\"")),
    (-1, 999999999, Ok("\"1969-12-31T23:59:59.999999999+00:00\"")),
    (59, 1000000000, Ok("\"1970-01-01T00:00:60+00:00\"")),
    (59, 1500000000, Ok("\"1970-01-01T00:00:60.500+00:00\"")),
    (58, 1000000000, Err("invalid or out-of-range datetime")),
    (59, 2000000000, Err("invalid or out-of-range datetime")),
    (
        0,
        -1,
        Err("out of range integral type conversion attempted"),
    ),
    (-62167219200, 0, Ok("\"0000-01-01T00:00:00+00:00\"")),
    (-62167219201, 0, Ok("\"-0001-12-31T23:59:59+00:00\"")),
    (253402300799, 0, Ok("\"9999-12-31T23:59:59+00:00\"")),
    (253402300800, 0, Ok("\"+10000-01-01T00:00:00+00:00\"")),
    (-8334601228800, 0, Ok("\"-262143-01-01T00:00:00+00:00\"")),
    (-8334601228801, 0, Err("invalid or out-of-range datetime")),
    (
        8210266876799,
        999999999,
        Ok("\"+262142-12-31T23:59:59.999999999+00:00\""),
    ),
    (8210266876800, 0, Err("invalid or out-of-range datetime")),
    (951782400, 0, Ok("\"2000-02-29T00:00:00+00:00\"")),
    (
        9223372036854775807,
        0,
        Err("invalid or out-of-range datetime"),
    ),
    (
        -9223372036854775808,
        0,
        Err("invalid or out-of-range datetime"),
    ),
];
const DE: &[(&str, Result<(i64, i32), &str>)] = &[
    ("2016-11-08T21:07:09+05:00", Ok((1478621229, 0))),
    ("2016-11-08T16:07:09Z", Ok((1478621229, 0))),
    ("2016-11-08t16:07:09z", Ok((1478621229, 0))),
    ("2016-11-08 16:07:09+00:00", Ok((1478621229, 0))),
    ("1970-01-01T00:00:00.123456789Z", Ok((0, 123456789))),
    ("1970-01-01T00:00:00.1234567891234Z", Ok((0, 123456789))),
    ("1970-01-01T00:00:00.5-00:30", Ok((1800, 500000000))),
    ("2016-12-31T23:59:60Z", Ok((1483228799, 1000000000))),
    ("2016-12-31T23:59:60.25+01:00", Ok((1483225199, 1250000000))),
    ("2016-12-31T23:58:60Z", Ok((1483228739, 1000000000))),
    ("0000-01-01T00:00:00+23:59", Ok((-62167305540, 0))),
    (
        "9999-12-31T23:59:59.999999999-23:59",
        Ok((253402387139, 999999999)),
    ),
    ("2000-02-29T00:00:00Z", Ok((951782400, 0))),
    ("1900-02-29T00:00:00Z", Err("input is out of range")),
    ("2016-13-01T00:00:00Z", Err("input is out of range")),
    ("2016-00-01T00:00:00Z", Err("input is out of range")),
    ("2016-11-31T00:00:00Z", Err("input is out of range")),
    ("2016-11-08T24:00:00Z", Err("input is out of range")),
    ("2016-11-08T23:60:00Z", Err("input is out of range")),
    ("2016-11-08T23:00:61Z", Err("input is out of range")),
    ("2016-11-08T21:07:09−05:00", Ok((1478657229, 0))),
    ("2016-11-08T21:07:09+24:00", Err("input is out of range")),
    ("2016-11-08T21:07:09+99:59", Err("input is out of range")),
    ("2016-11-08T21:07:09+05:60", Err("input is out of range")),
    (
        "2016-11-08T21:07:09+05:6x",
        Err("input contains invalid characters"),
    ),
    (
        "2016-11-08T21:07:09+0500",
        Err("input contains invalid characters"),
    ),
    ("2016-11-08T21:07:09+05", Err("premature end of input")),
    ("2016-11-08T21:07:09", Err("premature end of input")),
    (
        "2016-11-08T21:07:09.Z",
        Err("input contains invalid characters"),
    ),
    (
        "2016-11-08T21:07:09.xZ",
        Err("input contains invalid characters"),
    ),
    ("2016-11-08T21:07:09Zx", Err("trailing input")),
    (
        "2016-11-08X21:07:09Z",
        Err("input contains invalid characters"),
    ),
    (
        "2016/11/08T21:07:09Z",
        Err("input contains invalid characters"),
    ),
    ("2016-11-0", Err("premature end of input")),
    ("", Err("premature end of input")),
    (
        "x016-11-08T21:07:09Z",
        Err("input contains invalid characters"),
    ),
    (
        "2016-11-08T21:07:09x",
        Err("input contains invalid characters"),
    ),
    ("2016-11-08T21:07:09+05:00:00", Err("trailing input")),
];

#[test]
fn serialize_matches_chrono() {
    for &(seconds, nanos, expected) in SER {
        let got = serde_json::to_string(&Timestamp { seconds, nanos }).map_err(|e| e.to_string());
        assert_eq!(
            got.as_deref().map_err(String::as_str),
            expected,
            "{seconds} {nanos}"
        );
    }
}

#[test]
fn deserialize_matches_chrono() {
    for &(input, expected) in DE {
        let json = serde_json::to_string(input).unwrap();
        let got = serde_json::from_str::<Timestamp>(&json);
        match (got, expected) {
            (Ok(t), Ok((seconds, nanos))) => {
                assert_eq!((t.seconds, t.nanos), (seconds, nanos), "{input:?}");
            }
            (Err(e), Err(message)) => {
                let e = e.to_string();
                assert!(e.starts_with(message), "{input:?}: {e}");
            }
            (got, expected) => panic!("{input:?}: got {got:?}, want {expected:?}"),
        }
    }
}
