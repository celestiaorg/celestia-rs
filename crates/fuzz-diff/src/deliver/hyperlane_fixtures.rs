//! Generator of the `hyperlane-boundaries` scripted `deliver` fixtures:
//! Hyperlane handler outcomes of the F1.3 message review
//! (`crates/fuzz-diff/msg-review.tsv`) that need a mailbox, ISM, hook and
//! token layout the random generator does not build.
//!
//! Block 0 creates a noop and a routing ISM, a noop hook and an IGP,
//! mailboxes without a required hook, with a required hook only, with
//! both hooks, and with default ISM ids whose type does not match the
//! stored ISM, then collateral and synthetic tokens with an enrolled remote
//! router. Hyperlane ids are deterministic (`util.HexAddress`: the router
//! name, the module type and the router's sequence), and the recorded
//! scenarios hold no Hyperlane objects, so the script names them up front.
//! Block 1 processes incoming messages and sends remote transfers that fail
//! in the ISM, warp and hook paths.
//!
//! The tests compare the committed fixtures with this generator. To
//! regenerate it, run the tests with `FUZZ_DIFF_BLESS_FIXTURES=1`.

use celestia_proto::Any;

use super::accounts;
use super::script_fixtures::{Fixture, Tx, fail, ok, render, utia};

/// Signs every Hyperlane transaction.
const OWNER: usize = 4;
/// Local domain of every mailbox.
const LOCAL: u32 = 77;
/// The remote domain and its enrolled router.
const REMOTE: u32 = 88;
const ROUTER: [u8; 32] = {
    let mut r = [0u8; 32];
    r[30] = 0xb0;
    r[31] = 0xc0;
    r
};
/// The distribution module account: blocked from receiving funds.
const DISTRIBUTION: [u8; 20] = [
    0x93, 0x35, 0x48, 0x45, 0x03, 0x02, 0x74, 0xcd, 0x4b, 0xf1, 0x68, 0x6a, 0xbd, 0x60, 0xab, 0x28,
    0xec, 0x52, 0xe1, 0xa7,
];

/// `util.GenerateHexAddress`: a 20-byte router name, the module type and
/// the router's sequence.
fn id(router: &str, module_type: u32, seq: u64) -> String {
    let mut b = [0u8; 32];
    b[..router.len()].copy_from_slice(router.as_bytes());
    b[20..24].copy_from_slice(&module_type.to_be_bytes());
    b[24..].copy_from_slice(&seq.to_be_bytes());
    format!("0x{}", hex::encode(b))
}

fn ism(module_type: u32, seq: u64) -> String {
    id("router_ism", module_type, seq)
}

fn hook(module_type: u32, seq: u64) -> String {
    id("router_post_dispatch", module_type, seq)
}

fn mailbox(seq: u64) -> String {
    id("hyperlane", 0, seq)
}

fn token(module_type: u32, seq: u64) -> String {
    id("router_app", module_type, seq)
}

/// Raw bytes of a `0x` id.
fn raw(id: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(&hex::decode(&id[2..]).unwrap_or_else(|_| vec![0; 32]));
    out
}

/// A version 3 message from the remote router to `recipient` carrying a
/// warp payload: a 20-byte account (zero-padded) and a uint256 amount.
fn message(nonce: u32, recipient: &str, account: &[u8], amount: [u8; 32]) -> String {
    let mut m = vec![3u8];
    m.extend_from_slice(&nonce.to_be_bytes());
    m.extend_from_slice(&REMOTE.to_be_bytes());
    m.extend_from_slice(&ROUTER);
    m.extend_from_slice(&LOCAL.to_be_bytes());
    m.extend_from_slice(&raw(recipient));
    let mut to = [0u8; 32];
    to[12..].copy_from_slice(&account[..20]);
    m.extend_from_slice(&to);
    m.extend_from_slice(&amount);
    format!("0x{}", hex::encode(m))
}

fn amount(n: u8) -> [u8; 32] {
    let mut a = [0u8; 32];
    a[31] = n;
    a
}

