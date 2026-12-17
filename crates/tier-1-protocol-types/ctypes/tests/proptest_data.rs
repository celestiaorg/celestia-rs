//! Property tests for transactions, results, consensus parameters and
//! duplicate-vote evidence.
//!
//! Wrapper transactions are written field by field here, Merkle roots are
//! compared with roots over leaves made by hand, and the parameter rules
//! are compared with predicates written from the rule, not from the code.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use ctypes::block_id::BlockId;
use ctypes::evidence::{DuplicateVoteEvidence, Evidence, evidence_list_has, evidence_list_hash};
use ctypes::merkle_proof::hash_from_byte_slices;
use ctypes::params::{
    AbciParams, BlockParams, ConsensusParams, EvidenceParams, ValidatorParams, VersionParams,
};
use ctypes::part_set::PartSetHeader;
use ctypes::proto::abci::ExecTxResult;
use ctypes::proto::types as pb;
use ctypes::results::{prove_result, results_hash};
use ctypes::time::Time;
use ctypes::tx::{
    Tx, TxProof, compute_proto_size_for_txs, txs_hash, txs_proof, unmarshal_blob_tx,
    unmarshal_index_wrapper, validate_txs,
};
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE, Vote};
use ctypes::{PubKey, Validator, ValidatorSet};
use proptest::prelude::*;
use prost::Message as _;

const MAX_BLOCK_BYTES: i64 = 128 * 1024 * 1024;

fn uvarint(mut n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while n >= 0x80 {
        out.push(u8::try_from(n & 0x7f).unwrap() | 0x80);
        n >>= 7;
    }
    out.push(u8::try_from(n).unwrap());
    out
}

/// A length-delimited field.
fn delimited(field: u64, value: &[u8]) -> Vec<u8> {
    let mut out = uvarint(field << 3 | 2);
    out.extend(uvarint(value.len() as u64));
    out.extend_from_slice(value);
    out
}

/// A varint field.
fn varint_field(field: u64, value: u64) -> Vec<u8> {
    let mut out = uvarint(field << 3);
    out.extend(uvarint(value));
    out
}

fn small_bytes() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..24)
}

fn sha(bytes: &[u8]) -> Vec<u8> {
    hash::sha256(bytes).to_vec()
}

/// A blob of a blob transaction, with a namespace ID of `id_len` bytes.
fn blob(id_len: usize, data: &[u8], versions: (u32, u32)) -> Vec<u8> {
    let mut out = delimited(1, &vec![7; id_len]);
    out.extend(delimited(2, data));
    out.extend(varint_field(3, u64::from(versions.0)));
    out.extend(varint_field(4, u64::from(versions.1)));
    out
}

fn tx() -> impl Strategy<Value = Tx> {
    prop_oneof![
        3 => small_bytes().prop_map(Tx),
        1 => (small_bytes(), small_bytes()).prop_map(|(inner, data)| {
            let mut out = delimited(1, &inner);
            out.extend(delimited(2, &blob(28, &data, (0, 0))));
            out.extend(delimited(3, b"BLOB"));
            Tx(out)
        }),
        1 => (small_bytes(), 0u64..1000).prop_map(|(inner, index)| {
            let mut out = delimited(1, &inner);
            out.extend(varint_field(2, index));
            out.extend(delimited(3, b"INDX"));
            Tx(out)
        }),
    ]
}

fn result() -> impl Strategy<Value = ExecTxResult> {
    (
        any::<u32>(),
        small_bytes(),
        any::<i64>(),
        any::<i64>(),
        "[a-z ]{0,10}",
        "[a-z]{0,6}",
    )
        .prop_map(
            |(code, data, gas_wanted, gas_used, log, codespace)| ExecTxResult {
                code,
                data,
                log: log.clone(),
                info: log,
                gas_wanted,
                gas_used,
                events: Vec::new(),
                codespace,
                signers: Vec::new(),
            },
        )
}

