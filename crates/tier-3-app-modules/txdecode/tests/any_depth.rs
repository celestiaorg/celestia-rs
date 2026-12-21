//! `gogo_unmarshal` bounds how deep it follows nested `Any` values.

use celestia_proto::cosmos::gov::v1::MsgExecLegacyContent;
use prost::Message as _;

const TYPE_URL: &[u8] = b"/cosmos.gov.v1.MsgExecLegacyContent";

/// Appends `value` as a protobuf varint.
fn put_varint(out: &mut Vec<u8>, mut value: usize) {
    while value >= 0x80 {
        out.push(u8::try_from(value & 0x7f).unwrap_or_default() | 0x80);
        value >>= 7;
    }
    out.push(u8::try_from(value).unwrap_or_default());
}

/// The varint encoding of `value`.
fn varint(value: usize) -> Vec<u8> {
    let mut out = Vec::new();
    put_varint(&mut out, value);
    out
}

/// A `MsgExecLegacyContent` whose content holds another one, `levels`
/// deep. Built from the inside out as prefixes, so the work is linear.
fn nested(levels: usize) -> Vec<u8> {
    let mut prefixes: Vec<Vec<u8>> = Vec::with_capacity(levels);
    let mut inner_len = 0_usize;
    for _ in 0..levels {
        // Any { 1: type_url, 2: inner }.
        let mut any = vec![0x0a];
        put_varint(&mut any, TYPE_URL.len());
        any.extend_from_slice(TYPE_URL);
        // gogoproto omits an empty value, so the innermost `Any` has none.
        if inner_len > 0 {
            any.push(0x12);
            put_varint(&mut any, inner_len);
        }
        let any_len = any.len() + inner_len;
        // MsgExecLegacyContent { 1: any }.
        let mut prefix = vec![0x0a];
        prefix.extend_from_slice(&varint(any_len));
        prefix.extend_from_slice(&any);
        inner_len += prefix.len();
        prefixes.push(prefix);
    }
    prefixes.reverse();
    prefixes.concat()
}

/// A few levels of nesting still decode and re-encode at every level.
#[test]
fn shallow_nesting_still_normalizes() {
    let msg = nested(3);
    let out = txdecode::gogo_unmarshal("cosmos.gov.v1.MsgExecLegacyContent", &msg);
    // The input is already canonical, so normalizing every level gives the
    // same bytes back.
    assert_eq!(out.as_deref(), Ok(msg.as_slice()));
    let decoded = MsgExecLegacyContent::decode(msg.as_slice());
    assert!(decoded.is_ok_and(|m| m.content.is_some()));
}

/// Nesting far past Go's limit returns instead of overflowing a default
/// thread stack.
#[test]
fn deep_nesting_does_not_overflow_the_stack() {
    let msg = nested(50_000);
    // 2 MiB: the default stack of a Rust thread.
    let handle = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            txdecode::gogo_unmarshal("cosmos.gov.v1.MsgExecLegacyContent", &msg).is_ok()
        });
    let joined = handle.map(std::thread::JoinHandle::join);
    assert!(matches!(joined, Ok(Ok(true))));
}
