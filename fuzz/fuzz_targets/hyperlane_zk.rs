//! Hyperlane and ZK interchain-security-module inputs that a relayer puts
//! in a transaction (`MsgProcessMessage`, `MsgSubmitMessages`,
//! `MsgUpdateInterchainSecurityModule`, ISM creation). They are decoded and
//! verified during transaction execution. The first byte picks the
//! decoder, the rest is its input.
//!
//! - 0: a Hyperlane message and, as its body, a warp payload.
//! - 1: an ISM `Any`, multisig metadata and a message ([`VerifyCase`]):
//!   `Ism::verify` as the mailbox calls it.
//! - 2: a Groth16 verifying key.
//! - 3: an SP1 proof, program key and public values against the real
//!   verifying keys ([`ProofCase`]).
//! - 4: ZK ISM public values (state transition, state membership).
//! - 5: ZK ISM messages: `ValidateBasic`.
//! - 6: hex and address helpers, routers, merkle trees.
//!
//! Checked beyond "does not panic":
//! - a parsed Hyperlane message encodes to the bytes it was parsed from;
//! - an ISM that decodes encodes to an `Any` that decodes to the same ISM;
//! - multisig metadata that verifies a message does not verify the same
//!   message with another nonce;
//! - an SP1 proof that verifies does not verify for other public values
//!   or another program key.
#![no_main]

use celestia_proto::Any;
use libfuzzer_sys::fuzz_target;
use prost::Message as _;
use sdk::{Context, ExecMode, Header, MultiStore};
use x_hyperlane::ism::{self, Ism};
use x_hyperlane::util::{self, HexAddress, HyperlaneMessage};
use x_zkism::{groth16, msgs};

/// celestia-app's SP1 v6 and v5 (app version 9) Groth16 verifying keys.
const VK: &[u8] = include_bytes!("../../crates/tier-3-app-modules/x/zkism/testdata/groth16_vk.bin");
const VK_V9: &[u8] =
    include_bytes!("../../crates/tier-3-app-modules/x/zkism/testdata/v9/groth16_vk.bin");

