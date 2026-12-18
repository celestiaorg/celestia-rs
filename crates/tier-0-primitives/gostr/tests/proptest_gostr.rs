//! Property tests for Go strings carried in Rust strings.
//!
//! The references are written here from the Go rules: `utf8.DecodeRune`
//! ported from its accept-range table, an unquoter for `strconv.Quote`
//! output, case-folding orbits found by iterating `simple_fold`, and the
//! space set of `unicode.IsSpace`.

#![expect(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap or expect is a test failure"
)]

use std::borrow::Cow;

use gostr::{
    R_BASE, canonical, equal_fold, from_go_bytes, from_go_vec, go_len, is_blank, is_print,
    is_valid_utf8, json_bytes, json_escape_invalid, lossy, push_char, quote, r_byte, runes,
    simple_fold, to_go_bytes,
};
use proptest::prelude::*;

/// Byte strings made of valid text, chars of the reserved set, cut UTF-8
/// sequences, overlong forms, surrogates and single bytes.
fn go_bytes() -> impl Strategy<Value = Vec<u8>> {
    let piece = prop_oneof![
            4 => proptest::sample::select(vec![
    &b"a"[..], b"A", b"B", b"Z", b"z", b"K", b"k", b" ", b"\t", b"\n", b"\"", b"\\", b"\x00", b"\x07", b"\x7f",
                "é".as_bytes(), "ſ".as_bytes(), "\u{212a}".as_bytes(), "θ".as_bytes(),
                "\u{fffd}".as_bytes(), "\u{a0}".as_bytes(), "\u{85}".as_bytes(),
                "\u{2028}".as_bytes(), "\u{3000}".as_bytes(), "\u{200b}".as_bytes(),
                "\u{1f600}".as_bytes(), "\u{10ff7f}".as_bytes(), "\u{10ff80}".as_bytes(),
                "\u{10ffff}".as_bytes(), "\u{d7ff}".as_bytes(), "\u{e000}".as_bytes(),
                // Cut, overlong, surrogate and out-of-range sequences.
                b"\xf4\x8f", b"\xf4\x8f\xbe", b"\xf4", b"\xc3", b"\xa9", b"\xe2\x82", b"\xf0\x9f",
                b"\xc0\x80", b"\xc1\xbf", b"\xe0\x80\x80", b"\xed\xa0\x80", b"\xf4\x90\x80\x80",
                b"\xf5\x80\x80\x80", b"\xff", b"\xfe", b"\x80", b"\xbf",
            ])
            .prop_map(<[u8]>::to_vec),
            1 => any::<u8>().prop_map(|byte| vec![byte]),
            1 => any::<char>().prop_map(|c| c.to_string().into_bytes()),
        ];
    proptest::collection::vec(piece, 0..8).prop_map(|pieces| pieces.concat())
}

/// Any Rust string, with chars of the reserved set among the others: not
/// every such string is the Go form of some bytes.
fn rust_string() -> impl Strategy<Value = String> {
    proptest::collection::vec(
        prop_oneof![
            3 => any::<char>(),
            2 => (0x80u32..=0xff).prop_map(|byte| char::from_u32(R_BASE + byte).unwrap()),
            2 => proptest::sample::select(vec!['a', 'é', '\u{10ff7f}', '\u{fffd}']),
        ],
        0..8,
    )
    .prop_map(|chars| chars.into_iter().collect())
}

