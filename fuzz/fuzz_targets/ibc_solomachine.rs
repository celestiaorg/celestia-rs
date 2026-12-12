//! The 06-solomachine light client: headers, misbehaviour and membership
//! proofs that a relayer sends for a solo machine client, checked against
//! the stored client state. The first byte picks the mode.
//!
//! - even: the rest is a [`RawCase`]: a client state, a client message
//!   `Any`, a membership proof with its path and value, and a substitute
//!   client state, all from the input.
//! - odd: the target makes a client with a real key (ed25519, secp256k1
//!   or a 2-of-3 multisig of them), signs a header, a membership proof and a misbehaviour for
//!   it, then changes one thing.
//!
//! Checked beyond "does not panic":
//! - a signed header, proof and misbehaviour of the generated client
//!   verify;
//! - a header or proof that verified does not verify again on the state it
//!   produced (the sequence is used one time), for single keys in both
//!   modes;
//! - an accepted proof moves the sequence by one and sets the timestamp
//!   of the proof;
//! - with one changed field (sequence, timestamp, diversifier, key, path,
//!   value, data, one signature bit) the generated message is refused;
//! - a recovered client takes the substitute's sequence and consensus
//!   state and is not frozen.
#![no_main]

use celestia_proto::Any;
use celestia_proto::cosmos::crypto::multisig::v1beta1::CompactBitArray;
use celestia_proto::cosmos::tx::signing::v1beta1::signature_descriptor::{Data, data};
use celestia_proto::ibc::core::commitment::v1::MerklePath;
use celestia_proto::ibc::lightclients::solomachine::v3 as sm;
use libfuzzer_sys::fuzz_target;
use prost::Message as _;
use x_ibc::lightclients::solomachine::{self as solo, ClientMessage};

const ED25519: &str = "/cosmos.crypto.ed25519.PubKey";
const SECP256K1: &str = "/cosmos.crypto.secp256k1.PubKey";
const MULTISIG: &str = "/cosmos.crypto.multisig.LegacyAminoPubKey";

#[derive(Clone, PartialEq, prost::Message)]
struct RawCase {
    #[prost(message, optional, tag = "1")]
    client_state: Option<sm::ClientState>,
    /// `MsgUpdateClient.client_message`.
    #[prost(message, optional, tag = "2")]
    client_message: Option<Any>,
    /// A `TimestampedSignatureData`.
    #[prost(bytes = "vec", tag = "3")]
    proof: Vec<u8>,
    #[prost(message, optional, tag = "4")]
    path: Option<MerklePath>,
    #[prost(bytes = "vec", tag = "5")]
    value: Vec<u8>,
    /// Non-membership when false.
    #[prost(bool, tag = "6")]
    membership: bool,
    #[prost(message, optional, tag = "7")]
    substitute: Option<sm::ClientState>,
}

/// The stored key is one key, not a multisig. (A multisig key with
/// threshold zero accepts every message in Go too, so the "one time"
/// checks do not hold for it.)
fn single_key(cs: &sm::ClientState) -> bool {
    cs.consensus_state
        .as_ref()
        .and_then(|c| c.public_key.as_ref())
        .is_some_and(|k| k.type_url == ED25519 || k.type_url == SECP256K1)
}

fn check_header_accepted(cs: &sm::ClientState, h: &sm::Header) {
    let (next, heights) = solo::update_state(cs, h);
    assert_eq!(next.sequence, cs.sequence.wrapping_add(1));
    assert_eq!(heights.len(), 1);
    assert_eq!(heights[0].revision_height, next.sequence);
    let cons = next.consensus_state.as_ref().expect("consensus state");
    assert_eq!(cons.timestamp, h.timestamp);
    assert_eq!(cons.public_key, h.new_public_key);
    // An update does not change the frozen flag. (The status check that
    // refuses a frozen client is in `client::update_client`, before
    // this code.)
    assert_eq!(next.is_frozen, cs.is_frozen);
    if single_key(cs) && single_key(&next) {
        let again = ClientMessage::Header(Box::new(h.clone().into()));
        assert!(
            solo::verify_client_message(&next, &again).is_err(),
            "a header verified two times"
        );
    }
}

