//! Generators of scripted `deliver` fixtures (`DELIVER_SCRIPT` and
//! `DELIVER_SCRIPT_REQUIRE`) that reach handler and ante outcomes of the
//! F1.3 message review (`crates/fuzz-diff/msg-review.tsv`).
//!
//! `circuit-breaker-boundaries`: a passed governance proposal makes fuzz
//! account 1 a circuit super admin. The account then sends the reachable `MsgAuthorizeCircuitBreaker` and
//! `MsgResetCircuitBreaker` handler errors, re-enables the two upgrade
//! messages that genesis disables (so their direct authority errors are
//! reached), and finally trips batches of message types. In each trip block
//! the other accounts send one transaction of every tripped type after the
//! trip. `CheckTx`, `PrepareProposal` and `ProcessProposal` see state without
//! the trip, so the block is valid. In `FinalizeBlock` the trip executes
//! first; each later transaction passes the ante and its message fails the
//! message router's circuit check (`undefined/1` with the SDK message index,
//! `baseapp/msg_service_router.go:192`), so it is a handler error.
//!
//! `handler-boundaries`: direct transactions that reach handler errors on
//! the recorded `authz-feegrant` state (one bonded validator, no proposal):
//! governance length, balance and denomination checks, staking creation and
//! entry limits, fee allowance validation, vesting to a blocked address,
//! fibre, valaddr and zkISM lookups, and recovered panics of coins whose
//! amount is omitted.
//!
//! The tests compare the committed fixtures with this generator. To
//! regenerate it, run the tests with `FUZZ_DIFF_BLESS_FIXTURES=1`.

use celestia_proto::Any;
use celestia_proto::cosmos::base::v1beta1::Coin;
use prost::Name as _;
use std::fmt::Write as _;

use super::{ACCOUNTS, GOV, accounts};

/// Fuzz account that governance makes a circuit super admin.
const ADMIN: usize = 1;
/// A recipient that holds no account.
fn fresh() -> String {
    encoding::bech32::encode("celestia", &[0x42; 20]).unwrap_or_default()
}
/// A type URL no message has; tripping it disables nothing in use.
const UNUSED_URL: &str = "/coverage.unused.Msg";
const HEX_ID: &str = "0x726f757465725f69736d00000000000000000000000000010000000000000000";
/// In `FinalizeBlock` the message router's circuit check rejects the
/// message after the ante (`baseapp/msg_service_router.go`), so the error
/// carries the SDK message index.
const NOT_ALLOWED: &str = "circuit breaker disables execution of this message";

/// One scripted line: a transaction and its required Go outcome, a
/// generated vote, or a directive.
/// Signer indexes from `FRESH` on are the script's fresh accounts
/// (`fresh<k>`, [`super::script_fresh_account`]).
pub(super) const FRESH: usize = 1000;

fn signer_token(signer: usize) -> String {
    match signer.checked_sub(FRESH) {
        Some(k) => format!("fresh{k}"),
        None => signer.to_string(),
    }
}

pub(super) struct Tx {
    pub signer: usize,
    pub msg: Option<Any>,
    /// `vote`, `voteall` or `doublesign` when `msg` is `None`.
    pub line: &'static str,
    pub type_url: String,
    pub codespace: &'static str,
    pub code: u32,
    pub log: &'static str,
    /// Required end of the proposal this transaction submits.
    pub proposal: Option<Proposal>,
}

/// Required end of a scripted proposal: the message whose execution ends
/// it and that message's outcome.
pub(super) struct Proposal {
    pub type_url: String,
    pub codespace: &'static str,
    pub code: u32,
    pub log: String,
}

pub(super) fn ok(signer: usize, msg: Any) -> Tx {
    fail(signer, msg, "", 0, "")
}

pub(super) fn fail(
    signer: usize,
    msg: Any,
    codespace: &'static str,
    code: u32,
    log: &'static str,
) -> Tx {
    Tx {
        signer,
        type_url: msg.type_url.clone(),
        msg: Some(msg),
        line: "",
        codespace,
        code,
        log,
        proposal: None,
    }
}

fn vote(signer: usize) -> Tx {
    Tx {
        line: "vote",
        ..voteall(signer)
    }
}

/// One transaction of `signer` with a yes vote on every scripted proposal
/// whose end is still open.
pub(super) fn voteall(signer: usize) -> Tx {
    Tx {
        signer,
        msg: None,
        line: "voteall",
        type_url: celestia_proto::cosmos::gov::v1::MsgVote::type_url(),
        codespace: "",
        code: 0,
        log: "",
        proposal: None,
    }
}

/// Duplicate-vote evidence against the validator of `operator` (not a
/// transaction).
pub(super) fn doublesign(operator: usize) -> Tx {
    Tx {
        line: "doublesign",
        type_url: String::new(),
        ..voteall(operator)
    }
}

pub(super) fn utia(amount: &str) -> Coin {
    Coin {
        denom: "utia".into(),
        amount: amount.into(),
    }
}

fn time(seconds: i64) -> Option<protobuf_wkt::Timestamp> {
    Some(protobuf_wkt::Timestamp { seconds, nanos: 0 })
}

