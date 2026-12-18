//! Loaders for `conformance/fixtures/devnet/<scenario>/` (see
//! `conformance/devnet/README.md`).

pub mod querycorpus;
pub mod replay;

use std::collections::BTreeMap;
use std::path::PathBuf;

use abci_server::record::{Exchange, exchanges, parse};
use anyhow::Context;
use serde::Deserialize;

/// Path of a devnet scenario fixture directory.
#[must_use]
pub fn scenario_dir(scenario: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../conformance/fixtures/devnet")
        .join(scenario)
}

/// The target oracle of the mainnet RPC suite (`policy.json` `oracle`, ADR 0012).
///
/// # Errors
///
/// If `conformance/mainnet-rpc/policy.json` cannot be read or has no oracle.
pub fn target_oracle() -> anyhow::Result<serde_json::Value> {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../conformance/mainnet-rpc/policy.json");
    let policy: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).context("read policy.json")?)
            .context("decode policy.json")?;
    let oracle = policy["oracle"].clone();
    anyhow::ensure!(oracle.is_object(), "policy.json has no target oracle");
    Ok(oracle)
}

/// Fixture label of the target oracle, as `oracle.py` derives it:
/// celestia-app v11.0.0 is `v110`, the prefix of its scenario directories.
///
/// # Errors
///
/// If the target oracle has no `vX.Y.Z` `celestia_app` release.
pub fn target_label() -> anyhow::Result<String> {
    label(
        target_oracle()?["celestia_app"]
            .as_str()
            .context("target celestia_app release")?,
    )
}

fn label(release: &str) -> anyhow::Result<String> {
    let version = release.strip_prefix('v').context("release starts with v")?;
    let mut parts = version.split('.');
    match (parts.next(), parts.next()) {
        (Some(major), Some(minor)) => Ok(format!("v{major}{minor}")),
        _ => anyhow::bail!("release {release} is not vX.Y.Z"),
    }
}

/// Target-oracle scenarios whose Go capture does not exist yet. Each is the
/// suffix of a retained historical scenario (for example `v105-<suffix>`).
/// A test of such a scenario skips with a message; it does not pass as
/// evidence. Remove an entry in the change that adds its capture.
pub const PENDING_TARGET_SCENARIOS: &[&str] = &[
    "authz-feegrant",
    "populated-governance",
    "populated-staking",
];

/// The `<target label>-<suffix>` scenario, or `None` when its capture is
/// listed in [`PENDING_TARGET_SCENARIOS`] and absent. The caller then skips
/// and says so; see [`skip_pending`].
///
/// # Errors
///
/// If the capture is absent but not listed as pending, or present but still
/// listed as pending.
pub fn target_scenario(suffix: &str) -> anyhow::Result<Option<String>> {
    target_scenario_in(&target_label()?, suffix, |name| scenario_dir(name).is_dir())
}

fn target_scenario_in(
    label: &str,
    suffix: &str,
    exists: impl Fn(&str) -> bool,
) -> anyhow::Result<Option<String>> {
    let name = format!("{label}-{suffix}");
    let pending = PENDING_TARGET_SCENARIOS.contains(&suffix);
    match (exists(&name), pending) {
        (true, false) => Ok(Some(name)),
        (true, true) => {
            anyhow::bail!("{name} exists; remove {suffix} from PENDING_TARGET_SCENARIOS")
        }
        (false, true) => Ok(None),
        (false, false) => {
            anyhow::bail!("missing target capture {name}; it is not listed as pending")
        }
    }
}

/// The message a test prints when it skips a pending target capture.
#[must_use]
pub fn skip_pending(suffix: &str) -> String {
    format!("skipped: the target oracle has no {suffix} capture yet (PENDING_TARGET_SCENARIOS)")
}

/// One store in a state dump.
#[derive(Debug, Clone)]
pub struct StoreDump {
    /// Store name (e.g. `acc`).
    pub name: String,
    /// IAVL root hash.
    pub hash: Vec<u8>,
    /// All key/value pairs in key order.
    pub kv: BTreeMap<Vec<u8>, Vec<u8>>,
}

/// A committed multistore at one height.
#[derive(Debug, Clone)]
pub struct StateDump {
    /// Height (= multistore version).
    pub height: i64,
    /// Commit-info hash (app hash).
    pub app_hash: Vec<u8>,
    /// Stores sorted by name.
    pub stores: Vec<StoreDump>,
}

#[derive(Deserialize)]
struct RawStore {
    name: String,
    hash: String,
    #[serde(default)]
    kv: Vec<[String; 2]>,
}

#[derive(Deserialize)]
struct RawDump {
    height: i64,
    app_hash: String,
    stores: Vec<RawStore>,
}

/// Loads `state/<height>.json` of a scenario.
pub fn load_state(scenario: &str, height: i64) -> anyhow::Result<StateDump> {
    let path = scenario_dir(scenario).join(format!("state/{height}.json"));
    let raw: RawDump =
        serde_json::from_slice(&std::fs::read(&path).with_context(|| path.display().to_string())?)?;
    let mut stores = Vec::new();
    for s in raw.stores {
        let mut kv = BTreeMap::new();
        for [k, v] in s.kv {
            kv.insert(hex::decode(k)?, hex::decode(v)?);
        }
        stores.push(StoreDump {
            name: s.name,
            hash: hex::decode(s.hash)?,
            kv,
        });
    }
    Ok(StateDump {
        height: raw.height,
        app_hash: hex::decode(raw.app_hash)?,
        stores,
    })
}

/// Loads and pairs the recorded ABCI exchanges of a scenario.
pub fn load_exchanges(scenario: &str) -> anyhow::Result<Vec<Exchange>> {
    let data = std::fs::read(scenario_dir(scenario).join("abci.rec"))?;
    Ok(exchanges(&parse(&data)?)?)
}

/// Loads the SDK app genesis JSON of a scenario.
pub fn load_genesis(scenario: &str) -> anyhow::Result<serde_json::Value> {
    Ok(serde_json::from_slice(&std::fs::read(
        scenario_dir(scenario).join("genesis.json"),
    )?)?)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]
mod target_tests {
    use super::*;

    #[test]
    fn label_matches_oracle_py() {
        assert_eq!(label("v11.0.0").unwrap(), "v110");
        assert_eq!(label("v10.5.0").unwrap(), "v105");
        assert!(label("11.0.0").is_err());
        let release = target_oracle().unwrap()["celestia_app"].clone();
        assert_eq!(
            target_label().unwrap(),
            label(release.as_str().unwrap()).unwrap()
        );
    }

    #[test]
    fn pending_target_scenario_skips_only_when_absent() {
        assert_eq!(
            target_scenario_in("v110", "populated-staking", |_| false).unwrap(),
            None
        );
        assert_eq!(
            target_scenario_in("v110", "blob", |_| true).unwrap(),
            Some("v110-blob".into())
        );
    }

    #[test]
    fn present_capture_must_leave_the_pending_list() {
        let error = target_scenario_in("v110", "populated-staking", |_| true).unwrap_err();
        assert!(
            error.to_string().contains("remove populated-staking"),
            "{error}"
        );
    }

    #[test]
    fn absent_capture_must_be_listed() {
        let error = target_scenario_in("v110", "blob", |_| false).unwrap_err();
        assert!(
            error.to_string().contains("not listed as pending"),
            "{error}"
        );
    }

    #[test]
    fn every_pending_scenario_has_a_retained_capture() {
        for suffix in PENDING_TARGET_SCENARIOS {
            assert!(
                scenario_dir(&format!("v105-{suffix}")).is_dir(),
                "{suffix} names no retained scenario"
            );
        }
    }
}
