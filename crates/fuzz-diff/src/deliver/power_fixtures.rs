//! Generator of the `power-boundaries` scripted `deliver` fixtures: handler
//! outcomes of the F1.3 message review (`crates/fuzz-diff/msg-review.tsv`)
//! that need the fuzz accounts to hold most of the voting power, a partial
//! double-sign slash, more expired authz grants than one `BeginBlock`
//! prunes, an account created by a scripted transaction, or payment
//! promises certified by a validator the harness holds the key of.
//!
//! Block 0 moves the fuzz accounts' bootstrap stake to a validator a fuzz
//! account operates (more than the 5/6 signal quorum), submits a proposal
//! that sets the double-sign slash fraction to 0.3 and makes a fuzz account
//! a circuit super admin, creates a small validator to slash, makes a
//! delayed vesting account for a fresh key, funds a fibre escrow, and
//! grants more authorizations to one grantee than `BeginBlock` prunes in a
//! block, each expiring at its own time before the next block. Block 1 is
//! the run's time jump: the proposal passes, `BeginBlock` prunes 200 of the
//! expired grants and leaves the latest ones, and the fuzz validator
//! signals version 0. `FinalizeBlock` never sets the header's app version,
//! so a quorum on version 0 is not above the current version (signal/3).
//! Block 2 pays a promise the fuzz validator certified. Block 3 slashes
//! the small validator by 0.3, and the admin trips `MsgPayForFibre` ahead of
//! a second promise. Block 4 redelegates one utia from the slashed
//! validator, which unbonds to zero tokens (staking/30). Block 5 sends
//! v1beta1 IBC client contents that fail their own checks.
//!
//! The tests compare the committed fixtures with this generator. To
//! regenerate it, run the tests with `FUZZ_DIFF_BLESS_FIXTURES=1`.

use celestia_proto::Any;
use prost::Name as _;

use super::governed_fixtures::{
    DEPOSIT, GOV_FIRST_PROPOSAL, UPGRADE_FIRST_PROPOSAL, create_validator, propose,
};
use super::script_fixtures::{FRESH, Fixture, Tx, doublesign, fail, ok, render, utia, voteall};
use super::{ACCOUNTS, GOV, accounts};

/// The run's time jump (after block 0).
pub(super) const JUMP_SECONDS: i64 = 90_000;
/// Operates the validator that takes over the voting power.
const SIGNALLER: usize = 9;
/// Operates the validator slashed by 0.3.
const SLASHED: usize = 6;
/// Delegates to the slashed validator.
const DELEGATOR: usize = 10;
/// Receives the many expiring authz grants.
const GRANTEE: usize = 7;
/// Granter and grantee of a spend-limited `SendAuthorization`.
const SEND_GRANTER: usize = 1;
const SEND_GRANTEE: usize = 2;
/// Sends an unrouted message through `MsgExec` on its own behalf.
const SELF_EXEC: usize = 3;
/// The bootstrap stake of each fuzz account, delegated to the scenario's
/// validator before the script (`deliver.rs`).
const BOOTSTRAP: &str = "100000000000000";
/// Self-delegation and delegation of the slashed validator: power 3, so a
/// 0.3 slash burns 900000 of its 3500000 tokens, and one utia of the
/// remaining 2600000 unbonds to less than one token (rounded to 0).
const SLASHED_SELF: &str = "3000000";
const SLASHED_DELEGATION: &str = "500000";

/// Message types of the expiring grants; `MsgSend` last, so the latest
/// grant (the one exercised) authorizes it.
const GRANT_TYPES: [&str; 19] = [
    "/cosmos.staking.v1beta1.MsgDelegate",
    "/cosmos.staking.v1beta1.MsgUndelegate",
    "/cosmos.staking.v1beta1.MsgBeginRedelegate",
    "/cosmos.staking.v1beta1.MsgCancelUnbondingDelegation",
    "/cosmos.staking.v1beta1.MsgEditValidator",
    "/cosmos.distribution.v1beta1.MsgWithdrawDelegatorReward",
    "/cosmos.distribution.v1beta1.MsgSetWithdrawAddress",
    "/cosmos.distribution.v1beta1.MsgFundCommunityPool",
    "/cosmos.distribution.v1beta1.MsgWithdrawValidatorCommission",
    "/cosmos.gov.v1.MsgVote",
    "/cosmos.gov.v1.MsgDeposit",
    "/cosmos.gov.v1.MsgVoteWeighted",
    "/cosmos.gov.v1beta1.MsgVote",
    "/cosmos.gov.v1beta1.MsgDeposit",
    "/cosmos.feegrant.v1beta1.MsgGrantAllowance",
    "/cosmos.feegrant.v1beta1.MsgRevokeAllowance",
    "/cosmos.bank.v1beta1.MsgMultiSend",
    "/cosmos.slashing.v1beta1.MsgUnjail",
    "/cosmos.bank.v1beta1.MsgSend",
];

