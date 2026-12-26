//! First initialization must never replace an identity or its last-sign state.

use std::fs;
use std::sync::Barrier;

use privval::{FilePv, FilePvKey};

type TestResult = Result<(), Box<dyn std::error::Error>>;

// Both initializers reach key generation before either can publish a file.
#[test]
fn only_one_initializer_can_publish_the_pair() -> TestResult {
    let dir = tempfile::tempdir()?;
    let key = dir.path().join("key.json");
    let state = dir.path().join("state.json");
    let ready = Barrier::new(2);
    let initialize = |seed: u8| {
        FilePv::load_or_generate_with(&key, &state, || {
            ready.wait();
            FilePvKey::from_priv_key(crypto::ed25519::private_key_from_seed(&[seed; 32]))
        })
    };
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| initialize(1));
        let second = initialize(2);
        (first.join(), second)
    });
    let first = first.map_err(|_| "initializer panicked")?;
    assert_ne!(first.is_ok(), second.is_ok());
    let winner = first.or(second)?;
    let loaded = FilePv::load(&key, &state)?;
    assert_eq!(loaded.key, winner.key);
    assert_eq!(loaded.last_sign_state, winner.last_sign_state);
    assert_eq!(fs::read_dir(dir.path())?.count(), 2);
    Ok(())
}

// Losing the private key must not turn an advanced signing guard into an empty one.
#[test]
fn state_without_key_blocks_generation() -> TestResult {
    let dir = tempfile::tempdir()?;
    let key = dir.path().join("key.json");
    let state = dir.path().join("state.json");
    let saved = br#"{"height":"50","round":0,"step":3}"#;
    fs::write(&state, saved)?;
    assert!(FilePv::load_or_generate(&key, &state).is_err());
    assert!(!key.try_exists()?);
    assert_eq!(fs::read(&state)?, saved);
    Ok(())
}

// A broken mount or link must not be interpreted as an empty validator home.
#[cfg(unix)]
#[test]
fn dangling_state_link_blocks_generation() -> TestResult {
    let dir = tempfile::tempdir()?;
    let key = dir.path().join("key.json");
    let state = dir.path().join("state.json");
    std::os::unix::fs::symlink(dir.path().join("absent"), &state)?;
    assert!(FilePv::load_or_generate(&key, &state).is_err());
    assert!(!key.try_exists()?);
    assert!(state.is_symlink());
    Ok(())
}
