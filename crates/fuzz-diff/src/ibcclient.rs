//! Light-client and client-message cases of the mock counterparty
//! (`DELIVER_IBC_CLIENT_MUTATIONS_REQUIRE`, [`crate::ibcmock`]).
//!
//! The random IBC relays update one 07-tendermint client with valid
//! headers of one ed25519 validator. The cases here create their own
//! clients of synthetic chains (any chain ID, revision, validator set,
//! trusting period and consensus time) and send headers, misbehaviour and
//! client messages that reach the light client's checks: each header and
//! commit field (`light.rs`), batch and single commit verification with
//! several validators (ed25519 and secp256k1), trust-level, trusting-period
//! and adjacency rules, consensus states between two stored heights,
//! misbehaviour detection and its basic validation, chain IDs without a
//! revision, upgrades of frozen or unsuitable clients and invalid creates.
//! Only signatures matter to the light client, so a synthetic chain needs
//! no store: its headers carry a hash of the height as app hash.

#![expect(
    deprecated,
    reason = "fills IBC fields ibc-go deprecates but reads, such as Plan.time"
)]

use celestia_proto::Any;
use celestia_proto::celestia_core_proto::tendermint::crypto::{PublicKey, public_key};
use celestia_proto::celestia_core_proto::tendermint::types as tm;
use celestia_proto::celestia_core_proto::tendermint::version::Consensus;
use celestia_proto::ibc::core::channel::v1 as ch;
use celestia_proto::ibc::core::client::v1 as cl;
use celestia_proto::ibc::core::commitment::v1::MerklePrefix;
use celestia_proto::ibc::core::connection::v1 as conn;
use celestia_proto::ibc::lightclients::solomachine::v3 as solo;
use celestia_proto::ibc::lightclients::tendermint::v1 as tmlc;
use prost::Message as _;
use std::collections::BTreeMap;
use x_ibc::lightclients::light;

use crate::ibcproof::Expect;
use crate::ibcspec::{self, Nx, Spec};

/// A validator key of a synthetic chain (index of a fixed seed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// An ed25519 key.
    Ed(u8),
    /// A secp256k1 key.
    Secp(u8),
}

impl Key {
    fn seed(self) -> [u8; 32] {
        let (Self::Ed(i) | Self::Secp(i)) = self;
        hash::sha256(&[b"fuzz-diff ibc client key ".as_slice(), &[i]].concat())
    }

    /// The CometBFT public key.
    #[must_use]
    pub fn public(self) -> PublicKey {
        let sum = match self {
            Self::Ed(_) => public_key::Sum::Ed25519(self.ed_public().to_vec()),
            Self::Secp(_) => public_key::Sum::Secp256k1(self.secp_public().to_vec()),
        };
        PublicKey { sum: Some(sum) }
    }

    fn ed_public(self) -> [u8; 32] {
        let sk = crypto::ed25519::private_key_from_seed(&self.seed());
        crypto::ed25519::public_key_from_private_key(&sk).unwrap_or([0; 32])
    }

    fn secp_secret(self) -> [u8; 32] {
        crypto::secp256k1::secret_key_from_secret(&self.seed())
    }

    fn secp_public(self) -> [u8; 33] {
        crypto::secp256k1::public_key_from_secret_key(&self.secp_secret()).unwrap_or([0; 33])
    }

    /// The validator address.
    #[must_use]
    pub fn address(self) -> Vec<u8> {
        match self {
            Self::Ed(_) => crypto::ed25519::address(&self.ed_public()).to_vec(),
            Self::Secp(_) => crypto::secp256k1::address(&self.secp_public()).to_vec(),
        }
    }

    /// A signature of `msg`.
    #[must_use]
    pub fn sign(self, msg: &[u8]) -> Vec<u8> {
        match self {
            Self::Ed(_) => {
                let sk = crypto::ed25519::private_key_from_seed(&self.seed());
                crypto::ed25519::sign(&sk, msg)
                    .map(|s| s.to_vec())
                    .unwrap_or_default()
            }
            Self::Secp(_) => crypto::secp256k1::sign(&self.secp_secret(), msg)
                .map(|s| s.to_vec())
                .unwrap_or_default(),
        }
    }
}

/// A validator: key and voting power.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Val(pub Key, pub i64);

/// One ed25519 validator.
pub const SINGLE: &[Val] = &[Val(Key::Ed(0), 10)];
/// Three ed25519 validators of equal power (batch verification).
pub const MULTI: &[Val] = &[
    Val(Key::Ed(1), 10),
    Val(Key::Ed(2), 10),
    Val(Key::Ed(3), 10),
];
/// Three validators that share only `Ed(1)` with [`MULTI`].
pub const OTHER: &[Val] = &[
    Val(Key::Ed(1), 10),
    Val(Key::Ed(5), 10),
    Val(Key::Ed(6), 10),
];
/// An ed25519 and a secp256k1 validator (single verification).
pub const MIXED: &[Val] = &[Val(Key::Ed(1), 10), Val(Key::Secp(4), 10)];
/// [`MIXED`] with the ed25519 validator first (more power), so a batch
/// check meets its signature before the secp256k1 key.
pub const MIXED_HEAVY: &[Val] = &[Val(Key::Ed(1), 20), Val(Key::Secp(4), 10)];

/// The `tendermint.types.Validator` of `v`.
#[must_use]
pub fn validator(v: &Val) -> tm::Validator {
    tm::Validator {
        address: v.0.address(),
        pub_key: Some(v.0.public()),
        voting_power: v.1,
        proposer_priority: 0,
    }
}

/// The validator set of `vals` (proposer: the first).
#[must_use]
pub fn valset(vals: &[Val]) -> tm::ValidatorSet {
    tm::ValidatorSet {
        validators: vals.iter().map(validator).collect(),
        proposer: vals.first().map(validator),
        total_voting_power: vals.iter().map(|v| v.1).sum(),
    }
}

/// `ValidatorSet.Hash()` of `vals`.
#[must_use]
pub fn valset_hash(vals: &[Val]) -> Vec<u8> {
    light::ValidatorSet::from_proto(Some(&valset(vals)))
        .map(|v| v.hash())
        .unwrap_or_default()
}

fn ts(secs: i64) -> protobuf_wkt::Timestamp {
    protobuf_wkt::Timestamp {
        seconds: secs,
        nanos: 0,
    }
}

fn dur(secs: i64) -> protobuf_wkt::Duration {
    protobuf_wkt::Duration {
        seconds: secs,
        nanos: 0,
    }
}

/// The app hash of a synthetic chain at `h` (`fork` > 0: a conflicting one).
fn app_hash(h: i64, fork: u8) -> Vec<u8> {
    hash::sha256(&[h.to_be_bytes().as_slice(), &[fork]].concat()).to_vec()
}

fn parts() -> tm::PartSetHeader {
    tm::PartSetHeader {
        total: 1,
        hash: hash::sha256(b"parts").to_vec(),
    }
}

/// An unsigned header of a synthetic chain.
#[must_use]
pub fn header(chain_id: &str, h: i64, secs: i64, vals: &[Val], fork: u8) -> tm::Header {
    tm::Header {
        version: Some(Consensus { block: 11, app: 0 }),
        chain_id: chain_id.into(),
        height: h,
        time: Some(ts(secs)),
        last_block_id: Some(tm::BlockId {
            hash: hash::sha256(&h.to_be_bytes()).to_vec(),
            part_set_header: Some(parts()),
        }),
        last_commit_hash: Vec::new(),
        data_hash: Vec::new(),
        validators_hash: valset_hash(vals),
        next_validators_hash: valset_hash(vals),
        consensus_hash: Vec::new(),
        app_hash: app_hash(h, fork),
        last_results_hash: Vec::new(),
        evidence_hash: Vec::new(),
        proposer_address: vals.first().map(|v| v.0.address()).unwrap_or_default(),
    }
}

/// `header` with a commit every validator of `vals` signs; `edit` changes
/// the commit before it is signed.
#[must_use]
pub fn sign(
    header: tm::Header,
    vals: &[Val],
    edit: impl FnOnce(&mut tm::Commit),
) -> tm::SignedHeader {
    let time = header.time;
    let mut commit = tm::Commit {
        height: header.height,
        round: 0,
        block_id: Some(tm::BlockId {
            hash: light::header_hash(&header).unwrap_or_default(),
            part_set_header: Some(parts()),
        }),
        signatures: vals
            .iter()
            .map(|v| tm::CommitSig {
                block_id_flag: 2,
                validator_address: v.0.address(),
                timestamp: time,
                signature: Vec::new(),
            })
            .collect(),
    };
    edit(&mut commit);
    let chain_id = header.chain_id.clone();
    for (i, v) in vals.iter().enumerate().take(commit.signatures.len()) {
        let sb = light::vote_sign_bytes(&chain_id, &commit, i);
        commit.signatures[i].signature = v.0.sign(&sb);
    }
    tm::SignedHeader {
        header: Some(header),
        commit: Some(commit),
    }
}

/// A synthetic chain a dedicated client follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chain {
    /// Chain ID.
    pub chain_id: &'static str,
    /// Revision of its heights (the chain ID's, or 0).
    pub revision: u64,
    /// Its validators.
    pub vals: &'static [Val],
    /// Age of the created consensus state (seconds before the create).
    pub age: i64,
    /// Trusting period (seconds).
    pub trusting: i64,
    /// Whether the client state has the default upgrade path.
    pub upgrade_path: bool,
    /// Its first proof spec ([`Spec::Sdk`]: the SDK specs).
    pub spec: Spec,
}

/// Height of the consensus state every dedicated client is created with.
pub const CREATED: i64 = 10;
const TRUSTING: i64 = 60 * 86_400;
const DAYS10: i64 = 10 * 86_400;

const fn chain(chain_id: &'static str, revision: u64, vals: &'static [Val]) -> Chain {
    Chain {
        chain_id,
        revision,
        vals,
        age: 1000,
        trusting: TRUSTING,
        upgrade_path: true,
        spec: Spec::Sdk,
    }
}

/// A chain whose client verifies proofs with `spec`.
const fn crafted(chain_id: &'static str, spec: Spec) -> Chain {
    Chain {
        spec,
        ..chain(chain_id, 0, SINGLE)
    }
}

const CP: Chain = chain("cp-1", 1, SINGLE);

impl Chain {
    /// A height of this chain.
    #[must_use]
    pub const fn height(&self, h: i64) -> cl::Height {
        cl::Height {
            revision_number: self.revision,
            revision_height: h.unsigned_abs(),
        }
    }

    /// The client state at `latest`.
    #[must_use]
    pub fn client_state(&self, latest: i64) -> tmlc::ClientState {
        tmlc::ClientState {
            chain_id: self.chain_id.into(),
            trust_level: Some(tmlc::Fraction {
                numerator: 1,
                denominator: 3,
            }),
            trusting_period: Some(dur(self.trusting)),
            unbonding_period: Some(dur(self.trusting * 2)),
            max_clock_drift: Some(dur(600)),
            frozen_height: Some(cl::Height::default()),
            latest_height: Some(self.height(latest)),
            proof_specs: if self.spec == Spec::Sdk {
                vec![ics23::iavl_spec(), ics23::tendermint_spec()]
            } else {
                self.spec.specs()
            },
            upgrade_path: if self.upgrade_path {
                vec!["upgrade".into(), "upgradedIBCState".into()]
            } else {
                Vec::new()
            },
            allow_update_after_expiry: false,
            allow_update_after_misbehaviour: false,
        }
    }

    /// The consensus state of height `h` at `secs`.
    #[must_use]
    pub fn consensus_state(&self, h: i64, secs: i64) -> tmlc::ConsensusState {
        tmlc::ConsensusState {
            timestamp: Some(ts(secs)),
            root: Some(celestia_proto::ibc::core::commitment::v1::MerkleRoot {
                hash: app_hash(h, 0),
            }),
            next_validators_hash: valset_hash(self.vals),
        }
    }
}

/// When a header is timed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Time {
    /// The created consensus time plus seconds.
    At(i64),
    /// Five seconds before the block it goes into.
    Fresh,
}

/// A change of an update header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    /// None: a valid header.
    None,
    /// `last_block_id` without a part set header (signed).
    NoPartSetHeader,
    /// Empty `validators_hash` (no header hash).
    ValidatorsHashEmpty,
    /// Commit block ID with an empty hash and part set total 1.
    CommitBlockIdEmptyHash,
    /// The commit block ID has only a part-set-header hash (not zero).
    CommitBlockIdPshHashOnly,
    /// The commit block ID is zero (a nil block).
    CommitBlockIdZero,
    /// The commit signature names another 20-byte address.
    SigOtherAddress,
    /// Header validator set above the maximum total voting power.
    PowerOverflow,
    /// Header validator set whose proposer is not in it.
    ProposerNotInSet,
    /// Header validator set with a negative voting power.
    NegativePower,
    /// Commit height -1.
    CommitHeightNegative,
    /// Commit height 0.
    CommitHeightZero,
    /// Commit round -1.
    CommitRoundNegative,
    /// 10001 commit signatures.
    TooManySigs,
    /// Absent (flag 1) signature that keeps its address.
    AbsentWithAddress,
    /// Absent signature that keeps its time.
    AbsentWithTime,
    /// Absent signature that keeps its signature.
    AbsentWithSignature,
    /// A clean absent signature.
    AbsentClean,
    /// A nil (flag 3) signature.
    NilSig,
    /// A commit signature with no signature bytes.
    EmptySig,
    /// A 65-byte commit signature.
    LongSig,
    /// A 19-byte commit signature address.
    Address19,
    /// Header height -1.
    HeightNegative,
    /// Header height 0.
    HeightZero,
    /// A 19-byte proposer address.
    Proposer19,
    /// Header (and its validator set) of these validators.
    SignedBy(&'static [Val]),
    /// Header of another chain ID (signed).
    ChainId(&'static str),
    /// Trusted validators [`MULTI`], their total power field 0.
    TrustedMulti,
    /// Trusted validator of zero power and non-zero priority.
    TrustedZeroPower,
    /// Signature `i` changed.
    BadSig(usize),
    /// Signature 1 is a copy of signature 0.
    DoubleVote,
    /// Signature `i` cut to 63 bytes.
    ShortSig(usize),
    /// Signature `i` nil (flag 3).
    NilSigAt(usize),
    /// The last signature dropped.
    DropLastSig,
}

/// A misbehaviour (two headers trusting the created height).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mb {
    /// Two valid headers of one height with different app hashes.
    Conflict,
    /// `header_1` missing.
    NoHeader1,
    /// `header_2` missing.
    NoHeader2,
    /// `header_1` trusted revision height 0.
    TrustedZero1,
    /// `header_2` trusted revision height 0.
    TrustedZero2,
    /// `header_1` without trusted validators.
    NoTrustedVals1,
    /// `header_2` without trusted validators.
    NoTrustedVals2,
    /// `header_1` without a signed header (a Go nil dereference).
    NoSignedHeader,
    /// `header_1`'s signed header without a header.
    NoInnerHeader,
    /// `header_2` of another chain ID.
    ChainMismatch,
    /// `header_1` lower than `header_2`.
    Header1Lower,
    /// A bad commit signature in `header_2`.
    BadCommit,
    /// Trusted height without a consensus state.
    TrustedMissing,
    /// Trusted validators of `header_1` that do not hash to the trusted ones.
    TrustedValsMismatch,
    /// The same header twice (valid, not misbehaviour).
    Identical,
    /// `header_1` higher but not later than `header_2` (BFT time).
    BftTime,
    /// One height, both commits with an empty part set hash.
    EmptyPartSetHash,
    /// An invalid misbehaviour client ID.
    BadClientId,
}

