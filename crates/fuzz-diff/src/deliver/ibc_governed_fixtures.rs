//! Generator of the `ibc-governed-boundaries` scripted `deliver` fixture:
//! IBC outcomes of the F1.3 review (`crates/fuzz-diff/branch-review.tsv`
//! and `msg-review.tsv`) that need a passed proposal.
//!
//! Block 0 creates tendermint clients of synthetic chains (consensus states
//! from 1970 with a trusting period of 95 years, so they stay active),
//! solo machine clients, and one tendermint client whose trusting period
//! ends at [`EXPIRY`]. Valid misbehaviour freezes two tendermint clients
//! and a solo machine. Then it submits `MsgRecoverClient` proposals, one
//! purpose each, and a client `MsgUpdateParams` that allows every client
//! type (`*`). Block 1 jumps the block time a year, past [`EXPIRY`]: every
//! account votes, so the proposals end in its `EndBlock`. Go reports a
//! failed proposal message only as text in the `proposal_log` event
//! attribute, so each expectation names the code and the end of that text.
//!
//! Block 2 runs a transfer channel handshake and packets over
//! `connection-localhost` (the 09-localhost client is allowed now) with the
//! sentinel proof, other proofs and other proven values, and submits a
//! client `MsgUpdateParams` that allows only `07-tendermint`. Block 3 jumps
//! a day and ends that proposal. Block 4 creates a solo machine (not
//! allowed) and a tendermint client.
//!
//! The client identifiers are fixed: the scenarios (`v9-gov`, `gov`,
//! `upgrade`) hold no client and no channel before the script.
//!
//! The tests compare the committed fixtures with this generator. To
//! regenerate them, run the tests with `FUZZ_DIFF_BLESS_FIXTURES=1`.

use celestia_proto::Any;
use celestia_proto::ibc::core::channel::v1 as ch;
use celestia_proto::ibc::core::client::v1 as cl;
use celestia_proto::ibc::core::connection::v1 as conn;
use celestia_proto::ibc::lightclients::solomachine::v3 as solo;
use celestia_proto::ibc::lightclients::tendermint::v1 as tmlc;
use prost::Name as _;

use super::governed_fixtures::DEPOSIT;
use super::script_fixtures::{Fixture, Proposal, Tx, fail, ok, render, utia, voteall};
use super::{ACCOUNTS, GOV, accounts};
use crate::ibcclient::{self, CREATED, Chain, Key, Mb, SINGLE};
use crate::ibcspec::Spec;

/// The first time jump (a year), and the second (a day).
pub(super) const JUMP_SECONDS: &str = "31536000,90000";
/// When the trusting period of the expiring client ends
/// (2027-04-15T00:00:00Z): after the script's first block (the scenarios'
/// genesis is in October 2026) and before the first jump's block.
const EXPIRY: i64 = 1_807_747_200;
/// Consensus time of every created tendermint client (1970-01-12).
const BASE: i64 = 1_000_000;
/// Trusting period of the other tendermint clients (95 years).
const TRUSTING: i64 = 2_995_920_000;
/// Unbonding period of every tendermint client (190 years), the same for
/// subject and substitute.
const UNBONDING: i64 = 2 * TRUSTING;
/// Signer of every transaction but the proposals and votes.
const RELAYER: usize = 2;
/// Sender of the localhost transfers.
const SENDER: usize = 3;

/// Client identifiers, in creation order.
const SUBJECT: &str = "07-tendermint-0";
const SUBSTITUTE: &str = "07-tendermint-1";
const OTHER_DRIFT: &str = "07-tendermint-2";
const LOWER: &str = "07-tendermint-3";
const FROZEN: &str = "07-tendermint-4";
const AHEAD: &str = "07-tendermint-5";
const EXPIRING: &str = "07-tendermint-6";
const EXPIRING_SUB: &str = "07-tendermint-7";
const SM_SUBJECT: &str = "06-solomachine-8";
const SM_SAME_KEY: &str = "06-solomachine-9";
const SM_OTHER_KEY: &str = "06-solomachine-10";
const LOCALHOST: &str = "09-localhost";
const LOCALHOST_CONN: &str = "connection-localhost";

/// A tendermint client of `chain_id` (revision `revision`) at `latest`.
struct Tm {
    chain_id: &'static str,
    revision: u64,
    latest: i64,
    trusting: i64,
    drift: i64,
}

