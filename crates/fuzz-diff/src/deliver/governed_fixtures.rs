//! Generator of the `governed-boundaries` scripted `deliver` fixtures: handler
//! outcomes of the F1.3 message review (`crates/fuzz-diff/msg-review.tsv`)
//! that need a passed proposal, a slashed validator, or a block time a day
//! after a validator's commission was set.
//!
//! Block 0 submits single-purpose proposals and creates validators. Block 1
//! is the run's first time jump (a day and an hour): every account votes yes
//! on every open proposal, so the proposals end in that block's `EndBlock`,
//! and the transactions of the block see the jumped time. Go reports a failed
//! proposal message only as text in the `proposal_log` event attribute, so
//! each proposal's expectation names the failing message and its code, and
//! the required log ends with that code's registered error description. The
//! later blocks send the transactions that the executed proposals make
//! reachable, and a `doublesign` line slashes a validator by the double-sign
//! fraction a proposal set to one, so its tokens become zero while its
//! delegator shares stay. The last two blocks send v1beta1 contents that
//! fail their own checks, and transactions that `CheckTx` rejects but
//! `ProcessProposal` accepts (a `ValidateBasic` failure or a recovered
//! panic), which only the unfiltered scripted proposal delivers.
//!
//! The tests compare the committed fixtures with this generator. To
//! regenerate it, run the tests with `FUZZ_DIFF_BLESS_FIXTURES=1`.

use celestia_proto::Any;
use prost::Name as _;

use super::script_fixtures::{Fixture, Proposal, Tx, doublesign, fail, ok, render, utia, voteall};
use super::{ACCOUNTS, GOV, accounts, module_address};

/// A denomination that a passed proposal disables for sending.
const NO_SEND: &str = "nosend";
/// The deposit of each proposal (the scenarios' `min_deposit`).
pub(super) const DEPOSIT: &str = "10000000";
/// The first block time jump: past every voting period, and more than the
/// 24 hours a validator must wait between commission changes.
pub(super) const JUMP_SECONDS: i64 = 90_000;
/// Validator operators (fuzz account indexes).
const COMMISSION: usize = 5;
const SLASHED: usize = 6;
const BELOW_MIN_SELF: usize = 8;
const NO_SELF: usize = 9;
/// Delegates to the slashed validator.
const DELEGATOR: usize = 10;
/// Free account: not a validator operator.
const OTHER: usize = 11;

fn desc(code: &str) -> &'static str {
    match code {
        "sdk/4" => "unauthorized",
        "sdk/9" => "unknown address",
        "sdk/10" => "invalid coins",
        "sdk/18" => "invalid request",
        "sdk/35" => "internal logic error",
        "distribution/9" => "community pool does not have sufficient coins to distribute",
        _ => "",
    }
}

/// A transaction submitting a proposal with `messages`, whose execution must
/// end with `outcome` (`ok` or `codespace/code`) of `type_url`, the required
/// error text being `log` followed by the code's description.
pub(super) fn propose(
    proposer: &str,
    messages: Vec<Any>,
    type_url: String,
    outcome: &'static str,
    log: &str,
) -> Tx {
    use celestia_proto::cosmos::gov::v1 as gov;
    let mut tx = ok(
        0,
        Any::pack(&gov::MsgSubmitProposal {
            messages,
            initial_deposit: vec![utia(DEPOSIT)],
            proposer: proposer.into(),
            metadata: String::new(),
            title: "governed boundary".into(),
            summary: "governed boundary fixture".into(),
            expedited: false,
        }),
    );
    let (codespace, code) = match outcome.split_once('/') {
        Some((space, code)) => (space, code.parse().unwrap_or_default()),
        None => ("", 0),
    };
    tx.proposal = Some(Proposal {
        type_url,
        codespace,
        code,
        log: match (code, log) {
            (0, _) => String::new(),
            // An error returned without a wrap is its description alone.
            (_, "") => desc(outcome).to_owned(),
            _ => format!("{log}: {}", desc(outcome)),
        },
    });
    tx
}

