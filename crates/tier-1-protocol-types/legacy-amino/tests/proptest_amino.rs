//! Property tests for the amino JSON scalars and the `StdTx` codec.
//!
//! The crate has its own port of Go's JSON scanner. It is compared with
//! `serde_json`'s syntax-only scan and with the value tree of the `gojson`
//! crate, which shares no code with it. The codec is checked on changed
//! copies of the Go vectors: it returns a value or an error, and what it
//! encodes decodes back.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use gojson::Kind;
use legacy_amino::gojson_scalar::{
    array_items, check_valid, kind_name, object_entries, trim, type_error, unmarshal_bool,
    unmarshal_int, unmarshal_string, unquote,
};
use legacy_amino::{Error, tx_decode_amino, tx_encode_amino};
use proptest::prelude::*;

const VECTORS: &str = include_str!("../../../../conformance/aminoschema/vectors.json");

// --- Generators ---------------------------------------------------------------

/// A scalar that is valid JSON or just misses it.
fn scalar() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        3 => "-?(0|[1-9][0-9]{0,4})(\\.[0-9]{1,3})?([eE][+-]?[0-9]{1,2})?".prop_map(String::into_bytes),
        // The bounds of Go's integer types, and literals that are numbers
        // but not integers.
        3 => proptest::sample::select(vec![
            "0", "-0", "1", "-1", "127", "128", "-128", "-129", "255", "256", "65535", "65536",
            "2147483647", "2147483648", "-2147483648", "-2147483649", "9223372036854775807",
            "9223372036854775808", "-9223372036854775808", "-9223372036854775809",
            "18446744073709551615", "18446744073709551616", "1.0", "1e2", "1E0", "0.0", "1e400",
            "100000000000000000000000000000",
        ])
        .prop_map(|s| s.as_bytes().to_vec()),
        2 => proptest::sample::select(vec![
            "01", "-", "1.", ".5", "+1", "1e", "1e+", "0x1", "nul", "tru", "fals", "True", "nil",
        ])
        .prop_map(|s| s.as_bytes().to_vec()),
        3 => "\"([a-zA-Z0-9 /+=_-]|\\\\[bfnrt\\\\/\"]|\\\\u[0-9a-fA-F]{4}|\\\\u[dD][89abAB][0-9a-f]{2}\\\\u[dD][c-fC-F][0-9a-f]{2}|\\\\u[dD][89a-fA-F][0-9a-f]{2}|\\PC){0,6}\""
            .prop_map(String::into_bytes),
        // Raw bytes in a string: invalid UTF-8 and control characters.
        1 => proptest::collection::vec(prop_oneof![0x1eu8..0x22, 0x23u8..0x5c, 0x5du8..=0xff], 0..5)
            .prop_map(|inner| [&b"\""[..], &inner, &b"\""[..]].concat()),
        1 => "\"[a-z]{0,2}\\\\[a-zA-Z0-9]?(u[0-9a-fg-z]{0,4})?\"".prop_map(String::into_bytes),
        2 => proptest::sample::select(vec!["null", "true", "false"]).prop_map(|s| s.as_bytes().to_vec()),
    ]
}

fn gap() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        6 => Just(Vec::new()),
        2 => "[ \t\r\n]{1,2}".prop_map(String::into_bytes),
        1 => proptest::sample::select(vec![vec![0x0bu8], vec![0x0c], vec![0xa0], vec![0]]),
    ]
}