#[expect(
    deprecated,
    reason = "some tripped message types use fields Go deprecates but still accepts"
)]
/// A valid instance of every tripped type, signed by `acc` (operator
/// `val`). Each passes the stateless ante, so only the circuit check of
/// `FinalizeBlock` rejects it.
#[expect(
    clippy::too_many_lines,
    reason = "one match arm per tripped message type URL"
)]
fn tripped_message(type_url: &str, acc: &str, val: &str) -> Any {
    use celestia_proto::celestia::{
        blob::v1 as blob, fibre::v1 as fibre, minfee::v1 as minfee, signal::v1 as signal,
        valaddr::v1 as valaddr, zkism::v1 as zkism,
    };
    use celestia_proto::cosmos::{
        authz::v1beta1 as authz, bank::v1beta1 as bank, circuit::v1 as circuit,
        consensus::v1 as consensus, distribution::v1beta1 as distribution,
        evidence::v1beta1 as evidence, gov::v1 as gov, gov::v1beta1 as legacy,
        slashing::v1beta1 as slashing, staking::v1beta1 as staking, upgrade::v1beta1 as upgrade,
        vesting::v1beta1 as vesting,
    };
    use celestia_proto::hyperlane::core::{
        interchain_security::v1 as ism, post_dispatch::v1 as post_dispatch,
    };
    let text = || {
        Any::pack(&legacy::TextProposal {
            title: "circuit".into(),
            description: "circuit".into(),
        })
    };
    let zk_proof = vec![7u8; 356];
    let msg = match type_url {
        "/celestia.blob.v1.MsgUpdateBlobParams" => Any::pack(&blob::MsgUpdateBlobParams {
            authority: acc.into(),
            params: Some(blob::Params {
                gas_per_blob_byte: 8,
                gov_max_square_size: 64,
            }),
        }),
        "/celestia.fibre.v1.MsgDepositToEscrow" => Any::pack(&fibre::MsgDepositToEscrow {
            signer: acc.into(),
            amount: Some(utia("1")),
        }),
        "/celestia.fibre.v1.MsgRequestWithdrawal" => Any::pack(&fibre::MsgRequestWithdrawal {
            signer: acc.into(),
            amount: Some(utia("1")),
        }),
        "/celestia.fibre.v1.MsgPaymentPromiseTimeout" => {
            // Version 0, 18 zero bytes, then a 10-byte user ID.
            let mut namespace = vec![0u8; 19];
            namespace.extend_from_slice(b"circuitfix");
            Any::pack(&fibre::MsgPaymentPromiseTimeout {
                signer: acc.into(),
                payment_promise: Some(fibre::PaymentPromise {
                    chain_id: "circuit".into(),
                    height: 1,
                    namespace,
                    blob_size: 1,
                    blob_version: 0,
                    commitment: vec![1; 32],
                    creation_timestamp: time(1),
                    signer_public_key: Some(celestia_proto::cosmos::crypto::secp256k1::PubKey {
                        key: vec![2; 33],
                    }),
                    signature: vec![1],
                }),
            })
        }
        "/celestia.minfee.v1.MsgUpdateMinfeeParams" => Any::pack(&minfee::MsgUpdateMinfeeParams {
            authority: acc.into(),
            params: Some(minfee::Params {
                network_min_gas_price: "1000000000000".into(),
            }),
        }),
        "/celestia.signal.v1.MsgSignalVersion" => Any::pack(&signal::MsgSignalVersion {
            validator_address: val.into(),
            version: 99,
        }),
        "/celestia.signal.v1.MsgTryUpgrade" => {
            Any::pack(&signal::MsgTryUpgrade { signer: acc.into() })
        }
        "/celestia.valaddr.v1.MsgSetFibreProviderInfo" => {
            Any::pack(&valaddr::MsgSetFibreProviderInfo {
                signer: val.into(),
                host: "fibre.example:7980".into(),
            })
        }
        "/celestia.zkism.v1.MsgSubmitMessages" => Any::pack(&zkism::MsgSubmitMessages {
            id: HEX_ID.into(),
            proof: zk_proof,
            public_values: vec![1],
            signer: acc.into(),
        }),
        "/celestia.zkism.v1.MsgCreateInterchainSecurityModule" => {
            Any::pack(&zkism::MsgCreateInterchainSecurityModule {
                creator: acc.into(),
                state: vec![1; 32],
                merkle_tree_address: vec![2; 32],
                groth16_vkey: include_bytes!(
                    "../../../tier-3-app-modules/x/zkism/testdata/groth16_vk.bin"
                )
                .to_vec(),
                state_transition_vkey: vec![3; 32],
                state_membership_vkey: vec![4; 32],
            })
        }
        "/celestia.zkism.v1.MsgUpdateInterchainSecurityModule" => {
            Any::pack(&zkism::MsgUpdateInterchainSecurityModule {
                id: HEX_ID.into(),
                proof: zk_proof,
                public_values: vec![1],
                signer: acc.into(),
            })
        }
        "/cosmos.authz.v1beta1.MsgPruneExpiredGrants" => {
            Any::pack(&authz::MsgPruneExpiredGrants { pruner: acc.into() })
        }
        "/cosmos.bank.v1beta1.MsgMultiSend" => Any::pack(&bank::MsgMultiSend {
            inputs: vec![bank::Input {
                address: acc.into(),
                coins: vec![utia("1")],
            }],
            outputs: vec![bank::Output {
                address: fresh(),
                coins: vec![utia("1")],
            }],
        }),
        "/cosmos.bank.v1beta1.MsgSetSendEnabled" => Any::pack(&bank::MsgSetSendEnabled {
            authority: acc.into(),
            send_enabled: Vec::new(),
            use_default_for: Vec::new(),
        }),
        "/cosmos.bank.v1beta1.MsgUpdateParams" => Any::pack(&bank::MsgUpdateParams {
            authority: acc.into(),
            params: Some(bank::Params {
                send_enabled: Vec::new(),
                default_send_enabled: true,
            }),
        }),
        "/cosmos.circuit.v1.MsgAuthorizeCircuitBreaker" => {
            Any::pack(&circuit::MsgAuthorizeCircuitBreaker {
                granter: acc.into(),
                grantee: fresh(),
                permissions: Some(circuit::Permissions {
                    level: circuit::permissions::Level::SomeMsgs as i32,
                    limit_type_urls: vec!["/coverage.unused.Msg".into()],
                }),
            })
        }
        "/cosmos.consensus.v1.MsgUpdateParams" => Any::pack(&consensus::MsgUpdateParams {
            authority: acc.into(),
            ..Default::default()
        }),
        "/cosmos.distribution.v1beta1.MsgCommunityPoolSpend" => {
            Any::pack(&distribution::MsgCommunityPoolSpend {
                authority: acc.into(),
                recipient: fresh(),
                amount: vec![utia("1")],
            })
        }
        "/cosmos.distribution.v1beta1.MsgDepositValidatorRewardsPool" => {
            Any::pack(&distribution::MsgDepositValidatorRewardsPool {
                depositor: acc.into(),
                validator_address: val.into(),
                amount: vec![utia("1")],
            })
        }
        "/cosmos.distribution.v1beta1.MsgUpdateParams" => {
            Any::pack(&distribution::MsgUpdateParams {
                authority: acc.into(),
                params: Some(distribution::Params {
                    community_tax: "20000000000000000".into(),
                    base_proposer_reward: "0".into(),
                    bonus_proposer_reward: "0".into(),
                    withdraw_addr_enabled: true,
                }),
            })
        }
        "/cosmos.distribution.v1beta1.MsgWithdrawDelegatorReward" => {
            Any::pack(&distribution::MsgWithdrawDelegatorReward {
                delegator_address: acc.into(),
                validator_address: val.into(),
            })
        }
        "/cosmos.distribution.v1beta1.MsgWithdrawValidatorCommission" => {
            Any::pack(&distribution::MsgWithdrawValidatorCommission {
                validator_address: val.into(),
            })
        }
        "/cosmos.evidence.v1beta1.MsgSubmitEvidence" => Any::pack(&evidence::MsgSubmitEvidence {
            submitter: acc.into(),
            evidence: Some(Any::pack(&evidence::Equivocation {
                height: 1,
                time: time(1),
                power: 1,
                consensus_address: encoding::bech32::encode("celestiavalcons", &[9; 20])
                    .unwrap_or_default(),
            })),
        }),
        "/cosmos.gov.v1.MsgExecLegacyContent" => Any::pack(&gov::MsgExecLegacyContent {
            content: Some(text()),
            authority: acc.into(),
        }),
        "/cosmos.gov.v1.MsgUpdateParams" => Any::pack(&gov::MsgUpdateParams {
            authority: acc.into(),
            params: Some(gov::Params::default()),
        }),
        "/cosmos.gov.v1.MsgVoteWeighted" => Any::pack(&gov::MsgVoteWeighted {
            proposal_id: 1,
            voter: acc.into(),
            options: vec![gov::WeightedVoteOption {
                option: gov::VoteOption::Yes as i32,
                weight: "1.000000000000000000".into(),
            }],
            metadata: String::new(),
        }),
        "/cosmos.gov.v1beta1.MsgSubmitProposal" => Any::pack(&legacy::MsgSubmitProposal {
            content: Some(text()),
            initial_deposit: Vec::new(),
            proposer: acc.into(),
        }),
        "/cosmos.gov.v1beta1.MsgVote" => Any::pack(&legacy::MsgVote {
            proposal_id: 1,
            voter: acc.into(),
            option: legacy::VoteOption::Yes as i32,
        }),
        "/cosmos.slashing.v1beta1.MsgUnjail" => Any::pack(&slashing::MsgUnjail {
            validator_addr: val.into(),
        }),
        "/cosmos.slashing.v1beta1.MsgUpdateParams" => Any::pack(&slashing::MsgUpdateParams {
            authority: acc.into(),
            params: Some(slashing::Params::default()),
        }),
        "/cosmos.staking.v1beta1.MsgBeginRedelegate" => Any::pack(&staking::MsgBeginRedelegate {
            delegator_address: acc.into(),
            validator_src_address: val.into(),
            validator_dst_address: val.into(),
            amount: Some(utia("1")),
        }),
        "/cosmos.staking.v1beta1.MsgEditValidator" => Any::pack(&staking::MsgEditValidator {
            description: Some(staking::Description {
                moniker: "circuit".into(),
                ..Default::default()
            }),
            validator_address: val.into(),
            commission_rate: String::new(),
            min_self_delegation: String::new(),
        }),
        "/cosmos.staking.v1beta1.MsgUpdateParams" => Any::pack(&staking::MsgUpdateParams {
            authority: acc.into(),
            params: Some(staking::Params::default()),
        }),
        "/cosmos.upgrade.v1beta1.MsgSoftwareUpgrade" => Any::pack(&upgrade::MsgSoftwareUpgrade {
            authority: acc.into(),
            plan: Some(upgrade::Plan {
                name: "circuit".into(),
                height: 1_000_000,
                ..Default::default()
            }),
        }),
        "/cosmos.vesting.v1beta1.MsgCreateVestingAccount" => {
            Any::pack(&vesting::MsgCreateVestingAccount {
                from_address: acc.into(),
                to_address: fresh(),
                amount: vec![utia("1")],
                end_time: 4_000_000_000,
                delayed: false,
                start_time: 0,
            })
        }
        "/cosmos.vesting.v1beta1.MsgCreatePeriodicVestingAccount" => {
            Any::pack(&vesting::MsgCreatePeriodicVestingAccount {
                from_address: acc.into(),
                to_address: fresh(),
                start_time: 1,
                vesting_periods: vec![vesting::Period {
                    length: 1,
                    amount: vec![utia("1")],
                }],
            })
        }
        "/cosmos.vesting.v1beta1.MsgCreatePermanentLockedAccount" => {
            Any::pack(&vesting::MsgCreatePermanentLockedAccount {
                from_address: acc.into(),
                to_address: fresh(),
                amount: vec![utia("1")],
            })
        }
        "/hyperlane.core.interchain_security.v1.MsgAnnounceValidator" => {
            Any::pack(&ism::MsgAnnounceValidator {
                validator: format!("0x{}", "11".repeat(20)),
                storage_location: "file:///circuit".into(),
                signature: format!("0x{}", "22".repeat(65)),
                mailbox_id: HEX_ID.into(),
                creator: acc.into(),
            })
        }
        "/hyperlane.core.interchain_security.v1.MsgCreateMerkleRootMultisigIsm" => {
            Any::pack(&ism::MsgCreateMerkleRootMultisigIsm {
                creator: acc.into(),
                validators: vec![format!("0x{}", "11".repeat(20))],
                threshold: 1,
            })
        }
        "/hyperlane.core.interchain_security.v1.MsgCreateMessageIdMultisigIsm" => {
            Any::pack(&ism::MsgCreateMessageIdMultisigIsm {
                creator: acc.into(),
                validators: vec![format!("0x{}", "11".repeat(20))],
                threshold: 1,
            })
        }
        "/hyperlane.core.interchain_security.v1.MsgCreateRoutingIsm" => {
            Any::pack(&ism::MsgCreateRoutingIsm {
                creator: acc.into(),
                routes: Vec::new(),
            })
        }
        "/hyperlane.core.interchain_security.v1.MsgRemoveRoutingIsmDomain" => {
            Any::pack(&ism::MsgRemoveRoutingIsmDomain {
                ism_id: HEX_ID.into(),
                domain: 1,
                owner: acc.into(),
            })
        }
        "/hyperlane.core.interchain_security.v1.MsgSetRoutingIsmDomain" => {
            Any::pack(&ism::MsgSetRoutingIsmDomain {
                ism_id: HEX_ID.into(),
                route: Some(ism::Route {
                    ism: HEX_ID.into(),
                    domain: 1,
                }),
                owner: acc.into(),
            })
        }
        "/hyperlane.core.interchain_security.v1.MsgUpdateRoutingIsmOwner" => {
            Any::pack(&ism::MsgUpdateRoutingIsmOwner {
                ism_id: HEX_ID.into(),
                owner: acc.into(),
                new_owner: fresh(),
                renounce_ownership: false,
            })
        }
        "/hyperlane.core.post_dispatch.v1.MsgCreateMerkleTreeHook" => {
            Any::pack(&post_dispatch::MsgCreateMerkleTreeHook {
                owner: acc.into(),
                mailbox_id: HEX_ID.into(),
            })
        }
        "/celestia.blob.v1.MsgPayForBlobs" => super::zero_blob_pfb(acc, *b"circuitpfb", 1),
        other => panic!("no circuit fixture message for {other}"),
    };
    assert_eq!(msg.type_url, type_url);
    msg
}

