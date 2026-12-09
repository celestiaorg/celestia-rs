//! The Go `encoding/json` port (`gojson`) that decides which JSON the
//! consensus paths accept: legacy amino JSON transactions, IBC packet data
//! and acknowledgements, governance metadata, genesis and key files. The
//! first byte picks the mode.
//!
//! - 0 mod 4: the rest is JSON text for the scanner and the tree builder.
//! - 1 mod 4: nested arrays and objects around the rest, as deep as two
//!   input bytes say (up to 12 000 levels; Go stops at 10 000).
//! - 2 mod 4: the rest is base64 text.
//! - 3 mod 4: the rest is bytes; they are encoded to base64, changed in
//!   one place, and decoded.
//!
//! Checked beyond "does not panic" (and does not overflow the stack):
//! - for text that is valid UTF-8, has no surrogate escapes and nests less
//!   than serde_json's limit, the scanner accepts exactly what serde_json
//!   accepts, and the tree holds the same strings, keys and literals;
//! - `parse` and `check_valid` agree, the span is the input without its
//!   outer whitespace, and the first-value scanner finds the same value
//!   when other text follows;
//! - a tree written back as JSON parses to the same tree;
//! - nesting is accepted up to exactly 10 000 levels;
//! - base64 that the decoder accepts has four characters per three bytes
//!   and encodes back to the same text; encoded bytes decode to
//!   themselves, also with line breaks inside.
#![no_main]

use gojson::{Kind, Value};
use libfuzzer_sys::fuzz_target;

/// serde_json stops at 128 nested values.
const SERDE_DEPTH: usize = 100;

fn write(v: &Value, out: &mut String) {
    match &v.kind {
        Kind::Null => out.push_str("null"),
        Kind::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Kind::Number(n) => out.push_str(n),
        Kind::String(s) => out.push_str(&serde_json::to_string(s).expect("string")),
        Kind::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(item, out);
            }
            out.push(']');
        }
        Kind::Object(members) => {
            out.push('{');
            for (i, (key, value)) in members.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("string"));
                out.push(':');
                write(value, out);
            }
            out.push('}');
        }
    }
}

fn same(a: &Value, b: &Value) -> bool {
    match (&a.kind, &b.kind) {
        (Kind::Null, Kind::Null) => true,
        (Kind::Bool(x), Kind::Bool(y)) => x == y,
        (Kind::Number(x), Kind::Number(y)) | (Kind::String(x), Kind::String(y)) => x == y,
        (Kind::Array(x), Kind::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same(p, q))
        }
        (Kind::Object(x), Kind::Object(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|((k, p), (l, q))| k == l && same(p, q))
        }
        _ => false,
    }
}

/// Compares with serde_json's tree. Numbers are compared by type only
/// (serde_json holds them as `f64`); an object with a repeated key is
/// compared by its last members, as serde_json keeps those.
fn same_as_serde(v: &Value, s: &serde_json::Value) -> bool {
    match (&v.kind, s) {
        (Kind::Null, serde_json::Value::Null) | (Kind::Number(_), serde_json::Value::Number(_)) => {
            true
        }
        (Kind::Bool(x), serde_json::Value::Bool(y)) => x == y,
        (Kind::String(x), serde_json::Value::String(y)) => x == y,
        (Kind::Array(x), serde_json::Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same_as_serde(p, q))
        }
        (Kind::Object(x), serde_json::Value::Object(y)) => {
            x.iter().all(|(k, _)| y.contains_key(k))
                && y.iter().all(|(k, q)| {
                    x.iter()
                        .rev()
                        .find(|(l, _)| l == k)
                        .is_some_and(|(_, p)| same_as_serde(p, q))
                })
        }
        _ => false,
    }
}

fn is_ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n')
}

fn text(b: &[u8]) {
    let valid = gojson::check_valid(b);
    let parsed = gojson::parse(b);
    match (&valid, &parsed) {
        (Ok(sc), Ok(tree)) => {
            assert_eq!(tree.span, sc.span);
            assert!(sc.depth <= gojson::MAX_NESTING_DEPTH);
            let start = b.iter().position(|c| !is_ws(*c)).expect("a value");
            let end = b.iter().rposition(|c| !is_ws(*c)).expect("a value") + 1;
            assert_eq!(sc.span, start..end, "span is not the trimmed input");
            // The same value alone, and with other text after it.
            let alone = gojson::check_valid(&b[sc.span.clone()]).expect("value alone");
            assert_eq!((alone.span, alone.depth), (0..end - start, sc.depth));
            let mut longer = b[..end].to_vec();
            longer.extend_from_slice(b" ] x");
            let first = gojson::first_value(&longer).expect("first value");
            assert_eq!(first, *sc, "first value differs");
            // Write the tree and read it again.
            if sc.depth <= 512 {
                let mut out = String::new();
                write(tree, &mut out);
                let again = gojson::parse(out.as_bytes()).expect("written tree parses");
                assert!(same(tree, &again), "tree changed after a round trip");
            }
            let _ = gojson::bytes_value(tree);
            let _ = tree.all(|v| !v.span.is_empty());
        }
        (Err(a), Err(b)) => assert_eq!(a, b),
        _ => panic!("parse and check_valid disagree"),
    }
    if let Ok(sc) = gojson::first_value(b) {
        let alone = gojson::check_valid(&b[sc.span.clone()]).expect("first value is a value");
        assert_eq!(alone.depth, sc.depth);
        let _ = gojson::parse_first(b);
    }

    // serde_json as a second opinion, where the two must agree.
    let Ok(s) = std::str::from_utf8(b) else {
        return;
    };
    let nesting = b.iter().filter(|c| matches!(c, b'[' | b'{')).count();
    let surrogate = s.contains("\\ud") || s.contains("\\uD");
    if nesting > SERDE_DEPTH || surrogate {
        return;
    }
    let serde: Result<serde::de::IgnoredAny, _> = serde_json::from_str(s);
    assert_eq!(
        valid.is_ok(),
        serde.is_ok(),
        "gojson {valid:?}, serde_json {:?}",
        serde.err()
    );
    // serde_json refuses numbers outside f64; the grammar check above
    // already covered them.
    if let (Ok(tree), Ok(value)) = (&parsed, serde_json::from_str::<serde_json::Value>(s)) {
        assert!(same_as_serde(tree, &value), "tree differs from serde_json");
    }
}