#[expect(
    clippy::too_many_lines,
    reason = "the hyperlane fixture blocks in order, as one table"
)]
fn blocks(chain: &Chain) -> Vec<(&'static str, Vec<Tx>)> {
    use celestia_proto::hyperlane::core::interchain_security::v1 as isms;
    use celestia_proto::hyperlane::core::post_dispatch::v1 as pd;
    use celestia_proto::hyperlane::core::v1 as core;
    use celestia_proto::hyperlane::warp::v1 as warp;
    let accts = accounts(0);
    let me = accts[OWNER].acc.clone();
    let noop_ism = ism(0, 0);
    let routing_ism = ism(1, 1);
    let noop_hook = hook(0, 0);
    let igp = hook(4, 1);
    let create_mailbox = |default_ism: String, required_hook: &str, default_hook: &str| {
        ok(
            OWNER,
            Any::pack(&core::MsgCreateMailbox {
                owner: me.clone(),
                local_domain: LOCAL,
                default_ism,
                default_hook: default_hook.into(),
                required_hook: required_hook.into(),
            }),
        )
    };
    // Mailbox 0: no hooks; 1: a required hook only; 2: both hooks; 3: a noop
    // type id naming the routing ISM; 4: a routing type id naming the noop
    // ISM; 5: the routing ISM, which has no routes.
    let mut setup = vec![
        ok(
            OWNER,
            Any::pack(&isms::MsgCreateNoopIsm {
                creator: me.clone(),
            }),
        ),
        ok(
            OWNER,
            Any::pack(&isms::MsgCreateRoutingIsm {
                creator: me.clone(),
                routes: Vec::new(),
            }),
        ),
        ok(
            OWNER,
            Any::pack(&pd::MsgCreateNoopHook { owner: me.clone() }),
        ),
        ok(
            OWNER,
            Any::pack(&pd::MsgCreateIgp {
                owner: me.clone(),
                denom: "utia".into(),
            }),
        ),
        create_mailbox(noop_ism.clone(), "", ""),
        create_mailbox(noop_ism.clone(), &noop_hook, ""),
        create_mailbox(noop_ism.clone(), &noop_hook, &noop_hook),
        create_mailbox(ism(0, 1), "", ""),
        create_mailbox(ism(1, 0), "", ""),
        create_mailbox(routing_ism, "", ""),
    ];
    // Token 0: collateral on mailbox 0; 1: synthetic on mailbox 0; 2:
    // collateral on mailbox 1; 3: collateral on mailbox 2. Tokens 4 to 6
    // (synthetic) receive on mailboxes 3 to 5: a recipient must belong to
    // the processing mailbox before its ISM runs.
    let tokens = [
        (token(1, 0), mailbox(0)),
        (token(2, 1), mailbox(0)),
        (token(1, 2), mailbox(1)),
        (token(1, 3), mailbox(2)),
    ];
    for (id, origin_mailbox) in &tokens {
        let msg = if id == &tokens[1].0 {
            Any::pack(&warp::MsgCreateSyntheticToken {
                owner: me.clone(),
                origin_mailbox: origin_mailbox.clone(),
            })
        } else {
            Any::pack(&warp::MsgCreateCollateralToken {
                owner: me.clone(),
                origin_mailbox: origin_mailbox.clone(),
                origin_denom: "utia".into(),
            })
        };
        setup.push(ok(OWNER, msg));
    }
    for k in 3..6 {
        setup.push(ok(
            OWNER,
            Any::pack(&warp::MsgCreateSyntheticToken {
                owner: me.clone(),
                origin_mailbox: mailbox(k),
            }),
        ));
    }
    for (id, _) in &tokens {
        setup.push(ok(
            OWNER,
            Any::pack(&warp::MsgEnrollRemoteRouter {
                owner: me.clone(),
                token_id: id.clone(),
                remote_router: Some(warp::RemoteRouter {
                    receiver_domain: REMOTE,
                    receiver_contract: format!("0x{}", hex::encode(ROUTER)),
                    gas: "0".into(),
                }),
            }),
        ));
    }
    // The gas config omitted: a nil dereference after the owner check.
    setup.push(fail(
        OWNER,
        Any::pack(&pd::MsgSetDestinationGasConfig {
            owner: me.clone(),
            igp_id: igp.clone(),
            destination_gas_config: None,
        }),
        "undefined",
        111_222,
        "panic",
    ));
    // The amount omitted: `Int.IsZero` on a nil Int.
    setup.push(fail(
        OWNER,
        Any::pack(&pd::MsgPayForGas {
            sender: me.clone(),
            igp_id: igp,
            message_id: mailbox(9),
            destination_domain: REMOTE,
            gas_limit: "1".into(),
            amount: None,
        }),
        "undefined",
        111_222,
        "panic",
    ));

    let process = |mailbox_id: String, message: String| {
        Any::pack(&core::MsgProcessMessage {
            mailbox_id,
            relayer: me.clone(),
            metadata: String::new(),
            message,
        })
    };
    let synthetic = &tokens[1].0;
    let max = [0xffu8; 32];
    let mut incoming = vec![
        fail(
            OWNER,
            process(
                mailbox(3),
                message(0, &token(2, 4), &accts[OWNER].addr, amount(1)),
            ),
            "ism",
            1,
            "Verify should not be called on RoutingISM: unexpected error",
        ),
        fail(
            OWNER,
            process(
                mailbox(4),
                message(0, &token(2, 5), &accts[OWNER].addr, amount(1)),
            ),
            "ism",
            6,
            "invalid ism type",
        ),
        fail(
            OWNER,
            process(
                mailbox(5),
                message(0, &token(2, 6), &accts[OWNER].addr, amount(1)),
            ),
            "ism",
            8,
            "no route found",
        ),
        fail(
            OWNER,
            process(
                mailbox(0),
                message(1, &tokens[0].0, &accts[OWNER].addr, amount(1)),
            ),
            "warp",
            1,
            "not enough collateral",
        ),
        fail(
            OWNER,
            process(mailbox(0), message(2, synthetic, &DISTRIBUTION, amount(1))),
            "sdk",
            4,
            "is not allowed to receive funds: unauthorized",
        ),
        ok(
            OWNER,
            process(mailbox(0), message(3, synthetic, &accts[OWNER].addr, max)),
        ),
        fail(
            OWNER,
            process(mailbox(0), message(4, synthetic, &accts[OWNER].addr, max)),
            "undefined",
            111_222,
            "panic",
        ),
    ];
    let transfer = |token_id: &str, amount: &str, custom_hook_id: String| {
        Any::pack(&warp::MsgRemoteTransfer {
            sender: me.clone(),
            token_id: token_id.into(),
            destination_domain: REMOTE,
            recipient: format!("0x{}", hex::encode(ROUTER)),
            amount: amount.into(),
            custom_hook_id,
            gas_limit: "0".into(),
            max_fee: Some(utia("0")),
            custom_hook_metadata: String::new(),
        })
    };
    incoming.extend([
        fail(
            OWNER,
            transfer(&tokens[0].0, "1", String::new()),
            "hyperlane",
            2,
            "required hook not set",
        ),
        fail(
            OWNER,
            transfer(&tokens[2].0, "1", String::new()),
            "hyperlane",
            3,
            "default hook not set",
        ),
        fail(
            OWNER,
            transfer(&tokens[3].0, "1", hook(0, 99)),
            "post_dispatch",
            3,
            "hook does not exist or isn't registered",
        ),
        fail(
            OWNER,
            transfer(&tokens[3].0, "", String::new()),
            "undefined",
            111_222,
            "panic",
        ),
    ]);
    vec![
        ("ISMs, hooks, mailboxes, tokens and remote routers", setup),
        ("incoming messages and remote transfers that fail", incoming),
        (
            "fibre escrows in the synthetic token's denom",
            fibre_escrows(chain, &me, &tokens[1].0),
        ),
    ]
}