/// The tripped types, in trip batches. `MsgSoftwareUpgrade` is in a batch
/// after its genesis breaker is reset; `MsgAuthorizeCircuitBreaker` is in
/// the fourth batch because the admin needs it until then. The last batch
/// trips zkISM creation (with the zkism crate's test verifying key, which
/// `ValidateBasic` parses) and `MsgPayForBlobs`, sent as a blob tx, which
/// `PrepareProposal` puts after the other transactions.
pub(super) const TRIP_BATCHES: [&[&str]; 5] = [
    &[
        "/celestia.blob.v1.MsgUpdateBlobParams",
        "/celestia.fibre.v1.MsgDepositToEscrow",
        "/celestia.fibre.v1.MsgRequestWithdrawal",
        "/celestia.fibre.v1.MsgPaymentPromiseTimeout",
        "/celestia.minfee.v1.MsgUpdateMinfeeParams",
        "/celestia.signal.v1.MsgSignalVersion",
        "/celestia.signal.v1.MsgTryUpgrade",
        "/celestia.valaddr.v1.MsgSetFibreProviderInfo",
        "/celestia.zkism.v1.MsgSubmitMessages",
        "/celestia.zkism.v1.MsgUpdateInterchainSecurityModule",
        "/cosmos.authz.v1beta1.MsgPruneExpiredGrants",
    ],
    &[
        "/cosmos.bank.v1beta1.MsgMultiSend",
        "/cosmos.bank.v1beta1.MsgSetSendEnabled",
        "/cosmos.bank.v1beta1.MsgUpdateParams",
        "/cosmos.consensus.v1.MsgUpdateParams",
        "/cosmos.distribution.v1beta1.MsgCommunityPoolSpend",
        "/cosmos.distribution.v1beta1.MsgDepositValidatorRewardsPool",
        "/cosmos.distribution.v1beta1.MsgUpdateParams",
        "/cosmos.distribution.v1beta1.MsgWithdrawDelegatorReward",
        "/cosmos.distribution.v1beta1.MsgWithdrawValidatorCommission",
        "/cosmos.evidence.v1beta1.MsgSubmitEvidence",
        "/cosmos.gov.v1.MsgExecLegacyContent",
    ],
    &[
        "/cosmos.gov.v1.MsgUpdateParams",
        "/cosmos.gov.v1.MsgVoteWeighted",
        "/cosmos.gov.v1beta1.MsgSubmitProposal",
        "/cosmos.gov.v1beta1.MsgVote",
        "/cosmos.slashing.v1beta1.MsgUnjail",
        "/cosmos.slashing.v1beta1.MsgUpdateParams",
        "/cosmos.staking.v1beta1.MsgBeginRedelegate",
        "/cosmos.staking.v1beta1.MsgEditValidator",
        "/cosmos.staking.v1beta1.MsgUpdateParams",
        "/cosmos.upgrade.v1beta1.MsgSoftwareUpgrade",
        "/cosmos.vesting.v1beta1.MsgCreateVestingAccount",
    ],
    &[
        "/cosmos.vesting.v1beta1.MsgCreatePeriodicVestingAccount",
        "/cosmos.vesting.v1beta1.MsgCreatePermanentLockedAccount",
        "/hyperlane.core.interchain_security.v1.MsgAnnounceValidator",
        "/hyperlane.core.interchain_security.v1.MsgCreateMerkleRootMultisigIsm",
        "/hyperlane.core.interchain_security.v1.MsgCreateMessageIdMultisigIsm",
        "/hyperlane.core.interchain_security.v1.MsgCreateRoutingIsm",
        "/hyperlane.core.interchain_security.v1.MsgRemoveRoutingIsmDomain",
        "/hyperlane.core.interchain_security.v1.MsgSetRoutingIsmDomain",
        "/hyperlane.core.interchain_security.v1.MsgUpdateRoutingIsmOwner",
        "/hyperlane.core.post_dispatch.v1.MsgCreateMerkleTreeHook",
        "/cosmos.circuit.v1.MsgAuthorizeCircuitBreaker",
    ],
    &[
        "/celestia.zkism.v1.MsgCreateInterchainSecurityModule",
        "/celestia.blob.v1.MsgPayForBlobs",
    ],
];

