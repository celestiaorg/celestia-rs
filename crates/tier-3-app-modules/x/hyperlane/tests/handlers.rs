//! Message handler tests against an in-memory bank.

#![expect(
    clippy::unwrap_used,
    clippy::too_many_lines,
    reason = "test code: unwraps fail the test; each handler flow stays in one test"
)]

use std::cell::RefCell;

use celestia_proto::Any;
use celestia_proto::hyperlane::core::interchain_security::v1 as ismpb;
use celestia_proto::hyperlane::core::post_dispatch::v1 as pdpb;
use celestia_proto::hyperlane::core::v1 as pb;
use k256::ecdsa::{RecoveryId, Signature, SigningKey, VerifyingKey};
use math::Int;
use prost::Message;
use sdk::{Context, ExecMode, Header, Kind, MultiStore, Result};
use x_hyperlane::coins::{Coin, Coins};
use x_hyperlane::ism::{self, Route};
use x_hyperlane::testing::FakeBank;
use x_hyperlane::util::{acc_address_string, branch_root, eth_signing_hash, keccak256};
use x_hyperlane::{
    Deps, HexAddress, HyperlaneApp, HyperlaneMessage, STORE_KEY, StandardHookMetadata, core,
    genesis, handle_msg, post_dispatch,
};

fn store() -> MultiStore {
    let mut ms = MultiStore::new();
    ms.mount(STORE_KEY, Kind::Iavl).unwrap();
    ms
}

fn ctx(ms: &mut MultiStore) -> Context<'_> {
    Context::new(ms, Header::default(), ExecMode::Finalize)
}

fn owner() -> String {
    acc_address_string(&[1u8; 20])
}

/// Test recipient app: records handled messages; ISM is the mailbox default.
#[derive(Default)]
struct RecordingApp {
    handled: RefCell<Vec<HyperlaneMessage>>,
}

impl HyperlaneApp for RecordingApp {
    fn exists(&self, _: &mut Context<'_>, _: &Deps<'_>, _: &HexAddress) -> Result<bool> {
        Ok(true)
    }
    fn handle(
        &self,
        _: &mut Context<'_>,
        _: &Deps<'_>,
        _: &HexAddress,
        message: &HyperlaneMessage,
    ) -> Result<()> {
        self.handled.borrow_mut().push(message.clone());
        Ok(())
    }
    fn receiver_ism_id(
        &self,
        _: &mut Context<'_>,
        _: &Deps<'_>,
        _: &HexAddress,
    ) -> Result<HexAddress> {
        Err(x_hyperlane::errors::core::no_receiver_ism(""))
    }
}

fn exec<M: prost::Name>(ctx: &mut Context<'_>, deps: &Deps<'_>, m: &M) -> Result<Any> {
    handle_msg(ctx, deps, &Any::pack(m)).unwrap()
}

fn id_of(a: &Any) -> HexAddress {
    // All create responses carry the id in field 1.
    let r = pb::MsgCreateMailboxResponse::decode(a.value.as_slice()).unwrap();
    HexAddress::decode(&r.id).unwrap()
}

#[test]
fn genesis_writes_sequences_and_roundtrips() {
    let mut ms = store();
    let mut c = ctx(&mut ms);
    let json = serde_json::json!({
        "ism_genesis": {"isms": [], "validator_storage_locations": []},
        "post_dispatch_genesis": {"igps": [], "igp_gas_configs": [], "merkle_tree_hooks": [], "noop_hooks": []},
        "mailboxes": [], "messages": [],
        "ism_sequence": "0", "post_dispatch_sequence": "0", "app_sequence": "0"
    });
    genesis::init_genesis_json(&mut c, &json).unwrap();
    for k in [[0u8, 2], [0, 4], [0, 5], [0, 6]] {
        assert_eq!(c.get(STORE_KEY, &k).unwrap(), Some(vec![0; 8]));
    }
    let exported = genesis::export_genesis(&mut c).unwrap();
    assert_eq!(exported.mailboxes.len(), 0);
    assert_eq!(exported.ism_sequence, 0);

    // Missing post-dispatch lists abort like Go's panic.
    let mut bad = json.clone();
    bad["post_dispatch_genesis"] = serde_json::json!({"igps": []});
    assert!(genesis::init_genesis_json(&mut c, &bad).is_err());
}