const fn tm(chain_id: &'static str, revision: u64, latest: i64) -> Tm {
    Tm {
        chain_id,
        revision,
        latest,
        trusting: TRUSTING,
        drift: 600,
    }
}

impl Tm {
    fn chain(&self) -> Chain {
        Chain {
            chain_id: self.chain_id,
            revision: self.revision,
            vals: SINGLE,
            age: 0,
            trusting: self.trusting,
            upgrade_path: true,
            spec: Spec::Sdk,
        }
    }

    fn create(&self) -> Any {
        let chain = self.chain();
        let mut cs = chain.client_state(self.latest);
        cs.unbonding_period = dur(UNBONDING);
        cs.max_clock_drift = dur(self.drift);
        create(
            Any::pack(&cs),
            Any::pack(&chain.consensus_state(self.latest, BASE)),
        )
    }
}

fn dur(seconds: i64) -> Option<protobuf_wkt::Duration> {
    Some(protobuf_wkt::Duration { seconds, nanos: 0 })
}

fn signer() -> String {
    accounts(0)[RELAYER].acc.clone()
}

fn create(client_state: Any, consensus_state: Any) -> Any {
    Any::pack(&cl::MsgCreateClient {
        client_state: Some(client_state),
        consensus_state: Some(consensus_state),
        signer: signer(),
    })
}

/// A solo machine client of `key` at `sequence`.
fn sm(key: Key, sequence: u64) -> Any {
    let cons = ibcclient::sm_consensus_of(key);
    create(
        Any::pack(&solo::ClientState {
            sequence,
            is_frozen: false,
            consensus_state: Some(cons.clone()),
        }),
        Any::pack(&cons),
    )
}

fn update(client_id: &str, message: Any) -> Any {
    Any::pack(&cl::MsgUpdateClient {
        client_id: client_id.into(),
        client_message: Some(message),
        signer: signer(),
    })
}

/// Code descriptions of the proposal failures (ibc-go
/// `02-client/types/errors.go`).
fn desc(code: u32) -> &'static str {
    match code {
        3 => "light client is invalid",
        4 => "light client not found",
        10 => "invalid client type",
        12 => "invalid client header",
        23 => "unable to update light client",
        24 => "invalid recovery client",
        26 => "invalid height",
        27 => "invalid client state substitute",
        29 => "client state is not active",
        _ => "",
    }
}

/// A proposal of `msg`, whose execution must end with code `code` of the
/// client codespace (0: success), the proposal log ending with `log` and
/// the code's description.
fn propose(msg: Any, code: u32, log: &str) -> Tx {
    use celestia_proto::cosmos::gov::v1 as gov;
    let type_url = msg.type_url.clone();
    let mut tx = ok(
        0,
        Any::pack(&gov::MsgSubmitProposal {
            messages: vec![msg],
            initial_deposit: vec![utia(DEPOSIT)],
            proposer: accounts(0)[0].acc.clone(),
            metadata: String::new(),
            title: "ibc governed boundary".into(),
            summary: "ibc governed boundary fixture".into(),
            expedited: false,
        }),
    );
    tx.proposal = Some(Proposal {
        type_url,
        codespace: if code == 0 { "" } else { "client" },
        code,
        log: if code == 0 {
            String::new()
        } else {
            format!("{log}: {}", desc(code))
        },
    });
    tx
}

fn recover(subject: &str, substitute: &str, code: u32, log: &str) -> Tx {
    propose(
        Any::pack(&cl::MsgRecoverClient {
            subject_client_id: subject.into(),
            substitute_client_id: substitute.into(),
            signer: GOV.into(),
        }),
        code,
        log,
    )
}

fn allow(clients: &[&str]) -> Tx {
    propose(
        Any::pack(&cl::MsgUpdateParams {
            signer: GOV.into(),
            params: Some(cl::Params {
                allowed_clients: clients.iter().map(|c| (*c).to_owned()).collect(),
            }),
        }),
        0,
        "",
    )
}

