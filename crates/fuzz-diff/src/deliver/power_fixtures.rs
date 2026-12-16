//! Generator of the `power-boundaries` scripted `deliver` fixtures: handler
//! outcomes of the F1.3 message review (`crates/fuzz-diff/msg-review.tsv`)
//! that need the fuzz accounts to hold most of the voting power, a partial
//! double-sign slash, more expired authz grants than one `BeginBlock`
//! prunes, or an account created by a scripted transaction.
//!
//! Block 0 moves the fuzz accounts' bootstrap stake to a validator a fuzz
//! account operates (more than the 5/6 signal quorum), submits a proposal
//! that sets the double-sign slash fraction to 0.3, creates a small
//! validator to slash, makes a delayed vesting account for a fresh key, and
//! grants more authorizations to one grantee than `BeginBlock` prunes in a
//! block, each expiring at its own time before the next block. Block 1 is
//! the run's time jump: the proposal passes, `BeginBlock` prunes 200 of the
//! expired grants and leaves the latest ones, and the fuzz validator
//! signals version 0. `FinalizeBlock` never sets the header's app version,
//! so a quorum on version 0 is not above the current version (signal/3).
//! Block 2 slashes the small validator by 0.3; block 3 redelegates one utia
//! from it, which unbonds to zero tokens (staking/30). Block 4 sends v1beta1
//! IBC client contents that fail their own checks.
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
    /// The validator the bootstrap stake went to.
    validator: &'static str,
    /// The id of the fixture's proposal.
    proposal: u64,
    /// A time after block 0 and a day before block 1: the expiring grants
    /// expire one second apart from it.
    expiry: i64,
}

#[allow(clippy::too_many_lines)]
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
            vec![slash_partly],
            slashing::MsgUpdateParams::type_url(),
            "ok",
            "",
        ),
        ok(
            SIGNALLER,
            create_validator(&accts[SIGNALLER], 91, "1000000", "1"),
        ),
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
    #[allow(deprecated)]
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
            "the small validator joins the CometBFT validator set",
            Vec::new(),
        ),
        (
            "duplicate-vote evidence slashes the small validator by 0.3",
            vec![doublesign(SLASHED)],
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
                validator: "celestiavaloper1kvusna9xde6llupdzupm02xjzllyjd4xycjsgd",
                proposal: GOV_FIRST_PROPOSAL,
                expiry: GOV_EXPIRY,
            },
        ),
        (
            "power-boundaries-v11",
            "Scenario `upgrade` at app version 11.",
            Scenario {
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
