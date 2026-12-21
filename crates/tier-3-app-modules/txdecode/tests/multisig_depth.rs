//! cosmos-sdk `MaxMultisigDepth` (celestiaorg/cosmos-sdk #335, released
//! from app version 12): the tx decoders reject a signer whose multisig
//! mode info nests deeper than four levels. Earlier versions decode it.

use celestia_proto::cosmos::crypto::multisig::v1beta1::{CompactBitArray, MultiSignature};
use celestia_proto::cosmos::tx::v1beta1::{
    AuthInfo, ModeInfo, SignerInfo, TxBody, TxRaw, mode_info,
};
use prost::Message as _;

const MAX_MULTISIG_DEPTH: usize = 4;

/// A mode info and signature for a multisig of one single signer, nested
/// in `depth` multisigs (0 is a single signer).
fn nested(depth: usize) -> (ModeInfo, Vec<u8>) {
    let mut mode = ModeInfo {
        sum: Some(mode_info::Sum::Single(mode_info::Single { mode: 1 })),
    };
    let mut signature = vec![7; 64];
    for _ in 0..depth {
        mode = ModeInfo {
            sum: Some(mode_info::Sum::Multi(mode_info::Multi {
                bitarray: Some(CompactBitArray {
                    extra_bits_stored: 1,
                    elems: vec![0x80],
                }),
                mode_infos: vec![mode],
            })),
        };
        signature = MultiSignature {
            signatures: vec![signature],
        }
        .encode_to_vec();
    }
    (mode, signature)
}

fn tx_with_multisig_depth(depth: usize) -> Vec<u8> {
    let (mode_info, signature) = nested(depth);
    let auth_info = AuthInfo {
        signer_infos: vec![SignerInfo {
            public_key: None,
            mode_info: Some(mode_info),
            sequence: 0,
        }],
        ..AuthInfo::default()
    };
    TxRaw {
        body_bytes: TxBody::default().encode_to_vec(),
        auth_info_bytes: auth_info.encode_to_vec(),
        signatures: vec![signature],
    }
    .encode_to_vec()
}

/// A multisig at MaxMultisigDepth decodes at every app version.
#[test]
fn multisig_at_max_depth_decodes_at_every_version() {
    let raw = tx_with_multisig_depth(MAX_MULTISIG_DEPTH);
    for version in [10, 11, 12] {
        let result = txdecode::decode_for(version, &raw);
        assert!(result.is_ok(), "version {version}: {result:?}");
    }
}

/// Before app version 12, a multisig past MaxMultisigDepth decodes.
#[test]
fn multisig_past_max_depth_decodes_before_version_12() {
    let raw = tx_with_multisig_depth(MAX_MULTISIG_DEPTH + 1);
    for version in [10, 11] {
        let result = txdecode::decode_for(version, &raw);
        assert!(result.is_ok(), "version {version}: {result:?}");
    }
}

/// From app version 12, a multisig past MaxMultisigDepth fails with ErrTxDecode.
#[test]
fn multisig_past_max_depth_fails_to_decode_from_version_12() {
    let raw = tx_with_multisig_depth(MAX_MULTISIG_DEPTH + 1);
    let err = txdecode::decode_for(12, &raw).unwrap_err();
    assert_eq!((err.codespace, err.code), ("sdk", 2));
    assert_eq!(err.log, "multisig nesting depth exceeds 4: tx parse error");
}

/// From app version 12, a very deep multisig fails to decode.
#[test]
fn very_deep_multisig_fails_to_decode_from_version_12() {
    // The strict decoder's canonical check (100 nested messages) fails first.
    let raw = tx_with_multisig_depth(1_000);
    let err = txdecode::decode_for(12, &raw).unwrap_err();
    assert_eq!((err.codespace, err.code), ("sdk", 2));
}

/// The default decoder also applies MaxMultisigDepth from app version 12 only.
#[test]
fn default_decoder_also_bounds_multisig_depth_from_version_12() {
    let raw = tx_with_multisig_depth(MAX_MULTISIG_DEPTH + 1);
    let previous = sdk::version::app_version();
    sdk::version::set_app_version(12);
    let result = txdecode::default_tx_decode(&raw);
    sdk::version::set_app_version(11);
    let historical = txdecode::default_tx_decode(&raw);
    sdk::version::set_app_version(previous);
    let err = result.unwrap_err();
    assert_eq!((err.codespace, err.code), ("sdk", 2));
    assert!(historical.is_ok(), "{historical:?}");
}
