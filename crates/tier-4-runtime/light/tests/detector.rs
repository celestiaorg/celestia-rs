//! The light client's cross-check of a new header with its witnesses. A
//! state-syncing node trusts a header only after a witness has the same
//! one, so the tests cover witnesses that lag, fail, lie or disagree, and
//! a primary that fails.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ctypes::{Evidence, LightBlock, Time};
use light::{Client, DbStore, Error, Options, Provider, ProviderError, TrustOptions};

mod common;
use common::{T0, light_block_on, light_block_with};

const CHAIN: &str = "detector-chain";
const WEEK_NS: i64 = 7 * 24 * 3600 * 1_000_000_000;
const LATEST: i64 = 8;
const TARGET: i64 = 6;

fn now() -> Time {
    Time::from_unix(T0 + 1000, 0)
}

fn block(height: i64) -> LightBlock {
    light_block_on(CHAIN, height, T0 + height * 10, 0)
}

fn honest_blocks(up_to: i64) -> BTreeMap<i64, LightBlock> {
    (1..=up_to).map(|h| (h, block(h))).collect()
}

type Answer = Result<LightBlock, ProviderError>;

/// A provider that serves `blocks`. `special(height, call)` can replace
/// the answer to call number `call` (from 0); height 0 asks for the
/// latest block.
struct Scripted {
    blocks: Mutex<BTreeMap<i64, LightBlock>>,
    special: Box<dyn Fn(i64, usize) -> Option<Answer> + Send + Sync>,
    calls: Mutex<Vec<i64>>,
    evidence: Mutex<Vec<Evidence>>,
}

impl std::fmt::Debug for Scripted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Scripted")
    }
}

impl Scripted {
    fn new(
        blocks: BTreeMap<i64, LightBlock>,
        special: impl Fn(i64, usize) -> Option<Answer> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            blocks: Mutex::new(blocks),
            special: Box::new(special),
            calls: Mutex::new(Vec::new()),
            evidence: Mutex::new(Vec::new()),
        })
    }

    fn honest(up_to: i64) -> Arc<Self> {
        Self::new(honest_blocks(up_to), |_, _| None)
    }

    fn add(&self, lb: LightBlock) {
        let height = lb.header().unwrap().height;
        self.blocks.lock().unwrap().insert(height, lb);
    }

    fn calls(&self) -> Vec<i64> {
        self.calls.lock().unwrap().clone()
    }

    fn evidence(&self) -> Vec<Evidence> {
        self.evidence.lock().unwrap().clone()
    }
}

impl Provider for Scripted {
    fn chain_id(&self) -> String {
        CHAIN.into()
    }

    fn light_block(&self, height: i64) -> Answer {
        let call = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(height);
            calls.len() - 1
        };
        if let Some(answer) = (self.special)(height, call) {
            return answer;
        }
        let blocks = self.blocks.lock().unwrap();
        let latest = blocks.keys().next_back().copied().unwrap_or(0);
        if height > latest {
            return Err(ProviderError::HeightTooHigh);
        }
        let height = if height == 0 { latest } else { height };
        blocks
            .get(&height)
            .cloned()
            .ok_or(ProviderError::LightBlockNotFound)
    }

    fn report_evidence(&self, ev: &Evidence) -> Result<(), ProviderError> {
        self.evidence.lock().unwrap().push(ev.clone());
        Ok(())
    }
}

/// Records each sleep that the detector asks for, and runs `on_sleep`.
fn sleeper(
    on_sleep: impl Fn() + Send + Sync + 'static,
) -> (Arc<Mutex<Vec<Duration>>>, light::client::SleepFn) {
    let slept = Arc::new(Mutex::new(Vec::new()));
    let record = slept.clone();
    let sleep: light::client::SleepFn = Arc::new(move |d| {
        record.lock().unwrap().push(d);
        on_sleep();
    });
    (slept, sleep)
}

fn client_with(
    primary: &Arc<Scripted>,
    witnesses: &[&Arc<Scripted>],
    sleep: light::client::SleepFn,
) -> Client {
    let root = block(1);
    Client::new(
        CHAIN,
        &TrustOptions {
            period: WEEK_NS,
            height: 1,
            hash: root.header().unwrap().hash().unwrap(),
        },
        primary.clone(),
        witnesses
            .iter()
            .map(|w| Arc::clone(*w) as Arc<dyn Provider>)
            .collect(),
        Box::new(DbStore::in_memory()),
        Options {
            sleep,
            ..Options::default()
        },
    )
    .unwrap()
}