/// Blocks of the fixture, each with a comment.
/// `upgrades_disabled`: the scenario's state disables the two upgrade
/// messages (Celestia's default genesis); the `upgrade` scenario, which runs
/// at app version 11, recorded an empty disabled list.
fn circuit_blocks(upgrades_disabled: bool) -> Vec<(&'static str, Vec<Tx>)> {
    use celestia_proto::cosmos::{
        circuit::v1 as circuit, gov::v1 as gov, upgrade::v1beta1 as upgrade,
    };
    let accts = accounts(0);
    let acc = |i: usize| accts[i].acc.clone();
    let admin = acc(ADMIN);
    let senders: Vec<usize> = (0..ACCOUNTS).filter(|&i| i != ADMIN).collect();
    let authorize = |grantee: String, permissions: Option<circuit::Permissions>| {
        Any::pack(&circuit::MsgAuthorizeCircuitBreaker {
            granter: admin.clone(),
            grantee,
            permissions,
        })
    };
    let super_admin = Some(circuit::Permissions {
        level: circuit::permissions::Level::SuperAdmin as i32,
        limit_type_urls: Vec::new(),
    });
    let upgrades = vec![
        upgrade::MsgSoftwareUpgrade::type_url(),
        upgrade::MsgCancelUpgrade::type_url(),
    ];
    let mut out = vec![
        (
            "an expedited proposal makes account 1 a circuit super admin",
            vec![ok(
                0,
                Any::pack(&gov::MsgSubmitProposal {
                    messages: vec![Any::pack(&circuit::MsgAuthorizeCircuitBreaker {
                        granter: GOV.into(),
                        grantee: admin.clone(),
                        permissions: super_admin.clone(),
                    })],
                    initial_deposit: vec![utia("50000000000")],
                    proposer: acc(0),
                    metadata: String::new(),
                    title: "circuit super admin".into(),
                    summary: "circuit breaker fixture".into(),
                    expedited: true,
                }),
            )],
        ),
        (
            "yes votes; the time jump of this block ends the voting period",
            (0..ACCOUNTS - 1).map(vote).collect(),
        ),
        (
            "authorization handler errors, an unauthorized reset of a type the admin \
             just tripped, then the admin re-enables the upgrade messages if disabled",
            {
                let mut txs = vec![
                    fail(
                        ADMIN,
                        authorize(acc(2), None),
                        "sdk",
                        18,
                        "permissions cannot be nil",
                    ),
                    fail(
                        ADMIN,
                        authorize(
                            encoding::bech32::encode("cosmos", &accts[2].addr).unwrap_or_default(),
                            super_admin.clone(),
                        ),
                        "sdk",
                        35,
                        "hrp does not match bech32 prefix",
                    ),
                    fail(
                        ADMIN,
                        authorize(
                            encoding::bech32::encode("celestia", &[]).unwrap_or_default(),
                            super_admin.clone(),
                        ),
                        "sdk",
                        9,
                        "addresses cannot be empty",
                    ),
                    fail(
                        ADMIN,
                        authorize(String::new(), super_admin.clone()),
                        "undefined",
                        1,
                        "empty address string is not allowed",
                    ),
                    ok(
                        ADMIN,
                        Any::pack(&circuit::MsgTripCircuitBreaker {
                            authority: admin.clone(),
                            msg_type_urls: vec![UNUSED_URL.into()],
                        }),
                    ),
                    fail(
                        2,
                        Any::pack(&circuit::MsgResetCircuitBreaker {
                            authority: acc(2),
                            msg_type_urls: vec![UNUSED_URL.into()],
                        }),
                        "sdk",
                        4,
                        "does not have permission to reset circuit breaker",
                    ),
                ];
                if upgrades_disabled {
                    txs.push(ok(
                        ADMIN,
                        Any::pack(&circuit::MsgResetCircuitBreaker {
                            authority: admin.clone(),
                            msg_type_urls: upgrades,
                        }),
                    ));
                }
                txs
            },
        ),
        (
            "direct upgrade messages whose authority is not governance",
            vec![
                fail(
                    2,
                    tripped_message(
                        &upgrade::MsgSoftwareUpgrade::type_url(),
                        &acc(2),
                        &accts[2].val,
                    ),
                    "upgrade",
                    6,
                    "expected authority account",
                ),
                fail(
                    3,
                    Any::pack(&upgrade::MsgCancelUpgrade { authority: acc(3) }),
                    "upgrade",
                    6,
                    "expected authority account",
                ),
            ],
        ),
    ];
    for batch in TRIP_BATCHES {
        assert!(batch.len() <= senders.len());
        let mut txs = vec![ok(
            ADMIN,
            Any::pack(&circuit::MsgTripCircuitBreaker {
                authority: admin.clone(),
                msg_type_urls: batch.iter().map(|url| (*url).to_owned()).collect(),
            }),
        )];
        for (url, &i) in batch.iter().zip(&senders) {
            txs.push(fail(
                i,
                tripped_message(url, &acc(i), &accts[i].val),
                "undefined",
                1,
                NOT_ALLOWED,
            ));
        }
        out.push((
            "the admin trips a batch; each later tx is of a tripped type",
            txs,
        ));
    }
    out
}