#[derive(Clone, PartialEq, prost::Message)]
struct VerifyCase {
    /// The stored ISM.
    #[prost(message, optional, tag = "1")]
    ism: Option<Any>,
    /// `MsgProcessMessage.metadata`.
    #[prost(bytes = "vec", tag = "2")]
    metadata: Vec<u8>,
    /// `MsgProcessMessage.message`.
    #[prost(bytes = "vec", tag = "3")]
    message: Vec<u8>,
    /// 9: hyperlane-cosmos v1.1.0 rules; other: v1.3.0 (app version 10).
    #[prost(uint64, tag = "4")]
    app_version: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProofCase {
    #[prost(bytes = "vec", tag = "1")]
    proof: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    program_vk: Vec<u8>,
    #[prost(bytes = "vec", tag = "3")]
    public_values: Vec<u8>,
    /// SP1 v5 (app version 9).
    #[prost(bool, tag = "4")]
    v5: bool,
}

fn message(raw: &[u8]) {
    let Ok(message) = HyperlaneMessage::parse(raw) else {
        return;
    };
    assert_eq!(message.bytes(), raw, "message bytes changed");
    let _ = message.id();
    if let Ok(payload) = x_warp::WarpPayload::parse(&message.body) {
        let _ = payload.cosmos_account();
        let _ = payload.bytes();
    }
}

fn verify_case(body: &[u8]) -> Option<()> {
    let case = VerifyCase::decode(body).ok()?;
    let _ = ism::MessageIdMultisigMetadata::parse(&case.metadata);
    let _ = ism::MerkleRootMultisigMetadata::parse(&case.metadata);
    let stored = Ism::from_any(case.ism.as_ref()?).ok()?;
    let again = Ism::from_any(&stored.to_any()).expect("an encoded ISM decodes");
    assert_eq!(again, stored, "ISM changed in an encode / decode");
    let _ = stored.id();
    let _ = stored.module_type();
    let message = HyperlaneMessage::parse(&case.message).ok()?;
    if matches!(stored, Ism::Routing { .. }) {
        return None;
    }
    let mut store = MultiStore::new();
    let mut ctx = Context::new(&mut store, Header::default(), ExecMode::Finalize);
    ctx.consensus_params.version = Some(
        celestia_proto::celestia_core_proto::tendermint::types::VersionParams {
            app: if case.app_version == 9 { 9 } else { 10 },
        },
    );
    if let Ok(true) = stored.verify(&mut ctx, &case.metadata, &message)
        && let Ism::MessageIdMultisig { threshold, .. } | Ism::MerkleRootMultisig { threshold, .. } =
            &stored
        // `ValidateNewMultisig` refuses a threshold of zero at creation.
        && *threshold > 0
    {
        // The signatures cover the message id.
        let mut other = message.clone();
        other.nonce ^= 1;
        assert!(
            !matches!(stored.verify(&mut ctx, &case.metadata, &other), Ok(true)),
            "multisig metadata verifies another message"
        );
    }
    Some(())
}

fn proof_case(body: &[u8]) -> Option<()> {
    static KEYS: std::sync::OnceLock<(groth16::VerifyingKey, groth16::VerifyingKey)> =
        std::sync::OnceLock::new();
    let (vk, vk_v9) = KEYS.get_or_init(|| {
        (
            groth16::new_verifying_key(VK).expect("the v6 key"),
            groth16::new_verifying_key(VK_V9).expect("the v5 key"),
        )
    });
    let case = ProofCase::decode(body).ok()?;
    let check = |proof: &[u8], program: &[u8], values: &[u8]| {
        if case.v5 {
            groth16::sp1_verify_v5(vk_v9, VK_V9, proof, program, values)
        } else {
            groth16::sp1_verify(vk, VK, proof, program, values)
        }
    };
    if check(&case.proof, &case.program_vk, &case.public_values).is_ok() {
        let mut values = case.public_values.clone();
        values.push(0);
        assert!(
            check(&case.proof, &case.program_vk, &values).is_err(),
            "proof verifies for other public values"
        );
        // The program key is read modulo the field order: change it by one.
        let mut program = case.program_vk.clone();
        let last = program.last_mut()?;
        *last ^= 1;
        assert!(
            check(&case.proof, &program, &case.public_values).is_err(),
            "proof verifies for another program key"
        );
    }
    Some(())
}

fn zk_messages(body: &[u8]) {
    use celestia_proto::celestia::zkism::v1 as pb;
    if let Ok(m) = pb::MsgCreateInterchainSecurityModule::decode(body) {
        let _ = msgs::validate_basic_create(&m);
    }
    if let Ok(m) = pb::MsgUpdateInterchainSecurityModule::decode(body) {
        let _ = msgs::validate_basic_update(&m);
    }
    if let Ok(m) = pb::MsgSubmitMessages::decode(body) {
        let _ = msgs::validate_basic_submit(&m);
    }
}

fn helpers(body: &[u8]) {
    let text = String::from_utf8_lossy(body);
    let _ = HexAddress::decode(&text);
    let _ = HexAddress::from_proto(&text);
    let _ = HexAddress::from_proto_opt(&text);
    let _ = util::decode_eth_hex(&text);
    let _ = util::go_hex_decode(&text);
    let _ = util::acc_address_from_bech32(&text);
    if let Some((hash, signature)) = body.split_first_chunk::<32>() {
        let _ = util::recover_eth_address(hash, signature);
        let _ = util::recover_eth_address_v1_1(hash, signature);
    }
    for v9 in [false, true] {
        let _ = x_warp::decode_router(v9, body);
    }
    if let Ok(tree) = celestia_proto::hyperlane::core::post_dispatch::v1::Tree::decode(body)
        && let Ok(tree) = x_hyperlane::post_dispatch::tree_from_proto(&tree)
    {
        let _ = tree.root();
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&which, body)) = data.split_first() else {
        return;
    };
    match which % 7 {
        0 => message(body),
        1 => {
            let _ = verify_case(body);
        }
        2 => {
            let _ = msgs::validate_groth16_vkey(body);
            let _ = groth16::new_verifying_key(body);
        }
        3 => {
            let _ = proof_case(body);
        }
        4 => {
            let _ = msgs::unmarshal_state_transition(body);
            let _ = msgs::unmarshal_state_membership_for(body, true);
            let _ = msgs::unmarshal_state_membership_for(body, false);
        }
        5 => zk_messages(body),
        _ => helpers(body),
    }
});
