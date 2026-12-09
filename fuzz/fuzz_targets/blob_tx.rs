//! Blob transaction validation (`ValidateBlobTx`), which `CheckTx`,
//! `PrepareProposal` and `ProcessProposal` run on every `BlobTx` a peer or a
//! proposer sends. The first byte picks the mode.
//!
//! - even: the rest is a raw transaction. It is decoded with the app's tx
//!   decoder, then its `MsgPayForBlobs` and blobs are validated.
//! - odd: the rest describes 1 to 4 blobs. The target builds a valid
//!   `BlobTx` for them (real share commitments), then changes one thing.
//!
//! Checked beyond "does not panic":
//! - a `BlobTx` that go-square v4 accepts is canonical: it encodes to the
//!   bytes it was parsed from, and the v9 parser gives the same result;
//! - a tx that passes with the commitment check passes without it, and its
//!   commitments are the ones `create_commitment` computes;
//! - the gas of a valid tx is `shares * 512 * gas_per_byte`, with the share
//!   count taken from the real share splitter;
//! - a generated tx survives encode, decode and validation;
//! - a generated tx with one changed commitment bit, blob byte, size,
//!   namespace, share version or signer, or with a blob removed, is
//!   rejected.
#![no_main]

use celestia_proto::Any;
use celestia_proto::celestia::blob::v1::MsgPayForBlobs;
use celestia_proto::cosmos::tx::v1beta1::{AuthInfo, Fee, TxBody, TxRaw};
use libfuzzer_sys::fuzz_target;
use prost::Message as _;

const GAS_PER_BYTE: u32 = x_blob::GAS_PER_BLOB_BYTE;

fn to_share_blob(b: &sdk::tx::Blob) -> Option<shares::Blob> {
    let mut ns = vec![u8::try_from(b.namespace_version).ok()?];
    ns.extend_from_slice(&b.namespace_id);
    let ns = shares::Namespace::from_slice(&ns).ok()?;
    let signer = if b.signer.is_empty() {
        None
    } else {
        Some(b.signer.as_slice().try_into().ok()?)
    };
    shares::Blob::new_with_signer(
        ns,
        b.data.clone(),
        u8::try_from(b.share_version).ok()?,
        signer,
    )
    .ok()
}

fn commitment(b: &shares::Blob) -> Vec<u8> {
    square::create_commitment(
        b,
        merkle::root_from_byte_slices,
        x_blob::SUBTREE_ROOT_THRESHOLD,
    )
    .expect("commitment of a valid blob")
    .to_vec()
}

/// Checks that hold for every tx that passes full validation.
fn check_valid(pfb: &MsgPayForBlobs, blobs: &[shares::Blob]) {
    x_blob::validate_blob_tx(pfb, blobs, false)
        .expect("passes with the commitment check, fails without it");
    assert_eq!(pfb.share_commitments.len(), blobs.len());
    let mut total_shares = 0u64;
    for (b, c) in blobs.iter().zip(&pfb.share_commitments) {
        assert_eq!(&commitment(b), c, "accepted another commitment");
        total_shares += b.to_shares().expect("shares of a valid blob").len() as u64;
    }
    assert_eq!(
        x_blob::gas_to_consume(pfb, GAS_PER_BYTE),
        total_shares * 512 * u64::from(GAS_PER_BYTE),
        "gas does not match the real share count"
    );
}

fn raw_mode(data: &[u8]) {
    let unwrapped = txdecode::unmarshal_blob_tx(data);
    if let Some(Ok(u)) = &unwrapped {
        assert_eq!(
            txdecode::marshal_blob_tx(&u.tx, &u.blobs),
            data,
            "accepted a non-canonical BlobTx"
        );
        assert_eq!(
            txdecode::unmarshal_blob_tx_v9(data),
            Some(Ok(u.clone())),
            "v9 parser disagrees on a canonical BlobTx"
        );
    }
    let Ok(tx) = txdecode::decode(data) else {
        return;
    };
    match unwrapped {
        Some(Ok(u)) => assert_eq!(tx.blobs, u.blobs),
        Some(Err(_)) => panic!("decoded a BlobTx that go-square rejects"),
        None => assert!(tx.blobs.is_empty()),
    }
    let Ok(pfb) = x_blob::pfb_from_msgs(tx.msgs()) else {
        return;
    };
    let _ = x_blob::gas_to_consume(&pfb, GAS_PER_BYTE);
    let _ = x_blob::validate_basic(&pfb);
    let Some(blobs) = tx
        .blobs
        .iter()
        .map(to_share_blob)
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let skip = x_blob::validate_blob_tx(&pfb, &blobs, false);
    if x_blob::validate_blob_tx(&pfb, &blobs, true).is_ok() {
        assert!(!blobs.is_empty());
        check_valid(&pfb, &blobs);
    } else if skip.is_ok() {
        // Only the commitments can be wrong.
        let real: Vec<Vec<u8>> = blobs.iter().map(commitment).collect();
        assert_ne!(real, pfb.share_commitments, "rejected the real commitments");
    }
}

