//! Property tests for the signature schemes and the parallel scan.
//!
//! secp256k1 signing is compared with k256 (another implementation of
//! RFC 6979 ECDSA), addresses with the hash functions directly, batch
//! verification with the single check, and the parallel scan with a
//! sequential one.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap or expect is a test failure"
)]

use std::sync::atomic::{AtomicUsize, Ordering};

use crypto::{bls12381, ed25519, parallel, secp256k1};
use proptest::prelude::*;

/// The order of the secp256k1 group, big endian.
const ORDER: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
    0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
];

/// `ORDER - value`, big endian.
fn order_minus(value: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let mut borrow = 0i16;
    for i in (0..32).rev() {
        let mut digit = i16::from(ORDER[i]) - i16::from(value[i]) - borrow;
        borrow = i16::from(digit < 0);
        if digit < 0 {
            digit += 256;
        }
        out[i] = u8::try_from(digit).unwrap();
    }
    out
}

fn message() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..200)
}

/// A secp256k1 secret key: any 32 bytes below the group order but zero.
fn secret_key() -> impl Strategy<Value = [u8; 32]> {
    prop_oneof![
        any::<[u8; 32]>(),
        (1u8..=255).prop_map(|low| {
            let mut key = [0u8; 32];
            key[31] = low;
            key
        }),
    ]
    .prop_filter("a scalar of the group", |key| {
        key.iter().any(|byte| *byte != 0) && key.as_slice() < ORDER.as_slice()
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// A secp256k1 signature is the RFC 6979 signature of SHA-256 of the
    /// message with a low `s`: the bytes k256 makes. The public key is
    /// k256's compressed key and the address is RIPEMD-160 of SHA-256 of
    /// it. The signature verifies under both verifiers, and not for
    /// another message, another key, or with `s` replaced by `n - s`.
    #[test]
    fn secp256k1_signs_as_rfc_6979_with_a_low_s(
        secret in secret_key(),
        other_secret in secret_key(),
        msg in message(),
        other_msg in message(),
    ) {
        use k256::ecdsa::signature::hazmat::PrehashSigner;
        let public = secp256k1::public_key_from_secret_key(&secret).unwrap();
        prop_assert_eq!(secp256k1::secret_key_from_bytes(&secret), Ok(secret));
        let reference_key = k256::ecdsa::SigningKey::from_slice(&secret).unwrap();
        let reference_public = reference_key.verifying_key().to_sec1_point(true);
        prop_assert_eq!(public.to_vec(), reference_public.as_bytes().to_vec());
        prop_assert_eq!(secp256k1::address(&public), hash::ripemd160(&hash::sha256(&public)));

        let signature = secp256k1::sign(&secret, &msg).unwrap();
        let reference: k256::ecdsa::Signature = reference_key.sign_prehash(&hash::sha256(&msg)).unwrap();
        let reference = reference.normalize_s();
        prop_assert_eq!(signature.to_vec(), reference.to_bytes().to_vec());
        // Low s: at most half the order, so `n - s` is larger.
        prop_assert!(signature[32..] <= order_minus(&signature[32..])[..]);
        prop_assert!(secp256k1::verify(&public, &msg, &signature));
        prop_assert!(secp256k1::verify_go(&public, &msg, &signature));

        let mut high = signature;
        high[32..].copy_from_slice(&order_minus(&signature[32..]));
        prop_assert!(!secp256k1::verify(&public, &msg, &high));
        prop_assert!(!secp256k1::verify_go(&public, &msg, &high));
        if other_msg != msg {
            prop_assert!(!secp256k1::verify(&public, &other_msg, &signature));
        }
        if other_secret != secret {
            let other_public = secp256k1::public_key_from_secret_key(&other_secret).unwrap();
            prop_assert!(!secp256k1::verify(&other_public, &msg, &signature));
        }
    }

    /// Only a scalar of the group is a secp256k1 secret key: zero and the
    /// values from the group order up are refused everywhere.
    #[test]
    fn secp256k1_refuses_keys_outside_the_group(
        above in any::<[u8; 16]>(),
        msg in message(),
    ) {
        let mut too_large = ORDER;
        // The order with its low half raised: still 32 bytes, not below n.
        for (byte, add) in too_large[16..].iter_mut().zip(above) {
            *byte = (*byte).max(add);
        }
        for key in [[0u8; 32], ORDER, too_large, [0xff; 32]] {
            prop_assert!(secp256k1::secret_key_from_bytes(&key).is_err());
            prop_assert!(secp256k1::public_key_from_secret_key(&key).is_err());
            prop_assert!(secp256k1::sign(&key, &msg).is_err());
        }
        let mut largest = ORDER;
        largest[31] -= 1;
        prop_assert!(secp256k1::sign(&largest, &msg).is_ok());
    }

    /// An Ed25519 private key is the seed followed by the public key. A
    /// signature is a function of key and message, verifies, and does not
    /// verify for another message, under another key, or with one bit
    /// changed. The address is the first 20 bytes of SHA-256 of the key.
    #[test]
    fn ed25519_signs_and_verifies(
        seed in any::<[u8; 32]>(),
        other_seed in any::<[u8; 32]>(),
        msg in message(),
        other_msg in message(),
        bit in 0usize..512,
    ) {
        let private = ed25519::private_key_from_seed(&seed);
        let public = ed25519::public_key_from_private_key(&private).unwrap();
        prop_assert_eq!(&private[..32], &seed[..]);
        prop_assert_eq!(&private[32..], &public[..]);
        prop_assert_eq!(&ed25519::address(&public)[..], &hash::sha256(&public)[..20]);
        prop_assert!(ed25519::validate_authority_key(&public).is_ok());

        let signature = ed25519::sign(&private, &msg).unwrap();
        prop_assert_eq!(ed25519::sign(&private, &msg).unwrap(), signature);
        prop_assert!(ed25519::verify(&public, &msg, &signature));
        if other_msg != msg {
            prop_assert!(!ed25519::verify(&public, &other_msg, &signature));
        }
        if other_seed != seed {
            let other = ed25519::private_key_from_seed(&other_seed);
            let other_public = ed25519::public_key_from_private_key(&other).unwrap();
            prop_assert!(!ed25519::verify(&other_public, &msg, &signature));
            // A private key with the public half of another key is
            // refused.
            let mut mixed = private;
            mixed[32..].copy_from_slice(&other_public);
            prop_assert!(ed25519::public_key_from_private_key(&mixed).is_err());
            prop_assert!(ed25519::sign(&mixed, &msg).is_err());
        }
        let mut changed = signature;
        changed[bit / 8] ^= 1 << (bit % 8);
        prop_assert!(!ed25519::verify(&public, &msg, &changed));
    }

    /// The batch check says yes exactly when every item verifies alone,
    /// wherever the bad items are.
    #[test]
    fn ed25519_batch_agrees_with_single_verification(
        items in proptest::collection::vec((1u8..=255, message(), 0u8..8), 0..12),
    ) {
        let built: Vec<([u8; 32], Vec<u8>, [u8; 64])> = items
            .iter()
            .map(|(seed, msg, kind)| {
                let private = ed25519::private_key_from_seed(&[*seed; 32]);
                let mut public = ed25519::public_key_from_private_key(&private).unwrap();
                let mut signature = ed25519::sign(&private, msg).unwrap();
                let mut msg = msg.clone();
                match kind {
                    0 => signature[5] ^= 0x10,
                    1 => msg.push(0),
                    2 => public = ed25519::public_key_from_private_key(&ed25519::private_key_from_seed(&[0; 32])).unwrap(),
                    _ => {}
                }
                (public, msg, signature)
            })
            .collect();
        let each = built.iter().all(|(public, msg, signature)| ed25519::verify(public, msg, signature));
        prop_assert_eq!(each, items.iter().all(|(_, _, kind)| *kind > 2));
        let batch = ed25519::verify_all(built.iter().map(|(public, msg, signature)| (public, msg.as_slice(), signature)));
        prop_assert_eq!(batch, each);
    }

    /// The parallel scan gives the index of the first failing item, as a
    /// sequential scan does, for any number of items; a batch check that
    /// passes only when all its items pass (or refuses for no reason)
    /// does not change the answer. Every item before the first failure is
    /// checked.
    #[test]
    fn the_parallel_scan_finds_the_first_failure(
        items in prop_oneof![
            proptest::collection::vec(prop_oneof![9 => Just(true), 1 => Just(false)], 0..40),
            proptest::collection::vec(prop_oneof![99 => Just(true), 1 => Just(false)], 0..400),
            (0usize..300).prop_map(|n| vec![true; n]),
        ],
        refuse_every in 1usize..5,
    ) {
        let expected = items.iter().position(|ok| !ok);
        let indexed: Vec<(usize, bool)> = items.iter().copied().enumerate().collect();
        let checked: Vec<AtomicUsize> = (0..items.len()).map(|_| AtomicUsize::new(0)).collect();
        let found = parallel::first_failure(&indexed, |(index, ok)| {
            checked[*index].fetch_add(1, Ordering::Relaxed);
            *ok
        });
        prop_assert_eq!(found, expected);
        let needed = expected.map_or(items.len(), |index| index + 1);
        prop_assert!(checked[..needed].iter().all(|count| count.load(Ordering::Relaxed) == 1));
        prop_assert!(checked.iter().all(|count| count.load(Ordering::Relaxed) <= 1));

        let batches = AtomicUsize::new(0);
        let found = parallel::first_failure_batched(
            &indexed,
            |(_, ok)| *ok,
            |part| {
                // Sometimes refuse a batch that is fine.
                let call = batches.fetch_add(1, Ordering::Relaxed);
                part.len() >= parallel::BATCH_MIN && !call.is_multiple_of(refuse_every) && part.iter().all(|(_, ok)| *ok)
            },
        );
        prop_assert_eq!(found, expected);
        let found = parallel::first_failure_batched(&indexed, |(_, ok)| *ok, |part| part.iter().all(|(_, ok)| *ok));
        prop_assert_eq!(found, expected);
    }
}

proptest! {
    // BLS operations take about a millisecond each.
    #![proptest_config(ProptestConfig::with_cases(12))]

    /// A BLS signature verifies for its key and message only. The
    /// aggregate of signatures of one message verifies under the keys of
    /// exactly its signers, in any order.
    #[test]
    fn bls_aggregates_verify_for_their_signers(
        seeds in proptest::collection::btree_set(1u8..=255, 1..5),
        msg in message(),
        other_msg in message(),
    ) {
        let secrets: Vec<[u8; 32]> = seeds.iter().map(|seed| bls12381::secret_key_from_ikm(&[*seed; 32]).unwrap()).collect();
        let publics: Vec<[u8; 48]> = secrets.iter().map(|secret| bls12381::public_key_from_secret_key(secret).unwrap()).collect();
        let signatures: Vec<[u8; 96]> = secrets.iter().map(|secret| bls12381::sign(secret, &msg).unwrap()).collect();
        for (index, (public, signature)) in publics.iter().zip(&signatures).enumerate() {
            prop_assert!(bls12381::verify(public, &msg, signature));
            if other_msg != msg {
                prop_assert!(!bls12381::verify(public, &other_msg, signature));
            }
            let next = &publics[(index + 1) % publics.len()];
            prop_assert_eq!(bls12381::verify(next, &msg, signature), next == public);
            prop_assert_eq!(bls12381::secret_key_from_bytes(&secrets[index]), Ok(secrets[index]));
        }
        let aggregate = bls12381::aggregate_signatures(&signatures).unwrap();
        prop_assert!(bls12381::fast_aggregate_verify(&publics, &msg, &aggregate));
        let mut reversed = publics.clone();
        reversed.reverse();
        prop_assert!(bls12381::fast_aggregate_verify(&reversed, &msg, &aggregate));
        // The aggregate key verifies the aggregate signature as one key.
        let key = bls12381::aggregate_public_keys(&publics).unwrap();
        prop_assert!(bls12381::verify(&key, &msg, &aggregate));
        prop_assert_eq!(bls12381::aggregate_public_keys(&reversed).unwrap(), key);

        if other_msg != msg {
            prop_assert!(!bls12381::fast_aggregate_verify(&publics, &other_msg, &aggregate));
        }
        if publics.len() > 1 {
            // Without one signer's key, or without one signature.
            prop_assert!(!bls12381::fast_aggregate_verify(&publics[1..], &msg, &aggregate));
            let fewer = bls12381::aggregate_signatures(&signatures[1..]).unwrap();
            prop_assert!(!bls12381::fast_aggregate_verify(&publics, &msg, &fewer));
        }
        prop_assert!(!bls12381::fast_aggregate_verify(&[], &msg, &aggregate));
    }
}
