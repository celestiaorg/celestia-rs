//! Property tests for the Go `encoding/json` port.
//!
//! Three references are used: a document model that is rendered to JSON
//! text in many styles and must parse back to itself; `serde_json`'s
//! syntax-only scan (`IgnoredAny`) for which bytes are valid JSON; and the
//! `base64` crate for byte strings.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap or expect is a test failure"
)]

use std::fmt::Write as _;

use base64::Engine as _;
use gojson::{
    Kind, MAX_NESTING_DEPTH, UNEXPECTED_END, Value, bytes_value, check_valid, decode_base64_std,
    first_value, on_large_stack, parse, parse_first, unquote,
};
use proptest::prelude::*;

// --- A document model and its rendering -------------------------------------

/// A JSON document. Objects keep their members in order, also duplicates.
#[derive(Debug, Clone, PartialEq)]
enum Doc {
    Null,
    Bool(bool),
    /// The number literal as written.
    Number(String),
    String(String),
    Array(Vec<Doc>),
    Object(Vec<(String, Doc)>),
}

impl Doc {
    fn depth(&self) -> usize {
        match self {
            Self::Array(items) => 1 + items.iter().map(Self::depth).max().unwrap_or(0),
            Self::Object(members) => 1 + members.iter().map(|(_, v)| v.depth()).max().unwrap_or(0),
            _ => 0,
        }
    }

    fn count(&self) -> usize {
        match self {
            Self::Array(items) => 1 + items.iter().map(Self::count).sum::<usize>(),
            Self::Object(members) => 1 + members.iter().map(|(_, v)| v.count()).sum::<usize>(),
            _ => 1,
        }
    }
}

/// How to write the next string character or separator: the bits pick an
/// escape style and whitespace.
#[derive(Debug, Clone)]
struct Style(Vec<u8>, usize);

impl Style {
    fn next(&mut self) -> u8 {
        let v = self.0[self.1 % self.0.len()];
        self.1 += 1;
        v
    }

    fn whitespace(&mut self, out: &mut String) {
        match self.next() % 8 {
            0 => out.push(' '),
            1 => out.push('\n'),
            2 => out.push_str("\t\r"),
            _ => {}
        }
    }
}

fn render_string(s: &str, style: &mut Style, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        let pick = style.next() % 4;
        let short = match ch {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\u{8}' => Some("\\b"),
            '\u{c}' => Some("\\f"),
            '\n' => Some("\\n"),
            '\r' => Some("\\r"),
            '\t' => Some("\\t"),
            _ => None,
        };
        let must_escape = ch == '"' || ch == '\\' || (ch as u32) < 0x20;
        if let (Some(short), true) = (short, pick < 2) {
            out.push_str(short);
        } else if ch == '/' && pick == 0 {
            out.push_str("\\/");
        } else if must_escape || pick == 3 {
            // A \u escape, as a surrogate pair above the basic plane. The
            // hex digits are in either case.
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                if style.next().is_multiple_of(2) {
                    write!(out, "\\u{unit:04x}").unwrap();
                } else {
                    write!(out, "\\u{unit:04X}").unwrap();
                }
            }
        } else {
            out.push(ch);
        }
    }
    out.push('"');
}

fn render(doc: &Doc, style: &mut Style, out: &mut String) {
    match doc {
        Doc::Null => out.push_str("null"),
        Doc::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Doc::Number(n) => out.push_str(n),
        Doc::String(s) => render_string(s, style, out),
        Doc::Array(items) => {
            out.push('[');
            style.whitespace(out);
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                style.whitespace(out);
                render(item, style, out);
                style.whitespace(out);
            }
            out.push(']');
        }
        Doc::Object(members) => {
            out.push('{');
            style.whitespace(out);
            for (i, (key, value)) in members.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                style.whitespace(out);
                render_string(key, style, out);
                style.whitespace(out);
                out.push(':');
                style.whitespace(out);
                render(value, style, out);
                style.whitespace(out);
            }
            out.push('}');
        }
    }
}

