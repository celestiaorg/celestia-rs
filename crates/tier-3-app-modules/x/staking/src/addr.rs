//! Bech32 address codecs (`address.Bech32Codec`) and consensus public keys.

use celestia_proto::Any;
use celestia_proto::celestia_core_proto::tendermint::crypto::{PublicKey, public_key};
use celestia_proto::cosmos::crypto::{ed25519, secp256k1};
use prost::{Message, Name};
use sdk::Result;
use sdk::error::sdk as errs;

/// Validator operator address prefix.
pub const VALOPER_PREFIX: &str = "celestiavaloper";
/// Validator consensus address prefix.
pub const VALCONS_PREFIX: &str = "celestiavalcons";

fn encode(prefix: &str, addr: &[u8]) -> Result<String> {
    encoding::bech32::encode(prefix, addr).map_err(|e| errs::invalid_address(e.to_string()))
}

fn decode(prefix: &str, s: &str) -> Result<Vec<u8>> {
    // Go's codec returns these as plain errors, which every caller wraps
    // (`ErrInvalidAddress.Wrapf("invalid ... address: %s", err)`): the
    // log is Go's text alone (the code stays `ErrInvalidAddress`).
    if s.trim().is_empty() {
        return Err(sdk::SdkError::new(
            "sdk",
            7,
            "empty address string is not allowed",
        ));
    }
    let (hrp, bytes) =
        encoding::bech32::decode_and_convert(s).map_err(|e| sdk::SdkError::new("sdk", 7, e))?;
    if hrp != prefix {
        return Err(errs::logic(format!(
            "hrp does not match bech32 prefix: expected '{prefix}' got '{hrp}'"
        )));
    }
    if bytes.is_empty() {
        return Err(errs::unknown_address("addresses cannot be empty"));
    }
    if bytes.len() > 255 {
        return Err(errs::unknown_address(format!(
            "address max length is 255, got {}",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Validator operator address to bech32.
pub fn val_to_string(addr: &[u8]) -> Result<String> {
    encode(VALOPER_PREFIX, addr)
}

/// Bech32 validator operator address to bytes.
pub fn val_from_string(s: &str) -> Result<Vec<u8>> {
    crate::memo::operator(s, |s| decode(VALOPER_PREFIX, s))
}

/// Account address to bech32.
pub fn acc_to_string(addr: &[u8]) -> Result<String> {
    x_auth::bech32(addr)
}

/// Bech32 account address to bytes.
pub fn acc_from_string(s: &str) -> Result<Vec<u8>> {
    decode(x_auth::BECH32_PREFIX, s)
}

/// Consensus address to bech32.
pub fn cons_to_string(addr: &[u8]) -> Result<String> {
    encode(VALCONS_PREFIX, addr)
}

/// Bech32 consensus address to bytes.
pub fn cons_from_string(s: &str) -> Result<Vec<u8>> {
    decode(VALCONS_PREFIX, s)
}

/// A consensus public key (`cryptotypes.PubKey`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PubKey {
    /// `cosmos.crypto.ed25519.PubKey`.
    Ed25519(Vec<u8>),
    /// `cosmos.crypto.secp256k1.PubKey`.
    Secp256k1(Vec<u8>),
}

impl PubKey {
    /// Unpacks an `Any`.
    pub fn from_any(any: &Any) -> Result<Self> {
        if any.type_url == ed25519::PubKey::type_url() {
            let pk = ed25519::PubKey::decode(any.value.as_slice())
                .map_err(|e| errs::unpack_any(e.to_string()))?;
            Ok(Self::Ed25519(pk.key))
        } else if any.type_url == secp256k1::PubKey::type_url() {
            let pk = secp256k1::PubKey::decode(any.value.as_slice())
                .map_err(|e| errs::unpack_any(e.to_string()))?;
            Ok(Self::Secp256k1(pk.key))
        } else {
            Err(errs::invalid_type(format!(
                "expecting cryptotypes.PubKey, got {}",
                any.type_url
            )))
        }
    }

    /// `pk.Address()`.
    pub fn address(&self) -> Result<Vec<u8>> {
        match self {
            Self::Ed25519(k) => {
                if k.len() != 32 {
                    return Err(sdk::error::go_panic("pubkey is incorrect size"));
                }
                Ok(hash::sha256(k)[..20].to_vec())
            }
            Self::Secp256k1(k) => {
                if k.len() != 33 {
                    return Err(sdk::error::go_panic("length of pubkey is incorrect"));
                }
                Ok(hash::ripemd160(&hash::sha256(k)).to_vec())
            }
        }
    }

    /// `codectypes.NewAnyWithValue(pk)`: the key re-marshaled canonically
    /// (a duplicated or unknown field of the tx's `Any` is not kept).
    #[must_use]
    pub fn to_any(&self) -> Any {
        match self {
            Self::Ed25519(k) => Any::pack(&ed25519::PubKey { key: k.clone() }),
            Self::Secp256k1(k) => Any::pack(&secp256k1::PubKey { key: k.clone() }),
        }
    }

    /// `pk.Type()`.
    #[must_use]
    pub fn type_str(&self) -> &'static str {
        match self {
            Self::Ed25519(_) => "ed25519",
            Self::Secp256k1(_) => "secp256k1",
        }
    }

    /// `cryptocodec.ToCmtProtoPublicKey`.
    #[must_use]
    pub fn to_cmt(&self) -> PublicKey {
        PublicKey {
            sum: Some(match self {
                Self::Ed25519(k) => public_key::Sum::Ed25519(k.clone()),
                Self::Secp256k1(k) => public_key::Sum::Secp256k1(k.clone()),
            }),
        }
    }
}

/// The consensus key of a `MsgCreateValidator`: `msg.Pubkey.GetCachedValue()`
/// is any `cryptotypes.PubKey` the fork registers (ed25519, secp256k1,
/// secp256r1, `LegacyAminoPubKey`), and Go reads its `Address()` and
/// `Type()` before rejecting a type the consensus params do not list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateValidatorKey {
    /// The key, when a validator can hold it (ed25519, secp256k1).
    pub pubkey: Option<PubKey>,
    /// `pk.Type()`.
    pub type_str: &'static str,
    /// `sdk.GetConsAddress(pk)`.
    pub address: Vec<u8>,
}

const SECP256R1_URL: &str = "/cosmos.crypto.secp256r1.PubKey";
const MULTISIG_URL: &str = "/cosmos.crypto.multisig.LegacyAminoPubKey";

impl CreateValidatorKey {
    /// Unpacks the `Any` and computes `Address()` (Go panics where it does).
    pub fn from_any(any: &Any) -> Result<Self> {
        match any.type_url.as_str() {
            SECP256R1_URL => {
                let key = key_bytes(any)?;
                // address.Hash("cosmos.crypto.secp256r1.PubKey", key)
                let mut buf = hash::sha256(b"cosmos.crypto.secp256r1.PubKey").to_vec();
                buf.extend_from_slice(&key);
                Ok(Self {
                    pubkey: None,
                    type_str: "secp256r1",
                    address: hash::sha256(&buf).to_vec(),
                })
            }
            MULTISIG_URL => Ok(Self {
                pubkey: None,
                type_str: "PubKeyMultisigThreshold",
                // cmtcrypto.AddressHash(AminoCdc.MustMarshal(m))
                address: hash::sha256(&amino_bytes(any)?)[..20].to_vec(),
            }),
            _ => {
                let pk = PubKey::from_any(any)?;
                Ok(Self {
                    type_str: pk.type_str(),
                    address: pk.address()?,
                    pubkey: Some(pk),
                })
            }
        }
    }
}

fn key_bytes(any: &Any) -> Result<Vec<u8>> {
    Ok(ed25519::PubKey::decode(any.value.as_slice())
        .map_err(|e| errs::unpack_any(e.to_string()))?
        .key)
}

/// Amino binary-bare encoding of a multisig key and its sub-keys
/// (`multisig.AminoCdc`); secp256r1 has no amino registration.
fn amino_bytes(any: &Any) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut key = |prefix: [u8; 4]| -> Result<()> {
        let k = key_bytes(any)?;
        out.extend_from_slice(&prefix);
        put_uvarint(&mut out, k.len() as u64);
        out.extend_from_slice(&k);
        Ok(())
    };
    match any.type_url.as_str() {
        t if t == secp256k1::PubKey::type_url() => key([0xeb, 0x5a, 0xe9, 0x87])?,
        t if t == ed25519::PubKey::type_url() => key([0x16, 0x24, 0xde, 0x64])?,
        MULTISIG_URL => {
            let m = celestia_proto::cosmos::crypto::multisig::LegacyAminoPubKey::decode(
                any.value.as_slice(),
            )
            .map_err(|e| errs::unpack_any(e.to_string()))?;
            out.extend_from_slice(&[0x22, 0xc1, 0xf7, 0xe2]);
            if m.threshold != 0 {
                out.push(0x08);
                put_uvarint(&mut out, u64::from(m.threshold));
            }
            for sub in &m.public_keys {
                let bz = amino_bytes(sub)?;
                out.push(0x12);
                put_uvarint(&mut out, bz.len() as u64);
                out.extend_from_slice(&bz);
            }
        }
        SECP256R1_URL => {
            return Err(sdk::error::go_panic(
                "amino: no concrete type registered for *secp256r1.PubKey",
            ));
        }
        other => {
            return Err(errs::invalid_type(format!(
                "expecting cryptotypes.PubKey, got {other}"
            )));
        }
    }
    Ok(out)
}

fn put_uvarint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(u8::try_from(v & 0x7f).unwrap_or(0) | 0x80);
        v >>= 7;
    }
    out.push(u8::try_from(v).unwrap_or(0));
}