/// A recorded scenario and what the fixture needs to know of it.
struct Scenario {
    /// The chain id payment promises name.
    chain_id: &'static str,
    /// The height of script block 0.
    height: i64,
    /// The validator the bootstrap stake went to.
    validator: &'static str,
    /// The id of the fixture's proposal.
    proposal: u64,
    /// A time after block 0 and a day before block 1: the expiring grants
    /// expire one second apart from it.
    expiry: i64,
}

#[allow(
    clippy::too_many_lines,
    reason = "the power fixture blocks in order, as one table"
)]
fn blocks(sc: &Scenario) -> Vec<(&'static str, Vec<Tx>)> {
    use celestia_proto::celestia::signal::v1 as signal;
    use celestia_proto::cosmos::{
        authz::v1beta1 as authz, bank::v1beta1 as bank, distribution::v1beta1 as distribution,
        gov::v1beta1 as legacy, slashing::v1beta1 as slashing, staking::v1beta1 as staking,
        vesting::v1beta1 as vesting,
    };
    use celestia_proto::ibc::applications::interchain_accounts::controller::v1 as icacontroller;
    use celestia_proto::ibc::core::client::v1 as client;
    let _ = sc.proposal;
    let accts = accounts(0);
    let acc = |i: usize| accts[i].acc.clone();
    let val = |i: usize| accts[i].val.clone();
    let fresh = super::script_fresh_account(0);
    let coin = |amount: &str| Some(utia(amount));
    let timestamp = |seconds| Some(protobuf_wkt::Timestamp { seconds, nanos: 0 });

    let slash_partly = Any::pack(&slashing::MsgUpdateParams {
        authority: GOV.into(),
        params: Some(slashing::Params {
            signed_blocks_window: 10_000,
            min_signed_per_window: b"1000000000000000".to_vec(),
            downtime_jail_duration: Some(protobuf_wkt::Duration {
                seconds: 60,
                nanos: 0,
            }),
            slash_fraction_double_sign: b"300000000000000000".to_vec(),
            slash_fraction_downtime: b"0".to_vec(),
        }),
    });
    let mut setup = vec![
        propose(
            &acc(0),
            vec![slash_partly, super_admin(&acc(ADMIN))],
            slashing::MsgUpdateParams::type_url(),
            "ok",
            "",
        ),
        ok(SIGNALLER, signing_validator(&accts[SIGNALLER], "1000000")),
        ok(
            SLASHED,
            create_validator(&accts[SLASHED], 92, SLASHED_SELF, "1"),
        ),
        ok(
            DELEGATOR,
            Any::pack(&staking::MsgDelegate {
                delegator_address: acc(DELEGATOR),
                validator_address: val(SLASHED),
                amount: coin(SLASHED_DELEGATION),
            }),
        ),
    ];
    // The bootstrap stake of every fuzz account, multisig ones included,
    // moves to the signalling validator.
    for i in 0..accts.len() {
        // The 4-of-8 multisig signs with more keys than `tx_sig_limit`.
        if i == ACCOUNTS + 3 {
            continue;
        }
        setup.push(ok(
            i,
            Any::pack(&staking::MsgBeginRedelegate {
                delegator_address: acc(i),
                validator_src_address: sc.validator.into(),
                validator_dst_address: val(SIGNALLER),
                amount: coin(BOOTSTRAP),
            }),
        ));
    }
    // An escrow for the payment promises of block 2.
    setup.push(ok(
        PROMISER,
        Any::pack(&celestia_proto::celestia::fibre::v1::MsgDepositToEscrow {
            signer: acc(PROMISER),
            amount: Some(utia("100000000")),
        }),
    ));
    // A delayed vesting account for a fresh key, with spendable coins for
    // its fees.
    setup.push(ok(
        0,
        Any::pack(&vesting::MsgCreateVestingAccount {
            from_address: acc(0),
            to_address: fresh.acc.clone(),
            amount: vec![utia("1000000")],
            end_time: 4_102_444_800,
            delayed: true,
            start_time: 1,
        }),
    ));
    setup.push(ok(
        0,
        Any::pack(&bank::MsgSend {
            from_address: acc(0),
            to_address: fresh.acc.clone(),
            amount: vec![utia("1000000")],
        }),
    ));
    setup.push(ok(
        SEND_GRANTER,
        Any::pack(&authz::MsgGrant {
            granter: acc(SEND_GRANTER),
            grantee: acc(SEND_GRANTEE),
            grant: Some(authz::Grant {
                authorization: Some(Any::pack(&bank::SendAuthorization {
                    spend_limit: vec![utia("10")],
                    allow_list: Vec::new(),
                })),
                expiration: None,
            }),
        }),
    ));
    // 209 grants to one grantee, each with its own expiration (its own
    // grant-queue item): BeginBlock prunes 200 per block.
    let granters: Vec<usize> = (0..ACCOUNTS).filter(|&i| i != GRANTEE).collect();
    let mut expiry = sc.expiry;
    for &g in &granters {
        for url in GRANT_TYPES {
            expiry += 1;
            setup.push(ok(
                g,
                Any::pack(&authz::MsgGrant {
                    granter: acc(g),
                    grantee: acc(GRANTEE),
                    grant: Some(authz::Grant {
                        authorization: Some(Any::pack(&authz::GenericAuthorization {
                            msg: url.into(),
                        })),
                        expiration: timestamp(expiry),
                    }),
                }),
            ));
        }
    }
    let last_granter = granters[granters.len() - 1];

    let mut jumped: Vec<Tx> = (0..ACCOUNTS).map(voteall).collect();
    jumped.extend([
        fail(
            GRANTEE,
            Any::pack(&authz::MsgExec {
                grantee: acc(GRANTEE),
                msgs: vec![Any::pack(&bank::MsgSend {
                    from_address: acc(last_granter),
                    to_address: acc(GRANTEE),
                    amount: vec![utia("1")],
                })],
            }),
            "authz",
            6,
            "authorization expired",
        ),
        fail(
            SELF_EXEC,
            Any::pack(&authz::MsgExec {
                grantee: acc(SELF_EXEC),
                msgs: vec![Any::pack(&icacontroller::MsgRegisterInterchainAccount {
                    owner: acc(SELF_EXEC),
                    connection_id: "connection-0".into(),
                    version: String::new(),
                    ordering: 0,
                })],
            }),
            "sdk",
            6,
            "",
        ),
        fail(
            SEND_GRANTEE,
            Any::pack(&authz::MsgExec {
                grantee: acc(SEND_GRANTEE),
                msgs: vec![Any::pack(&bank::MsgSend {
                    from_address: acc(SEND_GRANTER),
                    to_address: acc(SEND_GRANTEE),
                    amount: vec![utia("1"), utia("1")],
                })],
            }),
            "undefined",
            111_222,
            "panic",
        ),
        fail(
            FRESH,
            Any::pack(&distribution::MsgSetWithdrawAddress {
                delegator_address: fresh.acc.clone(),
                withdraw_address: acc(0),
            }),
            "sdk",
            18,
            "cannot set withdraw address for vesting account",
        ),
        ok(
            SIGNALLER,
            Any::pack(&signal::MsgSignalVersion {
                validator_address: val(SIGNALLER),
                version: 0,
            }),
        ),
        fail(
            SIGNALLER,
            Any::pack(&signal::MsgTryUpgrade {
                signer: acc(SIGNALLER),
            }),
            "signal",
            3,
            "can not upgrade to version 0",
        ),
    ]);
    let (certified, tripped) = pay_for_fibre(sc);

    let redelegate = vec![fail(
        DELEGATOR,
        Any::pack(&staking::MsgBeginRedelegate {
            delegator_address: acc(DELEGATOR),
            validator_src_address: val(SLASHED),
            validator_dst_address: val(SIGNALLER),
            amount: coin("1"),
        }),
        "staking",
        30,
        "",
    )];

    let plan = || {
        Some(celestia_proto::cosmos::upgrade::v1beta1::Plan {
            name: "power".into(),
            height: 1_000_000,
            ..Default::default()
        })
    };
    let legacy_submit = |content: Any| {
        Any::pack(&legacy::MsgSubmitProposal {
            content: Some(content),
            initial_deposit: vec![utia(DEPOSIT)],
            proposer: acc(0),
        })
    };
    let client_update = |subject: &str, substitute: &str| {
        legacy_submit(Any::pack(&client::ClientUpdateProposal {
            title: "power".into(),
            description: "power".into(),
            subject_client_id: subject.into(),
            substitute_client_id: substitute.into(),
        }))
    };
    #[allow(
        deprecated,
        reason = "upgraded_client_state is deprecated in ibc-go, but Go still decodes it"
    )]
    let ibc_content = vec![
        fail(
            0,
            client_update("07-tendermint-0", "07-tendermint-0"),
            "client",
            27,
            "",
        ),
        fail(
            0,
            legacy_submit(Any::pack(&client::UpgradeProposal {
                title: "power".into(),
                description: "power".into(),
                plan: plan(),
                upgraded_client_state: None,
            })),
            "client",
            28,
            "",
        ),
        fail(
            0,
            client_update("tendermint", "07-tendermint-1"),
            "host",
            2,
            "",
        ),
    ];
    vec![
        (
            "a partial double-sign fraction, the voting power moves to a fuzz \
             validator, a vesting account and expiring grants",
            setup,
        ),
        (
            "the block time jumps a day: the proposal passes, BeginBlock prunes 200 \
             expired grants, and the fuzz validator signals version 0",
            jumped,
        ),
        (
            "the small validator joins the CometBFT validator set; the fuzz \
             validator's certificate pays a promise",
            vec![certified],
        ),
        (
            "duplicate-vote evidence slashes the small validator by 0.3; the \
             admin trips MsgPayForFibre",
            std::iter::once(doublesign(SLASHED))
                .chain(tripped)
                .collect(),
        ),
        (
            "one utia of the slashed validator unbonds to zero tokens",
            redelegate,
        ),
        (
            "v1beta1 IBC client contents that fail their checks",
            ibc_content,
        ),
    ]
}

