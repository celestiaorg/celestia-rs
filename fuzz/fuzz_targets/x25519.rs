//! X25519 for the secret connection handshake: `crypto::x25519` against
//! x25519-dalek 2, the crate it replaced.
//!
//! Input: `[scalar (32 bytes), u (32 bytes), selector]`. The selector
//! swaps `u` for a low-order or non-canonical encoding (p + i), so those
//! are reached as often as random points; bit 255 of `u` is kept as given.
//!
//! Checked beyond "does not panic":
//! - `x25519`, `x25519_base` and `SecretKey::public_key` give x25519-dalek's
//!   bytes;
//! - `diffie_hellman` refuses exactly the inputs x25519-dalek calls
//!   non-contributory, and otherwise returns the same secret;
//! - both sides of a handshake with the scalar and a second key derived
//!   from it agree.
#![no_main]

use crypto::x25519::{self, SecretKey};
use libfuzzer_sys::fuzz_target;

const LOW_ORDER: [[u8; 32]; 2] = [
    [
        0xe0, 0xeb, 0x7a, 0x7c, 0x3b, 0x41, 0xb8, 0xae, 0x16, 0x56, 0xe3, 0xfa, 0xf1, 0x9f, 0xc4,
        0x6a, 0xda, 0x09, 0x8d, 0xeb, 0x9c, 0x32, 0xb1, 0xfd, 0x86, 0x62, 0x05, 0x16, 0x5f, 0x49,
        0xb8, 0x00,
    ],
    [
        0x5f, 0x9c, 0x95, 0xbc, 0xa3, 0x50, 0x8c, 0x24, 0xb1, 0xd0, 0xb1, 0x55, 0x9c, 0x83, 0xef,
        0x5b, 0x04, 0x44, 0x5c, 0xc4, 0x58, 0x1c, 0x8e, 0x86, 0xd8, 0x22, 0x4e, 0xdd, 0xd0, 0x9f,
        0x11, 0x57,
    ],
];

fuzz_target!(|data: &[u8]| {
    if data.len() < 65 {
        return;
    }
    let mut scalar = [0u8; 32];
    scalar.copy_from_slice(&data[..32]);
    let mut u = [0u8; 32];
    u.copy_from_slice(&data[32..64]);
    let high = u[31] & 0x80;
    match data[64] % 8 {
        // 0, 1 and the two points of order 8.
        0 => u = [0; 32],
        1 => {
            u = [0; 32];
            u[0] = 1;
        }
        2 => u = LOW_ORDER[0],
        3 => u = LOW_ORDER[1],
        // p + i for i < 19, else p - 1 (order 2).
        4 => {
            u = [0xff; 32];
            u[31] = 0x7f;
            let i = data[0] % 20;
            u[0] = if i < 19 { 0xed + i } else { 0xec };
        }
        _ => {}
    }
    u[31] = (u[31] & 0x7f) | high;

    let want = x25519_dalek::x25519(scalar, u);
    assert_eq!(x25519::x25519(&scalar, &u), want);

    let reference = x25519_dalek::StaticSecret::from(scalar);
    let shared = reference.diffie_hellman(&x25519_dalek::PublicKey::from(u));
    let secret = SecretKey::from_bytes(scalar);
    match secret.diffie_hellman(&u) {
        Ok(ours) => {
            assert!(shared.was_contributory());
            assert_eq!(ours.as_bytes(), shared.as_bytes());
        }
        Err(_) => {
            assert!(!shared.was_contributory());
            assert_eq!(want, [0u8; 32]);
        }
    }

    let public = secret.public_key();
    assert_eq!(public, x25519_dalek::PublicKey::from(&reference).to_bytes());
    assert_eq!(public, x25519::x25519_base(&scalar));

    let other = SecretKey::from_bytes(want);
    let ab = secret.diffie_hellman(&other.public_key());
    let ba = other.diffie_hellman(&public);
    match (ab, ba) {
        (Ok(ab), Ok(ba)) => assert_eq!(ab.as_bytes(), ba.as_bytes()),
        _ => panic!("prime-order public keys gave a zero secret"),
    }
});