/// Go's `utf8.DecodeRune`: the rune and its width, `None` for the
/// `RuneError` of width 1. (`utf8.go`: `first`, `acceptRanges`.)
fn decode_rune(bytes: &[u8]) -> (Option<char>, usize) {
    let first = bytes[0];
    // (number of bytes, range of the second byte)
    let (size, low, high) = match first {
        0x00..=0x7f => return (Some(char::from(first)), 1),
        0xc2..=0xdf => (2, 0x80, 0xbf),
        0xe0 => (3, 0xa0, 0xbf),
        0xe1..=0xec | 0xee..=0xef => (3, 0x80, 0xbf),
        0xed => (3, 0x80, 0x9f),
        0xf0 => (4, 0x90, 0xbf),
        0xf1..=0xf3 => (4, 0x80, 0xbf),
        0xf4 => (4, 0x80, 0x8f),
        _ => return (None, 1),
    };
    if bytes.len() < size || bytes[1] < low || bytes[1] > high {
        return (None, 1);
    }
    if bytes[2..size]
        .iter()
        .any(|byte| !(0x80..=0xbf).contains(byte))
    {
        return (None, 1);
    }
    let mut value = u32::from(first) & (0xff >> (size + 1));
    for byte in &bytes[1..size] {
        value = (value << 6) | u32::from(byte & 0x3f);
    }
    (Some(char::from_u32(value).expect("a scalar value")), size)
}

/// Go's `for _, r := range s`.
fn go_runes(mut bytes: &[u8]) -> Vec<Option<char>> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let (rune, width) = decode_rune(bytes);
        out.push(rune);
        bytes = &bytes[width..];
    }
    out
}

fn utf8(c: char) -> Vec<u8> {
    c.to_string().into_bytes()
}

/// Reads a `strconv.Quote` result back to bytes (the part of
/// `strconv.Unquote` that `Quote` can produce), with the chars it kept as
/// they are and the escapes it wrote.
fn unquote(quoted: &[u8]) -> (Vec<u8>, Vec<char>, Vec<String>) {
    assert!(quoted.len() >= 2);
    assert_eq!(quoted[0], b'"');
    assert_eq!(quoted[quoted.len() - 1], b'"');
    let mut body = &quoted[1..quoted.len() - 1];
    let (mut out, mut kept, mut escapes) = (Vec::new(), Vec::new(), Vec::new());
    while !body.is_empty() {
        if body[0] != b'\\' {
            let (rune, width) = decode_rune(body);
            let rune = rune.expect("Quote writes no invalid byte");
            assert_ne!(rune, '"');
            out.extend_from_slice(&body[..width]);
            kept.push(rune);
            body = &body[width..];
            continue;
        }
        let digits = match body[1] {
            b'x' => 2,
            b'u' => 4,
            b'U' => 8,
            _ => 0,
        };
        let escape = std::str::from_utf8(&body[..2 + digits]).unwrap().to_owned();
        if digits == 0 {
            out.push(match body[1] {
                b'a' => 7,
                b'b' => 8,
                b'f' => 12,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'v' => 11,
                b'\\' => b'\\',
                b'"' => b'"',
                // Not an escape of Go: the bytes then differ from the input.
                other => other,
            });
        } else {
            let hex = &escape[2..];
            assert!(
                hex.bytes()
                    .all(|d| d.is_ascii_digit() || (b'a'..=b'f').contains(&d))
            );
            let value = u32::from_str_radix(hex, 16).unwrap();
            if digits == 2 {
                out.push(u8::try_from(value).unwrap());
            } else {
                out.extend(utf8(char::from_u32(value).unwrap()));
            }
        }
        escapes.push(escape);
        body = &body[2 + digits..];
    }
    (out, kept, escapes)
}

/// The runes that fold to `rune`, found by walking `simple_fold`.
fn orbit(rune: u32) -> Vec<u32> {
    let mut orbit = vec![rune];
    let mut next = simple_fold(rune);
    while next != rune {
        assert!(orbit.len() < 8, "no cycle from {rune:#x}");
        orbit.push(next);
        next = simple_fold(next);
    }
    orbit
}

/// `unicode.IsSpace`.
fn go_is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{85}' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

