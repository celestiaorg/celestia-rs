//! Property tests for what the decoders refuse.
//!
//! `proptest_roundtrip.rs` checks that encoded values decode. These
//! properties check the other direction: a varint decodes only from its
//! shortest form, the two bech32 decoders (the `bech32` crate and the port
//! of Go's) accept the same strings, and the checksum finds changed
//! characters.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap or expect is a test failure"
)]

use ::bech32::{FromBase32, ToBase32 as _, Variant};
use encoding::bech32::{self, Error as Bech32Error};
use encoding::varint::{self, Error as VarintError};
use encoding::{base64, hex};
use proptest::prelude::*;

const CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

/// LEB128, least significant group first.
fn leb128(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while value >= 0x80 {
        out.push(u8::try_from(value % 0x80).unwrap() | 0x80);
        value /= 0x80;
    }
    out.push(u8::try_from(value).unwrap());
    out
}

/// Bytes that are a varint, almost a varint, or anything.
fn varint_bytes() -> impl Strategy<Value = Vec<u8>> {
    let value = prop_oneof![
        any::<u64>(),
        0u64..300,
        (0u32..64).prop_map(|shift| 1u64 << shift),
        Just(u64::MAX),
    ];
    prop_oneof![
        // The shortest form, then other bytes.
        (value.clone(), proptest::collection::vec(any::<u8>(), 0..3)).prop_map(|(value, tail)| [
            leb128(value),
            tail
        ]
        .concat()),
        // A longer form of the same value: zero groups added.
        (value.clone(), 1usize..11).prop_map(|(value, padding)| {
            let mut bytes = leb128(value);
            for _ in 0..padding {
                *bytes.last_mut().unwrap() |= 0x80;
                bytes.push(0);
            }
            bytes
        }),
        // A cut form.
        (value, any::<prop::sample::Index>()).prop_map(|(value, cut)| {
            let bytes = leb128(value);
            bytes[..cut.index(bytes.len())].to_vec()
        }),
        // Ten or more groups, the last ones with any bits.
        (proptest::collection::vec(0x80u8..=0xff, 9..12), any::<u8>()).prop_map(
            |(mut groups, last)| {
                groups.push(last);
                groups
            }
        ),
        proptest::collection::vec(any::<u8>(), 0..12),
    ]
}

/// The decoding of the `bech32` crate, for the checksum of BIP-173 only.
fn reference_decode(input: &str) -> Option<(String, Vec<u8>)> {
    let (prefix, data, variant) = ::bech32::decode(input).ok()?;
    if variant != Variant::Bech32 {
        return None;
    }
    Some((prefix, Vec::<u8>::from_base32(&data).ok()?))
}

fn prefix() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("celestia".to_owned()),
        Just("celestiavaloper".to_owned()),
        "[a-z]{1,10}",
        "[a-z0-9]{1,6}1[a-z]{1,3}",
        "[!-~&&[^A-Z]]{1,8}",
    ]
}

/// One change to a string.
#[derive(Debug, Clone)]
enum Edit {
    Replace(prop::sample::Index, char),
    Insert(prop::sample::Index, char),
    Remove(prop::sample::Index),
    Upper(prop::sample::Index),
    UpperAll,
    Truncate(prop::sample::Index),
}

fn edit() -> impl Strategy<Value = Edit> {
    let index = any::<prop::sample::Index>;
    let c = || {
        prop_oneof![
            proptest::sample::select(CHARSET.to_vec()).prop_map(char::from),
            proptest::sample::select(vec!['1', 'b', 'i', 'o', 'B', 'Q', ' ', '\u{7f}', 'é']),
        ]
    };
    prop_oneof![
        3 => (index(), c()).prop_map(|(i, c)| Edit::Replace(i, c)),
        1 => (index(), c()).prop_map(|(i, c)| Edit::Insert(i, c)),
        1 => index().prop_map(Edit::Remove),
        1 => index().prop_map(Edit::Upper),
        1 => Just(Edit::UpperAll),
        1 => index().prop_map(Edit::Truncate),
    ]
}