#[cfg(test)]
mod tests {
    use super::*;
    use celestia_proto::cosmos::crypto::multisig::LegacyAminoPubKey;

    fn any(type_url: &str, key: &[u8]) -> Any {
        Any {
            type_url: type_url.into(),
            value: ed25519::PubKey { key: key.to_vec() }.encode_to_vec(),
        }
    }

    /// `MsgCreateValidator` unpacks every `cryptotypes.PubKey` the fork
    /// registers. Go reaches the consensus-address lookup and the
    /// pub-key-type check (`ErrValidatorPubKeyTypeNotSupported`) for
    /// secp256r1 and multisig keys, so their `Type()` and `Address()` must
    /// match Go's.
    #[test]
    fn create_validator_key_covers_every_registered_pubkey() {
        let ed = [7u8; 32];
        let k1 = hex("0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798");
        let r1 = hex("036b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296");

        let key = CreateValidatorKey::from_any(&any("/cosmos.crypto.ed25519.PubKey", &ed)).unwrap();
        assert_eq!(key.type_str, "ed25519");
        assert_eq!(key.address, hash::sha256(&ed)[..20].to_vec());
        assert_eq!(key.pubkey, Some(PubKey::Ed25519(ed.to_vec())));

        let key =
            CreateValidatorKey::from_any(&any("/cosmos.crypto.secp256r1.PubKey", &r1)).unwrap();
        assert_eq!(key.type_str, "secp256r1");
        let mut buf = hash::sha256(b"cosmos.crypto.secp256r1.PubKey").to_vec();
        buf.extend_from_slice(&r1);
        assert_eq!(key.address, hash::sha256(&buf).to_vec());
        assert_eq!(key.pubkey, None);

        // AminoCdc: prefix 22c1f7e2, threshold, then each amino-encoded key.
        let multi = |keys: Vec<Any>| Any {
            type_url: "/cosmos.crypto.multisig.LegacyAminoPubKey".into(),
            value: LegacyAminoPubKey {
                threshold: 1,
                public_keys: keys,
            }
            .encode_to_vec(),
        };
        let key = CreateValidatorKey::from_any(&multi(vec![
            any("/cosmos.crypto.secp256k1.PubKey", &k1),
            any("/cosmos.crypto.ed25519.PubKey", &ed),
        ]))
        .unwrap();
        assert_eq!(key.type_str, "PubKeyMultisigThreshold");
        let mut amino = vec![
            0x22, 0xc1, 0xf7, 0xe2, 0x08, 0x01, 0x12, 38, 0xeb, 0x5a, 0xe9, 0x87, 33,
        ];
        amino.extend_from_slice(&k1);
        amino.extend_from_slice(&[0x12, 37, 0x16, 0x24, 0xde, 0x64, 32]);
        amino.extend_from_slice(&ed);
        assert_eq!(key.address, hash::sha256(&amino)[..20].to_vec());

        // A secp256r1 sub-key has no amino registration: Go's Address panics.
        let err =
            CreateValidatorKey::from_any(&multi(vec![any("/cosmos.crypto.secp256r1.PubKey", &r1)]))
                .unwrap_err();
        assert_eq!((err.codespace, err.code), ("undefined", 111_222));

        let err =
            CreateValidatorKey::from_any(&any("/cosmos.bank.v1beta1.MsgSend", &ed)).unwrap_err();
        assert_eq!((err.codespace, err.code), ("sdk", 29));
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