/// A `MsgCreateClient` that must fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadCreate {
    /// Trust level 1/4.
    TrustQuarter,
    /// Trust level 2/1.
    TrustTwo,
    /// Latest height {1, 0}.
    LatestZero,
    /// Tendermint client state, solo machine consensus state.
    TmWithSmConsensus,
    /// Localhost client state at height 0.
    LocalhostZero,
    /// Localhost client state at height 5.
    LocalhostFive,
}

/// A `MsgUpgradeClient` that must fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Up {
    /// A valid-looking upgrade (the client decides).
    Plain,
    /// Upgraded latest height not above the client's.
    NotHigher,
    /// Tendermint client state, solo machine consensus state.
    TypesDiffer,
    /// A solo machine client and consensus state.
    ToSolomachine,
    /// No client upgrade proof.
    EmptyProofClient,
    /// No consensus state upgrade proof.
    EmptyProofConsensus,
}

/// A `MsgIBCSoftwareUpgrade` from the relayer (not the authority).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanKind {
    /// A solo machine upgraded client state.
    NonTendermint,
    /// A plan with a real time.
    Time,
    /// A plan with Go's zero time (valid).
    ZeroTime,
    /// A plan with the deprecated upgraded client state.
    UpgradedClientState,
    /// A plan without a name.
    NoName,
    /// A plan at height 0.
    HeightZero,
}

/// A solo machine `MsgCreateClient` (`06-solomachine`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmCreate {
    /// One secp256k1 key.
    Single,
    /// A 1-of-2 multisig key.
    Multi,
    /// Consensus timestamp 0.
    TimestampZero,
    /// An empty diversifier (valid).
    EmptyDiversifier,
    /// A diversifier of spaces only.
    SpaceDiversifier,
    /// No public key.
    NoKey,
    /// A secp256k1 key of no bytes.
    EmptyKey,
    /// Client sequence 0.
    SequenceZero,
    /// The message consensus state differs from the client state's.
    ConsensusMismatch,
    /// A multisig key with a sub-key `Any` of empty type URL: Go's amino
    /// marshal panics in `ValidateBasic`, so CheckTx rejects it.
    EmptySubKey,
}

/// A solo machine header in `MsgUpdateClient`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmHeader {
    /// Signed by the single key over the sequence-1 sign bytes.
    Valid,
    /// No signature.
    EmptySignature,
    /// Multi signature data (for a single key).
    MultiSig,
    /// Single signature data (for a multisig key).
    SingleSig,
    /// Multi signature data of the first key of the multisig key, valid.
    MultiValid,
}

/// Solo machine misbehaviour in `MsgUpdateClient`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmMb {
    /// Sequence 0.
    SequenceZero,
    /// The same path and data in both signatures.
    SameData,
    /// The same path, other data: passes basic validation, the signatures
    /// do not verify.
    OtherData,
    /// The same signature twice.
    EqualSignatures,
    /// Signature one has no signature.
    EmptySignature,
    /// Signature one has no data.
    EmptyData,
    /// Signature one has no path.
    EmptyPath,
    /// Signature one has timestamp 0.
    TimestampZero,
    /// Other paths and the same data: passes basic validation, the
    /// signatures do not verify.
    OtherPath,
}

/// Counterparty ICS-27 metadata of a host `MsgChannelOpenTry` (the
/// driver proves a counterparty INIT channel with it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IcaMeta {
    /// Encoding `json`.
    EncodingJson,
    /// Transaction type `other`.
    TxTypeOther,
    /// Version `ics27-2`.
    VersionOther,
    /// Address `bad-addr` (not alphanumeric).
    BadAddress,
    /// A 129-character address.
    LongAddress,
    /// Another controller connection.
    WrongControllerConn,
    /// Another host connection.
    WrongHostConn,
    /// No `address` key.
    NoAddressKey,
}