fn check_proof_accepted(
    cs: &sm::ClientState,
    next: &sm::ClientState,
    proof: &[u8],
    path: &MerklePath,
    value: Option<&[u8]>,
) {
    assert_eq!(next.sequence, cs.sequence.wrapping_add(1));
    let ts = sm::TimestampedSignatureData::decode(proof).map_or(0, |t| t.timestamp);
    let (old, new) = (
        cs.consensus_state.as_ref().expect("consensus state"),
        next.consensus_state.as_ref().expect("consensus state"),
    );
    assert!(new.timestamp >= old.timestamp);
    if let Ok(t) = sm::TimestampedSignatureData::decode(proof) {
        assert_eq!(new.timestamp, t.timestamp);
    }
    let _ = ts;
    assert_eq!(new.public_key, old.public_key);
    if single_key(cs) {
        assert!(
            solo::verify_membership(next, proof, path, value).is_err(),
            "a proof verified two times"
        );
    }
}

fn raw_mode(data: &[u8]) {
    let Ok(case) = RawCase::decode(data) else {
        return;
    };
    let cs = case.client_state.unwrap_or_default();
    if let Some(c) = &cs.consensus_state {
        let _ = solo::validate_consensus_state(c);
    }
    if let Some(any) = &case.client_message
        && let Some(Ok(message)) = solo::unpack_client_message(any)
    {
        assert_eq!(
            solo::unpack_client_message(&message.to_any()),
            Some(Ok(message.clone()))
        );
        let basic = solo::validate_client_message(&message);
        let verified = solo::verify_client_message(&cs, &message);
        match &message {
            ClientMessage::Header(h) if basic.is_ok() && verified.is_ok() => {
                check_header_accepted(&cs, h);
            }
            ClientMessage::Misbehaviour(_) => {
                assert!(solo::update_state_on_misbehaviour(&cs).is_frozen);
            }
            ClientMessage::Header(_) => {}
        }
    }
    let path = case.path.unwrap_or_default();
    let value = case.membership.then_some(case.value.as_slice());
    if let Ok(next) = solo::verify_membership(&cs, &case.proof, &path, value) {
        check_proof_accepted(&cs, &next, &case.proof, &path, value);
    }
    let substitute = case.substitute.as_ref();
    if let Ok(recovered) =
        solo::check_substitute_and_update_state(&cs, substitute, "*solomachine.ClientState")
    {
        let sub = substitute.expect("substitute");
        assert_eq!(recovered.sequence, sub.sequence);
        assert_eq!(recovered.consensus_state, sub.consensus_state);
        assert!(!recovered.is_frozen);
    }
}

/// A key of the generated client.
#[derive(Clone, Copy)]
enum Key {
    Ed25519(crypto::ed25519::PrivateKeyBytes),
    Secp256k1(crypto::secp256k1::SecretKeyBytes),
    /// A 2-of-3 `LegacyAminoPubKey`: the kinds of its keys, and which of
    /// them sign (a bit mask).
    Multi(u8, u8),
}

impl Key {
    fn new(kind: u8, seed: u8, signers: u8) -> Self {
        if kind & 4 != 0 {
            return Self::Multi(
                kind >> 3,
                [0b011, 0b101, 0b110, 0b111][usize::from(signers % 4)],
            );
        }
        if kind & 1 == 0 {
            Self::Ed25519(crypto::ed25519::private_key_from_seed(&[seed; 32]))
        } else {
            Self::Secp256k1(crypto::secp256k1::secret_key_from_secret(&[seed, 0x5a]))
        }
    }

    /// Key `i` of the multisig key.
    fn part(kinds: u8, i: u8) -> Self {
        Self::new((kinds >> i) & 1, 10 + i, 0)
    }

    fn any(&self) -> Any {
        match self {
            Self::Multi(kinds, _) => Any {
                type_url: MULTISIG.into(),
                value: celestia_proto::cosmos::crypto::multisig::LegacyAminoPubKey {
                    threshold: 2,
                    public_keys: (0..3).map(|i| Self::part(*kinds, i).any()).collect(),
                }
                .encode_to_vec(),
            },
            Self::Ed25519(k) => Any {
                type_url: ED25519.into(),
                value: celestia_proto::cosmos::crypto::ed25519::PubKey {
                    key: crypto::ed25519::public_key_from_private_key(k)
                        .expect("public key")
                        .to_vec(),
                }
                .encode_to_vec(),
            },
            Self::Secp256k1(k) => Any {
                type_url: SECP256K1.into(),
                value: celestia_proto::cosmos::crypto::secp256k1::PubKey {
                    key: crypto::secp256k1::public_key_from_secret_key(k)
                        .expect("public key")
                        .to_vec(),
                }
                .encode_to_vec(),
            },
        }
    }