/// The single bonded validator of the recorded `authz-feegrant` state, whose
/// next proposal id is 1.
const AUTHZ_FEEGRANT_VALIDATOR: &str = "celestiavaloper19pxhsd5vj4uf8xa0268z7jmsgrm40n94udw976";
/// The single bonded validator of the recorded `upgrade` state (generated
/// blocks run at app version 11), whose next proposal id is 11.
const UPGRADE_VALIDATOR: &str = "celestiavaloper1mln96p0dvd0p4tu4zdtv2f87cgw8asesejcll5";
/// A coin whose `amount` field is omitted on the wire (Go: nil `Int`).
fn no_amount() -> Coin {
    utia("")
}

fn commission(
    rate: &str,
    max: &str,
    change: &str,
) -> Option<celestia_proto::cosmos::staking::v1beta1::CommissionRates> {
    Some(celestia_proto::cosmos::staking::v1beta1::CommissionRates {
        rate: rate.into(),
        max_rate: max.into(),
        max_change_rate: change.into(),
    })
}

fn create_validator(acct: &super::Acct, key: u8, value: &str, min_self: &str, change: &str) -> Any {
    use celestia_proto::cosmos::{crypto::ed25519, staking::v1beta1 as staking};
    #[expect(
        deprecated,
        reason = "delegator_address is deprecated; Go still decodes it"
    )]
    let msg = staking::MsgCreateValidator {
        description: Some(staking::Description {
            moniker: format!("boundary{key}"),
            ..Default::default()
        }),
        commission: commission("100000000000000000", "200000000000000000", change),
        min_self_delegation: min_self.into(),
        delegator_address: String::new(),
        validator_address: acct.val.clone(),
        pubkey: Some(Any::pack(&ed25519::PubKey { key: vec![key; 32] })),
        value: Some(utia(value)),
    };
    Any::pack(&msg)
}