fn encode_tx(pfb: &MsgPayForBlobs, blobs: &[shares::Blob]) -> Vec<u8> {
    let body = TxBody {
        messages: vec![Any {
            type_url: x_blob::URL_MSG_PAY_FOR_BLOBS.into(),
            value: pfb.encode_to_vec(),
        }],
        ..TxBody::default()
    };
    let auth = AuthInfo {
        fee: Some(Fee {
            gas_limit: 1_000_000,
            ..Fee::default()
        }),
        ..AuthInfo::default()
    };
    let inner = TxRaw {
        body_bytes: body.encode_to_vec(),
        auth_info_bytes: auth.encode_to_vec(),
        signatures: vec![],
    }
    .encode_to_vec();
    let wire: Vec<sdk::tx::Blob> = blobs
        .iter()
        .map(|b| sdk::tx::Blob {
            namespace_id: b.namespace().as_bytes()[1..].to_vec(),
            namespace_version: u32::from(b.namespace().version()),
            share_version: u32::from(b.share_version()),
            data: b.data().to_vec(),
            signer: b.signer.map(|s| s.to_vec()).unwrap_or_default(),
        })
        .collect();
    txdecode::marshal_blob_tx(&inner, &wire)
}

fn generated_mode(data: &[u8]) {
    let [n, mutation, pick, rest @ ..] = data else {
        return;
    };
    let signer = [0x5a_u8; 20];
    let bech = sdk::address::to_bech32(sdk::address::ACC_PREFIX, &signer);
    let n = usize::from(n % 4) + 1;
    let mut rest = rest;
    let mut blobs = Vec::new();
    for i in 0..n {
        // Header: namespace byte, share version, 2 size bytes.
        let (head, tail) = if rest.len() >= 4 {
            rest.split_at(4)
        } else {
            (&[1u8, 0, 1, 0][..], &[][..])
        };
        // Sizes up to 4096 bytes cross the 1, 2 and 8 share boundaries and
        // the 64-share subtree root threshold stays for the raw mode.
        let size = (usize::from(u16::from_le_bytes([head[2], head[3]])) % 4096).max(1);
        let take = size.min(tail.len());
        let mut blob_data = tail[..take].to_vec();
        blob_data.resize(size, u8::try_from(i).unwrap_or(0) ^ head[0]);
        rest = &tail[take..];
        let ns = shares::Namespace::new_v0(&[head[0].max(1), 0x77]).expect("user namespace");
        let blob = if head[1] & 1 == 0 {
            shares::Blob::new_v0(ns, blob_data)
        } else {
            shares::Blob::new_v1(ns, blob_data, signer)
        }
        .expect("valid blob");
        blobs.push(blob);
    }
    let mut pfb = MsgPayForBlobs {
        signer: bech,
        namespaces: blobs
            .iter()
            .map(|b| b.namespace().as_bytes().to_vec())
            .collect(),
        blob_sizes: blobs
            .iter()
            .map(|b| u32::try_from(b.data_len()).expect("small"))
            .collect(),
        share_commitments: blobs.iter().map(commitment).collect(),
        share_versions: blobs.iter().map(|b| u32::from(b.share_version())).collect(),
    };

    x_blob::validate_blob_tx(&pfb, &blobs, true).expect("generated tx is valid");
    check_valid(&pfb, &blobs);

    // The same tx through the wire format and the app's decoder.
    let raw = encode_tx(&pfb, &blobs);
    let tx = txdecode::decode(&raw).expect("generated tx decodes");
    let decoded_pfb = x_blob::pfb_from_msgs(tx.msgs()).expect("one MsgPayForBlobs");
    assert_eq!(decoded_pfb, pfb);
    let decoded_blobs: Vec<shares::Blob> = tx
        .blobs
        .iter()
        .map(|b| to_share_blob(b).expect("valid wire blob"))
        .collect();
    assert_eq!(decoded_blobs, blobs);

    // One change, which must be rejected.
    let i = usize::from(*pick) % n;
    let bit = pick >> 5;
    match mutation % 9 {
        0 => pfb.share_commitments[i][usize::from(*pick) % 32] ^= 1 << bit,
        1 => {
            let b = &blobs[i];
            let mut d = b.data().to_vec();
            let at = usize::from(*pick) * 31 % d.len();
            d[at] ^= 1 << bit;
            blobs[i] = shares::Blob::new_with_signer(b.namespace(), d, b.share_version(), b.signer)
                .expect("valid blob");
        }
        2 => pfb.blob_sizes[i] ^= 1 << bit,
        3 => {
            let at = pfb.namespaces[i].len() - 1;
            pfb.namespaces[i][at] ^= 1 << bit;
        }
        4 => pfb.share_versions[i] ^= 1,
        5 => {
            blobs.remove(i);
        }
        6 => {
            // A version 1 blob signed by someone else; a version 0 blob
            // made version 1 without telling the message.
            let b = &blobs[i];
            let mut other = signer;
            other[usize::from(*pick) % 20] ^= 1 << bit;
            blobs[i] =
                shares::Blob::new_v1(b.namespace(), b.data().to_vec(), other).expect("valid blob");
        }
        7 => {
            pfb.namespaces.remove(i);
        }
        _ => {
            // A longer blob with the same prefix.
            let b = &blobs[i];
            let mut d = b.data().to_vec();
            d.push(*pick);
            blobs[i] = shares::Blob::new_with_signer(b.namespace(), d, b.share_version(), b.signer)
                .expect("valid blob");
        }
    }
    assert!(
        x_blob::validate_blob_tx(&pfb, &blobs, true).is_err(),
        "accepted a changed blob tx (mutation {})",
        mutation % 9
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