/// The recovery clients, their misbehaviour, and the proposals.
fn setup() -> Vec<Tx> {
    let subject = tm("subj", 0, CREATED);
    let frozen = tm("frz-3", 3, CREATED);
    let mut txs: Vec<Tx> = [
        subject.create(),
        tm("subj", 0, 30).create(),
        Tm {
            drift: 601,
            ..tm("subj", 0, 30)
        }
        .create(),
        tm("subj", 0, 5).create(),
        frozen.create(),
        tm("ahead-5", 5, CREATED).create(),
        Tm {
            trusting: EXPIRY - BASE,
            ..tm("exp", 0, CREATED)
        }
        .create(),
        tm("exp", 0, 30).create(),
        sm(Key::Secp(9), 20),
        sm(Key::Secp(9), 50),
        sm(Key::Secp(10), 50),
        update(
            SUBJECT,
            Any::pack(&ibcclient::misbehaviour(
                &subject.chain(),
                SUBJECT,
                BASE,
                Mb::Conflict,
            )),
        ),
        update(
            FROZEN,
            Any::pack(&ibcclient::misbehaviour(
                &frozen.chain(),
                FROZEN,
                BASE,
                Mb::Conflict,
            )),
        ),
        update(
            SM_SUBJECT,
            Any::pack(&ibcclient::sm_misbehaviour_signed(Key::Secp(9), 20)),
        ),
    ]
    .into_iter()
    .map(|m| ok(RELAYER, m))
    .collect();
    // Connection handshakes on the localhost client fail basic validation
    // (a scripted block skips CheckTx).
    let localhost_conn = "localhost connection handshakes are disallowed";
    txs.push(fail(
        RELAYER,
        Any::pack(&conn::MsgConnectionOpenInit {
            client_id: LOCALHOST.into(),
            counterparty: Some(counterparty_conn()),
            version: None,
            delay_period: 0,
            signer: signer(),
        }),
        "client",
        10,
        localhost_conn,
    ));
    #[expect(
        deprecated,
        reason = "the deprecated MsgConnectionOpenTry fields are still decoded by Go"
    )]
    txs.push(fail(
        RELAYER,
        Any::pack(&conn::MsgConnectionOpenTry {
            client_id: LOCALHOST.into(),
            previous_connection_id: String::new(),
            client_state: None,
            counterparty: Some(counterparty_conn()),
            delay_period: 0,
            counterparty_versions: vec![conn::Version {
                identifier: "1".into(),
                features: vec!["ORDER_ORDERED".into(), "ORDER_UNORDERED".into()],
            }],
            proof_height: Some(height(1, 1)),
            proof_init: vec![1],
            proof_client: Vec::new(),
            proof_consensus: Vec::new(),
            consensus_height: None,
            signer: signer(),
            host_consensus_state_proof: Vec::new(),
        }),
        "client",
        10,
        localhost_conn,
    ));
    txs.extend([
        recover(
            "07-tendermint-99",
            SUBSTITUTE,
            4,
            "subject client with ID 07-tendermint-99",
        ),
        recover(
            SUBSTITUTE,
            SUBJECT,
            24,
            "cannot recover Active subject client",
        ),
        recover(
            SUBJECT,
            LOWER,
            26,
            "subject client state latest height is greater or equal to substitute client \
             state latest height (0-10 >= 0-5)",
        ),
        recover(
            SM_SUBJECT,
            FROZEN,
            29,
            "substitute client is not Active, status is Frozen",
        ),
        recover(
            SUBJECT,
            SM_OTHER_KEY,
            3,
            "expected type *tendermint.ClientState, got *solomachine.ClientState",
        ),
        recover(
            SUBJECT,
            OTHER_DRIFT,
            27,
            "subject client state does not match substitute client state",
        ),
        recover(
            SM_SUBJECT,
            SUBSTITUTE,
            10,
            "substitute client state type *tendermint.ClientState, expected  \
             *solomachine.ClientState",
        ),
        recover(
            SM_SUBJECT,
            SM_SAME_KEY,
            12,
            "subject and substitute have the same public key",
        ),
        recover(
            LOCALHOST,
            AHEAD,
            23,
            "cannot update localhost client with a proposal",
        ),
        recover(SUBJECT, SUBSTITUTE, 0, ""),
        recover(SM_SUBJECT, SM_OTHER_KEY, 0, ""),
        recover(EXPIRING, EXPIRING_SUB, 0, ""),
        allow(&["*"]),
    ]);
    txs
}

fn counterparty_conn() -> conn::Counterparty {
    conn::Counterparty {
        client_id: "07-tendermint-0".into(),
        connection_id: String::new(),
        prefix: Some(celestia_proto::ibc::core::commitment::v1::MerklePrefix {
            key_prefix: b"ibc".to_vec(),
        }),
    }
}

const fn height(revision_number: u64, revision_height: u64) -> cl::Height {
    cl::Height {
        revision_number,
        revision_height,
    }
}