fn text() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => "[a-zA-Z0-9 _/\"\\\\-]{0,8}",
        2 => "\\PC{0,4}",
        // Control characters, astral characters and the replacement
        // character itself.
        1 => proptest::collection::vec(
            prop_oneof![
                (0u32..0x20).prop_map(|c| char::from_u32(c).unwrap()),
                Just('\u{7f}'),
                Just('\u{fffd}'),
                Just('\u{1f600}'),
                Just('\u{10ffff}'),
                Just('\u{d7ff}'),
                Just('\u{e000}'),
            ],
            0..4,
        ).prop_map(|chars| chars.into_iter().collect()),
    ]
}

fn number() -> impl Strategy<Value = String> {
    prop_oneof![
        "-?(0|[1-9][0-9]{0,5})(\\.[0-9]{1,4})?([eE][+-]?[0-9]{1,3})?",
        (0u16..300).prop_map(|n| n.to_string()),
        Just("1e400".to_owned()),
        Just("-0".to_owned()),
    ]
}

fn doc() -> impl Strategy<Value = Doc> {
    let leaf = prop_oneof![
        Just(Doc::Null),
        any::<bool>().prop_map(Doc::Bool),
        number().prop_map(Doc::Number),
        text().prop_map(Doc::String),
    ];
    leaf.prop_recursive(5, 32, 4, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..4).prop_map(Doc::Array),
            proptest::collection::vec(
                (prop_oneof![3 => text(), 1 => Just("a".to_owned())], inner),
                0..4
            )
            .prop_map(Doc::Object),
        ]
    })
}

fn style() -> impl Strategy<Value = Style> {
    proptest::collection::vec(any::<u8>(), 1..24).prop_map(|bits| Style(bits, 0))
}

fn rendered() -> impl Strategy<Value = (Doc, String)> {
    (doc(), style()).prop_map(|(doc, mut style)| {
        let mut out = String::new();
        render(&doc, &mut style, &mut out);
        (doc, out)
    })
}

/// Arrays as a Go `[]byte` is written: mostly small integers and `null`,
/// with integers just past a byte and other values among them.
fn rendered_byte_array() -> impl Strategy<Value = (Doc, String)> {
    let element = prop_oneof![
        6 => (0u32..=255).prop_map(|n| Doc::Number(n.to_string())),
        2 => prop_oneof![256u32..=300, 256u32..70_000].prop_map(|n| Doc::Number(n.to_string())),
        1 => Just(Doc::Null),
        1 => doc(),
    ];
    (proptest::collection::vec(element, 0..6), style()).prop_map(|(items, mut style)| {
        let doc = Doc::Array(items);
        let mut out = String::new();
        render(&doc, &mut style, &mut out);
        (doc, out)
    })
}

/// The parsed tree as a model document.
fn to_doc(value: &Value) -> Doc {
    match &value.kind {
        Kind::Null => Doc::Null,
        Kind::Bool(b) => Doc::Bool(*b),
        Kind::Number(n) => Doc::Number(n.clone()),
        Kind::String(s) => Doc::String(s.clone()),
        Kind::Array(items) => Doc::Array(items.iter().map(to_doc).collect()),
        Kind::Object(members) => Doc::Object(
            members
                .iter()
                .map(|(k, v)| (k.clone(), to_doc(v)))
                .collect(),
        ),
    }
}

// --- Byte-level inputs --------------------------------------------------------

/// A byte that matters to the JSON grammar, or any byte.
fn grammar_byte() -> impl Strategy<Value = u8> {
    prop_oneof![
        6 => proptest::sample::select(b"{}[],:\"\\ \n\t0123456789eE+-.tfnu/'x".to_vec()),
        2 => proptest::sample::select(vec![0u8, 0x08, 0x0b, 0x0c, 0x1f, 0x7f, 0x80, 0xa0, 0xc2, 0xff]),
        1 => any::<u8>(),
    ]
}

#[derive(Debug, Clone)]
enum Mutation {
    Delete(prop::sample::Index),
    Insert(prop::sample::Index, u8),
    Replace(prop::sample::Index, u8),
    Truncate(prop::sample::Index),
    Append(Vec<u8>),
}