/// A number near the bounds the rules name, or any number.
fn near(bounds: &'static [i64]) -> impl Strategy<Value = i64> {
    prop_oneof![
        proptest::sample::select(bounds)
            .prop_flat_map(|bound| (bound.saturating_sub(2))..=(bound.saturating_add(2))),
        any::<i64>(),
        1i64..1_000_000,
    ]
}

fn any_params() -> impl Strategy<Value = ConsensusParams> {
    (
        near(&[-1, 0, MAX_BLOCK_BYTES]),
        near(&[-1, 0]),
        near(&[0, 1]),
        near(&[0, 1]),
        near(&[-1, 0, MAX_BLOCK_BYTES]),
        proptest::collection::vec(
            prop_oneof![3 => Just("ed25519"), 2 => Just("secp256k1"), 1 => Just("sr25519"), 1 => Just("")],
            0..3,
        ),
        any::<u64>(),
        near(&[0]),
    )
        .prop_map(|(max_bytes, max_gas, blocks, duration, evidence_bytes, keys, app, extensions)| ConsensusParams {
            block: BlockParams { max_bytes, max_gas },
            evidence: EvidenceParams { max_age_num_blocks: blocks, max_age_duration: duration, max_bytes: evidence_bytes },
            validator: ValidatorParams { pub_key_types: keys.into_iter().map(str::to_owned).collect() },
            version: VersionParams { app },
            abci: AbciParams { vote_extensions_enable_height: extensions },
        })
}

/// Parameters of any kind, or valid parameters with one value moved to a
/// bound of its rule, so that each rule decides alone.
fn params() -> impl Strategy<Value = ConsensusParams> {
    let one_changed = (0usize..6, -2i64..=2, any::<bool>()).prop_map(|(field, offset, high)| {
        let mut params = ConsensusParams::default_params();
        match field {
            0 => {
                params.block.max_bytes = if high {
                    MAX_BLOCK_BYTES + offset
                } else {
                    offset
                };
                params.evidence.max_bytes = 0;
            }
            1 => params.block.max_gas = offset - 1,
            2 => params.evidence.max_age_num_blocks = offset,
            3 => params.evidence.max_age_duration = offset,
            4 => {
                params.block.max_bytes = if high { -1 } else { 1000 };
                params.evidence.max_bytes = if offset < 0 {
                    offset
                } else if high {
                    MAX_BLOCK_BYTES - 1 + offset
                } else {
                    999 + offset
                };
            }
            _ => params.abci.vote_extensions_enable_height = offset,
        }
        params
    });
    prop_oneof![any_params(), one_changed]
}

fn block_id(seed: u8) -> BlockId {
    BlockId {
        hash: vec![seed; 32],
        part_set_header: PartSetHeader {
            total: 1,
            hash: vec![seed.wrapping_add(1); 32],
        },
    }
}