fn apply(text: &str, edit: &Edit) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    match edit {
        Edit::Replace(at, c) => {
            let at = at.index(chars.len());
            chars[at] = *c;
        }
        Edit::Insert(at, c) => chars.insert(at.index(chars.len() + 1), *c),
        Edit::Remove(at) => {
            chars.remove(at.index(chars.len()));
        }
        Edit::Upper(at) => {
            let at = at.index(chars.len());
            chars[at] = chars[at].to_ascii_uppercase();
        }
        Edit::UpperAll => chars.iter_mut().for_each(|c| *c = c.to_ascii_uppercase()),
        Edit::Truncate(at) => chars.truncate(at.index(chars.len())),
    }
    chars.into_iter().collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// An unsigned varint decodes exactly from its shortest form, whatever
    /// follows it. A form with groups it does not need is `NonCanonical`,
    /// bytes that end before the last group are `Incomplete`, and a value
    /// past 64 bits is `Overflow`.
    #[test]
    fn a_uvarint_decodes_only_from_its_shortest_form(bytes in varint_bytes()) {
        let result = varint::decode_uvarint(&bytes);
        // The value the groups hold, when they end within ten bytes.
        let end = bytes.iter().take(10).position(|byte| *byte < 0x80);
        match end {
            None => {
                let expected = if bytes.len() >= 10 { VarintError::Overflow } else { VarintError::Incomplete };
                prop_assert_eq!(result, Err(expected));
            }
            Some(last) => {
                let value = bytes[..=last]
                    .iter()
                    .enumerate()
                    .fold(0u128, |value, (i, byte)| value | (u128::from(byte & 0x7f) << (7 * i)));
                match u64::try_from(value) {
                    Err(_) => prop_assert_eq!(result, Err(VarintError::Overflow)),
                    Ok(value) if leb128(value) == bytes[..=last] => {
                        prop_assert_eq!(result, Ok((value, last + 1)));
                        prop_assert_eq!(varint::encode_uvarint(value), leb128(value));
                    }
                    Ok(_) => prop_assert_eq!(result, Err(VarintError::NonCanonical)),
                }
            }
        }
    }

    /// A signed varint is the unsigned varint of the zigzag value
    /// (`(v << 1) ^ (v >> 63)`, as Go's `binary.PutVarint`), so small
    /// magnitudes of either sign are short. Decoding inverts it.
    #[test]
    fn a_signed_varint_is_the_zigzag_uvarint(
        value in prop_oneof![any::<i64>(), -300i64..300, Just(i64::MIN), Just(i64::MAX)],
        tail in proptest::collection::vec(any::<u8>(), 0..3),
    ) {
        #[allow(
            clippy::cast_sign_loss,
            reason = "zigzag encoding reinterprets the i64 bits as u64 on purpose"
        )]
        let zigzag = ((value << 1) ^ (value >> 63)) as u64;
        let encoded = varint::encode_varint(value);
        prop_assert_eq!(&encoded, &leb128(zigzag));
        prop_assert_eq!(varint::encoded_varint_len(value), encoded.len());
        let with_tail = [encoded.clone(), tail].concat();
        prop_assert_eq!(varint::decode_varint(&with_tail), Ok((value, encoded.len())));
        prop_assert_eq!(varint::decode_uvarint(&with_tail), Ok((zigzag, encoded.len())));
        let mut exact = vec![0xffu8; encoded.len()];
        prop_assert_eq!(varint::put_varint(&mut exact, value), Ok(encoded.len()));
        prop_assert_eq!(&exact, &encoded);
        // A buffer one byte too short is refused and says how much is needed.
        let mut short = vec![0u8; encoded.len() - 1];
        prop_assert_eq!(
            varint::put_varint(&mut short, value),
            Err(VarintError::BufferTooSmall { required: encoded.len(), available: encoded.len() - 1 })
        );
    }

    /// The port of Go's bech32 decoder and the `bech32` crate accept the
    /// same strings and give the same prefix and bytes, for an encoded
    /// string and for a string with a few characters changed, added,
    /// removed or in upper case. The crate's wrapper agrees too.
    #[test]
    fn both_bech32_decoders_accept_the_same_strings(
        prefix in prefix(),
        payload in proptest::collection::vec(any::<u8>(), 0..40),
        edits in proptest::collection::vec(edit(), 0..3),
    ) {
        let mut text = bech32::encode(&prefix, &payload).unwrap();
        prop_assert_eq!(bech32::decode_and_convert(&text), Ok((prefix.clone(), payload.clone())));
        for edit in &edits {
            text = apply(&text, edit);
        }
        let reference = reference_decode(&text);
        let go = bech32::decode_and_convert(&text);
        prop_assert_eq!(go.clone().ok(), reference.clone(), "{:?}: {:?}", text, go);
        prop_assert_eq!(bech32::decode(&text).ok(), reference.clone());
        // The short limit of BIP-173 is the only difference of the other
        // Go decoder.
        let fibre = bech32::decode_to_base256(&text);
        prop_assert_eq!(fibre.ok(), reference.filter(|_| text.len() <= 90));
        if let Err(message) = go {
            prop_assert!(message.starts_with("decoding bech32 failed: "), "{}", message);
        }
    }

    /// A string made of any 5-bit groups with a correct checksum decodes
    /// exactly when the groups are whole bytes with zero bits as padding
    /// (at most four of them). A string with the checksum of bech32m
    /// (BIP-350) does not decode: the addresses use BIP-173.
    #[test]
    fn bech32_needs_whole_bytes_and_the_bip_173_checksum(
        prefix in "[a-z]{1,10}",
        groups in proptest::collection::vec(0u8..32, 0..24),
        payload in proptest::collection::vec(any::<u8>(), 0..24),
    ) {
        let data: Vec<::bech32::u5> = groups.iter().map(|g| ::bech32::u5::try_from_u8(*g).unwrap()).collect();
        let text = ::bech32::encode(&prefix, &data, Variant::Bech32).unwrap();
        // The bytes of the groups, most significant bit first.
        let bits: Vec<bool> = groups.iter().flat_map(|g| (0..5).rev().map(move |i| g >> i & 1 == 1)).collect();
        let spare = bits.len() % 8;
        let whole = spare < 5 && bits[bits.len() - spare..].iter().all(|bit| !bit);
        let bytes: Vec<u8> = bits[..bits.len() - spare]
            .chunks(8)
            .map(|byte| byte.iter().fold(0u8, |value, bit| value << 1 | u8::from(*bit)))
            .collect();
        let expected = whole.then(|| (prefix.clone(), bytes));
        prop_assert_eq!(bech32::decode_and_convert(&text).ok(), expected.clone(), "{}", text);
        prop_assert_eq!(bech32::decode_to_base256(&text).ok(), expected.clone());
        prop_assert_eq!(bech32::decode(&text).ok(), expected);

        let other_checksum = ::bech32::encode(&prefix, payload.to_base32(), Variant::Bech32m).unwrap();
        prop_assert!(bech32::decode_and_convert(&other_checksum).is_err());
        prop_assert!(bech32::decode_to_base256(&other_checksum).is_err());
        prop_assert!(bech32::decode(&other_checksum).is_err());
    }

    /// The checksum finds every change of up to four characters: a string
    /// with one to four of its data characters replaced does not decode.
    /// The same string in upper case decodes; in mixed case it does not.
    #[test]
    fn the_bech32_checksum_finds_up_to_four_changed_characters(
        prefix in "[a-z]{1,12}",
        payload in proptest::collection::vec(any::<u8>(), 1..33),
        changes in proptest::collection::vec((any::<prop::sample::Index>(), 1usize..32), 1..=4),
        mixed in any::<prop::sample::Index>(),
    ) {
        let text = bech32::encode(&prefix, &payload).unwrap();
        prop_assert!(text.len() <= 90);
        let data_start = prefix.len() + 1;
        let mut changed = text.clone().into_bytes();
        let mut positions = std::collections::BTreeSet::new();
        for (at, shift) in &changes {
            let at = data_start + at.index(changed.len() - data_start);
            if positions.insert(at) {
                let value = CHARSET.iter().position(|c| *c == changed[at]).unwrap();
                changed[at] = CHARSET[(value + shift) % 32];
            }
        }
        let changed = String::from_utf8(changed).unwrap();
        prop_assert_ne!(&changed, &text);
        prop_assert!(bech32::decode(&changed).is_err(), "{}", changed);
        prop_assert!(bech32::decode_and_convert(&changed).is_err());
        prop_assert!(bech32::decode_to_base256(&changed).is_err());

        let upper = text.to_ascii_uppercase();
        prop_assert_eq!(bech32::decode_and_convert(&upper), Ok((prefix.clone(), payload.clone())));
        // One letter in the other case.
        let letters: Vec<usize> = (0..text.len()).filter(|i| text.as_bytes()[*i].is_ascii_lowercase()).collect();
        if letters.len() > 1 {
            let at = letters[mixed.index(letters.len())];
            let mut one_upper = text.clone().into_bytes();
            one_upper[at] = one_upper[at].to_ascii_uppercase();
            let one_upper = String::from_utf8(one_upper).unwrap();
            prop_assert_eq!(
                bech32::decode_and_convert(&one_upper),
                Err("decoding bech32 failed: string not all lowercase or all uppercase".to_owned())
            );
            prop_assert!(bech32::decode(&one_upper).is_err());
        }
    }

    /// The address helpers take 20 bytes under their own prefix: an
    /// address of one kind does not decode as another kind, and bytes of
    /// another length do not decode as an address.
    #[test]
    fn addresses_decode_only_under_their_own_prefix(
        address in any::<[u8; 20]>(),
        other in proptest::collection::vec(any::<u8>(), 0..40).prop_filter("not 20 bytes", |bytes| bytes.len() != 20),
    ) {
        type Encode = fn(&[u8; 20]) -> Result<String, Bech32Error>;
        type Decode = fn(&str) -> Result<[u8; 20], Bech32Error>;
        let kinds: [(&str, Encode, Decode); 3] = [
            (bech32::ACCOUNT_PREFIX, bech32::encode_account_address, bech32::decode_account_address),
            (
                bech32::VALIDATOR_OPERATOR_PREFIX,
                bech32::encode_validator_operator_address,
                bech32::decode_validator_operator_address,
            ),
            (
                bech32::VALIDATOR_CONSENSUS_PREFIX,
                bech32::encode_validator_consensus_address,
                bech32::decode_validator_consensus_address,
            ),
        ];
        for (index, (prefix, encode, decode)) in kinds.iter().enumerate() {
            let text = encode(&address).unwrap();
            let start = format!("{prefix}1");
            prop_assert!(text.starts_with(&start));
            prop_assert_eq!(decode(&text).unwrap(), address);
            for (other_index, (_, _, other_decode)) in kinds.iter().enumerate() {
                if other_index != index {
                    let refused = matches!(other_decode(&text), Err(Bech32Error::WrongPrefix { .. }));
                    prop_assert!(refused);
                }
            }
            let wrong_length = bech32::encode(prefix, &other).unwrap();
            let refused = matches!(
                decode(&wrong_length),
                Err(Bech32Error::WrongLength { expected: 20, actual }) if actual == other.len()
            );
            prop_assert!(refused);
        }
    }

    /// Base64 and hex have one text for each byte string. Standard and
    /// URL-safe base64 differ in two characters only; both need the
    /// padding and refuse spare bits that are not zero. Hex is written in
    /// lower case, read in either case, and needs two digits for a byte.
    #[test]
    fn base64_and_hex_have_one_text_for_each_byte_string(
        bytes in proptest::collection::vec(any::<u8>(), 0..40),
    ) {
        let standard = base64::encode_standard(&bytes);
        let url_safe = base64::encode_url_safe(&bytes);
        prop_assert_eq!(&standard.replace('+', "-").replace('/', "_"), &url_safe);
        prop_assert_eq!(standard.len(), bytes.len().div_ceil(3) * 4);
        prop_assert_eq!(base64::decode_standard(&standard).unwrap(), bytes.clone());
        prop_assert_eq!(base64::decode_url_safe(&url_safe).unwrap(), bytes.clone());
        if standard.ends_with('=') {
            prop_assert!(base64::decode_standard(standard.trim_end_matches('=')).is_err());
            // The last character before the padding holds spare bits:
            // the next character of the alphabet sets one of them.
            let digits = standard.trim_end_matches('=');
            let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let last = alphabet.iter().position(|c| *c == digits.as_bytes()[digits.len() - 1]).unwrap();
            let spare = format!(
                "{}{}{}",
                &digits[..digits.len() - 1],
                char::from(alphabet[last + 1]),
                &standard[digits.len()..]
            );
            prop_assert!(base64::decode_standard(&spare).is_err(), "{}", spare);
        }
        if standard.contains('+') || standard.contains('/') {
            prop_assert!(base64::decode_url_safe(&standard).is_err());
            prop_assert!(base64::decode_standard(&url_safe).is_err());
        }

        let text = hex::encode(&bytes);
        prop_assert_eq!(text.len(), 2 * bytes.len());
        prop_assert!(text.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
        prop_assert_eq!(hex::decode(&text).unwrap(), bytes.clone());
        prop_assert_eq!(hex::decode(&text.to_ascii_uppercase()).unwrap(), bytes.clone());
        if !text.is_empty() {
            prop_assert!(hex::decode(&text[1..]).is_err());
            let not_hex = format!("{}g", &text[..text.len() - 1]);
            prop_assert!(hex::decode(&not_hex).is_err());
        }
    }
}