fn client(primary: &Arc<Scripted>, witnesses: &[&Arc<Scripted>]) -> Client {
    client_with(primary, witnesses, sleeper(|| {}).1)
}

fn hash_of(lb: &LightBlock) -> Vec<u8> {
    lb.header().unwrap().hash().unwrap()
}

#[test]
fn header_is_trusted_when_a_witness_has_the_same_one() {
    let primary = Scripted::honest(LATEST);
    let witness = Scripted::honest(LATEST);
    let mut c = client(&primary, &[&witness]);
    let got = c.verify_light_block_at_height(TARGET, now()).unwrap();
    assert_eq!(hash_of(&got), hash_of(&block(TARGET)));
    assert_eq!(c.last_trusted_height().unwrap(), TARGET);
    assert!(witness.calls().contains(&TARGET));
    assert!(witness.evidence().is_empty());
    assert!(primary.evidence().is_empty());
}

#[test]
fn witness_that_lags_gets_one_wait_and_then_no_header_is_trusted() {
    // The witness has blocks up to height 4 only. The detector waits
    // 2 * clock drift + block lag (30 s by default) for it, once.
    let primary = Scripted::honest(LATEST);
    let witness = Scripted::honest(4);
    let (slept, sleep) = sleeper(|| {});
    let mut c = client_with(&primary, &[&witness], sleep);
    let err = c.verify_light_block_at_height(TARGET, now()).unwrap_err();
    assert!(
        matches!(err, Error::FailedHeaderCrossReferencing),
        "{err:?}"
    );
    assert_eq!(*slept.lock().unwrap(), vec![Duration::from_secs(30)]);
    // The witness did nothing wrong: it stays.
    assert_eq!(c.witnesses().len(), 1);
    // The header was not saved as trusted.
    assert_eq!(c.last_trusted_height().unwrap(), 1);
    assert!(witness.evidence().is_empty());
}

#[test]
fn witness_that_catches_up_during_the_wait_confirms_the_header() {
    let primary = Scripted::honest(LATEST);
    let witness = Scripted::honest(4);
    let late = witness.clone();
    let (slept, sleep) = sleeper(move || {
        for h in 5..=LATEST {
            late.add(block(h));
        }
    });
    let mut c = client_with(&primary, &[&witness], sleep);
    let got = c.verify_light_block_at_height(TARGET, now()).unwrap();
    assert_eq!(hash_of(&got), hash_of(&block(TARGET)));
    assert_eq!(slept.lock().unwrap().len(), 1);
    assert_eq!(c.last_trusted_height().unwrap(), TARGET);
}

#[test]
fn header_from_the_future_of_the_witness_chain_is_an_attack() {
    // Forward lunatic attack: the primary serves a signed header at a
    // height that the chain did not reach, with a time before the time
    // of a block that the witness has at a lower height.
    let forged_height = LATEST + 4;
    let forged = light_block_on(CHAIN, forged_height, T0 + LATEST * 10 + 3, 9);
    let primary = Scripted::honest(LATEST);
    primary.add(forged.clone());

    // Case 1: the witness already has a later block at a lower height.
    let witness = Scripted::honest(LATEST);
    witness.add(light_block_on(CHAIN, LATEST + 1, T0 + LATEST * 10 + 5, 0));
    let (slept, sleep) = sleeper(|| {});
    let mut c = client_with(&primary, &[&witness], sleep);
    let err = c
        .verify_light_block_at_height(forged_height, now())
        .unwrap_err();
    assert!(matches!(err, Error::LightClientAttack), "{err:?}");
    assert!(slept.lock().unwrap().is_empty());
    assert_eq!(c.last_trusted_height().unwrap(), 1);
    // The witness gets the evidence against the primary: the forged block.
    let evidence = witness.evidence();
    assert_eq!(evidence.len(), 1);
    let Evidence::LightClientAttack(ev) = &evidence[0] else {
        panic!("unexpected evidence {evidence:?}");
    };
    assert_eq!(
        hash_of(ev.conflicting_block.as_ref().unwrap()),
        hash_of(&forged)
    );

    // Case 2: the witness gets that block only during the wait.
    let witness = Scripted::honest(LATEST);
    let late = witness.clone();
    let (slept, sleep) = sleeper(move || {
        late.add(light_block_on(CHAIN, LATEST + 1, T0 + LATEST * 10 + 5, 0));
    });
    let mut c = client_with(&primary, &[&witness], sleep);
    let err = c
        .verify_light_block_at_height(forged_height, now())
        .unwrap_err();
    assert!(matches!(err, Error::LightClientAttack), "{err:?}");
    assert_eq!(slept.lock().unwrap().len(), 1);
    assert_eq!(witness.evidence().len(), 1);
    assert_eq!(c.last_trusted_height().unwrap(), 1);
}