fn vote(seed: u8, address: &[u8], precommit: bool, height: i64) -> Vote {
    Vote {
        vote_type: if precommit {
            PRECOMMIT_TYPE
        } else {
            PREVOTE_TYPE
        },
        height,
        round: 0,
        block_id: block_id(seed),
        timestamp: Time::from_unix(1_700_000_000, 0),
        validator_address: address.to_vec(),
        validator_index: 0,
        signature: vec![seed; 64],
        extension: Vec::new(),
        extension_signature: Vec::new(),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// The hash and the key of a transaction are the SHA-256 of the
    /// transaction, or of the inner transaction when it is an index
    /// wrapper (type ID `INDX`) or a blob transaction (type ID `BLOB`, at
    /// least one blob, each namespace ID 28 bytes). A wrapper with another
    /// type ID, without blobs or with another ID length is a plain
    /// transaction.
    #[test]
    fn hash_and_key_unwrap_only_real_wrappers(
        inner in small_bytes(),
        data in small_bytes(),
        indexes in proptest::collection::vec(any::<u32>(), 0..4),
        packed in any::<bool>(),
        blobs in proptest::collection::vec(prop_oneof![4 => Just(28usize), 1 => 0usize..40], 0..3),
        type_id in prop_oneof![3 => Just(b"BLOB".to_vec()), 3 => Just(b"INDX".to_vec()), 1 => small_bytes()],
        versions in any::<(u32, u32)>(),
    ) {
        let mut wrapper = delimited(1, &inner);
        if packed {
            let all: Vec<u8> = indexes.iter().flat_map(|index| uvarint(u64::from(*index))).collect();
            wrapper.extend(delimited(2, &all));
        } else {
            for index in &indexes {
                wrapper.extend(varint_field(2, u64::from(*index)));
            }
        }
        wrapper.extend(delimited(3, &type_id));
        let is_wrapper = type_id == b"INDX";
        let decoded = unmarshal_index_wrapper(&wrapper);
        prop_assert_eq!(decoded.is_some(), is_wrapper);
        if let Some(decoded) = decoded {
            prop_assert_eq!(&decoded.tx, &inner);
            prop_assert_eq!(&decoded.share_indexes, &indexes);
        }
        prop_assert!(unmarshal_blob_tx(&wrapper).is_none());
        let expected = if is_wrapper { sha(&inner) } else { sha(&wrapper) };
        prop_assert_eq!(Tx(wrapper.clone()).hash(), expected.clone());
        prop_assert_eq!(Tx(wrapper).key().to_vec(), expected);

        let mut blob_tx = delimited(1, &inner);
        for id_len in &blobs {
            blob_tx.extend(delimited(2, &blob(*id_len, &data, versions)));
        }
        blob_tx.extend(delimited(3, &type_id));
        let is_blob_tx = type_id == b"BLOB" && !blobs.is_empty() && blobs.iter().all(|id_len| *id_len == 28);
        let decoded = unmarshal_blob_tx(&blob_tx);
        prop_assert_eq!(decoded.is_some(), is_blob_tx);
        if let Some(decoded) = decoded {
            prop_assert_eq!(&decoded.tx, &inner);
            prop_assert_eq!(decoded.blobs.len(), blobs.len());
            for blob in &decoded.blobs {
                prop_assert_eq!(&blob.data, &data);
                prop_assert_eq!((blob.share_version, blob.namespace_version), versions);
            }
        }
        // With the other type ID these bytes are an index wrapper when
        // each blob reads as packed share indexes; without blobs they
        // always are.
        let is_wrapper = unmarshal_index_wrapper(&blob_tx).is_some();
        prop_assert!(!is_wrapper || type_id == b"INDX");
        if blobs.is_empty() {
            prop_assert_eq!(is_wrapper, type_id == b"INDX");
        }
        let expected = if is_blob_tx || is_wrapper { sha(&inner) } else { sha(&blob_tx) };
        prop_assert_eq!(Tx(blob_tx.clone()).hash(), expected.clone());
        prop_assert_eq!(Tx(blob_tx).key().to_vec(), expected);
    }

    /// The hash of a list of transactions is the Merkle root of their
    /// hashes. Each transaction has a proof that validates against that
    /// root, survives its protobuf form, and validates for nothing else:
    /// not for another root and not with another transaction.
    #[test]
    fn tx_proofs_validate_against_the_root_of_the_hashes(
        txs in proptest::collection::vec(tx(), 1..9),
        index in any::<prop::sample::Index>(),
        other in tx(),
    ) {
        let hashes: Vec<Vec<u8>> = txs.iter().map(Tx::hash).collect();
        let root = txs_hash(&txs);
        prop_assert_eq!(&root, &hash_from_byte_slices(&hashes));
        prop_assert!(txs_proof(&txs, txs.len()).is_none());

        let index = index.index(txs.len());
        let proof = txs_proof(&txs, index).unwrap();
        prop_assert_eq!(&proof.data, &txs[index]);
        prop_assert_eq!(&proof.root_hash, &root);
        prop_assert!(proof.validate(&root).is_ok());
        let decoded = TxProof::from_proto(&pb::TxProof::decode(proof.to_proto().encode_to_vec().as_slice()).unwrap()).unwrap();
        prop_assert_eq!(&decoded, &proof);

        let mut other_root = root.clone();
        other_root[0] ^= 1;
        prop_assert!(proof.validate(&other_root).is_err());
        let forged_root = TxProof { root_hash: other_root.clone(), ..proof.clone() };
        prop_assert!(forged_root.validate(&other_root).is_err());
        if other.hash() != txs[index].hash() {
            let forged = TxProof { data: other, ..proof.clone() };
            prop_assert!(forged.validate(&root).is_err());
        }
        if txs.len() > 1 {
            let mut moved = proof.clone();
            moved.proof.index = (moved.proof.index + 1) % moved.proof.total;
            if txs[usize::try_from(moved.proof.index).unwrap()].hash() != txs[index].hash() {
                prop_assert!(moved.validate(&root).is_err());
            }
        }
    }

    /// The size of a list of transactions is the length of its protobuf
    /// `Data` message, and the list is valid exactly when that size is
    /// within the limit.
    #[test]
    fn txs_are_valid_up_to_their_protobuf_size(
        txs in proptest::collection::vec(tx(), 0..9),
        slack in -3i64..4,
    ) {
        let data = pb::Data { txs: txs.iter().map(|tx| tx.0.clone()).collect(), square_size: 0, hash: Vec::new() };
        let size = compute_proto_size_for_txs(&txs);
        prop_assert_eq!(size, i64::try_from(data.encoded_len()).unwrap());
        let limit = size + slack;
        prop_assert_eq!(validate_txs(&txs, limit).is_ok(), slack >= 0 || txs.is_empty());
    }

    /// The results hash is the Merkle root of the results with only the
    /// code, the data and the two gas numbers: the log, the info, the
    /// events, the codespace and the signers do not change it, and each of the four
    /// fields does. Each result has a proof against that root.
    #[test]
    fn the_results_hash_covers_four_fields(
        results in proptest::collection::vec(result(), 1..7),
        index in any::<prop::sample::Index>(),
        field in 0usize..4,
    ) {
        let leaf = |result: &ExecTxResult| {
            let mut out = Vec::new();
            if result.code != 0 {
                out.extend(varint_field(1, u64::from(result.code)));
            }
            if !result.data.is_empty() {
                out.extend(delimited(2, &result.data));
            }
            if result.gas_wanted != 0 {
                out.extend(varint_field(5, u64::from_ne_bytes(result.gas_wanted.to_ne_bytes())));
            }
            if result.gas_used != 0 {
                out.extend(varint_field(6, u64::from_ne_bytes(result.gas_used.to_ne_bytes())));
            }
            out
        };
        let leaves: Vec<Vec<u8>> = results.iter().map(leaf).collect();
        let root = results_hash(&results);
        prop_assert_eq!(&root, &hash_from_byte_slices(&leaves));

        let index = index.index(results.len());
        let proof = prove_result(&results, index).unwrap();
        prop_assert!(proof.verify(Some(&root), &leaves[index]).is_ok());
        prop_assert!(prove_result(&results, results.len()).is_none());

        let mut same = results.clone();
        same[index].log.push('x');
        same[index].info.push('y');
        same[index].codespace.push('z');
        same[index].signers.push("signer".to_owned());
        same[index].events.push(ctypes::proto::abci::Event { r#type: "t".to_owned(), attributes: Vec::new() });
        prop_assert_eq!(&results_hash(&same), &root);

        let mut changed = results.clone();
        match field {
            0 => changed[index].code ^= 1,
            1 => changed[index].data.push(1),
            2 => changed[index].gas_wanted ^= 1,
            _ => changed[index].gas_used ^= 1,
        }
        prop_assert_ne!(&results_hash(&changed), &root);
    }

    /// Consensus parameters are valid exactly when: the block size is -1
    /// or from 1 to 128 MiB; the gas limit is -1 or more; the evidence
    /// ages are positive; the evidence size is from 0 to the block size;
    /// the vote extension height is not negative; and there is one key
    /// type or more, each `ed25519` or `secp256k1`. The hash covers the
    /// block size and the gas limit only. The parameters survive their
    /// protobuf form, and an update with every section replaces them.
    #[test]
    fn consensus_params_follow_the_rules(params in params(), other in params()) {
        let block_bytes = params.block.max_bytes;
        let limit = if block_bytes == -1 { MAX_BLOCK_BYTES } else { block_bytes };
        let valid = (block_bytes == -1 || (1..=MAX_BLOCK_BYTES).contains(&block_bytes))
            && params.block.max_gas >= -1
            && params.evidence.max_age_num_blocks > 0
            && params.evidence.max_age_duration > 0
            && (0..=limit).contains(&params.evidence.max_bytes)
            && params.abci.vote_extensions_enable_height >= 0
            && !params.validator.pub_key_types.is_empty()
            && params.validator.pub_key_types.iter().all(|key| key == "ed25519" || key == "secp256k1");
        prop_assert_eq!(params.validate_basic().is_ok(), valid);

        let mut hashed = Vec::new();
        if params.block.max_bytes != 0 {
            hashed.extend(varint_field(1, u64::from_ne_bytes(params.block.max_bytes.to_ne_bytes())));
        }
        if params.block.max_gas != 0 {
            hashed.extend(varint_field(2, u64::from_ne_bytes(params.block.max_gas.to_ne_bytes())));
        }
        prop_assert_eq!(params.hash(), sha(&hashed));
        let same_block = ConsensusParams { block: params.block, ..other.clone() };
        prop_assert_eq!(same_block.hash(), params.hash());

        let bytes = params.to_proto().encode_to_vec();
        let decoded = ConsensusParams::from_proto(&pb::ConsensusParams::decode(bytes.as_slice()).unwrap()).unwrap();
        prop_assert_eq!(&decoded, &params);

        prop_assert_eq!(&params.update(None).unwrap(), &params);
        prop_assert_eq!(&params.update(Some(&other.to_proto())).unwrap(), &other);
        // A section that is not in the update stays as it was.
        let partial = pb::ConsensusParams { block: None, version: None, ..other.to_proto() };
        let updated = params.update(Some(&partial)).unwrap();
        prop_assert_eq!(updated.block, params.block);
        prop_assert_eq!(updated.version, params.version);
        prop_assert_eq!(&updated.evidence, &other.evidence);
        prop_assert_eq!(&updated.validator, &other.validator);
        prop_assert_eq!(updated.abci, other.abci);
    }

    /// The height at which vote extensions start can change only while
    /// they are not yet on: once the height is reached, no other value is
    /// accepted. Before that, the new value is 0 (off) or a height after
    /// the current one. A negative value is never accepted, and an update
    /// without the section changes nothing.
    #[test]
    fn vote_extensions_cannot_change_once_they_are_on(
        current in -2i64..8,
        new in -2i64..8,
        height in 1i64..8,
    ) {
        let params = ConsensusParams { abci: AbciParams { vote_extensions_enable_height: current }, ..ConsensusParams::default_params() };
        let update = |abci: Option<i64>| pb::ConsensusParams {
            abci: abci.map(|height| pb::AbciParams { vote_extensions_enable_height: height }),
            ..pb::ConsensusParams::default()
        };
        prop_assert!(params.validate_update(None, height).is_ok());
        prop_assert!(params.validate_update(Some(&update(None)), height).is_ok());

        let on = current > 0 && current <= height;
        let off = current <= 0;
        let expected = if new < 0 {
            false
        } else if new == current || (off && new == 0) {
            true
        } else if on {
            false
        } else {
            new == 0 || new > height
        };
        prop_assert_eq!(params.validate_update(Some(&update(Some(new))), height).is_ok(), expected);

        if current >= 0 {
            prop_assert_eq!(params.abci.vote_extensions_enabled(height).unwrap(), on);
        }
        prop_assert!(params.abci.vote_extensions_enabled(0).is_err());
    }

    /// Duplicate-vote evidence holds its two votes in the order of their
    /// block ID keys, whatever order they were given in, with the power of
    /// the validator and of the set. It survives its protobuf form; the
    /// form with the votes in the other order, or with the same block ID
    /// twice, is refused. Its hash is the SHA-256 of its bytes, the hash
    /// of an evidence list is the Merkle root of the bytes of its items,
    /// and a validator that is not in the set gives no evidence.
    #[test]
    fn duplicate_vote_evidence_orders_its_votes(
        (first, second) in (any::<u8>(), any::<u8>()).prop_filter("two blocks", |(a, b)| a != b),
        powers in proptest::collection::vec(1i64..1000, 1..5),
        precommit in any::<bool>(),
        height in 1i64..1000,
    ) {
        let validators: Vec<Validator> = powers
            .iter()
            .enumerate()
            .map(|(seed, power)| {
                let private = crypto::ed25519::private_key_from_seed(&[u8::try_from(seed).unwrap() + 1; 32]);
                Validator::new(PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(&private).unwrap()), *power)
            })
            .collect();
        let set = ValidatorSet::new(&validators).unwrap();
        let address = validators[0].address.clone();
        let time = Time::from_unix(1_700_000_100, 5);
        let one = vote(first, &address, precommit, height);
        let two = vote(second, &address, precommit, height);

        let evidence = DuplicateVoteEvidence::new(one.clone(), two.clone(), time, &set).unwrap();
        let swapped = DuplicateVoteEvidence::new(two.clone(), one.clone(), time, &set).unwrap();
        prop_assert_eq!(&evidence, &swapped);
        let (low, high) = if first < second { (&one, &two) } else { (&two, &one) };
        prop_assert_eq!(evidence.vote_a.as_ref(), Some(low));
        prop_assert_eq!(evidence.vote_b.as_ref(), Some(high));
        prop_assert_eq!(evidence.validator_power, powers[0]);
        prop_assert_eq!(evidence.total_voting_power, powers.iter().sum::<i64>());
        prop_assert_eq!(evidence.height(), height);
        prop_assert!(evidence.validate_basic().is_ok());

        let proto = evidence.to_proto();
        prop_assert_eq!(&DuplicateVoteEvidence::from_proto(&proto).unwrap(), &evidence);
        let reversed = pb::DuplicateVoteEvidence { vote_a: proto.vote_b.clone(), vote_b: proto.vote_a.clone(), ..proto.clone() };
        prop_assert!(DuplicateVoteEvidence::from_proto(&reversed).is_err());
        let twice = pb::DuplicateVoteEvidence { vote_b: proto.vote_a.clone(), ..proto.clone() };
        prop_assert!(DuplicateVoteEvidence::from_proto(&twice).is_err());
        let half = pb::DuplicateVoteEvidence { vote_b: None, ..proto.clone() };
        prop_assert!(DuplicateVoteEvidence::from_proto(&half).is_err());

        prop_assert_eq!(evidence.hash(), sha(&proto.encode_to_vec()));
        let misbehavior = evidence.abci();
        prop_assert_eq!(misbehavior.len(), 1);
        prop_assert_eq!(misbehavior[0].validator.as_ref().unwrap().address.as_slice(), address.as_slice());
        prop_assert_eq!(misbehavior[0].validator.as_ref().unwrap().power, powers[0]);
        prop_assert_eq!(misbehavior[0].height, height);

        let third = vote(first.wrapping_add(128), &address, precommit, height);
        let other = if third.block_id == two.block_id { evidence.clone() } else { DuplicateVoteEvidence::new(third, two.clone(), time, &set).unwrap() };
        let list = vec![Evidence::DuplicateVote(evidence.clone()), Evidence::DuplicateVote(other.clone())];
        prop_assert_eq!(evidence_list_hash(&list), hash_from_byte_slices(&[evidence.bytes(), other.bytes()]));
        prop_assert!(evidence_list_has(&list, &Evidence::DuplicateVote(other.clone())));
        prop_assert_eq!(evidence_list_has(&list[..1], &Evidence::DuplicateVote(other.clone())), other == evidence);
        let wrapped = Evidence::from_proto(&list[0].to_proto().unwrap()).unwrap();
        prop_assert_eq!(&wrapped, &list[0]);

        let stranger = vote(first, &[9; 20], precommit, height);
        prop_assert!(DuplicateVoteEvidence::new(stranger, two, time, &set).is_err());
    }
}