/// Signs and submits payment promises.
const PROMISER: usize = 8;
/// Made a circuit super admin by the block 0 proposal.
const ADMIN: usize = 4;

/// `MsgAuthorizeCircuitBreaker` from governance: `grantee` becomes a super
/// admin.
fn super_admin(grantee: &str) -> Any {
    use celestia_proto::cosmos::circuit::v1 as circuit;
    Any::pack(&circuit::MsgAuthorizeCircuitBreaker {
        granter: GOV.into(),
        grantee: grantee.into(),
        permissions: Some(circuit::Permissions {
            level: circuit::permissions::Level::SuperAdmin as i32,
            limit_type_urls: Vec::new(),
        }),
    })
}

/// The consensus key of the fuzz validator, which signs promises.
fn signing_key() -> crypto::ed25519::PrivateKeyBytes {
    crypto::ed25519::private_key_from_seed(&[91; 32])
}

/// `MsgCreateValidator` for `acct` with the consensus key of
/// [`signing_key`].
fn signing_validator(acct: &super::Acct, value: &str) -> Any {
    use celestia_proto::cosmos::{crypto::ed25519, staking::v1beta1 as staking};
    use prost::Message as _;
    let any = create_validator(acct, 91, value, "1");
    let mut msg = staking::MsgCreateValidator::decode(any.value.as_slice()).unwrap_or_default();
    let key = crypto::ed25519::public_key_from_private_key(&signing_key())
        .map(|k| k.to_vec())
        .unwrap_or_default();
    msg.pubkey = Some(Any::pack(&ed25519::PubKey { key }));
    Any::pack(&msg)
}