/// Blocks of the `handler-boundaries` fixture on a recorded state whose only
/// bonded validator is `validator` and whose next proposal id is `proposal`.
#[expect(
    clippy::too_many_lines,
    reason = "the handler-boundaries fixture blocks in order, as one table"
)]
fn handler_blocks(validator: &str, proposal_id: u64) -> Vec<(&'static str, Vec<Tx>)> {
    use celestia_proto::celestia::{
        fibre::v1 as fibre, valaddr::v1 as valaddr, zkism::v1 as zkism,
    };
    use celestia_proto::cosmos::{
        bank::v1beta1 as bank, distribution::v1beta1 as distribution,
        feegrant::v1beta1 as feegrant, gov::v1 as gov, gov::v1beta1 as legacy,
        staking::v1beta1 as staking, vesting::v1beta1 as vesting,
    };
    let accts = accounts(0);
    let acc = |i: usize| accts[i].acc.clone();
    let v0 = validator.to_owned();
    let too_much = "2000000000000000";
    let long_metadata = "m".repeat(256);
    let gov_send = |to: &str| {
        Any::pack(&bank::MsgSend {
            from_address: GOV.into(),
            to_address: to.into(),
            amount: vec![utia("1")],
        })
    };
    let proposal = |proposer: String, messages: Vec<Any>, deposit: Vec<Coin>, summary: String| {
        Any::pack(&gov::MsgSubmitProposal {
            messages,
            initial_deposit: deposit,
            proposer,
            metadata: String::new(),
            title: "boundary".into(),
            summary,
            expedited: false,
        })
    };
    let grant = |granter: String, grantee: String, allowance: Any| {
        Any::pack(&feegrant::MsgGrantAllowance {
            granter,
            grantee,
            allowance: Some(allowance),
        })
    };
    let zk_id = format!("0x{}", "ab".repeat(32));
    let undelegate = || {
        Any::pack(&staking::MsgUndelegate {
            delegator_address: acc(10),
            validator_address: v0.clone(),
            amount: Some(utia("1000")),
        })
    };
    let redelegate = |src: &str, dst: &str| {
        Any::pack(&staking::MsgBeginRedelegate {
            delegator_address: acc(11),
            validator_src_address: src.into(),
            validator_dst_address: dst.into(),
            amount: Some(utia("1000")),
        })
    };
    let v11 = accts[11].val.clone();
    let mut out = vec![
        (
            "proposal 1 enters its voting period; governance, balance and staking \
             creation errors",
            vec![
                ok(
                    0,
                    proposal(
                        acc(0),
                        vec![gov_send(&acc(0))],
                        vec![utia("10000000000")],
                        "ok".into(),
                    ),
                ),
                fail(
                    1,
                    proposal(
                        acc(1),
                        vec![gov_send(&acc(1))],
                        Vec::new(),
                        "s".repeat(10_201),
                    ),
                    "gov",
                    22,
                    "summary too long",
                ),
                fail(
                    2,
                    proposal(
                        acc(2),
                        vec![gov_send(&acc(2))],
                        vec![utia(too_much)],
                        "deposit".into(),
                    ),
                    "sdk",
                    5,
                    "insufficient funds",
                ),
                fail(
                    3,
                    proposal(
                        acc(3),
                        vec![Any::pack(&bank::MsgSend {
                            from_address: encoding::bech32::encode("celestia", &[])
                                .unwrap_or_default(),
                            to_address: acc(3),
                            amount: vec![utia("1")],
                        })],
                        Vec::new(),
                        "empty signer".into(),
                    ),
                    "sdk",
                    9,
                    "addresses cannot be empty",
                ),
                fail(
                    4,
                    proposal(
                        acc(4),
                        vec![gov_send(&acc(4))],
                        vec![no_amount()],
                        "nil deposit".into(),
                    ),
                    "undefined",
                    111_222,
                    "panic",
                ),
                fail(
                    5,
                    Any::pack(&gov::MsgUpdateParams {
                        authority: acc(5),
                        params: Some(gov::Params::default()),
                    }),
                    "gov",
                    13,
                    "expected gov account as only signer",
                ),
                fail(
                    6,
                    Any::pack(&bank::MsgMultiSend {
                        inputs: vec![bank::Input {
                            address: acc(6),
                            coins: vec![utia(too_much)],
                        }],
                        outputs: vec![bank::Output {
                            address: acc(0),
                            coins: vec![utia(too_much)],
                        }],
                    }),
                    "sdk",
                    5,
                    "insufficient funds",
                ),
                fail(
                    7,
                    create_validator(&accts[7], 107, too_much, "1", "10000000000000000"),
                    "sdk",
                    5,
                    "insufficient funds",
                ),
                fail(
                    8,
                    create_validator(&accts[8], 108, "1000000", "1", "-10000000000000000"),
                    "staking",
                    13,
                    "commission change rate must be positive",
                ),
                fail(
                    9,
                    create_validator(&accts[9], 109, "1", "2", "10000000000000000"),
                    "staking",
                    16,
                    "must be greater than their minimum self delegation",
                ),
                fail(
                    10,
                    create_validator(&accts[10], 110, "1000000", "", "10000000000000000"),
                    "undefined",
                    111_222,
                    "panic",
                ),
                ok(
                    11,
                    create_validator(&accts[11], 111, "1000000", "1", "10000000000000000"),
                ),
            ],
        ),
        (
            "vote, deposit and validator-update errors on proposal 1 and the new validator",
            vec![
                fail(
                    0,
                    Any::pack(&gov::MsgVote {
                        proposal_id,
                        voter: acc(0),
                        option: gov::VoteOption::Yes as i32,
                        metadata: long_metadata.clone(),
                    }),
                    "gov",
                    15,
                    "metadata too long",
                ),
                fail(
                    1,
                    Any::pack(&gov::MsgVoteWeighted {
                        proposal_id,
                        voter: acc(1),
                        options: vec![gov::WeightedVoteOption {
                            option: gov::VoteOption::Yes as i32,
                            weight: "1.000000000000000000".into(),
                        }],
                        metadata: long_metadata,
                    }),
                    "gov",
                    15,
                    "metadata too long",
                ),
                fail(
                    2,
                    Any::pack(&gov::MsgDeposit {
                        proposal_id,
                        depositor: acc(2),
                        amount: vec![utia(too_much)],
                    }),
                    "sdk",
                    5,
                    "insufficient funds",
                ),
                fail(
                    3,
                    Any::pack(&gov::MsgDeposit {
                        proposal_id,
                        depositor: acc(3),
                        amount: vec![no_amount()],
                    }),
                    "undefined",
                    111_222,
                    "panic",
                ),
                fail(
                    4,
                    Any::pack(&legacy::MsgDeposit {
                        proposal_id,
                        depositor: acc(4),
                        amount: vec![Coin {
                            denom: "uatom".into(),
                            amount: "1".into(),
                        }],
                    }),
                    "gov",
                    23,
                    "invalid deposit denom",
                ),
                fail(
                    5,
                    Any::pack(&legacy::MsgDeposit {
                        proposal_id,
                        depositor: acc(5),
                        amount: vec![utia(too_much)],
                    }),
                    "sdk",
                    5,
                    "insufficient funds",
                ),
                fail(
                    6,
                    Any::pack(&legacy::MsgDeposit {
                        proposal_id,
                        depositor: acc(6),
                        amount: vec![no_amount()],
                    }),
                    "undefined",
                    111_222,
                    "panic",
                ),
                fail(
                    7,
                    Any::pack(&distribution::MsgFundCommunityPool {
                        amount: vec![no_amount()],
                        depositor: acc(7),
                    }),
                    "undefined",
                    111_222,
                    "panic",
                ),
                fail(
                    8,
                    Any::pack(&distribution::MsgDepositValidatorRewardsPool {
                        depositor: acc(8),
                        validator_address: v0.clone(),
                        amount: vec![no_amount()],
                    }),
                    "undefined",
                    111_222,
                    "panic",
                ),
                fail(
                    9,
                    Any::pack(&distribution::MsgDepositValidatorRewardsPool {
                        depositor: acc(9),
                        validator_address: encoding::bech32::encode("celestiavaloper", &[])
                            .unwrap_or_default(),
                        amount: vec![utia("1")],
                    }),
                    "sdk",
                    9,
                    "addresses cannot be empty",
                ),
                fail(
                    10,
                    Any::pack(&distribution::MsgDepositValidatorRewardsPool {
                        depositor: acc(10),
                        validator_address: String::new(),
                        amount: vec![utia("1")],
                    }),
                    "undefined",
                    1,
                    "empty address string is not allowed",
                ),
                fail(
                    11,
                    Any::pack(&staking::MsgEditValidator {
                        description: Some(staking::Description {
                            moniker: "boundary111".into(),
                            ..Default::default()
                        }),
                        validator_address: v11.clone(),
                        commission_rate: "110000000000000000".into(),
                        min_self_delegation: String::new(),
                    }),
                    "staking",
                    12,
                    "commission cannot be changed more than once in 24h",
                ),
            ],
        ),
        (
            "allowance, vesting, staking, fibre, valaddr and zkISM errors; setup of \
             delegations and an escrow; redelegation entry limits",
            {
                let mut txs = vec![
                    fail(
                        0,
                        grant(
                            acc(0),
                            acc(1),
                            Any::pack(&feegrant::BasicAllowance {
                                spend_limit: Vec::new(),
                                expiration: time(-100),
                            }),
                        ),
                        "feegrant",
                        4,
                        "expiration time cannot be negative",
                    ),
                    fail(
                        1,
                        grant(
                            acc(1),
                            acc(2),
                            Any::pack(&feegrant::AllowedMsgAllowance {
                                allowance: Some(Any::pack(&feegrant::BasicAllowance::default())),
                                allowed_messages: Vec::new(),
                            }),
                        ),
                        "feegrant",
                        6,
                        "allowed messages are empty",
                    ),
                    fail(
                        2,
                        grant(
                            acc(2),
                            acc(2).to_uppercase(),
                            Any::pack(&feegrant::BasicAllowance::default()),
                        ),
                        "sdk",
                        7,
                        "cannot self-grant fee authorization",
                    ),
                    fail(
                        3,
                        Any::pack(&vesting::MsgCreateVestingAccount {
                            from_address: acc(3),
                            to_address: super::module_address("distribution"),
                            amount: vec![utia("1")],
                            end_time: 4_000_000_000,
                            delayed: false,
                            start_time: 1,
                        }),
                        "sdk",
                        4,
                        "is not allowed to receive funds",
                    ),
                    fail(
                        4,
                        Any::pack(&staking::MsgCancelUnbondingDelegation {
                            delegator_address: acc(4),
                            validator_address: accts[4].val.clone(),
                            amount: Some(utia("1")),
                            creation_height: 1,
                        }),
                        "staking",
                        3,
                        "validator does not exist",
                    ),
                    fail(
                        5,
                        Any::pack(&valaddr::MsgSetFibreProviderInfo {
                            signer: accts[5].val.clone(),
                            host: "fibre.example:7980".into(),
                        }),
                        "valaddr",
                        2,
                        "validator not found",
                    ),
                    fail(
                        6,
                        Any::pack(&zkism::MsgSubmitMessages {
                            id: zk_id.clone(),
                            proof: vec![7; 356],
                            public_values: vec![1],
                            signer: acc(6),
                        }),
                        "zkism",
                        2,
                        "ism not found",
                    ),
                    fail(
                        7,
                        Any::pack(&zkism::MsgUpdateInterchainSecurityModule {
                            id: zk_id,
                            proof: vec![7; 356],
                            public_values: vec![1],
                            signer: acc(7),
                        }),
                        "zkism",
                        2,
                        "ism not found",
                    ),
                    ok(
                        8,
                        Any::pack(&fibre::MsgDepositToEscrow {
                            signer: acc(8),
                            amount: Some(utia("1000")),
                        }),
                    ),
                    ok(
                        10,
                        Any::pack(&staking::MsgDelegate {
                            delegator_address: acc(10),
                            validator_address: v0.clone(),
                            amount: Some(utia("1000000000")),
                        }),
                    ),
                    ok(
                        11,
                        Any::pack(&staking::MsgDelegate {
                            delegator_address: acc(11),
                            validator_address: v0.clone(),
                            amount: Some(utia("1000000000")),
                        }),
                    ),
                ];
                // Redelegation entries never merge: the eighth of one
                // (delegator, source, destination) exceeds max_entries 7.
                for _ in 0..7 {
                    txs.push(ok(11, redelegate(&v0, &v11)));
                }
                txs.push(fail(
                    11,
                    redelegate(&v0, &v11),
                    "staking",
                    33,
                    "too many redelegation entries",
                ));
                // The destination just received a redelegation from this
                // delegator, so it cannot be a source yet.
                txs.push(fail(
                    11,
                    redelegate(&v11, &v0),
                    "staking",
                    32,
                    "redelegation to this validator already in progress",
                ));
                txs
            },
        ),
        (
            "a second withdrawal request in the same block; the first unbonding entry",
            vec![
                ok(
                    8,
                    Any::pack(&fibre::MsgRequestWithdrawal {
                        signer: acc(8),
                        amount: Some(utia("1")),
                    }),
                ),
                fail(
                    8,
                    Any::pack(&fibre::MsgRequestWithdrawal {
                        signer: acc(8),
                        amount: Some(utia("1")),
                    }),
                    "sdk",
                    18,
                    "withdrawal request already exists",
                ),
                ok(10, undelegate()),
            ],
        ),
    ];
    // Unbonding entries of one height merge, so each entry needs its own
    // block; the eighth exceeds max_entries 7.
    for _ in 0..6 {
        out.push(("another unbonding entry", vec![ok(10, undelegate())]));
    }
    out.push((
        "the eighth unbonding entry and a cancel at a height without an entry",
        vec![
            fail(
                10,
                undelegate(),
                "staking",
                27,
                "too many unbonding delegation entries",
            ),
            fail(
                10,
                Any::pack(&staking::MsgCancelUnbondingDelegation {
                    delegator_address: acc(10),
                    validator_address: v0,
                    amount: Some(utia("1")),
                    creation_height: 1,
                }),
                "sdk",
                38,
                "unbonding delegation entry is not found",
            ),
        ],
    ));
    out
}