    /// A `SignatureDescriptor.Data` with one signature.
    fn sign(&self, sign_bytes: &sm::SignBytes) -> Vec<u8> {
        let bytes = sign_bytes.encode_to_vec();
        let signature = match self {
            Self::Multi(kinds, signers) => {
                let signatures = (0..3)
                    .filter(|i| (signers >> i) & 1 == 1)
                    .map(|i| {
                        Data::decode(Self::part(*kinds, i).sign(sign_bytes).as_slice())
                            .expect("signature data")
                    })
                    .collect();
                // Bit `i` of a Go CompactBitArray is the bit `7 - i` of
                // its first byte.
                let elems = (0..3).fold(0u8, |e, i| e | ((signers >> i) & 1) << (7 - i));
                return Data {
                    sum: Some(data::Sum::Multi(data::Multi {
                        bitarray: Some(CompactBitArray {
                            extra_bits_stored: 3,
                            elems: vec![elems],
                        }),
                        signatures,
                    })),
                }
                .encode_to_vec();
            }
            Self::Ed25519(k) => crypto::ed25519::sign(k, &bytes)
                .expect("signature")
                .to_vec(),
            Self::Secp256k1(k) => crypto::secp256k1::sign(k, &bytes)
                .expect("signature")
                .to_vec(),
        };
        Data {
            sum: Some(data::Sum::Single(data::Single { mode: 1, signature })),
        }
        .encode_to_vec()
    }
}

/// Flips one bit of the signature inside an encoded `Data`.
fn flip_signature(encoded: &mut Vec<u8>, pick: u8) {
    let mut d = Data::decode(encoded.as_slice()).expect("signature data");
    let single = match &mut d.sum {
        Some(data::Sum::Multi(m)) => m.signatures.first_mut().and_then(|d| d.sum.as_mut()),
        other => other.as_mut(),
    };
    if let Some(data::Sum::Single(s)) = single {
        let at = usize::from(pick) % s.signature.len();
        s.signature[at] ^= 1 << (pick % 8);
    }
    *encoded = d.encode_to_vec();
}