pub(super) fn create_validator(acct: &super::Acct, key: u8, value: &str, min_self: &str) -> Any {
    use celestia_proto::cosmos::{crypto::ed25519, staking::v1beta1 as staking};
    #[expect(
        deprecated,
        reason = "delegator_address is deprecated; Go still decodes it"
    )]
    let msg = staking::MsgCreateValidator {
        description: Some(staking::Description {
            moniker: format!("governed{key}"),
            ..Default::default()
        }),
        commission: Some(staking::CommissionRates {
            rate: "100000000000000000".into(),
            max_rate: "200000000000000000".into(),
            max_change_rate: "10000000000000000".into(),
        }),
        min_self_delegation: min_self.into(),
        delegator_address: String::new(),
        validator_address: acct.val.clone(),
        pubkey: Some(Any::pack(&ed25519::PubKey { key: vec![key; 32] })),
        value: Some(utia(value)),
    };
    Any::pack(&msg)
}

/// Blocks of the fixture. `upgrades_disabled`: genesis trips the upgrade
/// messages (the `gov` scenario at app version 10), so the upgrade proposal
/// first resets them. `first_proposal`: the id of the first proposal.
#[expect(
    clippy::too_many_lines,
    reason = "the governed fixture blocks in order, as one table"
)]
fn blocks(upgrades_disabled: bool, first_proposal: u64) -> Vec<(&'static str, Vec<Tx>)> {
    use celestia_proto::celestia::blob::v1 as blob;
    use celestia_proto::celestia_core_proto::tendermint::types as cmt;
    use celestia_proto::cosmos::{
        bank::v1beta1 as bank, circuit::v1 as circuit, consensus::v1 as consensus,
        distribution::v1beta1 as distribution, gov::v1 as gov, gov::v1beta1 as legacy,
        params::v1beta1 as params, slashing::v1beta1 as slashing, staking::v1beta1 as staking,
        upgrade::v1beta1 as upgrade, vesting::v1beta1 as vesting,
    };
    let accts = accounts(0);
    let acc = |i: usize| accts[i].acc.clone();
    let val = |i: usize| accts[i].val.clone();
    let proposer = acc(0);
    let spend = |recipient: String, amount: Vec<celestia_proto::cosmos::base::v1beta1::Coin>| {
        Any::pack(&distribution::MsgCommunityPoolSpend {
            authority: GOV.into(),
            recipient,
            amount,
        })
    };
    let spend_url = distribution::MsgCommunityPoolSpend::type_url();
    #[expect(
        deprecated,
        reason = "base and bonus proposer rewards are deprecated, but Go still validates them"
    )]
    let distribution_params = |base: &str, withdraw: bool| {
        Any::pack(&distribution::MsgUpdateParams {
            authority: GOV.into(),
            params: Some(distribution::Params {
                community_tax: "20000000000000000".into(),
                base_proposer_reward: base.into(),
                bonus_proposer_reward: "0".into(),
                withdraw_addr_enabled: withdraw,
            }),
        })
    };
    let send_enabled = |denoms: &[&str]| {
        Any::pack(&bank::MsgSetSendEnabled {
            authority: GOV.into(),
            send_enabled: denoms
                .iter()
                .map(|d| bank::SendEnabled {
                    denom: (*d).into(),
                    enabled: false,
                })
                .collect(),
            use_default_for: Vec::new(),
        })
    };
    let mut upgrade_msgs = Vec::new();
    if upgrades_disabled {
        upgrade_msgs.push(Any::pack(&circuit::MsgResetCircuitBreaker {
            authority: GOV.into(),
            msg_type_urls: vec![upgrade::MsgSoftwareUpgrade::type_url()],
        }));
    }
    upgrade_msgs.push(Any::pack(&upgrade::MsgSoftwareUpgrade {
        authority: GOV.into(),
        plan: Some(upgrade::Plan {
            name: "governed-past".into(),
            height: 1,
            ..Default::default()
        }),
    }));
    let consensus_max_gas = Any::pack(&consensus::MsgUpdateParams {
        authority: GOV.into(),
        block: Some(cmt::BlockParams {
            max_bytes: 33_554_432,
            max_gas: 1_000_000,
        }),
        // celestia-app's EvidenceParams() and the default validator params,
        // which the ante's consensusParamFilter requires.
        evidence: Some(cmt::EvidenceParams {
            max_age_num_blocks: 404_400,
            max_age_duration: Some(protobuf_wkt::Duration {
                seconds: 337 * 3600,
                nanos: 0,
            }),
            max_bytes: 1_048_576,
        }),
        validator: Some(cmt::ValidatorParams {
            pub_key_types: vec!["ed25519".into()],
        }),
        abci: None,
    });
    let slash_all = Any::pack(&slashing::MsgUpdateParams {
        authority: GOV.into(),
        params: Some(slashing::Params {
            signed_blocks_window: 10_000,
            min_signed_per_window: b"1000000000000000".to_vec(),
            downtime_jail_duration: Some(protobuf_wkt::Duration {
                seconds: 60,
                nanos: 0,
            }),
            slash_fraction_double_sign: b"1000000000000000000".to_vec(),
            slash_fraction_downtime: b"0".to_vec(),
        }),
    });
    let proposals = vec![
        propose(
            &proposer,
            vec![send_enabled(&[NO_SEND])],
            bank::MsgSetSendEnabled::type_url(),
            "ok",
            "",
        ),
        propose(
            &proposer,
            vec![send_enabled(&[NO_SEND, NO_SEND])],
            bank::MsgSetSendEnabled::type_url(),
            "sdk/18",
            "duplicate denom entries found for \"nosend\"",
        ),
        propose(
            &proposer,
            vec![distribution_params("10000000000000000", true)],
            distribution::MsgUpdateParams::type_url(),
            "sdk/18",
            "cannot update base or bonus proposer reward because these are deprecated fields",
        ),
        propose(
            &proposer,
            vec![distribution_params("0", false)],
            distribution::MsgUpdateParams::type_url(),
            "ok",
            "",
        ),
        propose(
            &proposer,
            vec![spend(acc(OTHER), vec![utia("1000000000000000000")])],
            spend_url.clone(),
            "distribution/9",
            "",
        ),
        propose(
            &proposer,
            vec![spend(acc(OTHER), Vec::new())],
            spend_url.clone(),
            "sdk/10",
            "amount cannot be nil",
        ),
        propose(
            &proposer,
            vec![spend(
                encoding::bech32::encode("cosmos", &accts[OTHER].addr).unwrap_or_default(),
                vec![utia("1")],
            )],
            spend_url.clone(),
            "sdk/35",
            "hrp does not match bech32 prefix: expected 'celestia' got 'cosmos'",
        ),
        propose(
            &proposer,
            vec![spend(module_address("bonded_tokens_pool"), vec![utia("1")])],
            spend_url.clone(),
            "sdk/4",
            "is not allowed to receive external funds",
        ),
        propose(
            &proposer,
            vec![spend(
                encoding::bech32::encode("celestia", &[]).unwrap_or_default(),
                vec![utia("1")],
            )],
            spend_url,
            "sdk/9",
            "addresses cannot be empty",
        ),
        propose(
            &proposer,
            vec![consensus_max_gas],
            consensus::MsgUpdateParams::type_url(),
            "sdk/18",
            "block.MaxGas cannot be modified; current: -1, requested: 1000000",
        ),
        propose(
            &proposer,
            vec![Any::pack(&blob::MsgUpdateBlobParams {
                authority: GOV.into(),
                params: Some(blob::Params {
                    gas_per_blob_byte: 0,
                    gov_max_square_size: 64,
                }),
            })],
            blob::MsgUpdateBlobParams::type_url(),
            "sdk/18",
            "invalid parameters: gas per blob byte cannot be 0",
        ),
        propose(
            &proposer,
            upgrade_msgs,
            upgrade::MsgSoftwareUpgrade::type_url(),
            "sdk/18",
            "upgrade cannot be scheduled in the past",
        ),
        propose(
            &proposer,
            vec![slash_all],
            slashing::MsgUpdateParams::type_url(),
            "ok",
            "",
        ),
        // Last: later proposals of this block need no initial deposit.
        propose(
            &proposer,
            vec![Any::pack(&gov::MsgUpdateParams {
                authority: GOV.into(),
                params: Some(gov_params()),
            })],
            gov::MsgUpdateParams::type_url(),
            "ok",
            "",
        ),
    ];
    let mut setup = proposals;
    for (i, key, value, min_self) in [
        (COMMISSION, 51, "2000000", "1"),
        (SLASHED, 52, "3000000", "1"),
        (BELOW_MIN_SELF, 53, "2000000", "2000000"),
        (NO_SELF, 54, "1000000", "1"),
    ] {
        setup.push(ok(i, create_validator(&accts[i], key, value, min_self)));
    }
    let delegate = |i: usize, validator: String, amount: &str| {
        Any::pack(&staking::MsgDelegate {
            delegator_address: acc(i),
            validator_address: validator,
            amount: Some(utia(amount)),
        })
    };
    let undelegate = |i: usize, validator: String, amount: &str| {
        Any::pack(&staking::MsgUndelegate {
            delegator_address: acc(i),
            validator_address: validator,
            amount: Some(utia(amount)),
        })
    };
    let redelegate = |i: usize, src: String, dst: String, amount: &str| {
        Any::pack(&staking::MsgBeginRedelegate {
            delegator_address: acc(i),
            validator_src_address: src,
            validator_dst_address: dst,
            amount: Some(utia(amount)),
        })
    };
    let unjail = |i: usize| {
        Any::pack(&slashing::MsgUnjail {
            validator_addr: val(i),
        })
    };
    setup.push(ok(DELEGATOR, delegate(DELEGATOR, val(SLASHED), "1000000")));
    setup.push(ok(OTHER, delegate(OTHER, val(COMMISSION), "1000000")));

    let mut jump: Vec<Tx> = (0..ACCOUNTS - 1).map(voteall).collect();
    jump.push(fail(
        0,
        Any::pack(&gov::MsgCancelProposal {
            proposal_id: first_proposal,
            proposer: proposer.clone(),
        }),
        "gov",
        20,
        "voting period already ended",
    ));
    jump.push(fail(
        COMMISSION,
        Any::pack(&staking::MsgEditValidator {
            description: Some(staking::Description {
                moniker: "governed51".into(),
                ..Default::default()
            }),
            validator_address: val(COMMISSION),
            commission_rate: "150000000000000000".into(),
            min_self_delegation: String::new(),
        }),
        "staking",
        15,
        "commission cannot be changed more than max change rate",
    ));
    jump.push(ok(
        BELOW_MIN_SELF,
        undelegate(BELOW_MIN_SELF, val(BELOW_MIN_SELF), "1"),
    ));
    jump.push(ok(NO_SELF, undelegate(NO_SELF, val(NO_SELF), "1000000")));

    let after = vec![
        fail(
            2,
            Any::pack(&bank::MsgSend {
                from_address: acc(2),
                to_address: acc(OTHER),
                amount: vec![celestia_proto::cosmos::base::v1beta1::Coin {
                    denom: NO_SEND.into(),
                    amount: "1".into(),
                }],
            }),
            "bank",
            5,
            "nosend transfers are currently disabled",
        ),
        fail(
            3,
            Any::pack(&bank::MsgMultiSend {
                inputs: vec![bank::Input {
                    address: acc(3),
                    coins: vec![celestia_proto::cosmos::base::v1beta1::Coin {
                        denom: NO_SEND.into(),
                        amount: "1".into(),
                    }],
                }],
                outputs: vec![bank::Output {
                    address: acc(OTHER),
                    coins: vec![celestia_proto::cosmos::base::v1beta1::Coin {
                        denom: NO_SEND.into(),
                        amount: "1".into(),
                    }],
                }],
            }),
            "bank",
            5,
            "nosend transfers are currently disabled",
        ),
        fail(
            4,
            Any::pack(&vesting::MsgCreateVestingAccount {
                from_address: acc(4),
                to_address: encoding::bech32::encode("celestia", &[0x43; 20]).unwrap_or_default(),
                amount: vec![celestia_proto::cosmos::base::v1beta1::Coin {
                    denom: NO_SEND.into(),
                    amount: "1".into(),
                }],
                end_time: 4_000_000_000,
                delayed: false,
                start_time: 1,
            }),
            "bank",
            5,
            "nosend transfers are currently disabled",
        ),
        fail(
            1,
            Any::pack(&distribution::MsgSetWithdrawAddress {
                delegator_address: acc(1),
                withdraw_address: acc(OTHER),
            }),
            "distribution",
            8,
            "set withdraw address disabled",
        ),
        fail(
            BELOW_MIN_SELF,
            unjail(BELOW_MIN_SELF),
            "slashing",
            7,
            "1999999 less than 2000000",
        ),
        fail(NO_SELF, unjail(NO_SELF), "staking", 19, "no delegation"),
    ];
    let slashed = vec![
        fail(
            OTHER,
            delegate(OTHER, val(SLASHED), "1000000"),
            "staking",
            34,
            "cannot delegate to validators with invalid (zero) ex-rate",
        ),
        fail(
            DELEGATOR,
            undelegate(DELEGATOR, val(SLASHED), "1"),
            "staking",
            22,
            "insufficient delegation shares",
        ),
        fail(
            DELEGATOR,
            redelegate(DELEGATOR, val(SLASHED), val(COMMISSION), "1"),
            "staking",
            22,
            "insufficient delegation shares",
        ),
        fail(
            OTHER,
            redelegate(OTHER, val(COMMISSION), val(SLASHED), "1"),
            "staking",
            34,
            "cannot delegate to validators with invalid (zero) ex-rate",
        ),
        fail(
            DELEGATOR,
            Any::pack(&staking::MsgCancelUnbondingDelegation {
                delegator_address: acc(DELEGATOR),
                validator_address: val(SLASHED),
                amount: Some(utia("1")),
                creation_height: 1,
            }),
            "staking",
            34,
            "cannot delegate to validators with invalid (zero) ex-rate",
        ),
    ];
    let legacy = |content: Any, deposit: &str| {
        Any::pack(&legacy::MsgSubmitProposal {
            content: Some(content),
            initial_deposit: vec![utia(deposit)],
            proposer: proposer.clone(),
        })
    };
    let change = |subspace: &str, key: &str, value: &str| params::ParamChange {
        subspace: subspace.into(),
        key: key.into(),
        value: value.into(),
    };
    let parameter_change = |changes: Vec<params::ParamChange>| {
        Any::pack(&params::ParameterChangeProposal {
            title: "governed".into(),
            description: "governed".into(),
            changes,
        })
    };
    let text = Any::pack(&legacy::TextProposal {
        title: "governed".into(),
        description: "governed".into(),
    });
    let legacy_txs = vec![
        fail(
            0,
            legacy(text, "1"),
            "gov",
            16,
            "minimum deposit is too small",
        ),
        fail(
            0,
            legacy(parameter_change(Vec::new()), DEPOSIT),
            "params",
            4,
            "",
        ),
        fail(
            0,
            legacy(parameter_change(vec![change("", "k", "v")]), DEPOSIT),
            "params",
            5,
            "",
        ),
        fail(
            0,
            legacy(parameter_change(vec![change("s", "", "v")]), DEPOSIT),
            "params",
            6,
            "",
        ),
        fail(
            0,
            legacy(parameter_change(vec![change("s", "k", "")]), DEPOSIT),
            "params",
            7,
            "",
        ),
        fail(
            0,
            legacy(
                Any::pack(&distribution::CommunityPoolSpendProposal {
                    title: "governed".into(),
                    description: "governed".into(),
                    recipient: acc(OTHER),
                    amount: vec![utia("1")],
                }),
                DEPOSIT,
            ),
            "gov",
            6,
            "",
        ),
        // A valid content reaches the pre-execution at submit, where the
        // empty legacy router fails it.
        fail(
            0,
            legacy(parameter_change(vec![change("s", "k", "v")]), DEPOSIT),
            "gov",
            9,
            "no handler exists for proposal type",
        ),
    ];
    // `Plan.ValidateBasic`: each field check, then a valid plan.
    #[expect(
        deprecated,
        reason = "deprecated Plan fields are still checked by Go's ValidateBasic"
    )]
    let plan = |name: &str, height, time, ucs| {
        legacy(
            Any::pack(&upgrade::SoftwareUpgradeProposal {
                title: "governed".into(),
                description: "governed".into(),
                plan: Some(upgrade::Plan {
                    name: String::from(name),
                    height,
                    time,
                    upgraded_client_state: ucs,
                    ..Default::default()
                }),
            }),
            DEPOSIT,
        )
    };
    let mut legacy_txs = legacy_txs;
    for (msg, log) in [
        (
            plan("governed", 0, None, None),
            "height must be greater than 0",
        ),
        (plan("", 1, None, None), "name cannot be empty"),
        (
            plan(
                "governed",
                1,
                Some(protobuf_wkt::Timestamp {
                    seconds: 1,
                    nanos: 0,
                }),
                None,
            ),
            "time-based upgrades have been deprecated",
        ),
        (
            plan("governed", 1, None, Some(text_again())),
            "upgrade logic for IBC has been moved",
        ),
    ] {
        legacy_txs.push(fail(0, msg, "sdk", 18, log));
    }
    legacy_txs.push(fail(
        0,
        plan("governed", 1, None, None),
        "gov",
        9,
        "no handler exists for proposal type",
    ));
    let panics = unchecked_txs(&acc, &val, legacy(text_again(), ""));
    vec![
        (
            "proposals, one purpose each, and validators for the staking outcomes",
            setup,
        ),
        (
            "the block time jumps a day: every account votes on every open proposal, \
             so they end in this block; transactions see the jumped time",
            jump,
        ),
        (
            "transactions that the executed proposals and the jail make reachable",
            after,
        ),
        (
            "duplicate-vote evidence slashes the validator by the double-sign fraction 1",
            vec![doublesign(SLASHED)],
        ),
        (
            "the slashed validator has no tokens and keeps its delegator shares",
            slashed,
        ),
        ("legacy proposal content", legacy_txs),
        (
            "recovered panics, blocked grantees and basic checks that ProcessProposal \
             does not run",
            panics,
        ),
    ]
}