#[test]
fn fork_signed_by_the_validators_is_reported_to_both_sides() {
    let primary = Scripted::honest(LATEST);
    let fork = light_block_on(CHAIN, TARGET, T0 + TARGET * 10, 7);
    primary.add(fork.clone());
    let witness = Scripted::honest(LATEST);
    let mut c = client(&primary, &[&witness]);
    let err = c.verify_light_block_at_height(TARGET, now()).unwrap_err();
    assert!(matches!(err, Error::LightClientAttack), "{err:?}");
    assert_eq!(c.last_trusted_height().unwrap(), 1);

    let conflicting = |evidence: &[Evidence]| {
        assert_eq!(evidence.len(), 1, "{evidence:?}");
        let Evidence::LightClientAttack(ev) = &evidence[0] else {
            panic!("unexpected evidence {evidence:?}");
        };
        (
            hash_of(ev.conflicting_block.as_ref().unwrap()),
            ev.common_height,
        )
    };
    // The witness learns of the primary's block and the primary of the
    // witness's block. Both forks start after the trusted height 1.
    assert_eq!(conflicting(&witness.evidence()), (hash_of(&fork), 1));
    assert_eq!(
        conflicting(&primary.evidence()),
        (hash_of(&block(TARGET)), 1)
    );

    // Equivocation: the primary's block differs only in its data hash, so
    // the validators signed two blocks of one height. The evidence then
    // names that height as the common height.
    let primary = Scripted::honest(LATEST);
    let twin = light_block_with(CHAIN, TARGET, T0 + TARGET * 10, |header| {
        header.data_hash = vec![0xdd; 32];
    });
    primary.add(twin.clone());
    let witness = Scripted::honest(LATEST);
    let mut c = client(&primary, &[&witness]);
    let err = c.verify_light_block_at_height(TARGET, now()).unwrap_err();
    assert!(matches!(err, Error::LightClientAttack), "{err:?}");
    assert_eq!(conflicting(&witness.evidence()), (hash_of(&twin), TARGET));
    assert_eq!(
        conflicting(&primary.evidence()),
        (hash_of(&block(TARGET)), TARGET)
    );
}

#[test]
fn witness_that_fails_is_removed_and_one_that_does_not_answer_stays() {
    // An error that is not benign: the witness is removed. The second
    // witness confirms the header.
    let primary = Scripted::honest(LATEST);
    let broken = Scripted::new(honest_blocks(LATEST), |height, _| {
        (height == TARGET).then(|| Err(ProviderError::Other("connection refused".into())))
    });
    let good = Scripted::honest(LATEST);
    let mut c = client(&primary, &[&broken, &good]);
    c.verify_light_block_at_height(TARGET, now()).unwrap();
    assert_eq!(c.witnesses().len(), 1);
    assert_eq!(c.last_trusted_height().unwrap(), TARGET);

    // The only witness fails. The client does not remove its last
    // witness (as in Go): the error is "no witnesses" and nothing is
    // trusted.
    let broken = Scripted::new(honest_blocks(LATEST), |height, _| {
        (height == TARGET).then(|| Err(ProviderError::Other("connection refused".into())))
    });
    let mut c = client(&primary, &[&broken]);
    let err = c.verify_light_block_at_height(TARGET, now()).unwrap_err();
    assert!(matches!(err, Error::NoWitnesses), "{err:?}");
    assert_eq!(c.witnesses().len(), 1);
    assert_eq!(c.last_trusted_height().unwrap(), 1);

    // No response is benign: the witness stays, but nothing is trusted.
    for benign in [ProviderError::NoResponse, ProviderError::LightBlockNotFound] {
        let silent = Scripted::new(honest_blocks(LATEST), move |height, _| {
            (height == TARGET).then(|| Err(benign.clone()))
        });
        let mut c = client(&primary, &[&silent]);
        let err = c.verify_light_block_at_height(TARGET, now()).unwrap_err();
        assert!(
            matches!(err, Error::FailedHeaderCrossReferencing),
            "{err:?}"
        );
        assert_eq!(c.witnesses().len(), 1);
        assert_eq!(c.last_trusted_height().unwrap(), 1);
    }

    // A cancelled request stops the verification with that error.
    let cancelled = Scripted::new(honest_blocks(LATEST), |height, _| {
        (height == TARGET).then_some(Err(ProviderError::DeadlineExceeded))
    });
    let mut c = client(&primary, &[&cancelled]);
    let err = c.verify_light_block_at_height(TARGET, now()).unwrap_err();
    assert!(
        matches!(err, Error::Provider(ProviderError::DeadlineExceeded)),
        "{err:?}"
    );
    assert_eq!(c.witnesses().len(), 1);
}