fn generated_mode(data: &[u8]) {
    let [kinds, mutation, pick, seq, ts, rest @ ..] = data else {
        return;
    };
    let (key, new_key) = (Key::new(*kinds, 1, *pick), Key::new((kinds >> 1) & 1, 2, 0));
    let text = |from: usize, fallback: &str| {
        rest.get(from..)
            .map(|r| String::from_utf8_lossy(&r[..r.len().min(12)]).into_owned())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| fallback.to_owned())
    };
    let diversifier = text(0, "solo");
    let mut cs = sm::ClientState {
        sequence: u64::from(*seq) + 1,
        is_frozen: false,
        consensus_state: Some(sm::ConsensusState {
            public_key: Some(key.any()),
            diversifier: diversifier.clone(),
            timestamp: u64::from(*ts) + 1,
        }),
    };
    solo::validate_consensus_state(cs.consensus_state.as_ref().expect("state"))
        .expect("valid consensus state");
    let later = u64::from(*ts) + 1 + u64::from(pick & 3);

    // A header that moves the client to the new key.
    let mut header = sm::Header {
        timestamp: later,
        signature: Vec::new(),
        new_public_key: Some(new_key.any()),
        new_diversifier: text(4, "next"),
    };
    header.signature = key.sign(&sm::SignBytes {
        sequence: cs.sequence,
        timestamp: header.timestamp,
        diversifier: diversifier.clone(),
        path: solo::SENTINEL_HEADER_PATH.as_bytes().to_vec(),
        data: sm::HeaderData {
            new_pub_key: header.new_public_key.clone(),
            new_diversifier: header.new_diversifier.clone(),
        }
        .encode_to_vec(),
    });
    let as_message = |h: &sm::Header| ClientMessage::Header(Box::new(h.clone().into()));
    solo::validate_client_message(&as_message(&header)).expect("valid header");
    solo::verify_client_message(&cs, &as_message(&header)).expect("signed header verifies");
    check_header_accepted(&cs, &header);

    // A membership proof.
    let mut path = MerklePath {
        key_path: vec!["ibc".into(), text(8, "clients/07-tendermint-0/clientState")],
    };
    let mut value = rest.get(..rest.len().min(40)).unwrap_or_default().to_vec();
    value.push(1);
    let mut proof = sm::TimestampedSignatureData {
        signature_data: key.sign(&sm::SignBytes {
            sequence: cs.sequence,
            timestamp: later,
            diversifier: diversifier.clone(),
            path: path.key_path[1].as_bytes().to_vec(),
            data: value.clone(),
        }),
        timestamp: later,
    };
    let next = solo::verify_membership(&cs, &proof.encode_to_vec(), &path, Some(&value))
        .expect("signed proof verifies");
    check_proof_accepted(&cs, &next, &proof.encode_to_vec(), &path, Some(&value));

    // Two signatures over different data at one sequence.
    let signed = |data: &[u8]| {
        let path = path.encode_to_vec();
        sm::SignatureAndData {
            signature: key.sign(&sm::SignBytes {
                sequence: cs.sequence,
                timestamp: later,
                diversifier: diversifier.clone(),
                path: path.clone(),
                data: data.to_vec(),
            }),
            path,
            data: data.to_vec(),
            timestamp: later,
        }
    };
    let mut misbehaviour = sm::Misbehaviour {
        sequence: cs.sequence,
        signature_one: Some(signed(b"one")),
        signature_two: Some(signed(b"two")),
    };
    let as_misbehaviour = |m: &sm::Misbehaviour| ClientMessage::Misbehaviour(Box::new(m.clone()));
    solo::validate_client_message(&as_misbehaviour(&misbehaviour)).expect("valid misbehaviour");
    solo::verify_client_message(&cs, &as_misbehaviour(&misbehaviour))
        .expect("signed misbehaviour verifies");

    // One change; the changed message must be refused.
    let cons = cs.consensus_state.as_mut().expect("state");
    let refused = match mutation % 16 {
        0 => {
            header.timestamp += 1;
            solo::verify_client_message(&cs, &as_message(&header)).is_err()
        }
        1 => {
            header.new_diversifier.push('x');
            solo::verify_client_message(&cs, &as_message(&header)).is_err()
        }
        2 => {
            header.new_public_key = Some(key.any());
            solo::verify_client_message(&cs, &as_message(&header)).is_err()
        }
        3 => {
            flip_signature(&mut header.signature, *pick);
            solo::verify_client_message(&cs, &as_message(&header)).is_err()
        }
        4 => {
            cs.sequence += 1;
            solo::verify_client_message(&cs, &as_message(&header)).is_err()
                && solo::verify_membership(&cs, &proof.encode_to_vec(), &path, Some(&value))
                    .is_err()
        }
        5 => {
            cons.diversifier.push('x');
            solo::verify_client_message(&cs, &as_message(&header)).is_err()
                && solo::verify_membership(&cs, &proof.encode_to_vec(), &path, Some(&value))
                    .is_err()
                && solo::verify_client_message(&cs, &as_misbehaviour(&misbehaviour)).is_err()
        }
        6 => {
            cons.public_key = Some(new_key.any());
            solo::verify_client_message(&cs, &as_message(&header)).is_err()
                && solo::verify_membership(&cs, &proof.encode_to_vec(), &path, Some(&value))
                    .is_err()
                && solo::verify_client_message(&cs, &as_misbehaviour(&misbehaviour)).is_err()
        }
        7 => {
            let at = usize::from(*pick) % value.len();
            value[at] ^= 1 << (pick % 8);
            solo::verify_membership(&cs, &proof.encode_to_vec(), &path, Some(&value)).is_err()
        }
        8 => {
            path.key_path[1].push('x');
            solo::verify_membership(&cs, &proof.encode_to_vec(), &path, Some(&value)).is_err()
        }
        9 => {
            proof.timestamp += 1;
            solo::verify_membership(&cs, &proof.encode_to_vec(), &path, Some(&value)).is_err()
        }
        10 => {
            flip_signature(&mut proof.signature_data, *pick);
            solo::verify_membership(&cs, &proof.encode_to_vec(), &path, Some(&value)).is_err()
        }
        // The value was signed, so the proof shows no absence.
        11 => solo::verify_membership(&cs, &proof.encode_to_vec(), &path, None).is_err(),
        12 => {
            path.key_path.push("more".into());
            solo::verify_membership(&cs, &proof.encode_to_vec(), &path, Some(&value)).is_err()
        }
        13 => {
            misbehaviour.sequence += 1;
            solo::verify_client_message(&cs, &as_misbehaviour(&misbehaviour)).is_err()
        }
        14 => {
            let two = misbehaviour.signature_two.as_mut().expect("signature");
            two.data.push(*pick);
            solo::verify_client_message(&cs, &as_misbehaviour(&misbehaviour)).is_err()
        }
        _ => {
            let one = misbehaviour.signature_one.as_mut().expect("signature");
            flip_signature(&mut one.signature, *pick);
            solo::verify_client_message(&cs, &as_misbehaviour(&misbehaviour)).is_err()
        }
    };
    assert!(
        refused,
        "accepted a changed message (change {})",
        mutation % 16
    );
}

fuzz_target!(|data: &[u8]| {
    let Some((mode, rest)) = data.split_first() else {
        return;
    };
    if mode & 1 == 0 {
        raw_mode(rest);
    } else {
        generated_mode(rest);
    }
});
