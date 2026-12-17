//! `start --stop-at-height` stops every database user before the process
//! exits, so no RocksDB database is still open when C++ static destructors
//! run (issue #787: `pthread lock: Invalid argument` on macOS).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code: a failed unwrap or expect is a test failure"
)]

use std::process::Command;

use celestia_rs::ops::DATABASES_OPEN_AT_EXIT;

#[test]
fn start_stop_at_height_closes_every_database_before_exit() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("local");
    let out = Command::new(env!("CARGO_BIN_EXE_celestia-rs"))
        .args(["start", "--network", "local", "--stop-at-height", "3"])
        .arg("--home")
        .arg(&home)
        .args(["--log-level", "info", "--log-format", "plain"])
        // The check when the command returns logs at debug.
        .env("RUST_LOG", "info,celestia_rs::ops=debug")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "start failed ({}):\n{log}",
        out.status
    );
    assert!(log.contains("node stopped"), "no `node stopped` in:\n{log}");
    assert!(
        !log.contains(DATABASES_OPEN_AT_EXIT),
        "a database was still open at exit:\n{log}"
    );
}
