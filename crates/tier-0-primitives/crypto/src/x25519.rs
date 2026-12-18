//! X25519 Diffie-Hellman (RFC 7748) for the `CometBFT` secret connection.
//!
//! celestia-core computes the handshake secret with Go's
//! `golang.org/x/crypto/curve25519.X25519`: the scalar is clamped, the
//! most significant bit of `u` is ignored, `u` values at or above
//! `p = 2^255 - 19` are reduced, and an all-zero result is refused
//! ("bad input point: low order point"). This module gives the same
//! answers on curve25519-dalek 5's constant-time Montgomery ladder, the
//! one `ed25519` already uses.
//!
//! Evidence of equivalence: RFC 7748 and Wycheproof vectors, vectors from
//! Go's X25519 (`conformance/fixtures/crypto/x25519.json`), property tests
//! against x25519-dalek 2 (`tests/x25519_reference.rs`), a libFuzzer
//! target (`fuzz/fuzz_targets/x25519.rs`) and the `c_x25519` differential
//! op against the Go oracle (`crates/fuzz-diff`).

use curve25519_dalek::montgomery::MontgomeryPoint;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Length in bytes of a scalar, a public key and a shared secret.
pub const KEY_BYTES: usize = 32;

/// The peer's public key is a low-order point: the shared secret is all
/// zeros (Go: `bad input point: low order point`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowOrderPoint;

impl core::fmt::Display for LowOrderPoint {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("bad input point: low order point")
    }
}

impl std::error::Error for LowOrderPoint {}

/// `X25519(scalar, u)` (RFC 7748 section 5): the u-coordinate of
/// `clamp(scalar) * u`. Every input is accepted; a low-order `u` gives
/// all zeros.
#[must_use]
pub fn x25519(scalar: &[u8; KEY_BYTES], u: &[u8; KEY_BYTES]) -> [u8; KEY_BYTES] {
    // `MontgomeryPoint` arithmetic loads `u` with `FieldElement::from_bytes`,
    // which drops bit 255 and reduces modulo p, as RFC 7748 requires.
    MontgomeryPoint(*u).mul_clamped(*scalar).to_bytes()
}

/// `X25519(scalar, 9)`: the public key of `scalar`.
#[must_use]
pub fn x25519_base(scalar: &[u8; KEY_BYTES]) -> [u8; KEY_BYTES] {
    MontgomeryPoint::mul_base_clamped(*scalar).to_bytes()
}

/// Go's `curve25519.X25519(scalar, point)`: [`x25519`], refusing an
/// all-zero result.
pub fn x25519_checked(
    scalar: &[u8; KEY_BYTES],
    u: &[u8; KEY_BYTES],
) -> Result<SharedSecret, LowOrderPoint> {
    let shared = SharedSecret(x25519(scalar, u));
    if shared.is_zero() {
        return Err(LowOrderPoint);
    }
    Ok(shared)
}

/// An X25519 private key, wiped from memory on drop.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SecretKey([u8; KEY_BYTES]);

impl SecretKey {
    /// Wrap 32 random bytes. Clamping happens at each multiplication, so
    /// every byte string is a valid key.
    #[must_use]
    pub fn from_bytes(bytes: [u8; KEY_BYTES]) -> Self {
        Self(bytes)
    }

    /// The public key, `X25519(self, 9)`.
    #[must_use]
    pub fn public_key(&self) -> [u8; KEY_BYTES] {
        x25519_base(&self.0)
    }

    /// The shared secret with `peer`, refused when it is all zeros (a
    /// low-order `peer`), as celestia-core refuses it.
    pub fn diffie_hellman(&self, peer: &[u8; KEY_BYTES]) -> Result<SharedSecret, LowOrderPoint> {
        x25519_checked(&self.0, peer)
    }
}

impl core::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SecretKey(..)")
    }
}

/// An X25519 shared secret, wiped from memory on drop.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct SharedSecret([u8; KEY_BYTES]);

impl SharedSecret {
    /// The secret's bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; KEY_BYTES] {
        &self.0
    }

    /// Whether every byte is zero, read in constant time: every byte is
    /// folded in, whatever the earlier ones were.
    fn is_zero(&self) -> bool {
        let acc = self.0.iter().fold(0u8, |acc, b| acc | b);
        core::hint::black_box(acc) == 0
    }
}

impl core::fmt::Debug for SharedSecret {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SharedSecret(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A low-order peer key (u = 0, u = 1) gives Go's refusal, not a zero secret.
    #[test]
    fn low_order_point_is_refused() {
        let secret = SecretKey::from_bytes([7; KEY_BYTES]);
        assert_eq!(
            secret.diffie_hellman(&[0; KEY_BYTES]).unwrap_err(),
            LowOrderPoint
        );
        let mut one = [0; KEY_BYTES];
        one[0] = 1;
        assert_eq!(secret.diffie_hellman(&one).unwrap_err(), LowOrderPoint);
    }

    // Two keys derive the same shared secret from each other's public key.
    #[test]
    fn both_sides_agree() {
        let a = SecretKey::from_bytes([1; KEY_BYTES]);
        let b = SecretKey::from_bytes([2; KEY_BYTES]);
        let ab = a.diffie_hellman(&b.public_key()).unwrap();
        let ba = b.diffie_hellman(&a.public_key()).unwrap();
        assert_eq!(ab.as_bytes(), ba.as_bytes());
    }
}