/// Payment promises of [`PROMISER`] at block 1's height (whose historical
/// validator set `ProcessProposal` reads from block 2 on), created shortly
/// before block 1 (after the time jump), certified by the fuzz validator,
/// which holds more than 2/3 of the power and leads the historical set. The
/// first pays in block 2. In block 3 the governance-made circuit admin
/// trips `MsgPayForFibre` first (`PrepareProposal` puts `MsgPayForFibre`
/// last), so the second fails the message router's circuit check
/// (undefined/1): `ProcessProposal` and the ante see state without the
/// trip.
fn pay_for_fibre(sc: &Scenario) -> (Tx, Vec<Tx>) {
    use celestia_proto::celestia::fibre::v1 as fibre;
    let accts = accounts(0);
    let promiser = &accts[PROMISER];
    let promise = |commitment: u8| {
        let mut namespace = vec![0u8; 19];
        namespace.extend_from_slice(b"powerfibre");
        let mut p = fibre::PaymentPromise {
            chain_id: sc.chain_id.into(),
            height: sc.height + 1,
            namespace,
            blob_size: 1,
            blob_version: 0,
            commitment: vec![commitment; 32],
            creation_timestamp: Some(protobuf_wkt::Timestamp {
                seconds: sc.expiry - 3600 + JUMP_SECONDS - 120,
                nanos: 0,
            }),
            signer_public_key: Some(celestia_proto::cosmos::crypto::secp256k1::PubKey {
                key: promiser.key.pub_key.to_vec(),
            }),
            signature: Vec::new(),
        };
        let sign_bytes = x_fibre::promise::sign_bytes(&p).unwrap_or_default();
        p.signature = promiser
            .key
            .secret
            .and_then(|secret| crypto::secp256k1::sign(&secret, &sign_bytes).ok())
            .map(|sig| sig.to_vec())
            .unwrap_or_default();
        let certificate = crypto::ed25519::sign(&signing_key(), &sign_bytes)
            .map(|sig| sig.to_vec())
            .unwrap_or_default();
        (p, certificate)
    };
    let pff = |commitment: u8| {
        let (p, certificate) = promise(commitment);
        Any::pack(&fibre::MsgPayForFibre {
            signer: promiser.acc.clone(),
            payment_promise: Some(p),
            validator_signatures: vec![certificate],
        })
    };
    let certified = ok(PROMISER, pff(1));
    let tripped = vec![
        ok(
            ADMIN,
            Any::pack(
                &celestia_proto::cosmos::circuit::v1::MsgTripCircuitBreaker {
                    authority: accts[ADMIN].acc.clone(),
                    msg_type_urls: vec![fibre::MsgPayForFibre::type_url()],
                },
            ),
        ),
        fail(
            PROMISER,
            pff(2),
            "undefined",
            1,
            "circuit breaker disables execution of this message: /celestia.fibre.v1.MsgPayForFibre",
        ),
    ];
    (certified, tripped)
}