fn nested(b: &[u8]) {
    let [hi, lo, shape, inner @ ..] = b else {
        return;
    };
    let depth = usize::from(u16::from_le_bytes([*lo, *hi])) % 12_001;
    let inner = &inner[..inner.len().min(64)];
    let mut doc = Vec::with_capacity(depth * 6 + inner.len());
    for i in 0..depth {
        if (shape >> (i % 8)) & 1 == 0 {
            doc.push(b'[');
        } else {
            doc.extend_from_slice(b"{\"k\":");
        }
    }
    doc.extend_from_slice(inner);
    for i in (0..depth).rev() {
        doc.push(if (shape >> (i % 8)) & 1 == 0 {
            b']'
        } else {
            b'}'
        });
    }
    let inner_ok = gojson::check_valid(inner);
    let got = gojson::on_large_stack(doc.len(), || gojson::parse(&doc).map(|t| t.span.clone()));
    match inner_ok {
        Ok(sc) if depth + sc.depth <= gojson::MAX_NESTING_DEPTH => {
            assert!(got.is_ok(), "refused {depth} + {} levels", sc.depth);
        }
        Ok(_) => assert!(got.expect_err("too deep").ends_with("exceeded max depth")),
        // Text that is no value alone can be one inside the wrappers
        // (nothing or `1,2` in an array), so nothing is asserted.
        Err(_) => {}
    }
}

fn encode(data: &[u8]) -> Vec<u8> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let v = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                ALPHABET[(v >> (18 - 6 * i)) as usize & 63]
            } else {
                b'='
            });
        }
    }
    out
}

fn base64_text(b: &[u8]) {
    let Some(out) = gojson::decode_base64_std(b) else {
        return;
    };
    let stripped: Vec<u8> = b
        .iter()
        .copied()
        .filter(|c| !matches!(c, b'\r' | b'\n'))
        .collect();
    assert_eq!(stripped.len() % 4, 0, "accepted text without padding");
    let pad = stripped.iter().rev().take_while(|c| **c == b'=').count();
    assert!(pad <= 2);
    assert_eq!(out.len(), stripped.len() / 4 * 3 - pad);
    // Go does not check the unused bits of the last character, so only
    // the text without them must come back.
    let again = encode(&out);
    assert_eq!(again.len(), stripped.len());
    let keep = stripped.len() - pad - usize::from(pad > 0);
    assert_eq!(again[..keep], stripped[..keep], "decoded other text");
}

fn base64_bytes(b: &[u8]) {
    let [change, at, data @ ..] = b else {
        return;
    };
    let text = encode(data);
    assert_eq!(gojson::decode_base64_std(&text).as_deref(), Some(data));
    let at = if text.is_empty() {
        0
    } else {
        usize::from(*at) % (text.len() + 1)
    };
    let mut changed = text.clone();
    match change % 4 {
        0 => {
            // A line break anywhere is skipped.
            changed.insert(at, if change & 4 == 0 { b'\n' } else { b'\r' });
            assert_eq!(gojson::decode_base64_std(&changed).as_deref(), Some(data));
        }
        1 => {
            // A character outside the alphabet is refused.
            changed.insert(
                at,
                [b' ', b'-', b'_', b'*', 0, 0xff][usize::from(change >> 2) % 6],
            );
            assert_eq!(gojson::decode_base64_std(&changed), None);
        }
        2 if !text.is_empty() => {
            // A missing character is refused.
            changed.remove(at % text.len());
            assert_eq!(gojson::decode_base64_std(&changed), None);
        }
        _ => {
            // Padding in the middle is refused.
            if at + 4 <= text.len() && at % 4 != 3 {
                changed[at] = b'=';
                assert_eq!(gojson::decode_base64_std(&changed), None);
            }
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 4 {
        0 => text(rest),
        1 => nested(rest),
        2 => base64_text(rest),
        _ => base64_bytes(rest),
    }
});
