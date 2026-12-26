//! First initialization must never replace an identity or its last-sign state.

use std::fs;
use std::path::Path;
use std::sync::Barrier;

use privval::{FilePv, FilePvKey};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type KeySource<'a> = Box<dyn FnOnce() -> privval::Result<FilePvKey> + 'a>;

/// Coverage reports only the best covered copy of a generic function, so
/// every test calls the same one.
fn initialize(key: &Path, state: &Path, source: KeySource<'_>) -> privval::Result<FilePv> {
    FilePv::load_or_generate_with(key, state, source)
}

// Both initializers reach key generation before either can publish a file.
#[test]
fn only_one_initializer_can_publish_the_pair() -> TestResult {
    let dir = tempfile::tempdir()?;
    let key = dir.path().join("key.json");
    let state = dir.path().join("state.json");
    let ready = Barrier::new(2);
    let start = |seed: u8| {
        let source = || {
            ready.wait();
            FilePvKey::from_priv_key(crypto::ed25519::private_key_from_seed(&[seed; 32]))
        };
        initialize(&key, &state, Box::new(source))
    };
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| start(1));
        let second = start(2);
        (first.join(), second)
    });
    let first = first.map_err(|_| "initializer panicked")?;
    assert_ne!(first.is_ok(), second.is_ok());
    let winner = first.or(second)?;
    // A restart loads the pair and never asks for a key.
    let source = || Err(privval::Error("a key was requested".to_owned()));
    let loaded = initialize(&key, &state, Box::new(source))?;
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

// A home that cannot be inspected is an error, not an empty validator home.
#[test]
fn unreadable_home_blocks_generation() -> TestResult {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("file");
    fs::write(&file, b"kept")?;
    // Looking below a regular file fails with `NotADirectory`.
    let key = file.join("key.json");
    let source = || Err(privval::Error("a key was requested".to_owned()));
    let result = initialize(&key, &dir.path().join("state.json"), Box::new(source));
    let error = result.err().ok_or("a validator was created")?.to_string();
    assert!(error.starts_with(&key.display().to_string()), "{error}");
    assert_eq!(fs::read(&file)?, b"kept");
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    Ok(())
}

// A key source that fails, such as a wrong mnemonic, leaves the home empty.
#[test]
fn failed_key_source_leaves_no_files() -> TestResult {
    let dir = tempfile::tempdir()?;
    let source = || Err(privval::Error("no key".to_owned()));
    let result = initialize(
        &dir.path().join("key.json"),
        &dir.path().join("state.json"),
        Box::new(source),
    );
    let error = result.err().ok_or("a validator was created")?;
    assert_eq!(error.to_string(), "no key");
    assert_eq!(fs::read_dir(dir.path())?.count(), 0);
    Ok(())
}

// State that appears during initialization records what was signed. It must
// survive, or the validator could sign the same height twice.
#[test]
fn state_that_appears_meanwhile_is_kept() -> TestResult {
    let dir = tempfile::tempdir()?;
    let state = dir.path().join("state.json");
    let source = || {
        fs::write(&state, b"signed").map_err(|e| privval::Error(e.to_string()))?;
        FilePvKey::from_priv_key(crypto::ed25519::private_key_from_seed(&[1; 32]))
    };
    let result = initialize(&dir.path().join("key.json"), &state, Box::new(source));
    assert!(result.is_err());
    assert_eq!(fs::read(&state)?, b"signed");
    Ok(())
}