/// A committed fixture: its name and generated script and expectations.
pub(super) struct Fixture {
    pub name: &'static str,
    pub script: String,
    pub expected: String,
}

/// Every generated fixture.
pub(super) fn fixtures() -> Vec<Fixture> {
    let mut out = Vec::new();
    let circuit = "Circuit breaker boundaries: governance authorizes a super admin, who reaches\n\
         the circuit handler errors and trips message types ahead of transactions of\n\
         those types in the same block. Run with DELIVER_GOVPASS=1, DELIVER_SCRIPT_AT=4,\n\
         DELIVER_TIME_JUMP_AT=5 and DELIVER_TIME_JUMP_SECONDS=3600 (crates/fuzz-diff/coverage.sh).";
    for (name, header, blocks) in [
        (
            "circuit-breaker-boundaries",
            format!(
                "{circuit}\nScenario `gov` (app version 10), whose genesis disables the upgrade messages."
            ),
            circuit_blocks(true),
        ),
        (
            "circuit-breaker-boundaries-v11",
            format!("{circuit}\nScenario `upgrade` at app version 11, which disables no message."),
            circuit_blocks(false),
        ),
        (
            "handler-boundaries",
            "Direct handler errors on the recorded `authz-feegrant` state (app version 10;\n\
             proposal 1 is the first proposal; one bonded validator)."
                .to_owned(),
            handler_blocks(AUTHZ_FEEGRANT_VALIDATOR, 1),
        ),
        (
            "handler-boundaries-v11",
            "Direct handler errors on the recorded `upgrade` state at app version 11\n\
             (proposal 11 is the first proposal; one bonded validator)."
                .to_owned(),
            handler_blocks(UPGRADE_VALIDATOR, 11),
        ),
    ] {
        let (script, expected) = render(&header, blocks);
        out.push(Fixture {
            name,
            script,
            expected,
        });
    }
    out.extend(super::governed_fixtures::fixtures());
    out.extend(super::ibc_governed_fixtures::fixtures());
    out.extend(super::power_fixtures::fixtures());
    out.extend(super::hyperlane_fixtures::fixtures());
    out
}