fn mutation() -> impl Strategy<Value = Mutation> {
    prop_oneof![
        any::<prop::sample::Index>().prop_map(Mutation::Delete),
        (any::<prop::sample::Index>(), grammar_byte()).prop_map(|(i, b)| Mutation::Insert(i, b)),
        (any::<prop::sample::Index>(), grammar_byte()).prop_map(|(i, b)| Mutation::Replace(i, b)),
        any::<prop::sample::Index>().prop_map(Mutation::Truncate),
        proptest::collection::vec(grammar_byte(), 1..3).prop_map(Mutation::Append),
    ]
}

fn mutate(mut bytes: Vec<u8>, mutation: &Mutation) -> Vec<u8> {
    match mutation {
        Mutation::Delete(i) if !bytes.is_empty() => {
            bytes.remove(i.index(bytes.len()));
        }
        Mutation::Replace(i, b) if !bytes.is_empty() => {
            let at = i.index(bytes.len());
            bytes[at] = *b;
        }
        Mutation::Delete(_) | Mutation::Replace(..) => {}
        Mutation::Insert(i, b) => bytes.insert(i.index(bytes.len() + 1), *b),
        Mutation::Truncate(i) => bytes.truncate(i.index(bytes.len() + 1)),
        Mutation::Append(tail) => bytes.extend(tail),
    }
    bytes
}

/// Bytes near valid JSON: a rendered document with up to three changes.
fn near_json() -> impl Strategy<Value = Vec<u8>> {
    (rendered(), proptest::collection::vec(mutation(), 0..4))
        .prop_map(|((_, text), mutations)| mutations.iter().fold(text.into_bytes(), mutate))
}

/// A scalar that is valid JSON or just misses it: numbers with leading
/// zeros, a bare sign, no digits after the point or the exponent; strings
/// with control characters or escapes that do not exist; misspelt literals.
fn near_scalar() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        3 => "[-+]?[0-9]{0,3}\\.?[0-9]{0,2}[eE]?[+-]?[0-9]{0,2}".prop_map(String::into_bytes),
        3 => proptest::sample::select(vec![
            "01", "-01", "00", "0", "-0", "1.", "-1.", "1.e1", ".5", "-.5", "-", "+1", "1e", "1E+",
            "1e-", "1e+1", "0e0", "0.0", "1e01", "0x1", "1_0", "1.5.2", "1ee1", "--1", "1-", "0.",
            "-0.0e-0", "1ex", "1e+x", "1.x", "-x",
        ])
        .prop_map(|s| s.as_bytes().to_vec()),
        2 => number().prop_map(String::into_bytes),
        2 => "\"[a-z]{0,2}(\\\\[a-zA-Z0-9'\"/\\\\])?(\\\\u[0-9a-fA-Fg-zG-Z]{0,5})?[a-z]{0,2}\"".prop_map(String::into_bytes),
        2 => (proptest::collection::vec(prop_oneof![Just(b'a'), 0u8..0x21, Just(0x1fu8), Just(0x7fu8), Just(0xffu8)], 0..4))
            .prop_map(|inner| [&b"\""[..], &inner, &b"\""[..]].concat()),
        2 => "(null|true|false|nul|tru|fals|nulll|truee|True|NULL|nil|n|t|f)".prop_map(String::into_bytes),
        1 => text().prop_map(|s| {
            let mut out = String::new();
            render_string(&s, &mut Style(vec![0], 0), &mut out);
            out.into_bytes()
        }),
    ]
}