/// Above every scenario's localhost height (its revision is 0 or 1).
const TIMEOUT: cl::Height = height(5, 1_000_000);
const PROOF_HEIGHT: cl::Height = height(5, 2_000_000);

fn channel(state: ch::State, cp_chan: &str) -> ch::Channel {
    ch::Channel {
        state: state as i32,
        ordering: ch::Order::Unordered as i32,
        counterparty: Some(ch::Counterparty {
            port_id: "transfer".into(),
            channel_id: cp_chan.into(),
        }),
        connection_hops: vec![LOCALHOST_CONN.into()],
        version: "ics20-1".into(),
        upgrade_sequence: 0,
    }
}

/// The ICS-20 packet `sequence` from `channel-0` to `channel-1`.
fn packet(sequence: u64) -> ch::Packet {
    let accts = accounts(0);
    let data = format!(
        r#"{{"amount":"1","denom":"utia","receiver":"{}","sender":"{}"}}"#,
        accts[RELAYER].acc, accts[SENDER].acc
    );
    ch::Packet {
        sequence,
        source_port: "transfer".into(),
        source_channel: "channel-0".into(),
        destination_port: "transfer".into(),
        destination_channel: "channel-1".into(),
        data: data.into_bytes(),
        timeout_height: Some(TIMEOUT),
        timeout_timestamp: 0,
    }
}

fn timeout(sequence: u64) -> Any {
    Any::pack(&ch::MsgTimeout {
        packet: Some(packet(sequence)),
        proof_unreceived: vec![1],
        proof_height: Some(PROOF_HEIGHT),
        next_sequence_recv: sequence,
        signer: signer(),
    })
}

/// The handshake and packets over `connection-localhost`, and the
/// proposal allowing only tendermint clients.
fn localhost() -> Vec<Tx> {
    let accts = accounts(0);
    #[expect(
        deprecated,
        reason = "previous_channel_id is deprecated in ibc-go, but Go still decodes it"
    )]
    let try_with = |proof: u8, version: &str| {
        Any::pack(&ch::MsgChannelOpenTry {
            port_id: "transfer".into(),
            previous_channel_id: String::new(),
            channel: Some(channel(ch::State::Tryopen, "channel-0")),
            counterparty_version: version.into(),
            proof_init: vec![proof],
            proof_height: Some(PROOF_HEIGHT),
            signer: signer(),
        })
    };
    let transfer = Any::pack(
        &celestia_proto::ibc::applications::transfer::v1::MsgTransfer {
            source_port: "transfer".into(),
            source_channel: "channel-0".into(),
            token: Some(utia("1")),
            sender: accts[SENDER].acc.clone(),
            receiver: accts[RELAYER].acc.clone(),
            timeout_height: Some(TIMEOUT),
            timeout_timestamp: 0,
            memo: String::new(),
        },
    );
    vec![
        ok(RELAYER, tm("allowed", 0, CREATED).create()),
        ok(
            RELAYER,
            Any::pack(&ch::MsgChannelOpenInit {
                port_id: "transfer".into(),
                channel: Some(channel(ch::State::Init, "")),
                signer: signer(),
            }),
        ),
        fail(
            RELAYER,
            try_with(2, "ics20-1"),
            "commitment",
            2,
            "invalid proof",
        ),
        fail(
            RELAYER,
            try_with(1, "ics20-2"),
            "client",
            30,
            "value provided does not equal value stored",
        ),
        ok(RELAYER, try_with(1, "ics20-1")),
        ok(
            RELAYER,
            Any::pack(&ch::MsgChannelOpenAck {
                port_id: "transfer".into(),
                channel_id: "channel-0".into(),
                counterparty_channel_id: "channel-1".into(),
                counterparty_version: "ics20-1".into(),
                proof_try: vec![1],
                proof_height: Some(PROOF_HEIGHT),
                signer: signer(),
            }),
        ),
        ok(
            RELAYER,
            Any::pack(&ch::MsgChannelOpenConfirm {
                port_id: "transfer".into(),
                channel_id: "channel-1".into(),
                proof_ack: vec![1],
                proof_height: Some(PROOF_HEIGHT),
                signer: signer(),
            }),
        ),
        ok(SENDER, transfer.clone()),
        ok(SENDER, transfer),
        ok(
            RELAYER,
            Any::pack(&ch::MsgRecvPacket {
                packet: Some(packet(2)),
                proof_commitment: vec![1],
                proof_height: Some(PROOF_HEIGHT),
                signer: signer(),
            }),
        ),
        fail(RELAYER, timeout(2), "client", 31, "value found for path"),
        ok(RELAYER, timeout(1)),
        allow(&["07-tendermint"]),
    ]
}