/// A v1beta1 text proposal content.
fn text_again() -> Any {
    Any::pack(&celestia_proto::cosmos::gov::v1beta1::TextProposal {
        title: "governed".into(),
        description: "governed".into(),
    })
}

/// Transactions whose message fails a check that `CheckTx` runs but
/// `ProcessProposal` does not (`ValidateBasic`, or a recovered panic in the
/// handler), so only the unfiltered scripted proposal delivers them.
fn unchecked_txs(
    acc: &dyn Fn(usize) -> String,
    val: &dyn Fn(usize) -> String,
    no_deposit_proposal: Any,
) -> Vec<Tx> {
    use celestia_proto::celestia::{fibre::v1 as fibre, forwarding::v1 as forwarding};
    use celestia_proto::cosmos::base::v1beta1::Coin;
    use celestia_proto::cosmos::{
        authz::v1beta1 as authz, evidence::v1beta1 as evidence, feegrant::v1beta1 as feegrant,
        staking::v1beta1 as staking,
    };
    use prost::Message as _;
    let panic = |signer: usize, msg: Any| fail(signer, msg, "undefined", 111_222, "panic");
    let blocked = module_address;
    // `min_self_delegation` present with no bytes: Go decodes a non-nil
    // pointer to a nil `Int`.
    let mut edit = staking::MsgEditValidator {
        description: Some(staking::Description {
            moniker: "governed".into(),
            ..Default::default()
        }),
        validator_address: val(COMMISSION),
        commission_rate: String::new(),
        min_self_delegation: String::new(),
    }
    .encode_to_vec();
    edit.extend([0x22, 0x00]);
    vec![
        panic(0, no_deposit_proposal),
        panic(
            OTHER,
            Any::pack(&feegrant::MsgGrantAllowance {
                granter: acc(OTHER),
                grantee: acc(DELEGATOR),
                allowance: None,
            }),
        ),
        fail(
            OTHER,
            Any::pack(&feegrant::MsgGrantAllowance {
                granter: acc(OTHER),
                grantee: blocked("forwarding"),
                allowance: Some(Any::pack(&feegrant::BasicAllowance::default())),
            }),
            "sdk",
            4,
            "is not allowed to receive funds",
        ),
        fail(
            OTHER,
            Any::pack(&authz::MsgGrant {
                granter: acc(OTHER),
                grantee: blocked("interchainaccounts"),
                grant: Some(authz::Grant {
                    authorization: Some(Any::pack(&authz::GenericAuthorization {
                        msg: "/cosmos.bank.v1beta1.MsgSend".into(),
                    })),
                    expiration: None,
                }),
            }),
            "sdk",
            4,
            "is not allowed to receive funds",
        ),
        panic(
            OTHER,
            Any::pack(&authz::MsgGrant {
                granter: acc(OTHER),
                grantee: acc(DELEGATOR),
                grant: Some(authz::Grant {
                    authorization: Some(Any::pack(&staking::StakeAuthorization {
                        max_tokens: None,
                        authorization_type: 99,
                        policy: Some(staking::stake_authorization::Policy::AllowList(
                            staking::stake_authorization::Validators {
                                address: vec![val(COMMISSION)],
                            },
                        )),
                    })),
                    expiration: None,
                }),
            }),
        ),
        panic(
            OTHER,
            Any::pack(&evidence::MsgSubmitEvidence {
                submitter: acc(OTHER),
                evidence: Some(Any::pack(&evidence::Equivocation {
                    height: 1,
                    time: Some(protobuf_wkt::Timestamp {
                        seconds: 1_700_000_000,
                        nanos: 0,
                    }),
                    power: 1,
                    consensus_address: encoding::bech32::encode("celestiavalcons", &[0x42; 20])
                        .unwrap_or_default(),
                })),
            }),
        ),
        panic(
            COMMISSION,
            Any {
                type_url: "/cosmos.staking.v1beta1.MsgEditValidator".into(),
                value: edit,
            },
        ),
        ok(
            OTHER,
            Any::pack(&fibre::MsgDepositToEscrow {
                signer: acc(OTHER),
                amount: Some(utia("1000")),
            }),
        ),
        panic(
            OTHER,
            Any::pack(&fibre::MsgRequestWithdrawal {
                signer: acc(OTHER),
                amount: Some(Coin {
                    denom: NO_SEND.into(),
                    amount: "1".into(),
                }),
            }),
        ),
        fail(
            OTHER,
            Any::pack(&fibre::MsgUpdateFibreParams {
                authority: acc(OTHER),
                params: Some(x_fibre::default_params()),
            }),
            "sdk",
            4,
            "invalid authority",
        ),
        fail(
            OTHER,
            Any::pack(&forwarding::MsgForward {
                signer: acc(OTHER),
                forward_addr: encoding::bech32::encode("celestia", &[]).unwrap_or_default(),
                dest_domain: 1,
                dest_recipient: format!("0x{}", "00".repeat(32)),
                token_id: format!("0x{}", "00".repeat(32)),
                max_igp_fee: Some(utia("0")),
                ..Default::default()
            }),
            "sdk",
            9,
            "addresses cannot be empty",
        ),
    ]
}