/// Every power-boundaries fixture.
pub(super) fn fixtures() -> Vec<Fixture> {
    let header = |scenario: &str| {
        format!(
            "Power boundaries: the fuzz accounts take over the voting power, a partial\n\
             double-sign slash, expired authz grants left after BeginBlock's pruning and a\n\
             vesting account created by the script. Run with DELIVER_GOVPASS=1,\n\
             DELIVER_SCRIPT_AT=1, DELIVER_TIME_JUMP_AT=2 and\n\
             DELIVER_TIME_JUMP_SECONDS={JUMP_SECONDS} (crates/fuzz-diff/coverage.sh).\n{scenario}"
        )
    };
    let mut out = Vec::new();
    for (name, scenario, sc) in [
        (
            "power-boundaries",
            "Scenario `gov` (app version 10).",
            Scenario {
                chain_id: "rs-devnet-1",
                height: 96,
                validator: "celestiavaloper1kvusna9xde6llupdzupm02xjzllyjd4xycjsgd",
                proposal: GOV_FIRST_PROPOSAL,
                expiry: GOV_EXPIRY,
            },
        ),
        (
            "power-boundaries-v11",
            "Scenario `upgrade` at app version 11.",
            Scenario {
                chain_id: "test",
                height: 102,
                validator: "celestiavaloper1mln96p0dvd0p4tu4zdtv2f87cgw8asesejcll5",
                proposal: UPGRADE_FIRST_PROPOSAL,
                expiry: UPGRADE_EXPIRY,
            },
        ),
    ] {
        let (script, expected) = render(&header(scenario), blocks(&sc));
        out.push(Fixture {
            name,
            script,
            expected,
        });
    }
    out
}

/// About an hour after block 0 of the `gov` run (Go's grant error at a past
/// expiration names the block time). Script blocks start right after the
/// bootstrap block, so the fuzz accounts hold no other stake.
const GOV_EXPIRY: i64 = 1_791_968_857;
/// About an hour after block 0 of the `upgrade` run.
const UPGRADE_EXPIRY: i64 = 1_791_970_681;