fn code(rune: Option<char>) -> u32 {
    rune.map_or(0xfffd, u32::from)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// The Go form loses nothing: it gives the bytes back, its Go length
    /// is the number of bytes, and the owned conversion agrees. Bytes that
    /// are valid UTF-8 without a char of the reserved set are their own Go
    /// form, not copied. A Go form is a fixed point: its bytes convert to
    /// the same form again.
    #[test]
    fn the_go_form_is_lossless(bytes in go_bytes()) {
        let form = from_go_bytes(&bytes);
        prop_assert_eq!(to_go_bytes(&form).to_vec(), bytes.clone());
        prop_assert_eq!(go_len(&form), bytes.len());
        prop_assert_eq!(from_go_vec(bytes.clone()), form.as_ref());
        let plain = std::str::from_utf8(&bytes)
            .ok()
            .filter(|text| text.chars().all(|c| r_byte(c).is_none()));
        prop_assert_eq!(matches!(form, Cow::Borrowed(_)), plain.is_some());
        if let Some(text) = plain {
            prop_assert_eq!(form.as_ref(), text);
        }
        let again = from_go_bytes(&to_go_bytes(&form)).into_owned();
        prop_assert_eq!(again, form.as_ref());
        // Every char is a char of the bytes' valid text or stands for one
        // byte.
        prop_assert!(form.chars().all(|c| r_byte(c).is_none_or(|byte| byte >= 0x80)));
    }

    /// The bytes of a concatenation are the concatenated bytes, for any
    /// Rust strings, and the Go lengths add. `r_byte` gives the byte of
    /// exactly the 128 reserved chars, and `push_char` appends the UTF-8
    /// bytes of a char.
    #[test]
    fn the_bytes_of_a_concatenation_are_the_concatenated_bytes(
        left in rust_string(),
        right in rust_string(),
        c in prop_oneof![any::<char>(), (0u32..=0xff).prop_map(|b| char::from_u32(R_BASE + b).unwrap())],
    ) {
        let both = format!("{left}{right}");
        let expected = [to_go_bytes(&left).as_ref(), to_go_bytes(&right).as_ref()].concat();
        prop_assert_eq!(to_go_bytes(&both).to_vec(), expected.clone());
        prop_assert_eq!(go_len(&both), go_len(&left) + go_len(&right));
        prop_assert_eq!(go_len(&left), to_go_bytes(&left).len());

        let value = u32::from(c);
        let reserved = (R_BASE + 0x80..=R_BASE + 0xff).contains(&value);
        prop_assert_eq!(r_byte(c), reserved.then(|| u8::try_from(value - R_BASE).unwrap()));
        let mut pushed = left.clone();
        push_char(&mut pushed, c);
        let expected = [to_go_bytes(&left).as_ref(), utf8(c).as_slice()].concat();
        prop_assert_eq!(to_go_bytes(&pushed).to_vec(), expected.clone());
    }

    /// `canonical` is the Go form of text read as UTF-8: its bytes are the
    /// UTF-8 of the text, for any Rust string.
    #[test]
    fn canonical_keeps_the_text_bytes(text in rust_string()) {
        let form = canonical(&text);
        prop_assert_eq!(to_go_bytes(&form).to_vec(), text.as_bytes().to_vec());
        prop_assert_eq!(form.to_string(), from_go_bytes(text.as_bytes()).into_owned());
        prop_assert!(is_valid_utf8(&form));
    }

    /// A Go string is read rune by rune as Go reads it: each byte that
    /// does not start a valid sequence is one `RuneError`. The string is
    /// valid exactly when no byte is. `lossy` is `string([]rune(s))`, and
    /// the JSON forms write the six characters `\ufffd` for each such
    /// byte and leave everything else.
    #[test]
    fn runes_are_decoded_as_go_decodes_them(bytes in go_bytes()) {
        let form = from_go_bytes(&bytes);
        let expected = go_runes(&bytes);
        prop_assert_eq!(&runes(&form), &expected);
        let valid = expected.iter().all(Option::is_some);
        prop_assert_eq!(valid, std::str::from_utf8(&bytes).is_ok());
        prop_assert_eq!(is_valid_utf8(&form), valid);

        let replaced: Vec<u8> = expected
            .iter()
            .flat_map(|rune| utf8(rune.unwrap_or('\u{fffd}')))
            .collect();
        prop_assert_eq!(to_go_bytes(&lossy(&form)).to_vec(), replaced.clone());
        let mut escaped = Vec::new();
        for rune in &expected {
            match rune {
                Some(c) => escaped.extend(utf8(*c)),
                None => escaped.extend_from_slice(b"\\ufffd"),
            }
        }
        prop_assert_eq!(to_go_bytes(&json_escape_invalid(&form)).to_vec(), escaped.clone());
        prop_assert_eq!(json_bytes(&form).to_vec(), escaped.clone());
        if valid {
            prop_assert_eq!(lossy(&form).into_owned(), form.to_string());
            prop_assert_eq!(json_escape_invalid(&form).into_owned(), form.to_string());
        }
    }

    /// `quote` writes a Go string literal of the bytes: reading it back
    /// gives the bytes. It keeps exactly the printable chars (but `"` and
    /// `\`), and escapes the rest in Go's forms: the short escapes, `\x`
    /// with two digits for the other control chars and for each invalid
    /// byte, `\u` with four digits, `\U` with eight above U+FFFF.
    #[test]
    fn quote_writes_a_go_literal_of_the_bytes(bytes in go_bytes()) {
        let form = from_go_bytes(&bytes);
        let quoted = quote(&form);
        let literal = to_go_bytes(&quoted);
        let (read_back, kept, escapes) = unquote(&literal);
        prop_assert_eq!(&read_back, &bytes);
        prop_assert!(kept.iter().all(|c| is_print(*c) && *c != '\\'), "{:?}", quoted);
        // Whatever the print table says: of ASCII only 0x20 to 0x7e is
        // kept, and no control char and no other space.
        let plain = |c: &char| {
            if c.is_ascii() {
                (' '..='~').contains(c)
            } else {
                !c.is_control() && !c.is_whitespace()
            }
        };
        prop_assert!(kept.iter().all(plain));

        // The escapes, in order, are those of the runes that are not kept.
        let expected: Vec<String> = go_runes(&bytes)
            .into_iter()
            .zip(go_rune_bytes(&bytes))
            .filter_map(|(rune, byte)| match rune {
                None => Some(format!("\\x{byte:02x}")),
                Some('"') => Some("\\\"".to_owned()),
                Some('\\') => Some("\\\\".to_owned()),
                Some(c) if is_print(c) => None,
                Some(c) => Some(match c {
                    '\u{7}' => "\\a".to_owned(),
                    '\u{8}' => "\\b".to_owned(),
                    '\u{c}' => "\\f".to_owned(),
                    '\n' => "\\n".to_owned(),
                    '\r' => "\\r".to_owned(),
                    '\t' => "\\t".to_owned(),
                    '\u{b}' => "\\v".to_owned(),
                    c if u32::from(c) < 0x20 || c == '\u{7f}' => format!("\\x{:02x}", u32::from(c)),
                    c if u32::from(c) < 0x1_0000 => format!("\\u{:04x}", u32::from(c)),
                    c => format!("\\U{:08x}", u32::from(c)),
                }),
            })
            .collect();
        prop_assert_eq!(escapes, expected);
    }

    /// `simple_fold` walks an orbit as `unicode.SimpleFold` does: it gives
    /// the next larger rune of the orbit, or the smallest after the
    /// largest, and returns to the start in at most four steps. A rune
    /// without case folding is its own orbit. ASCII letters fold to the
    /// other case, with `k` and `s` in orbits of three.
    #[test]
    fn simple_fold_walks_an_orbit(
        rune in prop_oneof![
            0u32..0x250,
            0x370u32..0x530,
            0x1e00u32..0x2200,
            0x10400u32..0x10450,
            0xd7f0u32..0xe010,
            0u32..=0x10_ffff,
        ],
    ) {
        let orbit = orbit(rune);
        prop_assert!(orbit.len() <= 4, "{:x?}", orbit);
        let (min, max) = (*orbit.iter().min().unwrap(), *orbit.iter().max().unwrap());
        for member in &orbit {
            let next = simple_fold(*member);
            if *member == max {
                prop_assert_eq!(next, min);
            } else {
                let larger = orbit.iter().copied().filter(|other| other > member).min().unwrap();
                prop_assert_eq!(next, larger);
            }
            // A surrogate, which is no char, folds to itself.
            prop_assert_eq!(char::from_u32(next).is_some(), char::from_u32(*member).is_some());
        }
        if let Some(c) = char::from_u32(rune).filter(char::is_ascii_alphabetic) {
            let other_case = if c.is_ascii_uppercase() { c.to_ascii_lowercase() } else { c.to_ascii_uppercase() };
            prop_assert!(orbit.contains(&u32::from(other_case)));
            let size = if matches!(c, 'k' | 'K' | 's' | 'S') { 3 } else { 2 };
            prop_assert_eq!(orbit.len(), size);
        } else if rune < 0x80 {
            prop_assert_eq!(orbit.len(), 1);
        }
    }

    /// `equal_fold` is `strings.EqualFold`: two strings are equal when
    /// they have the same number of runes and each pair of runes is in one
    /// folding orbit, an invalid byte counting as U+FFFD. It is reflexive
    /// and symmetric.
    #[test]
    fn equal_fold_compares_rune_orbits(
        left in go_bytes(),
        choices in proptest::collection::vec((any::<prop::sample::Index>(), 0u8..10), 0..12),
        other in go_bytes(),
    ) {
        let left_runes = go_runes(&left);
        // A second string from the first: most runes replaced by a member
        // of their orbit, some by another rune, sometimes one more rune.
        let mut right = Vec::new();
        for (index, rune) in left_runes.iter().enumerate() {
            let orbit = orbit(code(*rune));
            let (pick, kind) = choices
                .get(index)
                .map_or((0, 0), |(pick, kind)| (pick.index(orbit.len()), *kind));
            match kind {
                0..=6 => right.extend(utf8(char::from_u32(orbit[pick]).unwrap())),
                7 => right.push(0xff),
                // Another ASCII letter, of either case.
                8 => right.push(b"Aa"[pick % 2] + u8::try_from(index % 26).unwrap()),
                _ => {}
            }
        }
        for candidate in [right, other, left.clone()] {
            let candidate_runes = go_runes(&candidate);
            let expected = left_runes.len() == candidate_runes.len()
                && left_runes
                    .iter()
                    .zip(&candidate_runes)
                    .all(|(a, b)| orbit(code(*a)).contains(&code(*b)));
            let (a, b) = (from_go_bytes(&left), from_go_bytes(&candidate));
            prop_assert_eq!(equal_fold(&a, &b), expected, "{:x?} and {:x?}", left, candidate);
            prop_assert_eq!(equal_fold(&b, &a), expected);
        }
    }

    /// `is_blank` is `strings.TrimSpace(s) == ""`: true exactly when every
    /// rune is a space of `unicode.IsSpace`; an invalid byte is not one.
    #[test]
    fn blank_is_only_go_spaces(
        bytes in prop_oneof![
            go_bytes(),
            proptest::collection::vec(
                proptest::sample::select(vec![
                    " ", "\t", "\n", "\u{b}", "\u{c}", "\r", "\u{85}", "\u{a0}", "\u{1680}", "\u{2000}",
                    "\u{200a}", "\u{2028}", "\u{2029}", "\u{202f}", "\u{205f}", "\u{3000}",
                    "\u{200b}", "\u{1c}", "\u{180e}", "\u{feff}", "x",
                ]),
                0..5,
            )
            .prop_map(|pieces| pieces.concat().into_bytes()),
            // A lone byte that is a space when it is a char: 0x85, 0xa0.
            proptest::sample::select(vec![vec![0x85u8], vec![0xa0], vec![b' ', 0x85]]),
        ],
    ) {
        let expected = go_runes(&bytes).iter().all(|rune| rune.is_some_and(go_is_space));
        prop_assert_eq!(is_blank(&from_go_bytes(&bytes)), expected, "{:x?}", bytes);
    }
}

/// The first byte of each rune `go_runes` gives.
fn go_rune_bytes(mut bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let (_, width) = decode_rune(bytes);
        out.push(bytes[0]);
        bytes = &bytes[width..];
    }
    out
}