#[test]
fn dispatch_with_merkle_and_igp_hooks() {
    let bank = FakeBank::default();
    let app = RecordingApp::default();
    let mut deps = Deps::new(&bank);
    deps.apps.register(9, &app).unwrap();
    let mut ms = store();
    let mut c = ctx(&mut ms);
    let o = owner();

    let noop_ism = id_of(
        &exec(
            &mut c,
            &deps,
            &ismpb::MsgCreateNoopIsm { creator: o.clone() },
        )
        .unwrap(),
    );
    assert_eq!(noop_ism.module_type(), 0);
    let mailbox = id_of(
        &exec(
            &mut c,
            &deps,
            &pb::MsgCreateMailbox {
                owner: o.clone(),
                local_domain: 7,
                default_ism: noop_ism.to_string(),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    assert_eq!(mailbox.internal_id(), 0);
    let merkle = id_of(
        &exec(
            &mut c,
            &deps,
            &pdpb::MsgCreateMerkleTreeHook {
                owner: o.clone(),
                mailbox_id: mailbox.to_string(),
            },
        )
        .unwrap(),
    );
    assert_eq!((merkle.module_type(), merkle.internal_id()), (3, 0));
    let igp = id_of(
        &exec(
            &mut c,
            &deps,
            &pdpb::MsgCreateIgp {
                owner: o.clone(),
                denom: "utia".into(),
            },
        )
        .unwrap(),
    );
    assert_eq!((igp.module_type(), igp.internal_id()), (4, 1));
    exec(
        &mut c,
        &deps,
        &pdpb::MsgSetDestinationGasConfig {
            owner: o.clone(),
            igp_id: igp.to_string(),
            destination_gas_config: Some(pdpb::DestinationGasConfig {
                remote_domain: 1,
                gas_oracle: Some(pdpb::GasOracle {
                    token_exchange_rate: "10000000000".into(),
                    gas_price: "2".into(),
                }),
                gas_overhead: "100".into(),
            }),
        },
    )
    .unwrap();

    // Dispatch before hooks are set fails with hyperlane/2.
    let md = StandardHookMetadata {
        address: vec![1; 20],
        gas_limit: Int::from(50_i64),
        custom_hook_metadata: vec![],
    };
    let fee = Coins::new([Coin {
        denom: "utia".into(),
        amount: Int::from(1000_i64),
    }])
    .unwrap();
    let e = core::dispatch_message(
        &mut c,
        &deps,
        &mailbox,
        HexAddress([5; 32]),
        &fee,
        1,
        HexAddress([6; 32]),
        vec![],
        &md,
        None,
    )
    .unwrap_err();
    assert_eq!((e.codespace, e.code), ("hyperlane", 2));

    // Unknown hook ids are rejected.
    let e = exec(
        &mut c,
        &deps,
        &pb::MsgSetMailbox {
            owner: o.clone(),
            mailbox_id: mailbox.to_string(),
            required_hook: HexAddress::generate(&[0; 20], 3, 99).to_string(),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!((e.codespace, e.code), ("undefined", 1));

    exec(
        &mut c,
        &deps,
        &pb::MsgSetMailbox {
            owner: o.clone(),
            mailbox_id: mailbox.to_string(),
            required_hook: merkle.to_string(),
            default_hook: igp.to_string(),
            ..Default::default()
        },
    )
    .unwrap();

    bank.fund(&[1; 20], "utia", 10_000);
    c.events.take();
    let id = core::dispatch_message(
        &mut c,
        &deps,
        &mailbox,
        HexAddress([5; 32]),
        &fee,
        1,
        HexAddress([6; 32]),
        vec![0xaa],
        &md,
        None,
    )
    .unwrap();
    // (50 + 100) * 2 * 1e10 / 1e10 = 300.
    assert_eq!(bank.balance(&[1; 20], "utia"), Int::from(9_700_i64));
    let types: Vec<String> = c.events.take().into_iter().map(|e| e.r#type).collect();
    assert_eq!(
        types,
        [
            "hyperlane.core.v1.EventDispatch",
            "hyperlane.core.post_dispatch.v1.EventInsertedIntoTree",
            "hyperlane.core.post_dispatch.v1.EventGasPayment"
        ]
    );
    assert!(core::message_delivered(&mut c, 0, &id).unwrap());
    let mb = core::get_mailbox(&mut c, &mailbox).unwrap();
    assert_eq!(mb.message_sent, 1);
    let hook = post_dispatch::get_merkle_tree_hook(&mut c, 0)
        .unwrap()
        .unwrap();
    assert_eq!(hook.tree.unwrap().count, 1);
    let stored = post_dispatch::get_igp(&mut c, 1).unwrap().unwrap();
    assert_eq!(stored.claimable_fees.to_string(), "300utia");

    // Quote matches the charge.
    let q = core::quote_dispatch(
        &mut c,
        &deps,
        &mailbox,
        &HexAddress::default(),
        &md,
        &HyperlaneMessage {
            destination: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(q.to_string(), "300utia");

    // Max fee too low.
    let low = Coins::new([Coin {
        denom: "utia".into(),
        amount: Int::from(10_i64),
    }])
    .unwrap();
    assert!(
        core::dispatch_message(
            &mut c,
            &deps,
            &mailbox,
            HexAddress([5; 32]),
            &low,
            1,
            HexAddress([6; 32]),
            vec![],
            &md,
            None
        )
        .is_err()
    );

    // Claim by a non-owner fails, by the owner pays out.
    assert!(
        exec(
            &mut c,
            &deps,
            &pdpb::MsgClaim {
                sender: acc_address_string(&[2; 20]),
                igp_id: igp.to_string()
            }
        )
        .is_err()
    );
    c.events.take();
    exec(
        &mut c,
        &deps,
        &pdpb::MsgClaim {
            sender: o.clone(),
            igp_id: igp.to_string(),
        },
    )
    .unwrap();
    assert_eq!(bank.balance(&[1; 20], "utia"), Int::from(10_000_i64));
    let ev = c.events.take();
    assert_eq!(ev[0].attributes[0].key, "amount");
    assert_eq!(ev[0].attributes[0].value, "\"\"");
}

fn incoming(recipient: HexAddress, message_index: u32) -> HyperlaneMessage {
    HyperlaneMessage {
        version: 3,
        nonce: message_index,
        origin: 1,
        sender: HexAddress([3; 32]),
        destination: 7,
        recipient,
        body: vec![1],
    }
}

fn setup_mailbox(c: &mut Context<'_>, deps: &Deps<'_>, ism: HexAddress) -> HexAddress {
    core::create_mailbox(c, deps, &owner(), 7, ism, None, None).unwrap()
}

#[test]
fn process_with_noop_and_routing_isms() {
    let bank = FakeBank::default();
    let app = RecordingApp::default();
    let mut deps = Deps::new(&bank);
    deps.apps.register(9, &app).unwrap();
    let mut ms = store();
    let mut c = ctx(&mut ms);
    let noop = ism::create_noop_ism(&mut c, &deps, &owner()).unwrap();
    let mailbox = setup_mailbox(&mut c, &deps, noop);
    let recipient = HexAddress::generate(&[0; 20], 9, 1);

    let msg = incoming(recipient, 0);
    let hexmsg = format!("0x{}", hex::encode(msg.bytes()));
    let gas0 = c.gas.consumed();
    exec(
        &mut c,
        &deps,
        &pb::MsgProcessMessage {
            mailbox_id: mailbox.to_string(),
            relayer: owner(),
            metadata: String::new(),
            message: hexmsg.clone(),
        },
    )
    .unwrap();
    assert!(c.gas.consumed() - gas0 > 10_000);
    assert_eq!(app.handled.borrow().len(), 1);
    assert_eq!(
        core::get_mailbox(&mut c, &mailbox)
            .unwrap()
            .message_received,
        1
    );
    // Replay is rejected.
    let e = core::process_message(&mut c, &deps, mailbox, &msg.bytes(), &[]).unwrap_err();
    assert!(e.log.contains("already received"));
    // Wrong destination / version.
    let mut m2 = incoming(recipient, 1);
    m2.destination = 8;
    assert!(core::process_message(&mut c, &deps, mailbox, &m2.bytes(), &[]).is_err());
    let mut m3 = incoming(recipient, 2);
    m3.version = 1;
    assert!(core::process_message(&mut c, &deps, mailbox, &m3.bytes(), &[]).is_err());
    assert!(
        exec(
            &mut c,
            &deps,
            &pb::MsgProcessMessage {
                mailbox_id: mailbox.to_string(),
                relayer: owner(),
                metadata: String::new(),
                message: String::new(),
            }
        )
        .is_err()
    );

    // Routing ISM: domain 1 -> noop; unknown route ISM rejected with ism/7.
    let e = ism::create_routing_ism(
        &mut c,
        &deps,
        &owner(),
        vec![Route {
            ism: HexAddress::generate(&[0; 20], 0, 77),
            domain: 1,
        }],
    )
    .unwrap_err();
    assert_eq!((e.codespace, e.code), ("ism", 7));
    let e = ism::create_routing_ism(
        &mut c,
        &deps,
        &owner(),
        vec![
            Route {
                ism: noop,
                domain: 1,
            },
            Route {
                ism: noop,
                domain: 1,
            },
        ],
    )
    .unwrap_err();
    assert_eq!((e.codespace, e.code), ("ism", 11));
    let routing = ism::create_routing_ism(&mut c, &deps, &owner(), vec![]).unwrap();
    assert_eq!(routing.module_type(), 1);
    let m4 = incoming(recipient, 4);
    let e = core::verify(&mut c, &deps, &routing, &[], &m4).unwrap_err();
    assert_eq!((e.codespace, e.code), ("ism", 8));
    ism::set_routing_ism_domain(
        &mut c,
        &deps,
        &routing,
        &owner(),
        Route {
            ism: noop,
            domain: 1,
        },
    )
    .unwrap();
    assert!(core::verify(&mut c, &deps, &routing, &[], &m4).unwrap());
    let e = ism::set_routing_ism_domain(
        &mut c,
        &deps,
        &routing,
        &acc_address_string(&[9; 20]),
        Route {
            ism: noop,
            domain: 2,
        },
    )
    .unwrap_err();
    assert_eq!((e.codespace, e.code), ("ism", 9));
    ism::remove_routing_ism_domain(&mut c, &routing, &owner(), 1).unwrap();
    assert!(core::verify(&mut c, &deps, &routing, &[], &m4).is_err());
    let e = ism::update_routing_ism_owner(&mut c, &routing, &owner(), "", false).unwrap_err();
    assert_eq!((e.codespace, e.code), ("ism", 10));
    ism::update_routing_ism_owner(&mut c, &routing, &owner(), "", true).unwrap();
    // Noop ISM is not a routing ISM.
    let e = ism::remove_routing_ism_domain(&mut c, &noop, &owner(), 1).unwrap_err();
    assert_eq!((e.codespace, e.code), ("ism", 6));
}

/// Runs `f` like a transaction: state changes are discarded on error.
fn tx<T>(c: &mut Context<'_>, f: impl FnOnce(&mut Context<'_>) -> Result<T>) -> Result<T> {
    let cp = c.branch();
    let r = f(c);
    if r.is_ok() {
        c.write(cp);
    } else {
        c.discard(cp);
    }
    r
}

fn eth_address(sk: &SigningKey) -> [u8; 20] {
    let pk = sk.verifying_key().to_sec1_point(false);
    let h = keccak256(&[&pk.as_bytes()[1..]]);
    h[12..].try_into().unwrap()
}

fn sign(sk: &SigningKey, digest: &[u8; 32]) -> Vec<u8> {
    let (sig, rid) = sk.sign_prehash_recoverable(digest);
    let mut v = sig.to_bytes().to_vec();
    v.push(rid.to_byte() + 27);
    v
}

fn edge_signature(hash: &[u8; 32], wire_id: u8) -> ([u8; 20], Vec<u8>) {
    let mut raw = vec![0u8; 65];
    raw[31] = 4;
    raw[63] = 4;
    raw[64] = wire_id;
    let signature = Signature::from_slice(&raw[..64]).unwrap();
    let recovery_id = RecoveryId::from_byte(wire_id - 27).unwrap();
    let key = VerifyingKey::recover_from_prehash(hash, &signature, recovery_id).unwrap();
    let point = key.to_sec1_point(false);
    let hash = keccak256(&[&point.as_bytes()[1..]]);
    (hash[12..].try_into().unwrap(), raw)
}

#[test]
fn validator_announcement_recovery_id_version_boundary() {
    let hash = [0x42; 32];
    let mut verify_store = store();
    let mut verify_ctx = ctx(&mut verify_store);
    for wire_id in [29, 30] {
        let (validator, signature) = edge_signature(&hash, wire_id);
        let validators = [format!("0x{}", hex::encode(validator))];
        assert!(
            ism::verify_multisig_v1_1(&validators, 1, std::slice::from_ref(&signature), &hash)
                .unwrap()
        );
        let error = ism::verify_multisig(
            &mut verify_ctx,
            &validators,
            1,
            std::slice::from_ref(&signature),
            &hash,
        )
        .unwrap_err();
        assert_eq!(
            error.log,
            "failed to recover validator signature: invalid signature recovery id"
        );
    }

    for app_version in [9, 10] {
        let bank = FakeBank::default();
        let deps = Deps::new(&bank);
        let mut ms = store();
        let mut c = ctx(&mut ms);
        c.consensus_params.version = Some(
            celestia_proto::celestia_core_proto::tendermint::types::VersionParams {
                app: app_version,
            },
        );
        let noop = ism::create_noop_ism(&mut c, &deps, &owner()).unwrap();
        let mailbox = setup_mailbox(&mut c, &deps, noop);
        c.events.take();

        for wire_id in [29, 30] {
            let location = format!("s3://edge-{wire_id}");
            let digest = ism::announcement_digest(&location, 7, &mailbox.0);
            let (validator, sig) = edge_signature(&eth_signing_hash(&digest), wire_id);
            let result = exec(
                &mut c,
                &deps,
                &ismpb::MsgAnnounceValidator {
                    validator: format!("0x{}", hex::encode(validator)),
                    storage_location: location.clone(),
                    signature: format!("0x{}", hex::encode(sig)),
                    mailbox_id: mailbox.to_string(),
                    creator: owner(),
                },
            );
            if app_version == 9 {
                result.unwrap();
                assert_eq!(
                    c.events
                        .take()
                        .into_iter()
                        .map(|event| event.r#type)
                        .collect::<Vec<_>>(),
                    ["hyperlane.core.interchain_security.v1.EventAnnounceStorageLocation"]
                );
                assert_eq!(
                    ism::storage_locations(&mut c, mailbox.internal_id(), &validator).unwrap(),
                    [location]
                );
            } else {
                let error = result.unwrap_err();
                assert_eq!((error.codespace, error.code), ("ism", 5));
                assert_eq!(
                    error.log,
                    "invalid signature recovery id: invalid signature"
                );
                assert!(c.events.take().is_empty());
                assert!(
                    ism::storage_locations(&mut c, mailbox.internal_id(), &validator)
                        .unwrap()
                        .is_empty()
                );
            }
        }

        let location = "s3://canonical";
        let digest = ism::announcement_digest(location, 7, &mailbox.0);
        let (validator, sig) = edge_signature(&eth_signing_hash(&digest), 27);
        exec(
            &mut c,
            &deps,
            &ismpb::MsgAnnounceValidator {
                validator: format!("0x{}", hex::encode(validator)),
                storage_location: location.into(),
                signature: format!("0x{}", hex::encode(sig)),
                mailbox_id: mailbox.to_string(),
                creator: owner(),
            },
        )
        .unwrap();
        assert_eq!(
            ism::storage_locations(&mut c, mailbox.internal_id(), &validator).unwrap(),
            [location]
        );
    }
}

/// From v12, a multisig ISM has at most 100 validators. Verification checks
/// the count first, for ISMs stored before the limit. v11 has no limit.
#[test]
fn multisig_validator_limit_starts_at_v12() {
    let bank = FakeBank::default();
    let deps = Deps::new(&bank);
    let validators = |count: u8| -> Vec<String> {
        (0..count)
            .map(|i| format!("0x{}", hex::encode([i; 20])))
            .collect()
    };
    let too_many = "validator count 101 exceeds maximum of 100";
    for (app, limited) in [(11, false), (12, true)] {
        let mut ms = store();
        let mut c = ctx(&mut ms);
        c.consensus_params.version =
            Some(celestia_proto::celestia_core_proto::tendermint::types::VersionParams { app });
        for merkle_root in [false, true] {
            let mut create = |count, threshold| {
                ism::create_multisig_ism(
                    &mut c,
                    &deps,
                    merkle_root,
                    &owner(),
                    validators(count),
                    threshold,
                )
            };
            create(100, 1).unwrap();
            let over = create(101, 1);
            if limited {
                let e = over.unwrap_err();
                assert_eq!((e.codespace, e.code), ("ism", 2));
                assert!(e.log.contains(too_many), "{}", e.log);
            } else {
                over.unwrap();
            }
            // The threshold is checked before the count.
            let e = create(101, 102).unwrap_err();
            assert!(e.log.contains("less than threshold"), "{}", e.log);
        }
        let mut verify = |count| {
            ism::verify_multisig(&mut c, &validators(count), 1, &[], &[0; 32])
                .unwrap_err()
                .log
        };
        let no_signatures = "threshold can not be reached";
        assert_eq!(verify(100), no_signatures);
        assert_eq!(verify(101), if limited { too_many } else { no_signatures });
    }
}

/// From v12, each public key recovery costs 36,000 gas, charged before it
/// runs. Signatures past the threshold are not recovered.
#[test]
fn signature_recovery_gas_starts_at_v12() {
    let mut keys: Vec<SigningKey> = (1u8..=3)
        .map(|i| SigningKey::from_slice(&[i; 32]).unwrap())
        .collect();
    keys.sort_by_key(eth_address);
    let digest = [0x42; 32];
    let validators: Vec<String> = keys
        .iter()
        .map(|k| format!("0x{}", hex::encode(eth_address(k))))
        .collect();
    let signatures: Vec<_> = keys.iter().map(|k| sign(k, &digest)).collect();
    let stranger = sign(&SigningKey::from_slice(&[9; 32]).unwrap(), &digest);
    let unknown_first = vec![stranger, signatures[0].clone()];

    for (app, recovery) in [(10, 0), (11, 0), (12, 36_000)] {
        let mut ms = store();
        let mut c = ctx(&mut ms);
        c.consensus_params.version =
            Some(celestia_proto::celestia_core_proto::tendermint::types::VersionParams { app });
        let mut gas = |signatures: &[Vec<u8>], accepted: bool| {
            let before = c.gas.consumed();
            let verified = ism::verify_multisig(&mut c, &validators, 2, signatures, &digest);
            assert_eq!(verified.unwrap(), accepted);
            c.gas.consumed() - before
        };
        assert_eq!(gas(&signatures, true), 2 * recovery, "v{app}");
        assert_eq!(gas(&unknown_first, false), recovery, "v{app}");
    }
}

#[test]
fn multisig_ism_recovery_id_version_boundary() {
    let mut ms = store();
    let mut c = ctx(&mut ms);
    let message = incoming(HexAddress::generate(&[0; 20], 9, 1), 0);
    let hook = [4u8; 32];
    let root = [8u8; 32];

    for wire_id in [29, 30] {
        let message_id_digest =
            ism::checkpoint_digest(message.origin, &hook, &root, 3, &message.id().0);
        let (validator, signature) = edge_signature(&message_id_digest, wire_id);
        let validators = vec![format!("0x{}", hex::encode(validator))];
        let message_id = ism::Ism::MessageIdMultisig {
            id: HexAddress::generate(&[0; 20], 0, 0),
            owner: owner(),
            validators: validators.clone(),
            threshold: 1,
        };
        let mut message_id_metadata = Vec::new();
        message_id_metadata.extend_from_slice(&hook);
        message_id_metadata.extend_from_slice(&root);
        message_id_metadata.extend_from_slice(&3u32.to_be_bytes());
        message_id_metadata.extend_from_slice(&signature);

        let proof = [[0u8; 32]; x_hyperlane::util::TREE_DEPTH];
        let signed_root = branch_root(message.id().0, &proof, 0);
        let merkle_digest =
            ism::checkpoint_digest(message.origin, &hook, &signed_root, 0, &message.id().0);
        let (validator, signature) = edge_signature(&merkle_digest, wire_id);
        let merkle_root = ism::Ism::MerkleRootMultisig {
            id: HexAddress::generate(&[0; 20], 0, 1),
            owner: owner(),
            validators: vec![format!("0x{}", hex::encode(validator))],
            threshold: 1,
        };
        let mut merkle_metadata = Vec::new();
        merkle_metadata.extend_from_slice(&hook);
        merkle_metadata.extend_from_slice(&0u32.to_be_bytes());
        merkle_metadata.extend_from_slice(&message.id().0);
        for branch in proof {
            merkle_metadata.extend_from_slice(&branch);
        }
        merkle_metadata.extend_from_slice(&0u32.to_be_bytes());
        merkle_metadata.extend_from_slice(&signature);

        for (app_version, accepted) in [(9, true), (10, false)] {
            c.consensus_params.version = Some(
                celestia_proto::celestia_core_proto::tendermint::types::VersionParams {
                    app: app_version,
                },
            );
            for (handler, metadata) in [
                (&message_id, message_id_metadata.as_slice()),
                (&merkle_root, merkle_metadata.as_slice()),
            ] {
                let result = handler.verify(&mut c, metadata, &message);
                if accepted {
                    assert!(result.unwrap());
                } else {
                    assert_eq!(
                        result.unwrap_err().log,
                        "failed to recover validator signature: invalid signature recovery id"
                    );
                }
            }
        }
    }
}

#[test]
fn message_id_multisig_and_announce() {
    let bank = FakeBank::default();
    let app = RecordingApp::default();
    let mut deps = Deps::new(&bank);
    deps.apps.register(9, &app).unwrap();
    let mut ms = store();
    let mut c = ctx(&mut ms);

    let mut keys: Vec<SigningKey> = (1u8..=3)
        .map(|i| SigningKey::from_slice(&[i; 32]).unwrap())
        .collect();
    keys.sort_by_key(eth_address);
    let validators: Vec<String> = keys
        .iter()
        .map(|k| format!("0x{}", hex::encode(eth_address(k))))
        .collect();

    // Unsorted validators are rejected with ism/2.
    let mut unsorted = validators.clone();
    unsorted.reverse();
    let e = ism::create_multisig_ism(&mut c, &deps, false, &owner(), unsorted, 2).unwrap_err();
    assert_eq!((e.codespace, e.code), ("ism", 2));
    let multisig =
        ism::create_multisig_ism(&mut c, &deps, false, &owner(), validators.clone(), 2).unwrap();
    assert_eq!(multisig.module_type(), 5);
    // The failed creation consumed sequence 0.
    assert_eq!(multisig.internal_id(), 1);

    let mailbox = setup_mailbox(&mut c, &deps, multisig);
    let recipient = HexAddress::generate(&[0; 20], 9, 1);
    let msg = incoming(recipient, 0);
    let hook = [4u8; 32];
    let root = [8u8; 32];
    let digest = ism::checkpoint_digest(msg.origin, &hook, &root, 3, &msg.id().0);
    let mut metadata = Vec::new();
    metadata.extend_from_slice(&hook);
    metadata.extend_from_slice(&root);
    metadata.extend_from_slice(&3u32.to_be_bytes());
    let one_sig = {
        let mut m = metadata.clone();
        m.extend(sign(&keys[0], &digest));
        m
    };
    let e = tx(&mut c, |c| {
        core::process_message(c, &deps, mailbox, &msg.bytes(), &one_sig)
    })
    .unwrap_err();
    assert!(e.log.contains("threshold"));
    // Out-of-order signatures do not verify.
    let mut wrong = metadata.clone();
    wrong.extend(sign(&keys[2], &digest));
    wrong.extend(sign(&keys[0], &digest));
    let e = tx(&mut c, |c| {
        core::process_message(c, &deps, mailbox, &msg.bytes(), &wrong)
    })
    .unwrap_err();
    assert!(e.log.contains("ism verification failed"));
    metadata.extend(sign(&keys[0], &digest));
    metadata.extend(sign(&keys[2], &digest));
    core::process_message(&mut c, &deps, mailbox, &msg.bytes(), &metadata).unwrap();
    assert_eq!(app.handled.borrow().len(), 1);

    // Validator announcement.
    let location = "s3://bucket";
    let ad = ism::announcement_digest(location, 7, &mailbox.0);
    let sig = sign(&keys[1], &eth_signing_hash(&ad));
    let announce = |c: &mut Context<'_>, loc: &str, sig: &[u8]| {
        exec(
            c,
            &deps,
            &ismpb::MsgAnnounceValidator {
                validator: format!("0x{}", hex::encode(eth_address(&keys[1]))),
                storage_location: loc.into(),
                signature: format!("0x{}", hex::encode(sig)),
                mailbox_id: mailbox.to_string(),
                creator: owner(),
            },
        )
    };
    announce(&mut c, location, &sig).unwrap();
    let e = announce(&mut c, location, &sig).unwrap_err();
    assert_eq!((e.codespace, e.code), ("ism", 3));
    let e = announce(&mut c, "other", &sig).unwrap_err();
    assert_eq!((e.codespace, e.code), ("ism", 5));
    let ad2 = ism::announcement_digest("other", 7, &mailbox.0);
    announce(&mut c, "other", &sign(&keys[1], &eth_signing_hash(&ad2))).unwrap();
    assert_eq!(
        ism::storage_locations(&mut c, 0, &eth_address(&keys[1])).unwrap(),
        ["s3://bucket", "other"]
    );
    let exported = ism::export_genesis(&mut c).unwrap();
    assert_eq!(exported.validator_storage_locations.len(), 2);
    assert_eq!(exported.validator_storage_locations[1].index, 1);
}

#[test]
fn igp_owner_and_noop_hook() {
    let bank = FakeBank::default();
    let deps = Deps::new(&bank);
    let mut ms = store();
    let mut c = ctx(&mut ms);
    let igp = post_dispatch::create_igp(&mut c, &deps, &owner(), "utia").unwrap();
    assert!(post_dispatch::create_igp(&mut c, &deps, &owner(), "u").is_err());
    let e = post_dispatch::set_igp_owner(&mut c, &owner(), &igp, "bad", false).unwrap_err();
    assert_eq!((e.codespace, e.code), ("post_dispatch", 5));
    post_dispatch::set_igp_owner(&mut c, &owner(), &igp, &acc_address_string(&[2; 20]), false)
        .unwrap();
    let noop = post_dispatch::create_noop_hook(&mut c, &deps, &owner()).unwrap();
    assert!(core::post_dispatch_hook_exists(&mut c, &deps, &noop).unwrap());
    let missing = HexAddress::generate(&[0; 20], 0, 50);
    let e = core::post_dispatch_hook_exists(&mut c, &deps, &missing).unwrap_err();
    assert_eq!((e.codespace, e.code), ("post_dispatch", 3));
    let e = post_dispatch::create_merkle_tree_hook(&mut c, &deps, &owner(), &missing).unwrap_err();
    assert_eq!((e.codespace, e.code), ("post_dispatch", 1));
    let gs = post_dispatch::export_genesis(&mut c).unwrap();
    assert_eq!((gs.igps.len(), gs.noop_hooks.len()), (1, 1));
}