/// Bytes shaped like a JSON document: mostly valid, with the scalars,
/// separators and whitespace that are easy to get wrong.
fn json_like() -> impl Strategy<Value = Vec<u8>> {
    let comma = || prop_oneof![12 => Just(&b","[..]), 1 => Just(&b",,"[..]), 1 => Just(&b""[..])];
    let tree = scalar().prop_recursive(4, 20, 4, move |inner| {
        prop_oneof![
            (
                proptest::collection::vec((inner.clone(), gap(), comma()), 0..4),
                any::<u8>()
            )
                .prop_map(|(items, shape)| {
                    let mut out = vec![b'['];
                    let count = items.len();
                    for (i, (item, gap, comma)) in items.into_iter().enumerate() {
                        out.extend(&gap);
                        out.extend(item);
                        out.extend(&gap);
                        if i + 1 < count || shape % 16 == 0 {
                            out.extend(comma);
                        }
                    }
                    if shape % 32 != 1 {
                        out.push(b']');
                    }
                    out
                }),
            (
                proptest::collection::vec(
                    (
                        "\"(a|b|type|value|[a-z]{0,3}|\\\\u00[4-6][0-9a-f])\"",
                        inner,
                        gap(),
                        comma(),
                        any::<u8>()
                    ),
                    0..4
                ),
                any::<u8>(),
            )
                .prop_map(|(members, shape)| {
                    let mut out = vec![b'{'];
                    let count = members.len();
                    for (i, (key, value, gap, comma, colon)) in members.into_iter().enumerate() {
                        out.extend(&gap);
                        out.extend(key.as_bytes());
                        out.extend(&gap);
                        if colon % 32 != 0 {
                            out.push(b':');
                        }
                        out.extend(&gap);
                        out.extend(value);
                        out.extend(&gap);
                        if i + 1 < count || shape % 16 == 0 {
                            out.extend(comma);
                        }
                    }
                    if shape % 32 != 1 {
                        out.push(b'}');
                    }
                    out
                }),
        ]
    });
    (
        tree,
        gap(),
        gap(),
        proptest::option::weighted(0.15, any::<prop::sample::Index>()),
    )
        .prop_map(|(tree, lead, trail, cut)| {
            let mut out = [lead, tree, trail].concat();
            if let Some(cut) = cut {
                out.truncate(cut.index(out.len() + 1));
            }
            out
        })
}