/// The metadata JSON of `kind` for a host connection and the
/// counterparty (controller) connection.
#[must_use]
pub fn ica_metadata(kind: IcaMeta, host_conn: &str, controller_conn: &str) -> String {
    let long = "a".repeat(129);
    let (mut version, mut controller, mut host, mut address, mut encoding, mut tx_type) = (
        "ics27-1",
        controller_conn,
        host_conn,
        "",
        "proto3",
        "sdk_multi_msg",
    );
    match kind {
        IcaMeta::EncodingJson => encoding = "json",
        IcaMeta::TxTypeOther => tx_type = "other",
        IcaMeta::VersionOther => version = "ics27-2",
        IcaMeta::BadAddress => address = "bad-addr",
        IcaMeta::LongAddress => address = &long,
        IcaMeta::WrongControllerConn => controller = "connection-7",
        IcaMeta::WrongHostConn => host = "connection-7",
        IcaMeta::NoAddressKey => {}
    }
    let address = if kind == IcaMeta::NoAddressKey {
        String::new()
    } else {
        format!(r#""address":"{address}","#)
    };
    format!(
        r#"{{"version":"{version}","controller_connection_id":"{controller}","host_connection_id":"{host}",{address}"encoding":"{encoding}","tx_type":"{tx_type}"}}"#
    )
}

/// A connection version: identifier and features.
pub type Ver = (&'static str, &'static [&'static str]);

/// The version ibc-go proposes.
pub const DEFAULT_VERSION: Ver = ("1", &["ORDER_ORDERED", "ORDER_UNORDERED"]);

/// One relay of the catalogue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// `MsgCreateClient` of a dedicated client.
    Create(&'static str, Chain),
    /// `MsgUpdateClient` of a dedicated client with a header at `h`
    /// trusting `trusted`.
    Update {
        /// The dedicated client.
        client: &'static str,
        /// Header height.
        h: i64,
        /// Trusted height.
        trusted: i64,
        /// Header time.
        time: Time,
        /// The change.
        edit: Edit,
    },
    /// A solo machine header to a dedicated tendermint client.
    SoloHeader(&'static str),
    /// Misbehaviour of a dedicated client (`MsgSubmitMisbehaviour` if
    /// `submit`, else `MsgUpdateClient`).
    Misbehaviour(&'static str, Mb, bool),
    /// An invalid `MsgCreateClient`.
    BadCreate(BadCreate),
    /// `MsgUpgradeClient` of a dedicated client.
    Upgrade(&'static str, Up),
    /// 02-client `MsgUpdateParams` from the relayer with these clients.
    Params(&'static [&'static str]),
    /// A solo machine `MsgCreateClient`, named if it is meant to succeed.
    SmCreate(&'static str, SmCreate),
    /// A solo machine header to a named solo machine client.
    SmUpdate(&'static str, SmHeader),
    /// Solo machine misbehaviour to a named solo machine client.
    SmMisbehaviour(&'static str, SmMb),
    /// `MsgConnectionOpenInit` on a dedicated tendermint client, with one
    /// version (`None`: ibc-go picks its default versions).
    ConnInit {
        /// Name of the new connection.
        name: &'static str,
        /// The client.
        client: &'static str,
        /// The proposed version.
        version: Option<Ver>,
    },
    /// `MsgConnectionOpenTry` on a dedicated client with these
    /// counterparty versions.
    ConnTry(&'static str, &'static [Ver]),
    /// `MsgConnectionOpenAck` of a named INIT connection (or of `id`).
    ConnAck {
        /// The connection.
        conn: &'static str,
        /// An id instead of the connection's.
        id: Option<&'static str>,
        /// The selected version.
        version: Ver,
    },
    /// `MsgConnectionOpenAck` of a named INIT connection on a solo machine
    /// client with a `TimestampedSignatureData` proof (empty signature data
    /// if the flag is set, else a signature that does not verify).
    ConnAckSmProof(&'static str, bool),
    /// ICS-27 host `MsgChannelOpenTry` with this counterparty metadata,
    /// built by the driver (it proves the counterparty channel).
    IcaTry(IcaMeta),
    /// A step of a multi-relay flow on channels and connections the driver
    /// opens itself (built by the driver).
    Flow(Flow),
    /// transfer `MsgChannelOpenInit` over a named connection.
    ChanInit {
        /// The connection.
        conn: &'static str,
        /// ORDERED instead of UNORDERED.
        ordered: bool,
    },
    /// transfer `MsgChannelOpenTry` over a named connection.
    ChanTry(&'static str),
    /// `MsgIBCSoftwareUpgrade` from the relayer.
    SoftwareUpgrade(PlanKind),
    /// `MsgRecoverClient` from the relayer with these subject and
    /// substitute ids.
    Recover(&'static str, &'static str),
    /// transfer `MsgChannelOpenAck` of a channel id, sent once the named
    /// connection exists.
    ChanAck(&'static str, &'static str),
    /// `MsgConnectionOpenTry` on a dedicated client whose proof of the
    /// counterparty INIT connection is crafted for the client's proof spec
    /// with this many inner ops ([`crate::ibcspec`]); an update whose app
    /// hash commits to it goes first.
    CraftTry(&'static str, usize),
    /// `MsgConnectionOpenAck` of a named INIT connection on a dedicated
    /// client, proving a crafted counterparty TRYOPEN connection.
    CraftConnAck(&'static str),
    /// transfer `MsgChannelOpenInit` (named) over a named connection.
    CraftChanInit(&'static str, &'static str),
    /// `MsgChannelOpenAck` of a named channel, proving a crafted
    /// counterparty TRYOPEN channel.
    CraftChanAck(&'static str),
    /// This many 1utia transfers over a named channel, timing out at the
    /// client's next height.
    CraftSend(&'static str, usize),
    /// `MsgTimeout` of the named channel's packet `i` with a crafted
    /// non-membership proof of its receipt.
    CraftTimeout(&'static str, usize, Nx),
}

/// A transfer packet relay with one changed field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PkBad {
    /// The packet data differs from the committed packet.
    Data,
    /// The destination port is not the channel's counterparty port.
    DstPort,
}

/// The two ICS-27 host channels the driver opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IcaChan {
    /// ORDERED, `proto3json` encoding; closed and opened again.
    Json,
    /// UNORDERED, `proto3` encoding.
    Proto,
}

/// The `CosmosTx` of an ICS-27 packet of a flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IcaPkt {
    /// JSON: a registered type that is not a message (`BaseAccount`).
    JsonNonMsg,
    /// JSON: a `null` element in a `[]*Any` field of a message.
    JsonNullElement,
    /// JSON: a `MsgSend` from the interchain account.
    JsonSend,
    /// Protobuf: a `MsgSend` whose sender is not valid UTF-8.
    ProtoBadUtf8,
}

/// A `MsgChannelUpgradeTry` of the upgrade flow's channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpTry {
    /// The counterparty proposes the channel's own fields.
    Identical,
    /// The proposed connection does not exist.
    UnknownConn,
    /// The counterparty's hop is not the proposed connection's
    /// counterparty.
    CpHop,
    /// A valid try to the `proto3json` encoding, at this counterparty
    /// upgrade sequence.
    Valid(u64),
}

/// A `MsgChannelUpgradeConfirm` of the upgrade flow's channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpConfirm {
    /// The counterparty upgrade has another version.
    Version,
    /// The counterparty upgrade has another ordering.
    Ordering,
    /// The counterparty upgrade timed out at a height.
    TimeoutHeight,
    /// A compatible counterparty upgrade.
    Valid,
}

/// A `MsgChannelUpgradeCancel` of the upgrade flow's channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpCancel {
    /// No error receipt proof (the relayer is not the authority).
    EmptyProof,
    /// A receipt for an older upgrade sequence.
    Stale,
    /// A receipt for a later upgrade sequence (FLUSHCOMPLETE needs the
    /// current one).
    Later,
    /// A receipt for the current upgrade sequence.
    Valid,
}

/// A step of a driver-built flow, in catalogue order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    /// `MsgConnectionOpenInit` on the main client with a delay period.
    DelayConnInit,
    /// Its `MsgConnectionOpenAck`.
    DelayConnAck,
    /// transfer `MsgChannelOpenTry` over the delayed connection.
    DelayChanTry,
    /// Its `MsgChannelOpenConfirm`.
    DelayChanConfirm,
    /// The counterparty sends a packet at a height the client then skips;
    /// `MsgRecvPacket` proves it at that height (no processed time).
    DelayRecvNoProcessed,
    /// `MsgUpdateClient` to a height that holds the packet.
    DelayUpdate,
    /// `MsgRecvPacket` one block later: the delay time has not passed.
    DelayRecvEarly,
    /// `MsgRecvPacket` in a block after a time jump: the delay time has
    /// passed, the delay in blocks has not.
    DelayRecvHeight,
    /// `MsgRecvPacket` once both have passed.
    DelayRecvOk,
    /// transfer `MsgChannelOpenTry` over the main connection.
    PkChanTry,
    /// Its `MsgChannelOpenConfirm`.
    PkChanConfirm,
    /// `MsgTransfer` on that channel (a packet to acknowledge).
    PkSend,
    /// `MsgAcknowledgement` of it with this JSON acknowledgement.
    PkAck(&'static str),
    /// `MsgAcknowledgement` of it with one changed field.
    PkAckBad(PkBad),
    /// `MsgTransfer` with a timeout a few blocks away.
    PkSendTimeout,
    /// `MsgTimeout` of it with one changed field.
    PkTimeout(PkBad),
    /// `MsgTimeoutOnClose` of it with one changed field (the counterparty
    /// closes its channel end first).
    PkTimeoutOnClose(PkBad),
    /// `MsgTimeoutOnClose` of it.
    PkTimeoutOnCloseOk,
    /// ICS-27 host `MsgChannelOpenTry` of a new counterparty channel.
    IcaOpenTry(IcaChan),
    /// Its `MsgChannelOpenConfirm`.
    IcaOpenConfirm(IcaChan),
    /// A second `MsgChannelOpenTry` on the JSON channel's port while the
    /// channel is open.
    IcaTryActive,
    /// `MsgRecvPacket` of a new counterparty packet with this `CosmosTx`.
    IcaRecv(IcaChan, IcaPkt),
    /// On the ORDERED channel: the counterparty sends two packets and the
    /// second is relayed first.
    IcaRecvOutOfOrder,
    /// On the ORDERED channel: the first packet is relayed again.
    IcaRecvRedundant,
    /// On the ORDERED channel: the skipped packet, relayed with this
    /// `CosmosTx`.
    IcaRecvSkipped(IcaPkt),
    /// `MsgChannelCloseConfirm` of the JSON channel.
    IcaCloseConfirm,
    /// `MsgChannelOpenTry` of a new counterparty channel on its port: the
    /// host opens the closed channel's account again.
    IcaReopenTry,
    /// A `MsgChannelUpgradeTry` of the `proto3` ICS-27 channel (transfer
    /// has no upgrade route in celestia-app).
    UpTry(UpTry),
    /// A `MsgChannelUpgradeConfirm` (the counterparty is FLUSHING).
    UpConfirm(UpConfirm),
    /// A `MsgChannelUpgradeCancel`.
    UpCancel(UpCancel),
}

/// Seconds the block of [`Flow::DelayRecvHeight`] jumps ahead.
pub const DELAY_JUMP: i64 = 200;
/// Delay period of the delayed connection (nanoseconds): more than two
/// blocks of 5 s and at most [`DELAY_JUMP`] (so the delay time has passed
/// in the block after the jump), and more than two blocks of
/// `max_expected_time_per_block` (so the delay in blocks has not).
pub const DELAY_PERIOD: u64 = 160_000_000_000;

/// A catalogue entry: name, relay, required outcome, and seconds to wait
/// after its client's create before it is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Case {
    /// Unique name.
    pub name: &'static str,
    /// The relay.
    pub op: Op,
    /// The required outcome.
    pub expect: Expect,
    /// Seconds after the client's create.
    pub wait: i64,
}

impl Case {
    /// Whether the case runs at `app_version`: the circuit breaker of
    /// app versions 9 and 10 rejects `MsgIBCSoftwareUpgrade` in CheckTx
    /// (before `ValidateBasic`), so those cases never reach a block there.
    #[must_use]
    pub const fn applies(&self, app_version: u64) -> bool {
        !matches!(self.op, Op::SoftwareUpgrade(_)) || app_version >= 11
    }
}

const fn case(name: &'static str, op: Op, expect: Expect) -> Case {
    Case {
        name,
        op,
        expect,
        wait: 0,
    }
}

const fn update(client: &'static str, h: i64, trusted: i64, time: Time, edit: Edit) -> Op {
    Op::Update {
        client,
        h,
        trusted,
        time,
        edit,
    }
}

/// Seconds the trusted consensus state of the `short` client stays within
/// its trusting period after the create.
const SHORT: i64 = 120;

/// The event a successful misbehaviour emits.
pub const FROZEN: Expect = Expect::OkEvent("client_misbehaviour");

/// The whole catalogue, in relay order.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "the whole case catalogue in relay order, as one table"
)]
pub fn catalogue() -> Vec<Case> {
    use Edit as E;
    use Expect::{Any as A, Fail as F, Ok as O};
    let hdr = |name, edit| case(name, update("hdr", 31, 30, Time::At(110), edit), F);
    let mb = |name, kind| case(name, Op::Misbehaviour("mb", kind, true), F);
    let mut out = vec![
        case("create_hdr", Op::Create("hdr", CP), O),
        case(
            "hdr_update",
            update("hdr", 30, CREATED, Time::At(100), E::None),
            O,
        ),
        case(
            "hdr_intermediate",
            update("hdr", 20, CREATED, Time::At(50), E::None),
            O,
        ),
        hdr("hdr_validators_hash_empty", E::ValidatorsHashEmpty),
        hdr("hdr_commit_block_id_empty_hash", E::CommitBlockIdEmptyHash),
        hdr(
            "hdr_commit_block_id_psh_hash_only",
            E::CommitBlockIdPshHashOnly,
        ),
        hdr("hdr_commit_block_id_zero", E::CommitBlockIdZero),
        hdr("hdr_sig_other_address", E::SigOtherAddress),
        hdr("hdr_power_overflow", E::PowerOverflow),
        hdr("hdr_proposer_not_in_set", E::ProposerNotInSet),
        hdr("hdr_negative_power", E::NegativePower),
        hdr("hdr_commit_height_negative", E::CommitHeightNegative),
        hdr("hdr_commit_height_zero", E::CommitHeightZero),
        hdr("hdr_commit_round_negative", E::CommitRoundNegative),
        hdr("hdr_too_many_sigs", E::TooManySigs),
        hdr("hdr_absent_with_address", E::AbsentWithAddress),
        hdr("hdr_absent_with_time", E::AbsentWithTime),
        hdr("hdr_absent_with_signature", E::AbsentWithSignature),
        hdr("hdr_absent_clean", E::AbsentClean),
        hdr("hdr_nil_sig", E::NilSig),
        hdr("hdr_empty_sig", E::EmptySig),
        hdr("hdr_long_sig", E::LongSig),
        hdr("hdr_address_19", E::Address19),
        hdr("hdr_height_negative", E::HeightNegative),
        hdr("hdr_height_zero", E::HeightZero),
        hdr("hdr_proposer_19", E::Proposer19),
        case(
            "hdr_time_not_after_trusted",
            update("hdr", 31, 30, Time::At(100), E::None),
            F,
        ),
        hdr("hdr_adjacent_new_valset", E::SignedBy(MULTI)),
        hdr("hdr_revision_mismatch", E::ChainId("cp-2")),
        hdr("hdr_trusted_vals_multi", E::TrustedMulti),
        hdr("hdr_trusted_vals_zero_power", E::TrustedZeroPower),
        case(
            "hdr_trusted_missing",
            update("hdr", 31, 25, Time::At(110), E::None),
            F,
        ),
        case(
            "hdr_trusted_not_below",
            update("hdr", 31, 31, Time::At(110), E::None),
            F,
        ),
        case("hdr_solomachine_header", Op::SoloHeader("hdr"), F),
        case("upgrade_not_higher", Op::Upgrade("hdr", Up::NotHigher), F),
        case(
            "upgrade_types_differ",
            Op::Upgrade("hdr", Up::TypesDiffer),
            F,
        ),
        case(
            "upgrade_empty_proof_client",
            Op::Upgrade("hdr", Up::EmptyProofClient),
            F,
        ),
        case(
            "upgrade_empty_proof_consensus",
            Op::Upgrade("hdr", Up::EmptyProofConsensus),
            F,
        ),
        case(
            "hdr_no_part_set_header",
            update("hdr", 40, 30, Time::At(150), E::NoPartSetHeader),
            A,
        ),
        // Connection and channel handshakes in the wrong state or with
        // versions ibc-go does not support.
        case(
            "conn_init",
            Op::ConnInit {
                name: "init",
                client: "hdr",
                version: None,
            },
            O,
        ),
        case(
            "conn_init_unordered_only",
            Op::ConnInit {
                name: "unord",
                client: "hdr",
                version: Some(("1", &["ORDER_UNORDERED"])),
            },
            O,
        ),
        case(
            "conn_init_unsupported_feature",
            Op::ConnInit {
                name: "",
                client: "hdr",
                version: Some(("1", &["ORDER_X"])),
            },
            F,
        ),
        case(
            "conn_init_no_features",
            Op::ConnInit {
                name: "",
                client: "hdr",
                version: Some(("1", &[])),
            },
            F,
        ),
        case(
            "conn_try_other_identifier",
            Op::ConnTry("hdr", &[("2", &["ORDER_ORDERED"])]),
            F,
        ),
        case(
            "conn_try_no_common_feature",
            Op::ConnTry("hdr", &[("1", &["ORDER_X"])]),
            F,
        ),
        case(
            "conn_ack_unsupported_version",
            Op::ConnAck {
                conn: "init",
                id: None,
                version: ("1", &["ORDER_X"]),
            },
            F,
        ),
        case(
            "conn_ack_bare_prefix",
            Op::ConnAck {
                conn: "init",
                id: Some("connection-"),
                version: DEFAULT_VERSION,
            },
            F,
        ),
        case(
            "chan_init_ordered_unsupported",
            Op::ChanInit {
                conn: "unord",
                ordered: true,
            },
            F,
        ),
        case("chan_try_init_connection", Op::ChanTry("init"), F),
        case("chan_ack_bare_prefix", Op::ChanAck("init", "channel-"), F),
        case(
            "chan_ack_long_number",
            Op::ChanAck("init", "channel-111111111111111111111"),
            F,
        ),
        // A header between two consensus states that is not later than the
        // previous one, or not earlier than the next one: misbehaviour.
        case("create_prev", Op::Create("prev", CP), O),
        case(
            "conn_init_on_prev",
            Op::ConnInit {
                name: "frz",
                client: "prev",
                version: Some(DEFAULT_VERSION),
            },
            O,
        ),
        case(
            "prev_update",
            update("prev", 30, CREATED, Time::At(100), E::None),
            O,
        ),
        case(
            "prev_freeze",
            update("prev", 40, CREATED, Time::At(50), E::None),
            FROZEN,
        ),
        case("upgrade_frozen", Op::Upgrade("prev", Up::Plain), F),
        case(
            "chan_init_frozen_client",
            Op::ChanInit {
                conn: "frz",
                ordered: false,
            },
            F,
        ),
        case("create_next", Op::Create("next", CP), O),
        case(
            "next_update",
            update("next", 30, CREATED, Time::At(100), E::None),
            O,
        ),
        case(
            "next_freeze",
            update("next", 20, CREATED, Time::At(150), E::None),
            FROZEN,
        ),
        case("create_mb", Op::Create("mb", CP), O),
        mb("mb_no_header_1", Mb::NoHeader1),
        mb("mb_no_header_2", Mb::NoHeader2),
        mb("mb_trusted_zero_1", Mb::TrustedZero1),
        mb("mb_trusted_zero_2", Mb::TrustedZero2),
        mb("mb_no_trusted_vals_1", Mb::NoTrustedVals1),
        mb("mb_no_trusted_vals_2", Mb::NoTrustedVals2),
        mb("mb_no_signed_header", Mb::NoSignedHeader),
        mb("mb_no_inner_header", Mb::NoInnerHeader),
        mb("mb_chain_mismatch", Mb::ChainMismatch),
        mb("mb_header_1_lower", Mb::Header1Lower),
        mb("mb_bad_commit", Mb::BadCommit),
        mb("mb_trusted_missing", Mb::TrustedMissing),
        mb("mb_trusted_vals_mismatch", Mb::TrustedValsMismatch),
        mb("mb_bad_client_id", Mb::BadClientId),
        // ibc-go v8 routes the deprecated MsgSubmitMisbehaviour to
        // UpdateClient: a valid non-misbehaviour is a no-op there too.
        case(
            "mb_identical_submit",
            Op::Misbehaviour("mb", Mb::Identical, true),
            A,
        ),
        case(
            "mb_identical_update",
            Op::Misbehaviour("mb", Mb::Identical, false),
            A,
        ),
        case(
            "mb_bft_time",
            Op::Misbehaviour("mb", Mb::BftTime, false),
            FROZEN,
        ),
        case("create_psh", Op::Create("psh", CP), O),
        case(
            "psh_freeze",
            Op::Misbehaviour("psh", Mb::EmptyPartSetHash, false),
            FROZEN,
        ),
        case(
            "create_multi",
            Op::Create("multi", chain("cp-1", 1, MULTI)),
            O,
        ),
        case(
            "multi_valid",
            update("multi", 20, CREATED, Time::At(50), E::None),
            O,
        ),
        case(
            "multi_low_trust",
            update("multi", 30, CREATED, Time::At(60), E::SignedBy(OTHER)),
            F,
        ),
        case(
            "multi_bad_sig",
            update("multi", 30, CREATED, Time::At(60), E::BadSig(1)),
            F,
        ),
        case(
            "multi_double_vote",
            update("multi", 30, CREATED, Time::At(60), E::DoubleVote),
            F,
        ),
        case(
            "multi_short_sig",
            update("multi", 30, CREATED, Time::At(60), E::ShortSig(0)),
            F,
        ),
        case(
            "multi_nil_sig",
            update("multi", 30, CREATED, Time::At(60), E::NilSigAt(0)),
            F,
        ),
        case(
            "multi_wrong_set_size",
            update("multi", 30, CREATED, Time::At(60), E::DropLastSig),
            F,
        ),
        case(
            "create_mixed",
            Op::Create("mixed", chain("cp-1", 1, MIXED)),
            O,
        ),
        case(
            "mixed_valid",
            update("mixed", 20, CREATED, Time::At(50), E::None),
            O,
        ),
        case(
            "mixed_short_sig",
            update("mixed", 30, CREATED, Time::At(60), E::ShortSig(0)),
            F,
        ),
        case(
            "create_rev_mock",
            Op::Create("rev_mock", chain("mock", 0, SINGLE)),
            O,
        ),
        case(
            "upgrade_to_solomachine",
            Op::Upgrade("rev_mock", Up::ToSolomachine),
            F,
        ),
        case(
            "rev_mock_freeze",
            Op::Misbehaviour("rev_mock", Mb::Conflict, true),
            FROZEN,
        ),
        case(
            "create_rev_mock0",
            Op::Create("rev_mock0", chain("mock-0", 0, SINGLE)),
            O,
        ),
        case(
            "rev_mock0_freeze",
            Op::Misbehaviour("rev_mock0", Mb::Conflict, false),
            FROZEN,
        ),
        case(
            "create_rev_dashdash",
            Op::Create("rev_dashdash", chain("a--1", 0, SINGLE)),
            O,
        ),
        case(
            "rev_dashdash_freeze",
            Op::Misbehaviour("rev_dashdash", Mb::Conflict, false),
            FROZEN,
        ),
        case(
            "create_rev_newline",
            Op::Create("rev_newline", chain("a\nb-1", 0, SINGLE)),
            O,
        ),
        case(
            "rev_newline_freeze",
            Op::Misbehaviour("rev_newline", Mb::Conflict, false),
            FROZEN,
        ),
        case(
            "create_nopath",
            Op::Create(
                "nopath",
                Chain {
                    upgrade_path: false,
                    ..CP
                },
            ),
            O,
        ),
        case("upgrade_no_path", Op::Upgrade("nopath", Up::Plain), F),
        case(
            "create_trust_quarter",
            Op::BadCreate(BadCreate::TrustQuarter),
            F,
        ),
        case("create_trust_two", Op::BadCreate(BadCreate::TrustTwo), F),
        case(
            "create_latest_zero",
            Op::BadCreate(BadCreate::LatestZero),
            F,
        ),
        case(
            "create_tm_sm_consensus",
            Op::BadCreate(BadCreate::TmWithSmConsensus),
            F,
        ),
        case(
            "create_localhost_zero",
            Op::BadCreate(BadCreate::LocalhostZero),
            F,
        ),
        case(
            "create_localhost_five",
            Op::BadCreate(BadCreate::LocalhostFive),
            F,
        ),
        case("params_allow_all", Op::Params(&["*"]), F),
        case(
            "params_allow_all_and_more",
            Op::Params(&["*", "07-tendermint"]),
            F,
        ),
        // ICS-27 host channel opens with metadata the host rejects.
        case(
            "ica_try_encoding_json",
            Op::IcaTry(IcaMeta::EncodingJson),
            F,
        ),
        case("ica_try_tx_type_other", Op::IcaTry(IcaMeta::TxTypeOther), F),
        case(
            "ica_try_version_other",
            Op::IcaTry(IcaMeta::VersionOther),
            F,
        ),
        case("ica_try_bad_address", Op::IcaTry(IcaMeta::BadAddress), F),
        case("ica_try_long_address", Op::IcaTry(IcaMeta::LongAddress), F),
        case(
            "ica_try_wrong_controller_connection",
            Op::IcaTry(IcaMeta::WrongControllerConn),
            F,
        ),
        case(
            "ica_try_wrong_host_connection",
            Op::IcaTry(IcaMeta::WrongHostConn),
            F,
        ),
        case(
            "ica_try_no_address_key",
            Op::IcaTry(IcaMeta::NoAddressKey),
            A,
        ),
        case(
            "conn_init_localhost",
            Op::ConnInit {
                name: "",
                client: "09-localhost",
                version: None,
            },
            F,
        ),
        case(
            "recover_same_client",
            Op::Recover("07-tendermint-0", "07-tendermint-0"),
            F,
        ),
        case(
            "software_upgrade_solomachine",
            Op::SoftwareUpgrade(PlanKind::NonTendermint),
            F,
        ),
        case(
            "software_upgrade_time",
            Op::SoftwareUpgrade(PlanKind::Time),
            F,
        ),
        case(
            "software_upgrade_zero_time",
            Op::SoftwareUpgrade(PlanKind::ZeroTime),
            F,
        ),
        case(
            "software_upgrade_plan_client_state",
            Op::SoftwareUpgrade(PlanKind::UpgradedClientState),
            F,
        ),
        case(
            "software_upgrade_no_name",
            Op::SoftwareUpgrade(PlanKind::NoName),
            F,
        ),
        case(
            "software_upgrade_height_zero",
            Op::SoftwareUpgrade(PlanKind::HeightZero),
            F,
        ),
        // Solo machine creates, headers and misbehaviour.
        case("sm_create", Op::SmCreate("sm", SmCreate::Single), O),
        case("sm_create_multi", Op::SmCreate("smm", SmCreate::Multi), O),
        case(
            "sm_create_empty_diversifier",
            Op::SmCreate("", SmCreate::EmptyDiversifier),
            O,
        ),
        case(
            "sm_create_timestamp_zero",
            Op::SmCreate("", SmCreate::TimestampZero),
            F,
        ),
        case(
            "sm_create_space_diversifier",
            Op::SmCreate("", SmCreate::SpaceDiversifier),
            F,
        ),
        case(
            "sm_create_empty_sub_key",
            Op::SmCreate("", SmCreate::EmptySubKey),
            // Go's tx decoder cannot unpack the sub-key's empty type URL.
            Expect::Dropped("unable to resolve type URL : tx parse error"),
        ),
        case("sm_create_no_key", Op::SmCreate("", SmCreate::NoKey), F),
        case(
            "sm_create_empty_key",
            Op::SmCreate("", SmCreate::EmptyKey),
            F,
        ),
        case(
            "sm_create_consensus_mismatch",
            Op::SmCreate("", SmCreate::ConsensusMismatch),
            F,
        ),
        case(
            "sm_create_sequence_zero",
            Op::SmCreate("", SmCreate::SequenceZero),
            F,
        ),
        case(
            "sm_header_empty_signature",
            Op::SmUpdate("sm", SmHeader::EmptySignature),
            F,
        ),
        case(
            "sm_header_multi_sig",
            Op::SmUpdate("sm", SmHeader::MultiSig),
            F,
        ),
        case(
            "sm_header_single_sig",
            Op::SmUpdate("smm", SmHeader::SingleSig),
            F,
        ),
        case(
            "sm_header_multi_valid",
            Op::SmUpdate("smm", SmHeader::MultiValid),
            O,
        ),
        case(
            "sm_mb_other_path",
            Op::SmMisbehaviour("sm", SmMb::OtherPath),
            F,
        ),
        case(
            "sm_conn_init",
            Op::ConnInit {
                name: "smconn",
                client: "sm",
                version: None,
            },
            O,
        ),
        case(
            "sm_conn_ack_empty_proof",
            Op::ConnAckSmProof("smconn", true),
            F,
        ),
        case(
            "sm_conn_ack_bad_proof",
            Op::ConnAckSmProof("smconn", false),
            F,
        ),
        case(
            "sm_mb_sequence_zero",
            Op::SmMisbehaviour("sm", SmMb::SequenceZero),
            F,
        ),
        case(
            "sm_mb_same_data",
            Op::SmMisbehaviour("sm", SmMb::SameData),
            F,
        ),
        case(
            "sm_mb_other_data",
            Op::SmMisbehaviour("sm", SmMb::OtherData),
            F,
        ),
        case(
            "sm_mb_equal_signatures",
            Op::SmMisbehaviour("sm", SmMb::EqualSignatures),
            F,
        ),
        case(
            "sm_mb_empty_signature",
            Op::SmMisbehaviour("sm", SmMb::EmptySignature),
            F,
        ),
        case(
            "sm_mb_empty_data",
            Op::SmMisbehaviour("sm", SmMb::EmptyData),
            F,
        ),
        case(
            "sm_mb_empty_path",
            Op::SmMisbehaviour("sm", SmMb::EmptyPath),
            F,
        ),
        case(
            "sm_mb_timestamp_zero",
            Op::SmMisbehaviour("sm", SmMb::TimestampZero),
            F,
        ),
        case("sm_header_valid", Op::SmUpdate("sm", SmHeader::Valid), O),
        // The trusted consensus state expires `SHORT` s after the create
        // (room for retries of `short_fresh`); the latest stays fresh.
        case(
            "create_short",
            Op::Create(
                "short",
                Chain {
                    age: DAYS10,
                    trusting: DAYS10 + SHORT,
                    ..CP
                },
            ),
            O,
        ),
        case(
            "short_fresh",
            update("short", 20, CREATED, Time::Fresh, E::None),
            O,
        ),
    ];
    out.extend(crafted_cases());
    for c in [
        case(
            "short_expired_update",
            update("short", 30, CREATED, Time::Fresh, E::None),
            Expect::FailWith("old header has expired"),
        ),
        case(
            "short_expired_adjacent",
            update("short", 11, CREATED, Time::Fresh, E::None),
            Expect::FailWith("old header has expired"),
        ),
        case(
            "short_expired_misbehaviour",
            Op::Misbehaviour("short", Mb::Conflict, true),
            Expect::FailWith("greater than or equal to the trusting period"),
        ),
        case(
            "short_prune",
            update("short", 30, 20, Time::Fresh, E::None),
            O,
        ),
    ] {
        out.push(Case {
            wait: SHORT + 1,
            ..c
        });
    }
    out.extend(flow_cases());
    out
}

/// Cases that check proofs crafted for clients with custom proof specs
/// (`ics23` spec checks Go runs only for such specs), and a mixed-key
/// update whose batch check meets a short ed25519 signature first.
fn crafted_cases() -> Vec<Case> {
    static CASES: std::sync::OnceLock<Vec<Case>> = std::sync::OnceLock::new();
    CASES.get_or_init(build_crafted_cases).clone()
}

fn build_crafted_cases() -> Vec<Case> {
    use Expect::{Fail as F, Ok as O};
    use Nx::{LeftOnly as L, RightOnly as R, TwoLeaf};
    use ibcspec::Step as St;
    let mut out = vec![
        case(
            "create_mixed_heavy",
            Op::Create("mixed_heavy", chain("cp-1", 1, MIXED_HEAVY)),
            O,
        ),
        case(
            "mixed_heavy_short_sig",
            update("mixed_heavy", 11, CREATED, Time::At(60), Edit::ShortSig(0)),
            F,
        ),
    ];
    // Clients whose connection handshake (ConnOpenTry) proves a membership.
    for (name, chain_id, spec, tries) in [
        (
            "cr_mindepth",
            "crmindepth",
            Spec::MinDepth1,
            &[(0, F), (1, O)][..],
        ),
        (
            "cr_maxdepth",
            "crmaxdepth",
            Spec::MaxDepth1,
            &[(2, F), (1, O)][..],
        ),
        ("cr_cs20", "crcs", Spec::InnerCs20, &[(1, O)][..]),
        ("cr_cs0", "crcs", Spec::InnerCs0, &[(1, F)][..]),
        (
            "cr_sha512",
            "crsha",
            Spec::IavlInnerSha512,
            &[(0, O), (1, F)][..],
        ),
        ("cr_cs32", "crcs", Spec::IavlCs32, &[(0, O)][..]),
        ("cr_max13", "crmax", Spec::IavlMax13, &[(0, O)][..]),
        ("cr_leaf512", "crleaf", Spec::IavlLeafSha512, &[(0, O)][..]),
        (
            "cr_prekey",
            "crleaf",
            Spec::IavlLeafPrehashKey,
            &[(0, O)][..],
        ),
        (
            "cr_preval",
            "crleaf",
            Spec::IavlLeafPrehashValue,
            &[(0, O)][..],
        ),
        ("cr_nolen", "crleaf", Spec::IavlLeafNoLength, &[(0, O)][..]),
        ("cr_noleaf", "crleaf", Spec::NoLeaf, &[(0, F)][..]),
        ("cr_noinner2", "crinner", Spec::NoInner, &[(1, F)][..]),
    ] {
        out.push(case(
            leak(format!("create_{name}")),
            Op::Create(name, crafted(chain_id, spec)),
            O,
        ));
        for &(depth, expect) in tries {
            out.push(case(
                leak(format!("{name}_try_depth{depth}")),
                Op::CraftTry(name, depth),
                expect,
            ));
        }
    }
    // Clients with an open channel, whose packet timeouts prove a
    // non-membership.
    for (name, chain_id, spec, sent, timeouts) in [
        (
            "cr_main",
            "crmain",
            Spec::Main,
            5,
            &[
                (0, R(St::Right(0xaa)), F),
                (0, R(St::Weird), F),
                (0, L(St::Left(0xaa)), F),
                (0, L(St::Weird), F),
                (0, R(St::Left(0xaa)), O),
                (1, R(St::Right(0)), O),
                (2, L(St::Right(0xaa)), O),
                (3, L(St::Left(0)), O),
                (4, TwoLeaf, O),
            ][..],
        ),
        (
            "cr_order10",
            "crorder",
            Spec::Order10,
            1,
            &[
                (0, R(St::PastCap), F),
                (0, R(St::ShortPrefix), F),
                (0, L(St::Branch0), F),
                (0, TwoLeaf, F),
            ][..],
        ),
        (
            "cr_noorder",
            "crorder",
            Spec::NoOrder,
            1,
            &[(0, R(St::Flat), F), (0, L(St::Flat), F)][..],
        ),
        (
            "cr_noinner",
            "crinner",
            Spec::NoInner,
            1,
            &[(0, R(St::Flat), F)][..],
        ),
    ] {
        out.extend([
            case(
                leak(format!("create_{name}")),
                Op::Create(name, crafted(chain_id, spec)),
                O,
            ),
            case(
                leak(format!("{name}_conn_init")),
                Op::ConnInit {
                    name,
                    client: name,
                    version: None,
                },
                O,
            ),
            case(leak(format!("{name}_conn_ack")), Op::CraftConnAck(name), O),
            case(
                leak(format!("{name}_chan_init")),
                Op::CraftChanInit(name, name),
                O,
            ),
            case(leak(format!("{name}_chan_ack")), Op::CraftChanAck(name), O),
            case(leak(format!("{name}_send")), Op::CraftSend(name, sent), O),
        ]);
        for (i, &(packet, nx, expect)) in timeouts.iter().enumerate() {
            out.push(case(
                leak(format!("{name}_timeout_{i}")),
                Op::CraftTimeout(name, packet, nx),
                expect,
            ));
        }
    }
    out
}

/// `s` as a static name (built once per process).
fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// The driver-built flows: a delayed connection, packets of a transfer
/// channel, and two ICS-27 host channels (one closed and opened again).
fn flow_cases() -> Vec<Case> {
    use Expect::{Any as A, Fail as F, FailWith, Ok as O};
    use Flow as W;
    let flow = |name, w, expect| case(name, Op::Flow(w), expect);
    vec![
        flow("delay_conn_init", W::DelayConnInit, O),
        flow("delay_conn_ack", W::DelayConnAck, O),
        flow("delay_chan_try", W::DelayChanTry, O),
        flow("delay_chan_confirm", W::DelayChanConfirm, O),
        flow(
            "delay_recv_no_processed_time",
            W::DelayRecvNoProcessed,
            FailWith("processed time not found"),
        ),
        flow("delay_update", W::DelayUpdate, O),
        flow(
            "delay_recv_early",
            W::DelayRecvEarly,
            FailWith("cannot verify packet until time"),
        ),
        flow(
            "delay_recv_blocks_left",
            W::DelayRecvHeight,
            FailWith("cannot verify packet until height"),
        ),
        flow("pk_chan_try", W::PkChanTry, O),
        flow("pk_chan_confirm", W::PkChanConfirm, O),
        flow("pk_send", W::PkSend, O),
        flow(
            "pk_ack_unknown_field",
            W::PkAck(r#"{"result":"AQ==","x":1}"#),
            A,
        ),
        flow(
            "pk_ack_response_key",
            W::PkAck(r#"{"response":{"result":"AQ=="}}"#),
            A,
        ),
        flow("pk_ack_other_data", W::PkAckBad(PkBad::Data), F),
        flow("pk_ack_other_port", W::PkAckBad(PkBad::DstPort), F),
        flow("pk_ack_null_result", W::PkAck(r#"{"result":null}"#), A),
        flow("pk_send_timeout", W::PkSendTimeout, O),
        flow("pk_timeout_other_port", W::PkTimeout(PkBad::DstPort), F),
        flow("pk_timeout_other_data", W::PkTimeout(PkBad::Data), F),
        flow(
            "pk_timeout_on_close_other_port",
            W::PkTimeoutOnClose(PkBad::DstPort),
            F,
        ),
        flow(
            "pk_timeout_on_close_other_data",
            W::PkTimeoutOnClose(PkBad::Data),
            F,
        ),
        flow("pk_timeout_on_close", W::PkTimeoutOnCloseOk, O),
        flow("ica_json_try", W::IcaOpenTry(IcaChan::Json), O),
        flow("ica_json_confirm", W::IcaOpenConfirm(IcaChan::Json), O),
        flow("ica_json_try_active", W::IcaTryActive, F),
        flow(
            "ica_json_recv_non_msg",
            W::IcaRecv(IcaChan::Json, IcaPkt::JsonNonMsg),
            A,
        ),
        flow("ica_json_recv_out_of_order", W::IcaRecvOutOfOrder, F),
        flow("ica_json_recv_redundant", W::IcaRecvRedundant, A),
        flow(
            "ica_json_recv_null_element",
            W::IcaRecvSkipped(IcaPkt::JsonNullElement),
            A,
        ),
        flow("ica_json_close_confirm", W::IcaCloseConfirm, O),
        flow("ica_json_reopen_try", W::IcaReopenTry, A),
        flow("ica_proto_try", W::IcaOpenTry(IcaChan::Proto), O),
        flow("ica_proto_confirm", W::IcaOpenConfirm(IcaChan::Proto), O),
        flow(
            "ica_proto_recv_bad_utf8",
            W::IcaRecv(IcaChan::Proto, IcaPkt::ProtoBadUtf8),
            A,
        ),
        // The proto3 ICS-27 channel upgraded to proto3json.
        flow("up_try_identical", W::UpTry(UpTry::Identical), F),
        flow("up_try_unknown_connection", W::UpTry(UpTry::UnknownConn), F),
        flow("up_try_counterparty_hop", W::UpTry(UpTry::CpHop), F),
        flow("up_try", W::UpTry(UpTry::Valid(5)), O),
        flow(
            "up_cancel_empty_proof",
            W::UpCancel(UpCancel::EmptyProof),
            F,
        ),
        flow("up_cancel_stale", W::UpCancel(UpCancel::Stale), F),
        flow(
            "up_confirm_other_version",
            W::UpConfirm(UpConfirm::Version),
            A,
        ),
        flow("up_confirm_not_flushing", W::UpConfirm(UpConfirm::Valid), F),
        flow("up_try_again", W::UpTry(UpTry::Valid(6)), O),
        flow(
            "up_confirm_other_ordering",
            W::UpConfirm(UpConfirm::Ordering),
            A,
        ),
        flow("up_try_third", W::UpTry(UpTry::Valid(7)), O),
        flow(
            "up_confirm_timeout_height",
            W::UpConfirm(UpConfirm::TimeoutHeight),
            A,
        ),
        flow("up_try_fourth", W::UpTry(UpTry::Valid(8)), O),
        flow("up_confirm", W::UpConfirm(UpConfirm::Valid), O),
        flow(
            "up_confirm_flush_complete",
            W::UpConfirm(UpConfirm::Valid),
            F,
        ),
        flow("up_cancel_later", W::UpCancel(UpCancel::Later), F),
        flow("up_cancel", W::UpCancel(UpCancel::Valid), O),
        // Last: it waits until the delay in blocks has passed.
        flow("delay_recv_ok", W::DelayRecvOk, O),
    ]
}

/// A dedicated client: its chain, id (once created) and times.
#[derive(Clone, Debug)]
pub struct Client {
    /// The chain it follows.
    pub chain: Chain,
    /// The id the create event named.
    pub id: Option<String>,
    /// Block time the create was built for.
    pub created_at: i64,
    /// Time of the created consensus state.
    pub base: i64,
    /// Time of each header sent (`Time::Fresh` resolved).
    pub times: BTreeMap<i64, i64>,
    /// Height of the last crafted-proof update built.
    pub crafted: i64,
}

/// The dedicated clients of the campaign.
#[derive(Debug, Default)]
pub struct Clients {
    /// By name.
    pub by_name: BTreeMap<&'static str, Client>,
    /// Ids of named solo machine clients and connections.
    pub ids: BTreeMap<&'static str, String>,
    /// The dedicated client of each named connection.
    pub conns: BTreeMap<&'static str, &'static str>,
    /// Ids and connections of named channels.
    pub chans: BTreeMap<&'static str, (String, &'static str)>,
    /// Packets sent over named channels, in order.
    pub packets: BTreeMap<&'static str, Vec<ch::Packet>>,
}

/// What a case needs from the step: block time and signer.
pub struct Env<'a> {
    /// Block time (seconds).
    pub now: i64,
    /// Relayer address.
    pub signer: &'a str,
}

fn tm_any(cs: &tmlc::ClientState) -> Any {
    Any::pack(cs)
}

fn sm_key() -> Any {
    Any::pack(&celestia_proto::cosmos::crypto::secp256k1::PubKey {
        key: Key::Secp(9).secp_public().to_vec(),
    })
}

fn sm_consensus(timestamp: u64) -> solo::ConsensusState {
    solo::ConsensusState {
        public_key: Some(sm_key()),
        diversifier: "fuzz".into(),
        timestamp,
    }
}

fn secp_any(k: Key) -> Any {
    Any::pack(&celestia_proto::cosmos::crypto::secp256k1::PubKey {
        key: k.secp_public().to_vec(),
    })
}

fn multisig_any(keys: Vec<Any>) -> Any {
    Any::pack(
        &celestia_proto::cosmos::crypto::multisig::LegacyAminoPubKey {
            threshold: 1,
            public_keys: keys,
        },
    )
}

/// The solo machine client state of a `MsgCreateClient` (its consensus
/// state is the message's consensus state too).
#[must_use]
pub fn sm_create(kind: SmCreate) -> solo::ClientState {
    let mut cons = sm_consensus(5);
    match kind {
        SmCreate::Single | SmCreate::SequenceZero | SmCreate::ConsensusMismatch => {}
        SmCreate::EmptySubKey => {
            cons.public_key = Some(multisig_any(vec![Any::default(), sm_key()]));
        }
        SmCreate::Multi => {
            cons.public_key = Some(multisig_any(vec![sm_key(), secp_any(Key::Secp(10))]));
        }
        SmCreate::TimestampZero => cons.timestamp = 0,
        SmCreate::EmptyDiversifier => cons.diversifier = String::new(),
        SmCreate::SpaceDiversifier => cons.diversifier = "  ".into(),
        SmCreate::NoKey => cons.public_key = None,
        SmCreate::EmptyKey => {
            cons.public_key = Some(Any::pack(
                &celestia_proto::cosmos::crypto::secp256k1::PubKey { key: Vec::new() },
            ));
        }
    }
    solo::ClientState {
        sequence: u64::from(kind != SmCreate::SequenceZero),
        is_frozen: false,
        consensus_state: Some(cons),
    }
}

fn single_sig(signature: Vec<u8>) -> Vec<u8> {
    use celestia_proto::cosmos::tx::signing::v1beta1::signature_descriptor::{Data, data};
    Data {
        sum: Some(data::Sum::Single(data::Single { mode: 1, signature })),
    }
    .encode_to_vec()
}

fn multi_sig() -> Vec<u8> {
    multi_sig_of(vec![1; 64])
}

fn multi_sig_of(signature: Vec<u8>) -> Vec<u8> {
    use celestia_proto::cosmos::tx::signing::v1beta1::signature_descriptor::{Data, data};
    Data {
        sum: Some(data::Sum::Multi(data::Multi {
            bitarray: Some(
                celestia_proto::cosmos::crypto::multisig::v1beta1::CompactBitArray {
                    extra_bits_stored: 2,
                    elems: vec![0x80],
                },
            ),
            signatures: vec![Data {
                sum: Some(data::Sum::Single(data::Single { mode: 1, signature })),
            }],
        })),
    }
    .encode_to_vec()
}

/// The solo machine header of `kind` (sequence 1, timestamp 6, the key
/// and diversifier unchanged).
#[must_use]
pub fn sm_header(kind: SmHeader) -> solo::Header {
    let data = solo::HeaderData {
        new_pub_key: Some(sm_key()),
        new_diversifier: "fuzz".into(),
    }
    .encode_to_vec();
    let sign_bytes = solo::SignBytes {
        sequence: 1,
        timestamp: 6,
        diversifier: "fuzz".into(),
        path: b"solomachine:header".to_vec(),
        data,
    }
    .encode_to_vec();
    let signature = match kind {
        SmHeader::Valid => single_sig(Key::Secp(9).sign(&sign_bytes)),
        SmHeader::EmptySignature => Vec::new(),
        SmHeader::MultiSig => multi_sig(),
        SmHeader::SingleSig => single_sig(vec![1; 64]),
        SmHeader::MultiValid => multi_sig_of(Key::Secp(9).sign(&sign_bytes)),
    };
    solo::Header {
        timestamp: 6,
        signature,
        new_public_key: Some(sm_key()),
        new_diversifier: "fuzz".into(),
    }
}

/// Solo machine misbehaviour of `kind`.
#[must_use]
pub fn sm_misbehaviour(kind: SmMb) -> solo::Misbehaviour {
    let path = celestia_proto::ibc::core::commitment::v1::MerklePath {
        key_path: vec!["ibc".into(), "clients/x/clientState".into()],
    }
    .encode_to_vec();
    let sd = |sig: u8, data: u8| solo::SignatureAndData {
        signature: single_sig(vec![sig; 64]),
        path: path.clone(),
        data: vec![data],
        timestamp: 6,
    };
    let mut one = sd(1, 1);
    let mut two = sd(2, 2);
    match kind {
        SmMb::SequenceZero | SmMb::OtherData => {}
        SmMb::SameData => two.data.clone_from(&one.data),
        SmMb::EqualSignatures => two.signature.clone_from(&one.signature),
        SmMb::EmptySignature => one.signature = Vec::new(),
        SmMb::EmptyData => one.data = Vec::new(),
        SmMb::EmptyPath => one.path = Vec::new(),
        SmMb::TimestampZero => one.timestamp = 0,
        SmMb::OtherPath => {
            two.data.clone_from(&one.data);
            two.path = celestia_proto::ibc::core::commitment::v1::MerklePath {
                key_path: vec!["ibc".into(), "clients/y/clientState".into()],
            }
            .encode_to_vec();
        }
    }
    solo::Misbehaviour {
        sequence: u64::from(kind != SmMb::SequenceZero),
        signature_one: Some(one),
        signature_two: Some(two),
    }
}

/// The solo machine consensus state of `key` (diversifier `fuzz`,
/// timestamp 5).
#[must_use]
pub fn sm_consensus_of(key: Key) -> solo::ConsensusState {
    solo::ConsensusState {
        public_key: Some(secp_any(key)),
        ..sm_consensus(5)
    }
}

/// Valid solo machine misbehaviour at `sequence`: two signatures of `key`
/// over other data at the same path.
#[must_use]
pub fn sm_misbehaviour_signed(key: Key, sequence: u64) -> solo::Misbehaviour {
    let path = celestia_proto::ibc::core::commitment::v1::MerklePath {
        key_path: vec!["ibc".into(), "clients/x/clientState".into()],
    }
    .encode_to_vec();
    let sd = |data: u8| {
        let sign_bytes = solo::SignBytes {
            sequence,
            timestamp: 6,
            diversifier: "fuzz".into(),
            path: path.clone(),
            data: vec![data],
        }
        .encode_to_vec();
        solo::SignatureAndData {
            signature: single_sig(key.sign(&sign_bytes)),
            path: path.clone(),
            data: vec![data],
            timestamp: 6,
        }
    };
    solo::Misbehaviour {
        sequence,
        signature_one: Some(sd(1)),
        signature_two: Some(sd(2)),
    }
}

/// The update header of `client` (`Op::Update`).
#[must_use]
pub fn update_header(chain: &Chain, h: i64, trusted: i64, secs: i64, edit: Edit) -> tmlc::Header {
    update_header_with(chain, h, trusted, secs, edit, None)
}

/// [`update_header`] whose header carries `app` as app hash (a crafted
/// proof's root, [`crate::ibcspec`]).
#[must_use]
pub fn update_header_with(
    chain: &Chain,
    h: i64,
    trusted: i64,
    secs: i64,
    edit: Edit,
    app: Option<Vec<u8>>,
) -> tmlc::Header {
    let vals = match edit {
        Edit::SignedBy(v) => v,
        _ => chain.vals,
    };
    let chain_id = match edit {
        Edit::ChainId(c) => c,
        _ => chain.chain_id,
    };
    let mut th = header(chain_id, h, secs, vals, 0);
    if let Some(app) = app {
        th.app_hash = app;
    }
    match edit {
        Edit::NoPartSetHeader => {
            if let Some(b) = th.last_block_id.as_mut() {
                b.part_set_header = None;
            }
        }
        Edit::ValidatorsHashEmpty => th.validators_hash.clear(),
        Edit::HeightNegative => th.height = -1,
        Edit::HeightZero => th.height = 0,
        Edit::Proposer19 => th.proposer_address.truncate(19),
        _ => {}
    }
    let mut sh = sign(th, vals, |_| {});
    if let Some(c) = sh.commit.as_mut() {
        let first = c.signatures.first().cloned().unwrap_or_default();
        let sig0 = c.signatures.first_mut();
        match (edit, sig0) {
            (Edit::CommitBlockIdEmptyHash, _) => {
                if let Some(b) = c.block_id.as_mut() {
                    b.hash.clear();
                }
            }
            (Edit::CommitBlockIdPshHashOnly | Edit::CommitBlockIdZero, _) => {
                if let Some(b) = c.block_id.as_mut() {
                    b.hash.clear();
                    if let Some(p) = b.part_set_header.as_mut() {
                        p.total = 0;
                        if edit == Edit::CommitBlockIdZero {
                            p.hash.clear();
                        }
                    }
                }
            }
            (Edit::SigOtherAddress, Some(s)) => s.validator_address = vec![9; 20],
            (Edit::CommitHeightNegative, _) => c.height = -1,
            (Edit::CommitHeightZero, _) => c.height = 0,
            (Edit::CommitRoundNegative, _) => c.round = -1,
            (Edit::TooManySigs, _) => {
                c.signatures = vec![tm::CommitSig::default(); light::MAX_VOTES_COUNT + 1];
            }
            (Edit::AbsentWithAddress, Some(s)) => s.block_id_flag = 1,
            (Edit::AbsentWithTime, Some(s)) => {
                s.block_id_flag = 1;
                s.validator_address.clear();
            }
            (Edit::AbsentWithSignature, Some(s)) => {
                s.block_id_flag = 1;
                s.validator_address.clear();
                s.timestamp = None;
            }
            (Edit::AbsentClean, Some(s)) => {
                *s = tm::CommitSig {
                    block_id_flag: 1,
                    ..Default::default()
                };
            }
            (Edit::NilSig, Some(s)) => s.block_id_flag = 3,
            (Edit::EmptySig, Some(s)) => s.signature.clear(),
            (Edit::LongSig, Some(s)) => s.signature.push(0),
            (Edit::Address19, Some(s)) => s.validator_address.truncate(19),
            (Edit::BadSig(i), _) => {
                if let Some(b) = c
                    .signatures
                    .get_mut(i)
                    .and_then(|s| s.signature.first_mut())
                {
                    *b ^= 1;
                }
            }
            (Edit::DoubleVote, _) => {
                if c.signatures.len() > 1 {
                    c.signatures[1] = first;
                }
            }
            (Edit::ShortSig(i), _) => {
                if let Some(s) = c.signatures.get_mut(i) {
                    s.signature.truncate(63);
                }
            }
            (Edit::NilSigAt(i), _) => {
                if let Some(s) = c.signatures.get_mut(i) {
                    s.block_id_flag = 3;
                }
            }
            (Edit::DropLastSig, _) => {
                c.signatures.pop();
            }
            _ => {}
        }
    }
    let mut vs = valset(vals);
    match edit {
        Edit::PowerOverflow => {
            if let Some(v) = vs.validators.first_mut() {
                v.voting_power = light::MAX_TOTAL_VOTING_POWER + 1;
            }
        }
        Edit::ProposerNotInSet => vs.proposer = Some(validator(&MULTI[0])),
        Edit::NegativePower => {
            if let Some(v) = vs.validators.first_mut() {
                v.voting_power = -1;
            }
        }
        _ => {}
    }
    let tvals = match edit {
        Edit::TrustedMulti => tm::ValidatorSet {
            total_voting_power: 0,
            ..valset(MULTI)
        },
        Edit::TrustedZeroPower => {
            let mut v = validator(&chain.vals[0]);
            v.voting_power = 0;
            v.proposer_priority = 7;
            tm::ValidatorSet {
                validators: vec![v.clone()],
                proposer: Some(v),
                total_voting_power: 99,
            }
        }
        _ => valset(chain.vals),
    };
    tmlc::Header {
        signed_header: Some(sh),
        validator_set: Some(vs),
        trusted_height: Some(chain.height(trusted)),
        trusted_validators: Some(tvals),
    }
}

/// The misbehaviour of `kind` against a client of `chain` whose created
/// consensus time is `base` (`fresh`: the time of the first header).
#[must_use]
pub fn misbehaviour(chain: &Chain, client_id: &str, base: i64, kind: Mb) -> tmlc::Misbehaviour {
    let at = |h: i64, secs: i64, fork: u8, edit: &dyn Fn(&mut tm::Commit)| {
        let th = header(chain.chain_id, h, base + secs, chain.vals, fork);
        tmlc::Header {
            signed_header: Some(sign(th, chain.vals, edit)),
            validator_set: Some(valset(chain.vals)),
            trusted_height: Some(chain.height(CREATED)),
            trusted_validators: Some(valset(chain.vals)),
        }
    };
    let none = |_: &mut tm::Commit| {};
    let (mut h1, mut h2) = match kind {
        Mb::Header1Lower => (at(20, 50, 0, &none), at(30, 100, 1, &none)),
        Mb::BftTime => (at(40, 50, 0, &none), at(30, 100, 0, &none)),
        Mb::Identical => (at(30, 100, 0, &none), at(30, 100, 0, &none)),
        Mb::EmptyPartSetHash => {
            let empty = |c: &mut tm::Commit| {
                if let Some(p) = c.block_id.as_mut().and_then(|b| b.part_set_header.as_mut()) {
                    p.hash.clear();
                }
            };
            (at(30, 100, 0, &empty), at(30, 100, 1, &empty))
        }
        _ => (at(30, 100, 0, &none), at(30, 100, 1, &none)),
    };
    match kind {
        Mb::TrustedZero1 => h1.trusted_height = Some(chain.height(0)),
        Mb::TrustedZero2 => h2.trusted_height = Some(chain.height(0)),
        Mb::NoTrustedVals1 => h1.trusted_validators = None,
        Mb::NoTrustedVals2 => h2.trusted_validators = None,
        Mb::NoSignedHeader => h1.signed_header = None,
        Mb::NoInnerHeader => {
            if let Some(sh) = h1.signed_header.as_mut() {
                sh.header = None;
            }
        }
        Mb::ChainMismatch => {
            let th = header("cp-2", 30, base + 100, chain.vals, 1);
            h2.signed_header = Some(sign(th, chain.vals, |_| {}));
        }
        Mb::BadCommit => {
            if let Some(b) = h2
                .signed_header
                .as_mut()
                .and_then(|s| s.commit.as_mut())
                .and_then(|c| c.signatures.first_mut())
                .and_then(|s| s.signature.first_mut())
            {
                *b ^= 1;
            }
        }
        Mb::TrustedMissing => {
            h1.trusted_height = Some(chain.height(CREATED + 1));
            h2.trusted_height = Some(chain.height(CREATED + 1));
        }
        Mb::TrustedValsMismatch => h1.trusted_validators = Some(valset(MULTI)),
        _ => {}
    }
    tmlc::Misbehaviour {
        client_id: if kind == Mb::BadClientId {
            "x".into()
        } else {
            client_id.into()
        },
        header_1: (kind != Mb::NoHeader1).then_some(h1),
        header_2: (kind != Mb::NoHeader2).then_some(h2),
    }
}

/// The counterparty connection and channel of the crafted-proof clients
/// (the mock counterparty uses neither).
const CRAFT_CP_CONN: &str = "connection-900";
const CRAFT_CP_CHAN: &str = "channel-900";

/// `m` as gogoproto encodes it (which Go compares proven values with).
fn gogo<M: prost::Name>(m: &M) -> Vec<u8> {
    txdecode::gogo_repack(&Any::pack(m)).value
}

fn ver(v: Ver) -> conn::Version {
    conn::Version {
        identifier: v.0.into(),
        features: v.1.iter().map(|f| (*f).to_owned()).collect(),
    }
}

fn cp_conn(connection_id: &str) -> conn::Counterparty {
    conn::Counterparty {
        client_id: "07-tendermint-0".into(),
        connection_id: connection_id.into(),
        prefix: Some(MerklePrefix {
            key_prefix: b"ibc".to_vec(),
        }),
    }
}

const fn proof_height() -> Option<cl::Height> {
    Some(cl::Height {
        revision_number: 1,
        revision_height: 5,
    })
}

fn transfer_channel(state: ch::State, ordered: bool, cp_chan: &str, hop: String) -> ch::Channel {
    ch::Channel {
        state: state as i32,
        ordering: if ordered {
            ch::Order::Ordered
        } else {
            ch::Order::Unordered
        } as i32,
        counterparty: Some(ch::Counterparty {
            port_id: "transfer".into(),
            channel_id: cp_chan.into(),
        }),
        connection_hops: vec![hop],
        version: if state == ch::State::Init {
            "ics20-1".into()
        } else {
            String::new()
        },
        upgrade_sequence: 0,
    }
}

impl Clients {
    fn id(&self, name: &str) -> Result<String, String> {
        self.ids
            .get(name)
            .cloned()
            .ok_or_else(|| format!("{name} not created"))
    }
    fn get(&self, name: &str) -> Result<(&Client, String), String> {
        let c = self
            .by_name
            .get(name)
            .ok_or_else(|| format!("client {name} not created"))?;
        let id =
            c.id.clone()
                .ok_or_else(|| format!("client {name} has no id"))?;
        Ok((c, id))
    }

    /// The messages of `case` in a block at `env.now`: `Ok(None)` while it
    /// waits, `Err` when a client it needs was not created.
    #[expect(
        clippy::too_many_lines,
        reason = "one match arm per catalogue op builds its messages"
    )]
    pub fn build(&mut self, case: &Case, env: &Env<'_>) -> Result<Option<Vec<Any>>, String> {
        let signer = env.signer.to_owned();
        let msg = match case.op {
            Op::Create(name, chain) => {
                let base = env.now - chain.age;
                self.by_name.insert(
                    name,
                    Client {
                        chain,
                        id: None,
                        created_at: env.now,
                        base,
                        times: BTreeMap::from([(CREATED, base)]),
                        crafted: CREATED,
                    },
                );
                Any::pack(&cl::MsgCreateClient {
                    client_state: Some(tm_any(&chain.client_state(CREATED))),
                    consensus_state: Some(Any::pack(&chain.consensus_state(CREATED, base))),
                    signer,
                })
            }
            Op::Update {
                client,
                h,
                trusted,
                time,
                edit,
            } => {
                let (c, id) = self.get(client)?;
                if env.now < c.created_at + case.wait {
                    return Ok(None);
                }
                let secs = match time {
                    Time::At(s) => c.base + s,
                    Time::Fresh => env.now - 5,
                };
                let header = update_header(&c.chain, h, trusted, secs, edit);
                if let Some(c) = self.by_name.get_mut(client) {
                    c.times.insert(h, secs);
                }
                Any::pack(&cl::MsgUpdateClient {
                    client_id: id,
                    client_message: Some(Any::pack(&header)),
                    signer,
                })
            }
            Op::SoloHeader(client) => {
                let (_, id) = self.get(client)?;
                let h = solo::Header {
                    timestamp: 5,
                    signature: vec![1; 64],
                    new_public_key: Some(sm_key()),
                    new_diversifier: "fuzz".into(),
                };
                Any::pack(&cl::MsgUpdateClient {
                    client_id: id,
                    client_message: Some(Any::pack(&h)),
                    signer,
                })
            }
            Op::Misbehaviour(client, kind, submit) => {
                let (c, id) = self.get(client)?;
                if env.now < c.created_at + case.wait {
                    return Ok(None);
                }
                let m = Any::pack(&misbehaviour(&c.chain, &id, c.base, kind));
                if submit {
                    Any::pack(&cl::MsgSubmitMisbehaviour {
                        client_id: id,
                        misbehaviour: Some(m),
                        signer,
                    })
                } else {
                    Any::pack(&cl::MsgUpdateClient {
                        client_id: id,
                        client_message: Some(m),
                        signer,
                    })
                }
            }
            Op::BadCreate(kind) => {
                let chain = CP;
                let base = env.now - chain.age;
                let mut cs = chain.client_state(CREATED);
                let mut consensus = Any::pack(&chain.consensus_state(CREATED, base));
                let mut state = None;
                match kind {
                    BadCreate::TrustQuarter => {
                        cs.trust_level = Some(tmlc::Fraction {
                            numerator: 1,
                            denominator: 4,
                        });
                    }
                    BadCreate::TrustTwo => {
                        cs.trust_level = Some(tmlc::Fraction {
                            numerator: 2,
                            denominator: 1,
                        });
                    }
                    BadCreate::LatestZero => cs.latest_height = Some(chain.height(0)),
                    BadCreate::TmWithSmConsensus => {
                        consensus = Any::pack(&sm_consensus(5));
                    }
                    BadCreate::LocalhostZero | BadCreate::LocalhostFive => {
                        let h = if kind == BadCreate::LocalhostZero {
                            0
                        } else {
                            5
                        };
                        state = Some(Any::pack(
                            &celestia_proto::ibc::lightclients::localhost::v2::ClientState {
                                latest_height: Some(cl::Height {
                                    revision_number: 0,
                                    revision_height: h,
                                }),
                            },
                        ));
                    }
                }
                Any::pack(&cl::MsgCreateClient {
                    client_state: Some(state.unwrap_or_else(|| tm_any(&cs))),
                    consensus_state: Some(consensus),
                    signer,
                })
            }
            Op::Upgrade(client, kind) => {
                let (c, id) = self.get(client)?;
                let next = Chain {
                    chain_id: "cp-2",
                    revision: 2,
                    ..c.chain
                };
                let (cs, cons) = match kind {
                    Up::Plain | Up::EmptyProofClient | Up::EmptyProofConsensus => (
                        tm_any(&next.client_state(5)),
                        Any::pack(&next.consensus_state(5, env.now - 10)),
                    ),
                    Up::NotHigher => (
                        tm_any(&c.chain.client_state(5)),
                        Any::pack(&c.chain.consensus_state(5, env.now - 10)),
                    ),
                    Up::TypesDiffer => (tm_any(&next.client_state(5)), Any::pack(&sm_consensus(5))),
                    Up::ToSolomachine => (
                        Any::pack(&solo::ClientState {
                            sequence: 100,
                            is_frozen: false,
                            consensus_state: Some(sm_consensus(5)),
                        }),
                        Any::pack(&sm_consensus(5)),
                    ),
                };
                Any::pack(&cl::MsgUpgradeClient {
                    client_id: id,
                    client_state: Some(cs),
                    consensus_state: Some(cons),
                    proof_upgrade_client: if kind == Up::EmptyProofClient {
                        Vec::new()
                    } else {
                        vec![1]
                    },
                    proof_upgrade_consensus_state: if kind == Up::EmptyProofConsensus {
                        Vec::new()
                    } else {
                        vec![1]
                    },
                    signer,
                })
            }
            Op::Params(clients) => Any::pack(&cl::MsgUpdateParams {
                signer,
                params: Some(cl::Params {
                    allowed_clients: clients.iter().map(|c| (*c).to_owned()).collect(),
                }),
            }),
            Op::SoftwareUpgrade(kind) => {
                let tm = tm_any(&CP.client_state(CREATED));
                let mut plan = celestia_proto::cosmos::upgrade::v1beta1::Plan {
                    name: "fuzz".into(),
                    height: 1_000_000,
                    ..Default::default()
                };
                let mut upgraded = tm.clone();
                match kind {
                    PlanKind::NonTendermint => upgraded = Any::pack(&sm_create(SmCreate::Single)),
                    PlanKind::Time => plan.time = Some(ts(1)),
                    PlanKind::ZeroTime => plan.time = Some(ts(light::GO_ZERO_TIME_SECONDS)),
                    PlanKind::UpgradedClientState => plan.upgraded_client_state = Some(tm),
                    PlanKind::NoName => plan.name = String::new(),
                    PlanKind::HeightZero => plan.height = 0,
                }
                Any::pack(&cl::MsgIbcSoftwareUpgrade {
                    plan: Some(plan),
                    upgraded_client_state: Some(upgraded),
                    signer,
                })
            }
            Op::Recover(subject, substitute) => Any::pack(&cl::MsgRecoverClient {
                subject_client_id: subject.into(),
                substitute_client_id: substitute.into(),
                signer,
            }),
            Op::SmCreate(_, kind) => {
                let cs = sm_create(kind);
                let mut cons = cs.consensus_state.clone().unwrap_or_default();
                if kind == SmCreate::ConsensusMismatch {
                    cons.timestamp += 1;
                }
                Any::pack(&cl::MsgCreateClient {
                    client_state: Some(Any::pack(&cs)),
                    consensus_state: Some(Any::pack(&cons)),
                    signer,
                })
            }
            Op::SmUpdate(name, kind) => Any::pack(&cl::MsgUpdateClient {
                client_id: self.id(name)?,
                client_message: Some(Any::pack(&sm_header(kind))),
                signer,
            }),
            Op::SmMisbehaviour(name, kind) => Any::pack(&cl::MsgUpdateClient {
                client_id: self.id(name)?,
                client_message: Some(Any::pack(&sm_misbehaviour(kind))),
                signer,
            }),
            Op::ConnInit {
                name,
                client,
                version,
            } => {
                if !name.is_empty() {
                    self.conns.insert(name, client);
                }
                Any::pack(&conn::MsgConnectionOpenInit {
                    client_id: if client == "09-localhost" {
                        client.to_owned()
                    } else if let Ok(id) = self.id(client) {
                        id
                    } else {
                        self.get(client)?.1
                    },
                    counterparty: Some(cp_conn("")),
                    version: version.map(ver),
                    delay_period: 0,
                    signer,
                })
            }
            Op::ConnTry(client, versions) => Any::pack(&conn::MsgConnectionOpenTry {
                client_id: self.get(client)?.1,
                previous_connection_id: String::new(),
                client_state: None,
                counterparty: Some(cp_conn("connection-0")),
                delay_period: 0,
                counterparty_versions: versions.iter().copied().map(ver).collect(),
                proof_height: proof_height(),
                proof_init: vec![1],
                proof_client: Vec::new(),
                proof_consensus: Vec::new(),
                consensus_height: None,
                signer,
                host_consensus_state_proof: Vec::new(),
            }),
            Op::ConnAck { conn, id, version } => Any::pack(&conn::MsgConnectionOpenAck {
                connection_id: {
                    let own = self.id(conn)?;
                    id.map_or(own, str::to_owned)
                },
                counterparty_connection_id: "connection-0".into(),
                version: Some(ver(version)),
                client_state: None,
                proof_height: proof_height(),
                proof_try: vec![1],
                proof_client: vec![1],
                proof_consensus: vec![1],
                consensus_height: proof_height(),
                signer,
                host_consensus_state_proof: Vec::new(),
            }),
            Op::ConnAckSmProof(conn, empty) => Any::pack(&conn::MsgConnectionOpenAck {
                connection_id: self.id(conn)?,
                counterparty_connection_id: "connection-0".into(),
                version: Some(ver(DEFAULT_VERSION)),
                client_state: None,
                proof_height: Some(cl::Height {
                    revision_number: 0,
                    revision_height: 1,
                }),
                proof_try: solo::TimestampedSignatureData {
                    signature_data: if empty {
                        Vec::new()
                    } else {
                        single_sig(vec![1; 64])
                    },
                    timestamp: 6,
                }
                .encode_to_vec(),
                proof_client: Vec::new(),
                proof_consensus: Vec::new(),
                consensus_height: None,
                signer,
                host_consensus_state_proof: Vec::new(),
            }),
            Op::IcaTry(_) | Op::Flow(_) => return Err("built by the driver".into()),
            Op::ChanInit { conn, ordered } => Any::pack(&ch::MsgChannelOpenInit {
                port_id: "transfer".into(),
                channel: Some(transfer_channel(
                    ch::State::Init,
                    ordered,
                    "",
                    self.id(conn)?,
                )),
                signer,
            }),
            Op::ChanTry(conn) => Any::pack(&ch::MsgChannelOpenTry {
                port_id: "transfer".into(),
                previous_channel_id: String::new(),
                channel: Some(transfer_channel(
                    ch::State::Tryopen,
                    false,
                    "channel-0",
                    self.id(conn)?,
                )),
                counterparty_version: "ics20-1".into(),
                proof_init: vec![1],
                proof_height: proof_height(),
                signer,
            }),
            Op::CraftTry(client, depth) => {
                let (c, id) = self.get(client)?;
                let spec = c.chain.spec;
                let expected = conn::ConnectionEnd {
                    client_id: "07-tendermint-0".into(),
                    versions: vec![ver(DEFAULT_VERSION)],
                    state: conn::State::Init as i32,
                    counterparty: Some(conn::Counterparty {
                        client_id: id.clone(),
                        connection_id: String::new(),
                        prefix: Some(MerklePrefix {
                            key_prefix: b"ibc".to_vec(),
                        }),
                    }),
                    delay_period: 0,
                };
                let (proof, app) = ibcspec::membership(
                    spec,
                    &format!("connections/{CRAFT_CP_CONN}"),
                    &gogo(&expected),
                    depth,
                );
                let (update, h) = self.crafted_update(client, env, app)?;
                return Ok(Some(vec![
                    update,
                    Any::pack(&conn::MsgConnectionOpenTry {
                        client_id: id,
                        previous_connection_id: String::new(),
                        client_state: None,
                        counterparty: Some(cp_conn(CRAFT_CP_CONN)),
                        delay_period: 0,
                        counterparty_versions: vec![ver(DEFAULT_VERSION)],
                        proof_height: Some(h),
                        proof_init: proof,
                        proof_client: Vec::new(),
                        proof_consensus: Vec::new(),
                        consensus_height: None,
                        signer,
                        host_consensus_state_proof: Vec::new(),
                    }),
                ]));
            }
            Op::CraftConnAck(name) => {
                let conn_id = self.id(name)?;
                let client = *self
                    .conns
                    .get(name)
                    .ok_or_else(|| format!("connection {name} has no client"))?;
                let (c, client_id) = self.get(client)?;
                let spec = c.chain.spec;
                let expected = conn::ConnectionEnd {
                    client_id: "07-tendermint-0".into(),
                    versions: vec![ver(DEFAULT_VERSION)],
                    state: conn::State::Tryopen as i32,
                    counterparty: Some(conn::Counterparty {
                        client_id,
                        connection_id: conn_id.clone(),
                        prefix: Some(MerklePrefix {
                            key_prefix: b"ibc".to_vec(),
                        }),
                    }),
                    delay_period: 0,
                };
                let (proof, app) = ibcspec::membership(
                    spec,
                    &format!("connections/{CRAFT_CP_CONN}"),
                    &gogo(&expected),
                    0,
                );
                let (update, h) = self.crafted_update(client, env, app)?;
                return Ok(Some(vec![
                    update,
                    Any::pack(&conn::MsgConnectionOpenAck {
                        connection_id: conn_id,
                        counterparty_connection_id: CRAFT_CP_CONN.into(),
                        version: Some(ver(DEFAULT_VERSION)),
                        client_state: None,
                        proof_height: Some(h),
                        proof_try: proof,
                        proof_client: Vec::new(),
                        proof_consensus: Vec::new(),
                        consensus_height: None,
                        signer,
                        host_consensus_state_proof: Vec::new(),
                    }),
                ]));
            }
            Op::CraftChanInit(_, conn) => Any::pack(&ch::MsgChannelOpenInit {
                port_id: "transfer".into(),
                channel: Some(transfer_channel(ch::State::Init, false, "", self.id(conn)?)),
                signer,
            }),
            Op::CraftChanAck(name) => {
                let (chan_id, conn) = self
                    .chans
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("channel {name} not opened"))?;
                let client = *self
                    .conns
                    .get(conn)
                    .ok_or_else(|| format!("connection {conn} has no client"))?;
                let spec = self.get(client)?.0.chain.spec;
                let expected = ch::Channel {
                    state: ch::State::Tryopen as i32,
                    ordering: ch::Order::Unordered as i32,
                    counterparty: Some(ch::Counterparty {
                        port_id: "transfer".into(),
                        channel_id: chan_id.clone(),
                    }),
                    connection_hops: vec![CRAFT_CP_CONN.into()],
                    version: "ics20-1".into(),
                    upgrade_sequence: 0,
                };
                let (proof, app) = ibcspec::membership(
                    spec,
                    &format!("channelEnds/ports/transfer/channels/{CRAFT_CP_CHAN}"),
                    &gogo(&expected),
                    0,
                );
                let (update, h) = self.crafted_update(client, env, app)?;
                return Ok(Some(vec![
                    update,
                    Any::pack(&ch::MsgChannelOpenAck {
                        port_id: "transfer".into(),
                        channel_id: chan_id,
                        counterparty_channel_id: CRAFT_CP_CHAN.into(),
                        counterparty_version: "ics20-1".into(),
                        proof_try: proof,
                        proof_height: Some(h),
                        signer,
                    }),
                ]));
            }
            Op::CraftSend(name, n) => {
                let (chan_id, conn) = self
                    .chans
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("channel {name} not opened"))?;
                let client = *self
                    .conns
                    .get(conn)
                    .ok_or_else(|| format!("connection {conn} has no client"))?;
                let c = self.get(client)?.0;
                let timeout = c.chain.height(c.crafted + 1);
                let transfer = Any::pack(
                    &celestia_proto::ibc::applications::transfer::v1::MsgTransfer {
                        source_port: "transfer".into(),
                        source_channel: chan_id,
                        token: Some(celestia_proto::cosmos::base::v1beta1::Coin {
                            denom: "utia".into(),
                            amount: "1".into(),
                        }),
                        sender: signer,
                        receiver: "fuzz-crafted-receiver".into(),
                        timeout_height: Some(timeout),
                        timeout_timestamp: 0,
                        memo: String::new(),
                    },
                );
                return Ok(Some(vec![transfer; n]));
            }
            Op::CraftTimeout(name, i, nx) => {
                let (_, conn) = self
                    .chans
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("channel {name} not opened"))?;
                let packet = self
                    .packets
                    .get(name)
                    .and_then(|p| p.get(i))
                    .cloned()
                    .ok_or_else(|| format!("channel {name} has no packet {i}"))?;
                let client = *self
                    .conns
                    .get(conn)
                    .ok_or_else(|| format!("connection {conn} has no client"))?;
                let spec = self.get(client)?.0.chain.spec;
                let key = format!(
                    "receipts/ports/{}/channels/{}/sequences/{}",
                    packet.destination_port, packet.destination_channel, packet.sequence
                );
                let (proof, app) = ibcspec::non_membership(spec, &key, nx);
                let (update, h) = self.crafted_update(client, env, app)?;
                return Ok(Some(vec![
                    update,
                    Any::pack(&ch::MsgTimeout {
                        next_sequence_recv: packet.sequence,
                        packet: Some(packet),
                        proof_unreceived: proof,
                        proof_height: Some(h),
                        signer,
                    }),
                ]));
            }
            Op::ChanAck(conn, id) => Any::pack(&ch::MsgChannelOpenAck {
                port_id: "transfer".into(),
                channel_id: {
                    self.id(conn)?;
                    id.into()
                },
                counterparty_channel_id: "channel-0".into(),
                counterparty_version: "ics20-1".into(),
                proof_try: vec![1],
                proof_height: proof_height(),
                signer,
            }),
        };
        Ok(Some(vec![msg]))
    }

    /// Records the id a case created (client, connection or channel).
    pub fn created(&mut self, case: &Case, id: &str) {
        match case.op {
            Op::Create(name, _) => {
                if let Some(c) = self.by_name.get_mut(name) {
                    c.id = Some(id.to_owned());
                }
            }
            Op::SmCreate(name, _) | Op::ConnInit { name, .. } if !name.is_empty() => {
                self.ids.insert(name, id.to_owned());
            }
            Op::CraftChanInit(name, conn) => {
                self.chans.insert(name, (id.to_owned(), conn));
            }
            _ => {}
        }
    }

    /// Records the packets a [`Op::CraftSend`] case sent.
    pub fn sent(&mut self, case: &Case, packets: Vec<ch::Packet>) {
        if let Op::CraftSend(name, _) = case.op {
            self.packets.entry(name).or_default().extend(packets);
        }
    }

    /// An update of a dedicated client to its next crafted height, whose
    /// header carries `app` as app hash, and that height.
    fn crafted_update(
        &mut self,
        client: &str,
        env: &Env<'_>,
        app: Vec<u8>,
    ) -> Result<(Any, cl::Height), String> {
        let (_, id) = self.get(client)?;
        let c = self
            .by_name
            .get_mut(client)
            .ok_or_else(|| format!("client {client} not created"))?;
        c.crafted += 1;
        let h = c.crafted;
        let secs = env.now - 5;
        c.times.insert(h, secs);
        let header = update_header_with(&c.chain, h, CREATED, secs, Edit::None, Some(app));
        Ok((
            Any::pack(&cl::MsgUpdateClient {
                client_id: id,
                client_message: Some(Any::pack(&header)),
                signer: env.signer.to_owned(),
            }),
            c.chain.height(h),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x_ibc::lightclients::tendermint as tmc;

    const NOW: i64 = 1_800_000_000;

    fn params(chain: &Chain, now: i64) -> light::Params {
        light::Params {
            trusting_period: i128::from(chain.trusting) * 1_000_000_000,
            now: i128::from(now) * 1_000_000_000,
            max_clock_drift: 600_000_000_000,
            trust_numerator: 1,
            trust_denominator: 3,
        }
    }

    /// `light.Verify` of an update header against the consensus state at
    /// `trusted` (time `trusted_secs`).
    fn verify(
        chain: &Chain,
        h: &tmlc::Header,
        trusted: i64,
        trusted_secs: i64,
    ) -> Result<(), String> {
        tmc::validate_header_basic(h).map_err(|e| e.log)?;
        let tvals = light::ValidatorSet::from_proto(h.trusted_validators.as_ref())?;
        if tvals.hash() != valset_hash(chain.vals) {
            return Err("trusted validators".into());
        }
        let vals = light::ValidatorSet::from_proto(h.validator_set.as_ref())?;
        let t = light::Trusted {
            chain_id: chain.chain_id.into(),
            height: trusted,
            time: i128::from(trusted_secs) * 1_000_000_000,
            next_validators_hash: valset_hash(chain.vals),
        };
        let sh = h.signed_header.clone().unwrap_or_default();
        light::verify(&t, &tvals, &sh, &vals, &params(chain, NOW))
    }

    fn edits() -> Vec<(&'static str, Edit, i64, i64, i64)> {
        catalogue()
            .into_iter()
            .filter_map(|c| match c.op {
                Op::Update {
                    client: "hdr",
                    h,
                    trusted,
                    time: Time::At(s),
                    edit,
                } => Some((c.name, edit, h, trusted, s)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn valid_headers_verify_for_every_validator_set() {
        let base = NOW - 1000;
        for (chain, h, trusted) in [
            (CP, 30, CREATED),
            (CP, 11, CREATED),
            (chain("cp-1", 1, MULTI), 20, CREATED),
            (chain("cp-1", 1, MIXED), 20, CREATED),
            (chain("mock", 0, SINGLE), 20, CREATED),
        ] {
            let hd = update_header(&chain, h, trusted, base + 50, Edit::None);
            verify(&chain, &hd, trusted, base).unwrap_or_else(|e| panic!("{chain:?}: {e}"));
        }
    }

    #[test]
    fn every_failing_header_edit_is_rejected() {
        let base = NOW - 1000;
        let names: Vec<_> = catalogue().iter().map(|c| (c.name, c.expect)).collect();
        for (name, edit, h, trusted, secs) in edits() {
            let expect = names.iter().find(|n| n.0 == name).map(|n| n.1);
            let trusted_secs = if trusted == 30 { base + 100 } else { base };
            let hd = update_header(&CP, h, trusted, base + secs, edit);
            let r = verify(&CP, &hd, trusted, trusted_secs);
            match expect {
                Some(Expect::Fail) if trusted == 30 && h > trusted => {
                    assert!(r.is_err(), "{name} must be rejected");
                }
                Some(Expect::Ok | Expect::Any) => r.unwrap_or_else(|e| panic!("{name}: {e}")),
                _ => {}
            }
        }
    }

    #[test]
    fn batch_cases_fail_on_the_intended_check() {
        let base = NOW - 1000;
        let multi = chain("cp-1", 1, MULTI);
        let cases = [
            (Edit::SignedBy(OTHER), "cant trust new val set"),
            (Edit::BadSig(1), "wrong signature (#1)"),
            (Edit::DoubleVote, "double vote"),
            (Edit::ShortSig(0), "invalid signature"),
            (Edit::NilSigAt(0), "insufficient voting power"),
            (Edit::DropLastSig, "wrong set size"),
        ];
        for (edit, want) in cases {
            let hd = update_header(&multi, 30, CREATED, base + 60, edit);
            let e = verify(&multi, &hd, CREATED, base).expect_err("rejected");
            assert!(e.contains(want), "{edit:?}: {e}");
        }
        let mixed = chain("cp-1", 1, MIXED);
        let hd = update_header(&mixed, 30, CREATED, base + 60, Edit::ShortSig(0));
        let e = verify(&mixed, &hd, CREATED, base).expect_err("rejected");
        assert!(e.contains("wrong signature (#0)"), "{e}");
        // The ed25519 validator leads, so the batch check meets its short
        // signature (not the secp256k1 key) first.
        let heavy = chain("cp-1", 1, MIXED_HEAVY);
        assert!(matches!(
            validator(&MIXED_HEAVY[0]).pub_key.and_then(|k| k.sum),
            Some(public_key::Sum::Ed25519(_))
        ));
        let hd = update_header(&heavy, 11, CREATED, base + 60, Edit::ShortSig(0));
        let e = verify(&heavy, &hd, CREATED, base).expect_err("rejected");
        assert!(e.contains("wrong signature (#0)"), "{e}");
        assert!(
            catalogue()
                .iter()
                .any(|c| c.name == "mixed_heavy_short_sig" && c.expect == Expect::Fail)
        );
    }

    #[test]
    fn misbehaviour_kinds_pass_or_fail_basic_validation_as_intended() {
        let base = NOW - 1000;
        for kind in [
            Mb::Conflict,
            Mb::BftTime,
            Mb::Identical,
            Mb::EmptyPartSetHash,
        ] {
            let m = misbehaviour(&CP, "07-tendermint-5", base, kind);
            tmc::validate_misbehaviour_basic(&m).unwrap_or_else(|e| panic!("{kind:?}: {}", e.log));
        }
        for kind in [
            Mb::NoHeader1,
            Mb::NoHeader2,
            Mb::TrustedZero1,
            Mb::TrustedZero2,
            Mb::NoTrustedVals1,
            Mb::NoTrustedVals2,
            Mb::NoSignedHeader,
            Mb::NoInnerHeader,
            Mb::ChainMismatch,
            Mb::Header1Lower,
            Mb::BadCommit,
            Mb::BadClientId,
        ] {
            let m = misbehaviour(&CP, "07-tendermint-5", base, kind);
            assert!(tmc::validate_misbehaviour_basic(&m).is_err(), "{kind:?}");
        }
        // ibc-go names both heights (misbehaviour.go `%s < %s`).
        let m = misbehaviour(&CP, "07-tendermint-5", base, Mb::Header1Lower);
        let e = tmc::validate_misbehaviour_basic(&m).expect_err("lower");
        assert!(
            e.log
                .starts_with("Header1 height is less than Header2 height (1-20 < 1-30)"),
            "{}",
            e.log
        );
        for chain_id in ["mock", "mock-0", "a--1", "a\nb-1"] {
            let c = chain(chain_id, 0, SINGLE);
            let m = misbehaviour(&c, "07-tendermint-5", base, Mb::Conflict);
            tmc::validate_misbehaviour_basic(&m)
                .unwrap_or_else(|e| panic!("{chain_id:?}: {}", e.log));
        }
    }

    #[test]
    fn solo_machine_cases_fail_or_pass_where_intended() {
        use x_ibc::lightclients::solomachine as smc;
        let verify = |cs: &solo::ClientState, k| {
            let h = smc::Header {
                header: sm_header(k),
                new_pk_raw: None,
            };
            smc::verify_client_message(cs, &smc::ClientMessage::Header(Box::new(h)))
                .map_err(|e| e.log)
        };
        let single = sm_create(SmCreate::Single);
        let multi = sm_create(SmCreate::Multi);
        verify(&single, SmHeader::Valid).unwrap_or_else(|e| panic!("valid header: {e}"));
        verify(&multi, SmHeader::MultiValid).unwrap_or_else(|e| panic!("multisig header: {e}"));
        let m = sm_misbehaviour(SmMb::OtherPath);
        smc::validate_misbehaviour(&m).unwrap_or_else(|e| panic!("other path: {}", e.log));
        assert!(smc::validate_header(&sm_header(SmHeader::EmptySignature)).is_err());
        for (cs, k, want) in [
            (&single, SmHeader::MultiSig, "SingleSignatureData"),
            (&multi, SmHeader::SingleSig, "MultiSignatureData"),
        ] {
            smc::validate_header(&sm_header(k)).unwrap_or_else(|e| panic!("{k:?}: {}", e.log));
            let e = verify(cs, k).expect_err("wrong signature data type");
            assert!(e.contains(want), "{k:?}: {e}");
        }
        for k in [
            SmMb::SequenceZero,
            SmMb::SameData,
            SmMb::EqualSignatures,
            SmMb::EmptySignature,
            SmMb::EmptyData,
            SmMb::EmptyPath,
            SmMb::TimestampZero,
        ] {
            assert!(
                smc::validate_misbehaviour(&sm_misbehaviour(k)).is_err(),
                "{k:?}"
            );
        }
        let m = sm_misbehaviour(SmMb::OtherData);
        smc::validate_misbehaviour(&m).unwrap_or_else(|e| panic!("other data: {}", e.log));
        let msg = smc::ClientMessage::Misbehaviour(Box::new(m));
        assert!(smc::verify_client_message(&single, &msg).is_err());
        for k in [
            SmCreate::Single,
            SmCreate::Multi,
            SmCreate::EmptyDiversifier,
        ] {
            let cs = sm_create(k);
            assert_ne!(cs.sequence, 0);
            let cons = cs.consensus_state.unwrap_or_default();
            smc::validate_consensus_state(&cons).unwrap_or_else(|e| panic!("{k:?}: {}", e.log));
        }
        for k in [
            SmCreate::TimestampZero,
            SmCreate::SpaceDiversifier,
            SmCreate::NoKey,
            SmCreate::EmptyKey,
        ] {
            let cons = sm_create(k).consensus_state.unwrap_or_default();
            assert!(smc::validate_consensus_state(&cons).is_err(), "{k:?}");
        }
        assert_eq!(sm_create(SmCreate::SequenceZero).sequence, 0);
    }

    #[test]
    fn authority_and_proof_cases_fail_basic_validation() {
        let mut clients = Clients::default();
        let env = Env {
            now: NOW,
            signer: "celestia1relayer",
        };
        let vb = |clients: &mut Clients, op| {
            let c = case("x", op, Expect::Fail);
            let env = Env {
                signer: "celestia1f4znva43r73c9806e0qkgcgzpdl2p8lzsu76kn",
                ..env
            };
            let msgs = clients.build(&c, &env).ok().flatten().unwrap_or_default();
            x_ibc::msgs::validate_basic(&msgs[0]).map(|r| r.map_err(|e| e.log))
        };
        clients
            .build(&case("c", Op::Create("hdr", CP), Expect::Ok), &env)
            .ok();
        clients.created(
            &case("c", Op::Create("hdr", CP), Expect::Ok),
            "07-tendermint-0",
        );
        for (op, want) in [
            (
                Op::SoftwareUpgrade(PlanKind::NonTendermint),
                "must be a Tendermint client",
            ),
            (Op::SoftwareUpgrade(PlanKind::Time), "time-based upgrades"),
            (
                Op::SoftwareUpgrade(PlanKind::UpgradedClientState),
                "moved to the IBC module",
            ),
            (
                Op::SoftwareUpgrade(PlanKind::NoName),
                "name cannot be empty",
            ),
            (
                Op::SoftwareUpgrade(PlanKind::HeightZero),
                "height must be greater than 0",
            ),
            (
                Op::Recover("07-tendermint-0", "07-tendermint-0"),
                "must be different",
            ),
            (Op::Upgrade("hdr", Up::EmptyProofClient), "proof"),
            (Op::Upgrade("hdr", Up::EmptyProofConsensus), "proof"),
            (
                Op::ConnInit {
                    name: "",
                    client: "09-localhost",
                    version: None,
                },
                "localhost connection handshakes are disallowed",
            ),
        ] {
            let r = vb(&mut clients, op);
            let e = r.and_then(Result::err).unwrap_or_default();
            assert!(e.contains(want), "{op:?}: {e}");
        }
        let r = vb(&mut clients, Op::SoftwareUpgrade(PlanKind::ZeroTime));
        assert_eq!(r, Some(Ok(())));
    }

    #[test]
    fn catalogue_names_are_unique_and_clients_are_created_first() {
        let cases = catalogue();
        let names: std::collections::BTreeSet<_> = cases.iter().map(|c| c.name).collect();
        assert_eq!(names.len(), cases.len());
        let mut clients = Clients::default();
        let env = Env {
            now: NOW,
            signer: "celestia1relayer",
        };
        for (i, c) in cases.iter().enumerate() {
            let now = NOW + 100 * i64::try_from(i).unwrap_or(0);
            if let Op::IcaTry(_) | Op::Flow(_) = c.op {
                continue;
            }
            let built = clients.build(c, &Env { now, ..env });
            assert!(built.is_ok(), "{}: {built:?}", c.name);
            assert!(built.unwrap_or_default().is_some(), "{} is sent", c.name);
            let id = match c.op {
                Op::ConnInit { .. } => format!("connection-{i}"),
                Op::SmCreate(..) => format!("06-solomachine-{i}"),
                Op::CraftChanInit(..) => format!("channel-{i}"),
                _ => format!("07-tendermint-{i}"),
            };
            clients.created(c, &id);
            if let Op::CraftSend(_, n) = c.op {
                let packets = (1..=n)
                    .map(|seq| ch::Packet {
                        sequence: u64::try_from(seq).unwrap_or(0),
                        source_port: "transfer".into(),
                        source_channel: "channel-1".into(),
                        destination_port: "transfer".into(),
                        destination_channel: CRAFT_CP_CHAN.into(),
                        ..ch::Packet::default()
                    })
                    .collect();
                clients.sent(c, packets);
            }
        }
    }
}