/// Bytes shaped like JSON, with the separators and whitespace that are
/// easy to get wrong: doubled, missing or trailing commas, missing colons,
/// vertical tabs and other bytes that are not JSON whitespace.
fn sloppy() -> impl Strategy<Value = Vec<u8>> {
    let gap = || {
        prop_oneof![
            5 => Just(Vec::new()),
            2 => "[ \t\r\n]{1,2}".prop_map(String::into_bytes),
            1 => proptest::sample::select(vec![vec![0x0bu8], vec![0x0c], vec![0xa0], vec![0xc2, 0xa0], vec![0]]),
        ]
    };
    let comma = || {
        prop_oneof![
            8 => Just(b",".to_vec()),
            1 => Just(b",,".to_vec()),
            1 => Just(Vec::new()),
            1 => Just(b";".to_vec()),
        ]
    };
    near_scalar().prop_recursive(4, 20, 4, move |inner| {
        prop_oneof![
            (
                proptest::collection::vec((inner.clone(), gap(), comma()), 0..4),
                any::<u8>(),
                gap()
            )
                .prop_map(|(items, shape, gap)| {
                    let mut out = vec![b'['];
                    out.extend(&gap);
                    let count = items.len();
                    for (i, (item, gap, comma)) in items.into_iter().enumerate() {
                        out.extend(&gap);
                        out.extend(item);
                        out.extend(&gap);
                        // Sometimes a comma after the last element too.
                        if i + 1 < count || shape % 8 == 0 {
                            out.extend(comma);
                        }
                    }
                    if shape % 16 != 1 {
                        out.push(b']');
                    }
                    out
                }),
            (
                proptest::collection::vec(
                    (near_scalar(), inner, gap(), comma(), any::<u8>()),
                    0..4
                ),
                any::<u8>(),
            )
                .prop_map(|(members, shape)| {
                    let mut out = vec![b'{'];
                    let count = members.len();
                    for (i, (key, value, gap, comma, colon)) in members.into_iter().enumerate() {
                        out.extend(&gap);
                        out.extend(key);
                        out.extend(&gap);
                        if colon % 16 != 0 {
                            out.push(b':');
                        }
                        out.extend(&gap);
                        out.extend(value);
                        if i + 1 < count || shape % 8 == 0 {
                            out.extend(comma);
                        }
                    }
                    if shape % 16 != 1 {
                        out.push(b'}');
                    }
                    out
                }),
        ]
    })
}

/// One scalar that may just miss JSON, alone or as the only doubtful part
/// of an array or an object, so that no other fault hides it.
fn one_doubtful_scalar() -> impl Strategy<Value = Vec<u8>> {
    let gap = || {
        prop_oneof![
            6 => Just(Vec::new()),
            2 => "[ \t\r\n]{1,2}".prop_map(String::into_bytes),
            2 => proptest::sample::select(vec![vec![0x0bu8], vec![0x0c], vec![0xa0], vec![0]]),
        ]
    };
    (near_scalar(), gap(), gap(), 0u8..4).prop_map(|(scalar, before, after, shape)| {
        let (open, close): (&[u8], &[u8]) = match shape {
            0 => (b"", b""),
            1 => (b"[", b"]"),
            2 => (b"[true,", b",null]"),
            _ => (b"{\"k\":", b"}"),
        };
        [open, &before, &scalar, &after, close].concat()
    })
}

/// Whether `bytes` is one JSON value by `serde_json`'s syntax-only scan.
fn serde_accepts(bytes: &[u8]) -> bool {
    serde_json::from_slice::<serde::de::IgnoredAny>(bytes).is_ok()
}