/// The recorded scenario: its chain id and a time shortly before block 0.
struct Chain {
    id: &'static str,
    time: i64,
}

/// Signs payment promises and holds an escrow in the synthetic denom.
const PROMISER: usize = 5;

/// Fibre escrow outcomes in a non-utia denom: the minted synthetic token
/// backs a deposit into a utia escrow (`Coin.Add` panics) and a new escrow
/// whose promises panic in `IsGTE` against the utia payment.
fn fibre_escrows(chain: &Chain, owner: &str, synthetic: &str) -> Vec<Tx> {
    use celestia_proto::celestia::fibre::v1 as fibre;
    use celestia_proto::cosmos::bank::v1beta1 as bank;
    use celestia_proto::cosmos::base::v1beta1::Coin;
    let accts = accounts(0);
    let denom = format!("hyperlane/{synthetic}");
    let coin = |amount: &str| Coin {
        denom: denom.clone(),
        amount: amount.into(),
    };
    let deposit = |signer: &str, amount: Coin| {
        Any::pack(&fibre::MsgDepositToEscrow {
            signer: signer.into(),
            amount: Some(amount),
        })
    };
    let promiser = &accts[PROMISER];
    // Version 0, 18 zero bytes, then a 10-byte user ID.
    let mut namespace = vec![0u8; 19];
    namespace.extend_from_slice(b"hyperlane0");
    let mut promise = fibre::PaymentPromise {
        chain_id: chain.id.into(),
        height: 1,
        namespace,
        blob_size: 1,
        blob_version: 0,
        commitment: vec![1; 32],
        creation_timestamp: Some(protobuf_wkt::Timestamp {
            seconds: chain.time,
            nanos: 0,
        }),
        signer_public_key: Some(celestia_proto::cosmos::crypto::secp256k1::PubKey {
            key: promiser.key.pub_key.to_vec(),
        }),
        signature: Vec::new(),
    };
    let sign_bytes = x_fibre::promise::sign_bytes(&promise).unwrap_or_default();
    promise.signature = promiser
        .key
        .secret
        .and_then(|secret| crypto::secp256k1::sign(&secret, &sign_bytes).ok())
        .map(|sig| sig.to_vec())
        .unwrap_or_default();
    let mut short_key = promise.clone();
    short_key.signer_public_key =
        Some(celestia_proto::cosmos::crypto::secp256k1::PubKey { key: vec![2; 32] });
    let timeout = |payment_promise| {
        Any::pack(&fibre::MsgPaymentPromiseTimeout {
            signer: promiser.acc.clone(),
            payment_promise: Some(payment_promise),
        })
    };
    vec![
        ok(
            OWNER,
            Any::pack(&bank::MsgSend {
                from_address: owner.into(),
                to_address: promiser.acc.clone(),
                amount: vec![coin("10")],
            }),
        ),
        ok(OWNER, deposit(owner, utia("1000"))),
        fail(
            OWNER,
            deposit(owner, coin("1")),
            "undefined",
            111_222,
            "panic",
        ),
        ok(PROMISER, deposit(&promiser.acc, coin("5"))),
        fail(PROMISER, timeout(promise), "undefined", 111_222, "panic"),
        fail(
            PROMISER,
            timeout(short_key),
            "sdk",
            8,
            "signer public key must be 33 bytes, got 32: invalid pubkey",
        ),
    ]
}