/// A fixture's script text and expectation JSON.
pub(super) fn render(header: &str, blocks: Vec<(&'static str, Vec<Tx>)>) -> (String, String) {
    let mut script = String::from(
        "# Generated by crates/fuzz-diff/src/deliver/script_fixtures.rs; do not edit.\n",
    );
    for line in header.lines() {
        let _ = writeln!(script, "# {line}");
    }
    let mut expected = Vec::new();
    for (i, (comment, txs)) in blocks.into_iter().enumerate() {
        if i > 0 {
            script.push_str("---\n");
        }
        let _ = writeln!(script, "# {comment}");
        for tx in txs {
            match &tx.msg {
                Some(msg) => {
                    let _ = writeln!(
                        script,
                        "{} {} {}",
                        signer_token(tx.signer),
                        msg.type_url,
                        hex::encode(&msg.value)
                    );
                }
                None => {
                    let _ = writeln!(script, "{} {}", tx.line, signer_token(tx.signer));
                }
            }
            if tx.line == "doublesign" {
                continue;
            }
            let mut outcome = serde_json::json!({
                "type_url": tx.type_url,
                "codespace": tx.codespace,
                "code": tx.code,
                "log_contains": tx.log,
            });
            if let Some(p) = &tx.proposal {
                outcome["proposal"] = serde_json::json!({
                    "type_url": p.type_url,
                    "codespace": p.codespace,
                    "code": p.code,
                    "log_contains": p.log,
                });
            }
            expected.push(outcome);
        }
    }
    let mut json = serde_json::to_string_pretty(&expected).unwrap_or_default();
    json.push('\n');
    (script, json)
}

#[cfg(test)]
mod tests {
    use super::super::{read_script, script_expectations, script_tx_count};
    use super::*;

    fn fixture(name: &str) -> (String, String) {
        let f = fixtures().into_iter().find(|f| f.name == name).unwrap();
        (f.script, f.expected)
    }

    #[test]
    fn script_fixtures_match_their_generator() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        for f in fixtures() {
            let script = root.join(format!("{}.script", f.name));
            let expected = root.join(format!("{}.expected.json", f.name));
            if std::env::var_os("FUZZ_DIFF_BLESS_FIXTURES").is_some() {
                std::fs::write(&script, &f.script).unwrap();
                std::fs::write(&expected, &f.expected).unwrap();
            }
            for (path, text) in [(script, &f.script), (expected, &f.expected)] {
                assert_eq!(
                    &std::fs::read_to_string(&path).unwrap_or_default(),
                    text,
                    "{} is stale: regenerate with FUZZ_DIFF_BLESS_FIXTURES=1",
                    path.display()
                );
            }
            // The deliver driver accepts both files.
            let parsed = read_script(&f.script, accounts(0).len()).unwrap();
            let outcomes = script_expectations(&f.expected).unwrap();
            assert_eq!(script_tx_count(&parsed), outcomes.len());
        }
    }

    #[test]
    fn handler_fixture_pins_one_outcome_per_transaction_without_ante_failures() {
        let (script, expected) = fixture("handler-boundaries");
        let script = read_script(&script, ACCOUNTS).unwrap();
        let expected = script_expectations(&expected).unwrap();
        let mut offset = 0;
        for block in &script {
            for (j, (_, msg, _)) in block.iter().enumerate() {
                assert_eq!(msg.type_url, expected[offset + j].type_url);
            }
            offset += block.len();
        }
        // Each staking limit needs eight entries: seven unbonding blocks
        // before the failing one, and eight redelegations in one block.
        let undelegate = celestia_proto::cosmos::staking::v1beta1::MsgUndelegate::type_url();
        let blocks_with_undelegate = script
            .iter()
            .filter(|b| b.iter().any(|t| t.1.type_url == undelegate))
            .count();
        assert_eq!(blocks_with_undelegate, 8);
        let failed: Vec<_> = expected.iter().filter(|e| e.code != 0).collect();
        assert!(failed.iter().all(|e| !e.type_url.contains("ibc")));
        assert!(
            failed
                .iter()
                .any(|e| (e.codespace.as_str(), e.code) == ("staking", 27))
        );
        assert!(
            failed
                .iter()
                .any(|e| (e.codespace.as_str(), e.code) == ("staking", 33))
        );
    }

    #[test]
    fn circuit_breaker_fixture_trips_each_type_before_one_sender_sends_it() {
        use celestia_proto::cosmos::circuit::v1::MsgTripCircuitBreaker;
        use prost::Message as _;

        let (script, expected) = fixture("circuit-breaker-boundaries");
        let script = read_script(&script, ACCOUNTS).unwrap();
        let expected = script_expectations(&expected).unwrap();
        assert_eq!(script.iter().map(Vec::len).sum::<usize>(), expected.len());
        let trips: Vec<_> = script
            .iter()
            .filter(|block| block[0].1.type_url == MsgTripCircuitBreaker::type_url())
            .collect();
        assert_eq!(trips.len(), TRIP_BATCHES.len());
        let mut tripped = std::collections::BTreeSet::new();
        for (block, batch) in trips.iter().zip(TRIP_BATCHES) {
            let (admin, trip, _) = &block[0];
            assert_eq!(*admin, ADMIN);
            let trip = MsgTripCircuitBreaker::decode(trip.value.as_slice()).unwrap();
            assert_eq!(trip.msg_type_urls, batch);
            // One transaction per sender: a circuit failure does not
            // increment the sequence, so a second one would fail differently.
            let senders: std::collections::BTreeSet<_> = block[1..].iter().map(|t| t.0).collect();
            assert_eq!(senders.len(), block.len() - 1);
            assert!(!senders.contains(&ADMIN));
            let sent: Vec<_> = block[1..].iter().map(|t| t.1.type_url.as_str()).collect();
            assert_eq!(sent, batch);
            for url in batch {
                assert!(tripped.insert(*url), "{url} tripped twice");
                assert!(!url.contains("ibc"), "IBC types are out of this fixture");
            }
        }
        let mut offset = 0;
        for block in &script {
            for (j, (_, msg, _)) in block.iter().enumerate() {
                let outcome = &expected[offset + j];
                if msg.type_url != "vote" {
                    assert_eq!(msg.type_url, outcome.type_url);
                }
                if j > 0 && block[0].1.type_url == MsgTripCircuitBreaker::type_url() {
                    assert_eq!((outcome.codespace.as_str(), outcome.code), ("undefined", 1));
                    assert_eq!(outcome.log_contains, NOT_ALLOWED);
                }
            }
            offset += block.len();
        }
    }
}