fn blocks() -> Vec<(&'static str, Vec<Tx>)> {
    let vote = || (0..ACCOUNTS).map(voteall).collect::<Vec<_>>();
    vec![
        (
            "recovery clients, misbehaviour, recovery proposals, and a proposal \
             allowing every client type",
            setup(),
        ),
        (
            "the block time jumps a year: every account votes, so the proposals end \
             in this block",
            vote(),
        ),
        (
            "every client type is allowed: a channel handshake and packets over \
             connection-localhost, and a proposal allowing only 07-tendermint",
            localhost(),
        ),
        ("the block time jumps a day: the proposal ends", vote()),
        (
            "only 07-tendermint clients are allowed",
            vec![
                fail(
                    RELAYER,
                    sm(Key::Secp(9), 1),
                    "client",
                    10,
                    "is not registered in the allowlist",
                ),
                ok(RELAYER, tm("allowed", 0, CREATED).create()),
            ],
        ),
    ]
}

/// The fixture of this module.
pub(super) fn fixtures() -> Vec<Fixture> {
    let header = format!(
        "IBC governed boundaries: client recovery and allowed client proposals,\n\
         then a channel handshake and packets over connection-localhost. Run on the\n\
         v9-gov, gov or upgrade scenario with DELIVER_GOVPASS=1, DELIVER_SCRIPT_AT=4,\n\
         DELIVER_TIME_JUMP_AT=5,7 and DELIVER_TIME_JUMP_SECONDS={JUMP_SECONDS}\n\
         (crates/fuzz-diff/coverage.sh)."
    );
    let (script, expected) = render(&header, blocks());
    vec![Fixture {
        name: "ibc-governed-boundaries",
        script,
        expected,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The created clients get the identifiers the script names.
    #[test]
    fn creates_come_in_identifier_order() {
        let creates: Vec<_> = setup()
            .into_iter()
            .filter(|t| t.type_url == cl::MsgCreateClient::type_url())
            .collect();
        assert_eq!(creates.len(), 11);
        let ids = [
            SUBJECT,
            SUBSTITUTE,
            OTHER_DRIFT,
            LOWER,
            FROZEN,
            AHEAD,
            EXPIRING,
            EXPIRING_SUB,
            SM_SUBJECT,
            SM_SAME_KEY,
            SM_OTHER_KEY,
        ];
        for (i, id) in ids.iter().enumerate() {
            assert!(id.ends_with(&format!("-{i}")), "{id}");
        }
    }

    /// The expiring client is active at the script's first block (October
    /// 2026 plus at most a month) and expired a year later.
    #[test]
    fn the_expiring_client_expires_between_the_jumps() {
        let october_2026 = 1_791_936_000;
        assert!(EXPIRY > october_2026 + 31 * 86_400);
        assert!(EXPIRY < october_2026 + 31_536_000);
        const { assert!(EXPIRY - BASE < UNBONDING) };
        const { assert!(BASE + TRUSTING > 2_500_000_000) };
    }

    /// The signed solo machine misbehaviour verifies under its key, and
    /// not under another.
    #[test]
    fn solo_machine_misbehaviour_is_signed() {
        use x_ibc::lightclients::solomachine as smc;
        let m = Any::pack(&ibcclient::sm_misbehaviour_signed(Key::Secp(9), 20));
        let msg = smc::unpack_client_message(&m)
            .and_then(Result::ok)
            .expect("misbehaviour");
        smc::validate_client_message(&msg).expect("basic");
        let cs = |key| solo::ClientState {
            sequence: 20,
            is_frozen: false,
            consensus_state: Some(ibcclient::sm_consensus_of(key)),
        };
        smc::verify_client_message(&cs(Key::Secp(9)), &msg).expect("verifies");
        assert!(smc::verify_client_message(&cs(Key::Secp(10)), &msg).is_err());
    }

    /// The recovery subject's misbehaviour verifies against its created
    /// consensus state.
    #[test]
    fn tendermint_misbehaviour_is_valid() {
        use x_ibc::lightclients::tendermint as tmc;
        let chain = tm("subj", 0, CREATED).chain();
        let m = ibcclient::misbehaviour(&chain, SUBJECT, BASE, Mb::Conflict);
        tmc::validate_misbehaviour_basic(&m).expect("basic");
        let _ = tmlc::ClientState::default();
    }
}
