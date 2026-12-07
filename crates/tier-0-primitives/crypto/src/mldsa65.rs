//! `CometBFT` ML-DSA-65 (FIPS 204) consensus signature helpers.
//!
//! These match `crypto/mldsa65` in `CometBFT` v0.40 / v0.38.26: keys and
//! signatures use the FIPS 204 packed encodings, signatures are "pure"
//! ML-DSA over an empty context string, and the address is
//! `SHA256(pubkey)[:20]`.

use hash::sha256;
use ml_dsa::{EncodedSignature, EncodedVerifyingKey, MlDsa65, Signature, SigningKey, VerifyingKey};

/// Size in bytes of an ML-DSA-65 key-generation seed (`xi`).
pub const SEED_LENGTH: usize = 32;

/// Size in bytes of an ML-DSA-65 public key.
pub const PUBLIC_KEY_LENGTH: usize = 1952;

/// Size in bytes of an ML-DSA-65 signature.
pub const SIGNATURE_LENGTH: usize = 3309;

/// Size in bytes of a `CometBFT` public-key address.
pub const ADDRESS_LENGTH: usize = 20;

/// Largest context string FIPS 204 allows.
pub const MAX_CONTEXT_LENGTH: usize = 255;

/// A 32-byte ML-DSA-65 key-generation seed.
pub type SeedBytes = [u8; SEED_LENGTH];

/// A 1,952-byte ML-DSA-65 public key.
pub type PublicKeyBytes = [u8; PUBLIC_KEY_LENGTH];

/// A 3,309-byte ML-DSA-65 signature.
pub type SignatureBytes = [u8; SIGNATURE_LENGTH];

/// A 20-byte `CometBFT` public-key address.
pub type AddressBytes = [u8; ADDRESS_LENGTH];

/// Errors returned by ML-DSA-65 helpers.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Signing failed (it does not for an empty context in practice).
    #[error("ML-DSA-65 signing failed")]
    Sign,
}

fn verifying_key(public_key: &PublicKeyBytes) -> VerifyingKey<MlDsa65> {
    VerifyingKey::decode(&EncodedVerifyingKey::<MlDsa65>::from(*public_key))
}

/// An ML-DSA-65 public key that expands its matrix once, on first use, and
/// reuses it for later verifications (as `CometBFT` keeps the parsed key).
/// Expanding the key costs about twice a verification. Equality, hashing
/// and `Debug` use the encoded bytes only.
#[derive(Clone)]
pub struct PublicKey {
    bytes: PublicKeyBytes,
    parsed: std::sync::OnceLock<Box<VerifyingKey<MlDsa65>>>,
}

impl PublicKey {
    /// Wraps an encoded key. Every 1,952-byte string is a valid key.
    #[must_use]
    pub const fn new(bytes: PublicKeyBytes) -> Self {
        Self {
            bytes,
            parsed: std::sync::OnceLock::new(),
        }
    }

    /// The encoded key.
    #[must_use]
    pub const fn as_bytes(&self) -> &PublicKeyBytes {
        &self.bytes
    }

    /// [`verify`] with this key.
    #[must_use]
    pub fn verify(&self, msg: &[u8], signature: &SignatureBytes) -> bool {
        self.verify_with_context(msg, &[], signature)
    }

    /// [`verify_with_context`] with this key.
    #[must_use]
    pub fn verify_with_context(&self, msg: &[u8], ctx: &[u8], signature: &SignatureBytes) -> bool {
        let vk = self
            .parsed
            .get_or_init(|| Box::new(verifying_key(&self.bytes)));
        verify_parsed(vk, msg, ctx, signature)
    }
}

impl PartialEq for PublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl Eq for PublicKey {}

impl core::hash::Hash for PublicKey {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.bytes.hash(state);
    }
}

impl core::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("PublicKey").field(&self.bytes).finish()
    }
}

/// Verify `signature` over `msg` with an empty context, as `CometBFT`'s
/// `PubKey.VerifySignature` does.
#[must_use]
pub fn verify(public_key: &PublicKeyBytes, msg: &[u8], signature: &SignatureBytes) -> bool {
    verify_with_context(public_key, msg, &[], signature)
}

/// FIPS 204 `ML-DSA.Verify` with an explicit context string. Returns
/// `false` for a context longer than 255 bytes or a malformed signature.
#[must_use]
pub fn verify_with_context(
    public_key: &PublicKeyBytes,
    msg: &[u8],
    ctx: &[u8],
    signature: &SignatureBytes,
) -> bool {
    verify_parsed(&verifying_key(public_key), msg, ctx, signature)
}

fn verify_parsed(
    vk: &VerifyingKey<MlDsa65>,
    msg: &[u8],
    ctx: &[u8],
    signature: &SignatureBytes,
) -> bool {
    if ctx.len() > MAX_CONTEXT_LENGTH {
        return false;
    }
    let Some(sig) = Signature::<MlDsa65>::decode(&EncodedSignature::<MlDsa65>::from(*signature))
    else {
        return false;
    };
    vk.verify_with_context(msg, ctx, &sig)
}

/// The public key derived from a key-generation seed (`NewKeyFromSeed`).
#[must_use]
pub fn public_key_from_seed(seed: &SeedBytes) -> PublicKeyBytes {
    let sk = SigningKey::<MlDsa65>::from_seed(&(*seed).into());
    sk.expanded_key().verifying_key().encode().into()
}

/// Deterministic signature over `msg` with an empty context, as
/// `CometBFT`'s `PrivKey.Sign` makes it.
pub fn sign(seed: &SeedBytes, msg: &[u8]) -> Result<SignatureBytes, Error> {
    let sk = SigningKey::<MlDsa65>::from_seed(&(*seed).into());
    let sig = sk
        .expanded_key()
        .sign_deterministic(msg, &[])
        .map_err(|_| Error::Sign)?;
    Ok(sig.encode().into())
}

/// `PubKey.Address()`: `SHA256(pubkey)[:20]`.
#[must_use]
pub fn address(public_key: &PublicKeyBytes) -> AddressBytes {
    let digest = sha256(public_key);
    let mut out = [0u8; ADDRESS_LENGTH];
    out.copy_from_slice(&digest[..ADDRESS_LENGTH]);
    out
}