/// The Go vectors: `(is_decode, input bytes)`.
fn vectors() -> Vec<(bool, Vec<u8>)> {
    let vectors: serde_json::Value = serde_json::from_str(VECTORS).expect("vectors.json");
    vectors
        .as_array()
        .expect("an array of vectors")
        .iter()
        .map(|vector| {
            let input = vector["input"].as_str().expect("input");
            if vector["op"] == "decode" {
                (true, hex::decode(input).expect("hex input"))
            } else {
                (false, input.as_bytes().to_vec())
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
enum Change {
    Flip(prop::sample::Index, u8),
    Delete(prop::sample::Index),
    Insert(prop::sample::Index, u8),
    Truncate(prop::sample::Index),
    /// Copy a slice of the input to another place.
    Splice(
        prop::sample::Index,
        prop::sample::Index,
        prop::sample::Index,
    ),
}

fn change() -> impl Strategy<Value = Change> {
    prop_oneof![
        (any::<prop::sample::Index>(), 0u8..8).prop_map(|(i, bit)| Change::Flip(i, bit)),
        any::<prop::sample::Index>().prop_map(Change::Delete),
        (any::<prop::sample::Index>(), any::<u8>()).prop_map(|(i, b)| Change::Insert(i, b)),
        any::<prop::sample::Index>().prop_map(Change::Truncate),
        (
            any::<prop::sample::Index>(),
            any::<prop::sample::Index>(),
            any::<prop::sample::Index>()
        )
            .prop_map(|(a, b, c)| Change::Splice(a, b, c)),
    ]
}

fn apply(mut bytes: Vec<u8>, change: &Change) -> Vec<u8> {
    if bytes.is_empty() {
        return bytes;
    }
    match change {
        Change::Flip(i, bit) => {
            let at = i.index(bytes.len());
            bytes[at] ^= 1 << bit;
        }
        Change::Delete(i) => {
            bytes.remove(i.index(bytes.len()));
        }
        Change::Insert(i, b) => bytes.insert(i.index(bytes.len() + 1), *b),
        Change::Truncate(i) => bytes.truncate(i.index(bytes.len() + 1)),
        Change::Splice(from, len, to) => {
            let from = from.index(bytes.len());
            let len = len.index((bytes.len() - from).min(64) + 1);
            let slice = bytes[from..from + len].to_vec();
            let to = to.index(bytes.len() + 1);
            bytes.splice(to..to, slice);
        }
    }
    bytes
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    /// The scanner accepts exactly the byte strings that are one JSON
    /// value by `serde_json`'s syntax-only scan, and the `gojson` crate's
    /// port agrees.
    #[test]
    fn scanner_validity_matches_references(input in json_like()) {
        let valid = serde_json::from_slice::<serde::de::IgnoredAny>(&input).is_ok();
        let result = check_valid(&input);
        prop_assert_eq!(result.is_ok(), valid, "{:?}: {:?}", String::from_utf8_lossy(&input), &result);
        prop_assert_eq!(gojson::check_valid(&input).is_ok(), valid);
    }

    /// For a valid document, the raw-value helpers cut it as the `gojson`
    /// value tree does: `trim` gives the value without the whitespace
    /// around it, `object_entries` every member in order (decoded key, raw
    /// value), `array_items` every element, `kind_name` the JSON kind, and
    /// `unquote` the decoded string.
    #[test]
    fn raw_values_match_the_value_tree(input in json_like()) {
        // About half of the inputs are valid documents.
        if check_valid(&input).is_err() {
            return Ok(());
        }
        let tree = gojson::parse(&input).unwrap();
        prop_assert_eq!(trim(&input), &input[tree.span.clone()]);

        let mut checked = 0;
        tree.all(|value| {
            let raw = &input[value.span.clone()];
            assert_eq!(trim(raw), raw);
            match &value.kind {
                Kind::Object(members) => {
                    assert_eq!(kind_name(raw), Some("object"));
                    let entries = object_entries(raw);
                    assert_eq!(entries.len(), members.len());
                    for ((key, entry), (expected_key, member)) in entries.iter().zip(members) {
                        assert_eq!(key, expected_key.as_bytes());
                        assert_eq!(*entry, &input[member.span.clone()]);
                    }
                }
                Kind::Array(items) => {
                    assert_eq!(kind_name(raw), Some("array"));
                    let raw_items = array_items(raw);
                    assert_eq!(raw_items.len(), items.len());
                    for (raw_item, item) in raw_items.iter().zip(items) {
                        assert_eq!(*raw_item, &input[item.span.clone()]);
                    }
                }
                Kind::String(s) => {
                    assert_eq!(kind_name(raw), Some("string"));
                    assert_eq!(unquote(raw), s.as_bytes());
                }
                Kind::Number(n) => {
                    assert_eq!(kind_name(raw), Some("number"));
                    assert_eq!(raw, n.as_bytes());
                }
                Kind::Bool(_) => assert_eq!(kind_name(raw), Some("bool")),
                Kind::Null => assert_eq!(kind_name(raw), None),
            }
            checked += 1;
            true
        });
        prop_assert!(checked > 0);
    }

    /// The scalar decoders follow `json.Unmarshal`: `null` leaves the
    /// target alone, a value of the right kind decodes, any other kind is
    /// Go's type error. An integer decodes only from an integer literal
    /// (no fraction, no exponent) in the range of the Go type; any other
    /// number is the type error that quotes the literal.
    #[test]
    fn scalars_decode_like_go(
        input in prop_oneof![3 => scalar(), 1 => json_like()],
        go_type in "[a-z]{1,6}[0-9]{0,2}",
        signed in any::<bool>(),
        bits in proptest::sample::select(vec![8u32, 16, 32, 64]),
    ) {
        if check_valid(&input).is_err() {
            return Ok(());
        }
        let raw = trim(&input);
        let kind = kind_name(raw);
        let wrong_kind = |kind: Option<&str>| type_error(kind.unwrap_or("null"), &go_type);

        let string = unmarshal_string(raw, &go_type);
        match kind {
            None => prop_assert_eq!(string, Ok(None)),
            Some("string") => prop_assert_eq!(string, Ok(Some(unquote(raw)))),
            other => prop_assert_eq!(string, Err(wrong_kind(other))),
        }
        let boolean = unmarshal_bool(raw, &go_type);
        match (kind, raw) {
            (None, _) => prop_assert_eq!(boolean, Ok(None)),
            (Some("bool"), b"true") => prop_assert_eq!(boolean, Ok(Some(true))),
            (Some("bool"), _) => prop_assert_eq!(boolean, Ok(Some(false))),
            (other, _) => prop_assert_eq!(boolean, Err(wrong_kind(other))),
        }

        let integer = unmarshal_int(raw, &go_type, signed, bits);
        match kind {
            None => prop_assert_eq!(integer, Ok(None)),
            Some("number") => {
                let literal = std::str::from_utf8(raw).unwrap();
                let (min, max) = if signed {
                    (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
                } else {
                    (0, (1i128 << bits) - 1)
                };
                // An integer literal: digits with an optional minus sign.
                // Go's unsigned parser takes no sign at all, not for zero.
                let is_integer = literal.trim_start_matches('-').bytes().all(|b| b.is_ascii_digit())
                    && (signed || !literal.starts_with('-'));
                let value = literal.parse::<i128>().ok().filter(|v| is_integer && (min..=max).contains(v));
                let expected = value.map(Some).ok_or_else(|| {
                    format!("json: cannot unmarshal number {literal} into Go value of type {go_type}")
                });
                prop_assert_eq!(integer, expected);
            }
            other => prop_assert_eq!(integer, Err(wrong_kind(other))),
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// The codec returns a value or an error for any change to a Go
    /// vector: it does not panic. Bytes that the encoder made decode
    /// again. For the vectors themselves those bytes are a fixed point:
    /// the JSON they decode to encodes to the same bytes.
    #[test]
    fn codec_is_total_and_stable_on_changed_vectors(
        pick in any::<prop::sample::Index>(),
        changes in proptest::collection::vec(change(), 0..3),
    ) {
        let vectors = vectors();
        let (is_decode, input) = &vectors[pick.index(vectors.len())];
        let input = changes.iter().fold(input.clone(), apply);

        // Bytes that the encoder made, from the input or from the JSON the
        // input decodes to.
        let encoded = if *is_decode {
            tx_decode_amino(&input).and_then(|json| tx_encode_amino(json.as_bytes()))
        } else {
            tx_encode_amino(&input)
        };
        if let Ok(bytes) = encoded {
            match tx_decode_amino(&bytes) {
                // For the unchanged vectors the bytes are a fixed point.
                Ok(json) if changes.is_empty() => {
                    prop_assert_eq!(tx_encode_amino(json.as_bytes()), Ok(bytes));
                }
                Ok(_) => {}
                Err(error) => prop_assert!(false, "encoded bytes do not decode: {error}"),
            }
        }
        // The other direction, on the same bytes, must not panic either.
        let _ = tx_encode_amino(&input);
        let _ = tx_decode_amino(&input);
    }

    /// A panic of the Go codec is an error value here, never a Rust
    /// panic, and an error has a message.
    #[test]
    fn codec_errors_are_values(input in json_like()) {
        for result in [tx_encode_amino(&input).map(|_| ()), tx_decode_amino(&input).map(|_| ())] {
            if let Err(error) = result {
                let (Error::Go(message) | Error::Panic(message) | Error::Sdk(_, message)) = &error;
                prop_assert!(!message.is_empty());
                prop_assert_eq!(error.to_string(), message.clone());
            }
        }
    }
}

// Go parity of the scanner at the end of the input.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    /// Go's `checkValid` ends its scan as if one more space followed the
    /// input, so an input and the same input with a space after it give
    /// the same result. An input that stops inside a literal, an escape or
    /// a number is therefore `invalid character ' ' in ...`, not
    /// `unexpected end of JSON input`.
    #[test]
    fn a_space_after_the_input_changes_nothing(
        input in json_like(),
        cut in any::<prop::sample::Index>(),
    ) {
        for input in [&input[..], &input[..cut.index(input.len() + 1)]] {
            let spaced = [input, b" "].concat();
            prop_assert_eq!(
                check_valid(input),
                check_valid(&spaced),
                "{:?}", String::from_utf8_lossy(input)
            );
        }
    }

    /// The error for each place a value can stop, as Go words it.
    #[test]
    fn truncated_tokens_report_go_errors(
        (prefix, context) in prop_oneof![
            "(n|nu|nul)".prop_map(|p| (p, "literal null")),
            "(t|tr|tru)".prop_map(|p| (p, "literal true")),
            "(f|fa|fal|fals)".prop_map(|p| (p, "literal false")),
            Just(("-".to_owned(), "in numeric literal")),
            "-?(0|[1-9][0-9]{0,2})\\.".prop_map(|p| (p, "after decimal point in numeric literal")),
            "-?[1-9][0-9]{0,2}[eE][+-]?".prop_map(|p| (p, "in exponent of numeric literal")),
            "\"[a-z]{0,3}\\\\".prop_map(|p| (p, "in string escape code")),
            "\"[a-z]{0,3}\\\\u[0-9a-f]{0,3}".prop_map(|p| (p, "in \\u hexadecimal character escape")),
        ],
        wrapper in prop_oneof![Just(""), Just("["), Just("{\"k\":"), Just("[1, ")],
    ) {
        let input = format!("{wrapper}{prefix}");
        let error = check_valid(input.as_bytes()).unwrap_err();
        prop_assert!(error.starts_with("invalid character ' ' "), "{:?}: {}", &input, &error);
        prop_assert!(error.contains(context), "{:?}: {}", &input, &error);
        if context.starts_with("literal") {
            // The next letter of the literal is named.
            let word = context.trim_start_matches("literal ");
            let expected = word.as_bytes()[prefix.len()] as char;
            prop_assert_eq!(error, format!("invalid character ' ' in {context} (expecting '{expected}')"));
        }

        // Where a space is allowed, the input just ends.
        for open in ["", "[", "{", "{\"k\"", "{\"k\":", "[1,", "\"abc", "[\"a\"", " "] {
            prop_assert_eq!(check_valid(open.as_bytes()), Err("unexpected end of JSON input".to_owned()));
        }
    }
}