#[test]
fn witness_that_fails_after_the_wait_does_not_confirm_the_header() {
    // The witness lags, and after the wait it gives an error. It is a bad
    // witness; because it is the last one, the error is "no witnesses".
    let primary = Scripted::honest(LATEST);
    let failing = Arc::new(AtomicBool::new(false));
    let flag = failing.clone();
    let witness = Scripted::new(honest_blocks(4), move |_, _| {
        flag.load(Ordering::SeqCst)
            .then(|| Err(ProviderError::Other("broken pipe".into())))
    });
    let (slept, sleep) = sleeper(move || failing.store(true, Ordering::SeqCst));
    let mut c = client_with(&primary, &[&witness], sleep);
    let err = c.verify_light_block_at_height(TARGET, now()).unwrap_err();
    assert!(matches!(err, Error::NoWitnesses), "{err:?}");
    assert_eq!(slept.lock().unwrap().len(), 1);
    assert_eq!(c.last_trusted_height().unwrap(), 1);
}

#[test]
fn same_header_with_other_proposer_priorities_is_refused() {
    // The witness has the same header, but its validator set has other
    // proposer priorities. A node that starts from such a set proposes
    // out of turn, so the header is not trusted.
    let primary = Scripted::honest(LATEST);
    let mut changed = block(TARGET);
    {
        let vals = changed.validator_set.as_mut().unwrap();
        vals.validators[0].proposer_priority += 7;
        vals.validators[1].proposer_priority -= 7;
    }
    assert_eq!(hash_of(&changed), hash_of(&block(TARGET)));
    let witness = Scripted::honest(LATEST);
    witness.add(changed);
    let mut c = client(&primary, &[&witness]);
    let err = c.verify_light_block_at_height(TARGET, now()).unwrap_err();
    assert!(
        matches!(
            err,
            Error::ProposerPrioritiesDiverge {
                witness_index: 0,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(c.last_trusted_height().unwrap(), 1);
}

#[test]
fn primary_that_fails_is_replaced_by_a_witness() {
    // Not benign: the primary is dropped and the witness becomes primary.
    let bad_primary = Scripted::new(honest_blocks(LATEST), |height, _| {
        (height == TARGET).then(|| Err(ProviderError::Other("connection reset".into())))
    });
    let (w1, w2) = (Scripted::honest(LATEST), Scripted::honest(LATEST));
    let mut c = client(&bad_primary, &[&w1, &w2]);
    let got = c.verify_light_block_at_height(TARGET, now()).unwrap();
    assert_eq!(hash_of(&got), hash_of(&block(TARGET)));
    assert_eq!(c.witnesses().len(), 1);
    assert!(
        bad_primary.calls().iter().filter(|h| **h == TARGET).count() == 1,
        "the dropped primary is not asked again: {:?}",
        bad_primary.calls()
    );

    // Benign: the primary goes to the witnesses and a witness is primary.
    let slow_primary = Scripted::new(honest_blocks(LATEST), |height, call| {
        (height == TARGET && call < 3).then_some(Err(ProviderError::NoResponse))
    });
    let (w1, w2) = (Scripted::honest(LATEST), Scripted::honest(LATEST));
    let mut c = client(&slow_primary, &[&w1, &w2]);
    c.verify_light_block_at_height(TARGET, now()).unwrap();
    assert_eq!(c.witnesses().len(), 2);

    // No witness can replace the primary: the error is the last error
    // of a witness.
    let bad_primary = Scripted::new(honest_blocks(LATEST), |height, _| {
        (height == TARGET).then(|| Err(ProviderError::Other("connection reset".into())))
    });
    let bad_witness = Scripted::new(honest_blocks(LATEST), |height, _| {
        (height == TARGET).then(|| Err(ProviderError::Other("connection reset".into())))
    });
    let mut c = client(&bad_primary, &[&bad_witness]);
    let err = c.verify_light_block_at_height(TARGET, now()).unwrap_err();
    assert!(
        matches!(&err, Error::Provider(ProviderError::Other(e)) if e == "connection reset"),
        "{err:?}"
    );
    assert_eq!(c.last_trusted_height().unwrap(), 1);
}