/// The `gov` scenario's governance parameters with a nonzero
/// `min_initial_deposit_ratio`.
fn gov_params() -> celestia_proto::cosmos::gov::v1::Params {
    let duration = |seconds| Some(protobuf_wkt::Duration { seconds, nanos: 0 });
    celestia_proto::cosmos::gov::v1::Params {
        min_deposit: vec![utia(DEPOSIT)],
        max_deposit_period: duration(60),
        voting_period: duration(90),
        quorum: "0.334000000000000000".into(),
        threshold: "0.500000000000000000".into(),
        veto_threshold: "0.334000000000000000".into(),
        min_initial_deposit_ratio: "0.500000000000000000".into(),
        proposal_cancel_ratio: "0.500000000000000000".into(),
        proposal_cancel_dest: String::new(),
        expedited_voting_period: duration(45),
        expedited_threshold: "0.667000000000000000".into(),
        expedited_min_deposit: vec![utia("50000000")],
        burn_vote_quorum: false,
        burn_proposal_deposit_prevote: false,
        burn_vote_veto: true,
        min_deposit_ratio: "0.010000000000000000".into(),
    }
}

/// The fixtures of this module.
pub(super) fn fixtures() -> Vec<Fixture> {
    let header = |scenario: &str| {
        format!(
            "Governed boundaries: proposals with one purpose each, executed after a time\n\
             jump of a day, then transactions that they and a full double-sign slash make\n\
             reachable. Run with DELIVER_GOVPASS=1, DELIVER_SCRIPT_AT=4,\n\
             DELIVER_TIME_JUMP_AT=5 and DELIVER_TIME_JUMP_SECONDS={JUMP_SECONDS}\n\
             (crates/fuzz-diff/coverage.sh).\n{scenario}"
        )
    };
    let mut out = Vec::new();
    for (name, scenario, upgrades_disabled, first) in [
        (
            "governed-boundaries",
            "Scenario `gov` (app version 10), whose genesis disables the upgrade messages.",
            true,
            GOV_FIRST_PROPOSAL,
        ),
        (
            "governed-boundaries-v11",
            "Scenario `upgrade` at app version 11, which disables no message.",
            false,
            UPGRADE_FIRST_PROPOSAL,
        ),
    ] {
        let (script, expected) = render(&header(scenario), blocks(upgrades_disabled, first));
        out.push(Fixture {
            name,
            script,
            expected,
        });
    }
    out
}

/// The id of the fixture's first proposal on the recorded `gov` state.
pub(super) const GOV_FIRST_PROPOSAL: u64 = 13;
/// The id of the fixture's first proposal on the recorded `upgrade` state.
pub(super) const UPGRADE_FIRST_PROPOSAL: u64 = 11;