/// Every hyperlane-boundaries fixture.
pub(super) fn fixtures() -> Vec<Fixture> {
    let header = |scenario: &str| {
        format!(
            "Hyperlane boundaries: ISM, warp and hook failures on a scripted mailbox, ISM\n\
             and token layout. Run with DELIVER_SCRIPT_AT=1 (crates/fuzz-diff/coverage.sh).\n\
             {scenario}"
        )
    };
    let mut out = Vec::new();
    for (name, scenario, chain) in [
        (
            "hyperlane-boundaries",
            "Scenario `gov` (app version 10).",
            Chain {
                id: "rs-devnet-1",
                time: 1_791_965_200,
            },
        ),
        (
            "hyperlane-boundaries-v11",
            "Scenario `upgrade` at app version 11.",
            Chain {
                id: "test",
                time: 1_791_967_000,
            },
        ),
    ] {
        let (script, expected) = render(&header(scenario), blocks(&chain));
        out.push(Fixture {
            name,
            script,
            expected,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_follow_go_generate_hex_address() {
        // hyperlane-cosmos util.GenerateHexAddress("router_ism", 1, 1).
        assert_eq!(
            ism(1, 1),
            "0x726f757465725f69736d00000000000000000000000000010000000000000001"
        );
        let m = message(7, &token(2, 1), &[1; 20], amount(5));
        let raw = hex::decode(&m[2..]).unwrap();
        assert_eq!(raw.len(), 1 + 4 + 4 + 32 + 4 + 32 + 64);
        assert_eq!(&raw[1..5], &7u32.to_be_bytes());
        assert_eq!(raw[raw.len() - 1], 5);
    }
}