/// Go's string decoding of raw bytes: each valid UTF-8 sequence is kept,
/// every other byte becomes U+FFFD on its own.
fn decode_like_go(mut bytes: &[u8]) -> String {
    let mut out = String::new();
    while !bytes.is_empty() {
        let valid = (1..=4.min(bytes.len()))
            .find_map(|len| std::str::from_utf8(&bytes[..len]).ok().map(|s| (s, len)));
        if let Some((s, len)) = valid {
            out.push_str(s);
            bytes = &bytes[len..];
        } else {
            out.push('\u{fffd}');
            bytes = &bytes[1..];
        }
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// A document written in any style (whitespace, `\u` escapes in either
    /// case, surrogate pairs, short escapes, `\/`) parses back to itself:
    /// strings unquoted, numbers as written, object members in order with
    /// duplicates. The reported span and depth are those of the document.
    #[test]
    fn documents_round_trip((doc, text) in rendered(), lead in "[ \t\r\n]{0,3}", trail in "[ \t\r\n]{0,3}") {
        let input = format!("{lead}{text}{trail}");
        let scanned = check_valid(input.as_bytes()).unwrap();
        prop_assert_eq!(&scanned.span, &(lead.len()..lead.len() + text.len()));
        prop_assert_eq!(scanned.depth, doc.depth());
        prop_assert_eq!(first_value(input.as_bytes()), Ok(scanned.clone()));

        let value = parse(input.as_bytes()).unwrap();
        prop_assert_eq!(&to_doc(&value), &doc);
        prop_assert_eq!(&value.span, &scanned.span);
        prop_assert_eq!(&to_doc(&parse_first(input.as_bytes()).unwrap()), &doc);

        // `all` visits every value once, and stops when told to.
        let mut visited = 0;
        let finished = value.all(|_| {
            visited += 1;
            true
        });
        prop_assert!(finished);
        prop_assert_eq!(visited, doc.count());
        let mut visited = 0;
        let finished = value.all(|_| {
            visited += 1;
            false
        });
        prop_assert!(!finished);
        prop_assert_eq!(visited, 1);

        // Every nested value's span is its own text: it parses alone to
        // the same value.
        value.all(|nested| {
            let alone = parse(&input.as_bytes()[nested.span.clone()]).unwrap();
            assert_eq!(to_doc(&alone), to_doc(nested));
            true
        });
    }

    /// `first_value` reads one value and ignores what follows it: the
    /// first value of `value ++ rest` is `value`. An input of only
    /// whitespace is `EOF`. A value cut short is `unexpected EOF`.
    #[test]
    fn first_value_ignores_the_rest(
        (_, text) in rendered(),
        rest in proptest::collection::vec(grammar_byte(), 0..6),
        cut in any::<prop::sample::Index>(),
        blank in "[ \t\r\n]{0,4}",
    ) {
        // A number or literal would grow with more of the same bytes, so
        // keep those apart from what follows.
        let closed = text.ends_with(['"', ']', '}']);
        let separator = if closed { "" } else { " " };
        let mut input = format!("{blank}{text}{separator}").into_bytes();
        input.extend(&rest);
        let first = first_value(&input).unwrap();
        prop_assert_eq!(&first.span, &(blank.len()..blank.len() + text.len()));
        prop_assert_eq!(&first, &check_valid(text.as_bytes()).map(|mut scanned| {
            scanned.span = first.span.clone();
            scanned
        }).unwrap());

        prop_assert_eq!(first_value(blank.as_bytes()), Err("EOF".to_owned()));
        prop_assert_eq!(check_valid(blank.as_bytes()), Err(UNEXPECTED_END.to_owned()));

        // A strict prefix of a string, an array or an object.
        if closed && text.len() > 1 {
            let prefix = &text.as_bytes()[..=cut.index(text.len() - 1)];
            prop_assert_eq!(first_value(prefix), Err("unexpected EOF".to_owned()));
            prop_assert!(check_valid(prefix).is_err());
        }
    }

    /// `unquote` decodes a string literal as Go does: escapes decoded, a
    /// surrogate pair joined, a lone surrogate escape and every byte that
    /// is not valid UTF-8 replaced by U+FFFD.
    #[test]
    fn unquote_decodes_like_go(
        pieces in proptest::collection::vec(
            prop_oneof![
                3 => "[a-z0-9 ]{0,4}".prop_map(|s| (s.clone().into_bytes(), s)),
                2 => "\\PC{1,2}".prop_map(|s| {
                    let s = s.replace(['"', '\\'], "x");
                    (s.clone().into_bytes(), s)
                }),
                // Raw bytes, valid UTF-8 or not (no quote, backslash or
                // control character).
                3 => proptest::collection::vec(prop_oneof![0x20u8..0x22, 0x23u8..0x5c, 0x5du8..=0xff], 1..5)
                    .prop_map(|raw| { let decoded = decode_like_go(&raw); (raw, decoded) }),
                // A lone surrogate escape, high or low.
                2 => (0xd800u32..0xe000).prop_map(|unit| (format!("\\u{unit:04x}").into_bytes(), "\u{fffd}".to_owned())),
                // A high surrogate followed by an escape that is not a low
                // surrogate: both are decoded on their own.
                1 => (0xd800u32..0xdc00, 0x20u32..0xd800).prop_map(|(high, other)| (
                    format!("\\u{high:04x}\\u{other:04X}").into_bytes(),
                    format!("\u{fffd}{}", char::from_u32(other).unwrap()),
                )),
                // A surrogate pair.
                1 => (0x1_0000u32..0x11_0000).prop_map(|scalar| {
                    let ch = char::from_u32(scalar).unwrap();
                    let mut units = [0u16; 2];
                    ch.encode_utf16(&mut units);
                    (format!("\\u{:04x}\\u{:04x}", units[0], units[1]).into_bytes(), ch.to_string())
                }),
            ],
            0..6,
        ),
    ) {
        let mut literal = vec![b'"'];
        let mut expected = String::new();
        for (raw, decoded) in &pieces {
            literal.extend(raw);
            expected.push_str(decoded);
            // Keep the pieces apart: two lone surrogate escapes next to
            // each other can be a pair.
            literal.push(b'.');
            expected.push('.');
        }
        literal.push(b'"');
        prop_assert!(check_valid(&literal).is_ok());
        prop_assert_eq!(&unquote(&literal), &expected);
        prop_assert_eq!(to_doc(&parse(&literal).unwrap()), Doc::String(expected));
    }

    /// `decode_base64_std` is Go's `base64.StdEncoding`: padded standard
    /// base64 in which `\r` and `\n` are skipped anywhere. Everything else
    /// is rejected.
    #[test]
    fn base64_matches_reference(
        data in proptest::collection::vec(any::<u8>(), 0..12),
        newlines in proptest::collection::vec((any::<prop::sample::Index>(), any::<bool>()), 0..3),
        noise in proptest::collection::vec(
            prop_oneof![
                4 => proptest::sample::select(b"ABCZabcz0189+/=".to_vec()),
                1 => proptest::sample::select(b"-_ \t.*\r\n".to_vec()),
            ],
            0..10,
        ),
    ) {
        // Go's standard encoding accepts unused bits that are not zero.
        let reference = base64::engine::GeneralPurpose::new(
            &base64::alphabet::STANDARD,
            base64::engine::GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
        );
        let decode = |text: &[u8]| {
            let stripped: Vec<u8> = text.iter().copied().filter(|b| !matches!(b, b'\r' | b'\n')).collect();
            reference.decode(stripped).ok()
        };

        let mut encoded = reference.encode(&data).into_bytes();
        prop_assert_eq!(decode_base64_std(&encoded), Some(data.clone()));
        for (at, carriage_return) in &newlines {
            encoded.insert(at.index(encoded.len() + 1), if *carriage_return { b'\r' } else { b'\n' });
        }
        prop_assert_eq!(decode_base64_std(&encoded), Some(data.clone()));

        prop_assert_eq!(decode_base64_std(&noise), decode(&noise), "{:?}", String::from_utf8_lossy(&noise));

        // The padding must be exactly right: one `=` less, none, or one
        // more is an error (unless nothing was padded).
        let exact = reference.encode(&data);
        let unpadded = exact.trim_end_matches('=');
        for changed in [
            exact.strip_suffix('=').unwrap_or(&exact).to_owned(),
            unpadded.to_owned(),
            format!("{exact}="),
            format!("{unpadded}=x"),
        ] {
            prop_assert_eq!(decode_base64_std(changed.as_bytes()), decode(changed.as_bytes()), "{}", &changed);
            prop_assert_eq!(decode_base64_std(changed.as_bytes()).is_some(), changed == exact, "{}", &changed);
        }

        // As a JSON value: a string is base64, `null` is no bytes, an
        // array holds the bytes as numbers.
        let text = String::from_utf8(encoded.iter().copied().filter(|b| !matches!(b, b'\r' | b'\n')).collect()).unwrap();
        let string = parse(format!("\"{text}\"").as_bytes()).unwrap();
        prop_assert_eq!(bytes_value(&string), Ok(Some(data.clone())));
        prop_assert_eq!(bytes_value(&parse(b"null").unwrap()), Ok(None));
        let numbers: Vec<String> = data.iter().map(u8::to_string).collect();
        let array = parse(format!("[{}]", numbers.join(",")).as_bytes()).unwrap();
        prop_assert_eq!(bytes_value(&array), Ok(Some(data)));
        let noise_text = String::from_utf8_lossy(&noise).replace(['\r', '\n', '\t'], "");
        let noise_string = parse(format!("\"{noise_text}\"").as_bytes()).unwrap();
        match bytes_value(&noise_string) {
            Ok(bytes) => prop_assert_eq!(bytes, decode(noise_text.as_bytes())),
            Err(error) => {
                prop_assert_eq!(error, "illegal base64 data");
                prop_assert_eq!(decode(noise_text.as_bytes()), None);
            }
        }
    }

    /// A value that is not a byte string is the type error Go reports:
    /// for the element type inside an array, for the slice type otherwise.
    #[test]
    fn bytes_value_reports_go_type_errors(
        (doc, text) in prop_oneof![rendered(), rendered_byte_array()],
    ) {
        let value = parse(text.as_bytes()).unwrap();
        let result = bytes_value(&value);
        let name = |doc: &Doc| match doc {
            Doc::Null => "null",
            Doc::Bool(_) => "bool",
            Doc::Number(_) => "number",
            Doc::String(_) => "string",
            Doc::Array(_) => "array",
            Doc::Object(_) => "object",
        };
        match &doc {
            Doc::Null => prop_assert_eq!(result, Ok(None)),
            Doc::String(s) => prop_assert_eq!(result.ok().flatten(), decode_base64_std(s.as_bytes())),
            Doc::Array(items) => {
                // The first element that is not a byte decides the error.
                let mut expected = Ok(Vec::new());
                for item in items {
                    match item {
                        Doc::Null => expected.as_mut().unwrap().push(0),
                        Doc::Number(n) if n.parse::<u8>().is_ok() => expected.as_mut().unwrap().push(n.parse().unwrap()),
                        Doc::Number(n) => {
                            expected = Err(format!("json: cannot unmarshal number {n} into Go value of type uint8"));
                            break;
                        }
                        other => {
                            expected = Err(format!("json: cannot unmarshal {} into Go value of type uint8", name(other)));
                            break;
                        }
                    }
                }
                prop_assert_eq!(result, expected.map(Some));
            }
            other => prop_assert_eq!(
                result,
                Err(format!("json: cannot unmarshal {} into Go value of type []uint8", name(other)))
            ),
        }
    }
}

proptest! {
    // Each case scans and builds trees of 10 000 levels.
    #![proptest_config(ProptestConfig::with_cases(12))]

    /// Arrays and objects nest up to 10 000 levels together. One more is
    /// the error Go reports, wherever the value is. A tree that deep is
    /// built and dropped without a stack overflow.
    #[test]
    fn nesting_limit_is_ten_thousand(
        over in 0usize..3,
        under in 0usize..3,
        objects in any::<u8>(),
        prefix in proptest::option::of(Just("[1,{\"k\":\"v\"},")),
    ) {
        let nested = |levels: usize| {
            let mut text = String::from(prefix.unwrap_or_default());
            let mut closers = String::new();
            for level in 0..levels {
                // A mix of the two kinds: both count toward the limit.
                if (level + usize::from(objects)) % 3 == 0 {
                    text.push_str("{\"a\":");
                    closers.insert(0, '}');
                } else {
                    text.push('[');
                    closers.insert(0, ']');
                }
            }
            text.push_str("null");
            text.push_str(&closers);
            if prefix.is_some() {
                text.push(']');
            }
            text
        };
        let outer = usize::from(prefix.is_some());

        let deepest = nested(MAX_NESTING_DEPTH - outer - under);
        let scanned = check_valid(deepest.as_bytes()).unwrap();
        prop_assert_eq!(scanned.depth, MAX_NESTING_DEPTH - under);
        let value = on_large_stack(deepest.len(), || parse(deepest.as_bytes())).unwrap();
        let mut count = 0;
        value.all(|_| {
            count += 1;
            true
        });
        prop_assert!(count > MAX_NESTING_DEPTH - 3);
        drop(value);

        let too_deep = nested(MAX_NESTING_DEPTH - outer + 1 + over);
        let opener = too_deep.as_bytes()[too_deep.len() / 2 - 2..]
            .iter()
            .copied()
            .find(|b| matches!(b, b'[' | b'{'));
        let error = check_valid(too_deep.as_bytes()).unwrap_err();
        prop_assert!(error.ends_with("exceeded max depth"), "{}", &error);
        prop_assert!(error.starts_with("invalid character '"), "{}", &error);
        prop_assert!(opener.is_some());
        prop_assert_eq!(first_value(too_deep.as_bytes()), Err(error.clone()));
        prop_assert_eq!(parse(too_deep.as_bytes()).err(), Some(error));
    }
}

proptest! {
    // Cheap cases, and many grammar edges to hit.
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// The scanner accepts exactly the byte strings that `serde_json`'s
    /// syntax-only scan accepts: one JSON value, strict numbers and
    /// literals, no control characters in strings, nothing after the value
    /// but whitespace.
    #[test]
    fn validity_matches_serde_json(input in prop_oneof![near_json(), sloppy(), one_doubtful_scalar()]) {
        let result = check_valid(&input);
        prop_assert_eq!(result.is_ok(), serde_accepts(&input), "{:?}: {:?}", String::from_utf8_lossy(&input), &result);
        if let Ok(scanned) = &result {
            // The span is the value: it is valid alone, and only
            // whitespace is around it.
            prop_assert!(check_valid(&input[scanned.span.clone()]).is_ok());
            prop_assert!(input[..scanned.span.start].iter().all(u8::is_ascii_whitespace));
            prop_assert!(input[scanned.span.end..].iter().all(u8::is_ascii_whitespace));
            // The tree is built without a panic.
            let value = parse(&input).unwrap();
            prop_assert_eq!(&value.span, &scanned.span);
        }
        // Parsing agrees with scanning.
        prop_assert_eq!(parse(&input).is_ok(), result.is_ok());
    }
}

// Go parity of `check_valid` at the end of the input.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Go's `checkValid` ends its scan as if one more space followed the
    /// input, so an input and the same input with a space after it give
    /// the same result: the same value, or the same error text. An input
    /// that stops inside a literal, an escape or a number is therefore
    /// `invalid character ' ' in ...`, not `unexpected end of JSON input`.
    #[test]
    fn a_space_after_the_input_changes_nothing(
        input in prop_oneof![near_json(), sloppy(), one_doubtful_scalar()],
        cut in any::<prop::sample::Index>(),
    ) {
        for input in [&input[..], &input[..cut.index(input.len() + 1)]] {
            let spaced = [input, b" "].concat();
            let (plain, spaced) = (check_valid(input), check_valid(&spaced));
            prop_assert_eq!(
                plain.as_ref().map(|scanned| &scanned.span).map_err(Clone::clone),
                spaced.as_ref().map(|scanned| &scanned.span).map_err(Clone::clone),
                "{:?}", String::from_utf8_lossy(input)
            );
            // The decoder's first value does not see the difference: a
            // value cut short is `unexpected EOF` whatever is missing.
            if plain.is_err() && check_valid(&[input, b"0"].concat()).is_ok() {
                prop_assert!(first_value(input).is_err());
            }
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
            "-?[1-9]\\.?[0-9]{0,2}[eE][+-]?".prop_filter("the dot needs a digit", |p| !p.contains(".e") && !p.contains(".E"))
                .prop_map(|p| (p, "in exponent of numeric literal")),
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
        // A decoder that reads the first value reports the end of input.
        prop_assert_eq!(first_value(input.as_bytes()), Err("unexpected EOF".to_owned()));

        // Where a space is allowed, the input just ends.
        for open in ["[", "{", "{\"k\"", "{\"k\":", "[1,", "\"abc", "[\"a\"", " "] {
            prop_assert_eq!(check_valid(open.as_bytes()), Err(UNEXPECTED_END.to_owned()));
        }
    }
}
