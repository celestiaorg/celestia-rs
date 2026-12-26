//! Exercise the publication boundary with deterministic competing writes.

use std::fs;
use std::io::ErrorKind;

use keyring::{Backend, Error, Keyring, Prompt, private_file};

type TestResult = Result<(), Box<dyn std::error::Error>>;

// The losing creator leaves the winner untouched and removes its temporary file.
#[test]
fn create_never_overwrites() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("identity");
    private_file::create(&path, b"first")?;
    let result = private_file::create(&path, b"second");
    assert!(matches!(result, Err(e) if e.kind() == ErrorKind::AlreadyExists));
    assert_eq!(fs::read(&path)?, b"first");
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
    }
    Ok(())
}

// Another initializer can publish a keyhash while we wait for confirmation.
#[test]
fn losing_initializer_does_not_cache_its_password() -> TestResult {
    let home = tempfile::tempdir()?;
    let ring = Keyring::new(home.path(), Backend::File);
    let path = ring.dir().join("keyhash");
    let mut ring = ring.with_password_source(Box::new(move |prompt| {
        match prompt {
            Prompt::Unlock => return Err(Error::WrongPassword),
            Prompt::New => {}
            Prompt::Confirm => fs::write(&path, b"winner").map_err(|e| Error::Io(e.to_string()))?,
        }
        Ok("loser".to_owned())
    }));
    assert!(matches!(
        ring.add_secret("alice", [7; 32]),
        Err(Error::Io(_))
    ));
    assert_eq!(fs::read(ring.dir().join("keyhash"))?, b"winner");
    assert!(matches!(
        ring.add_secret("alice", [7; 32]),
        Err(Error::WrongPassword)
    ));
    assert!(!ring.dir().join("alice.info").try_exists()?);
    Ok(())
}

// A name claimed after the initial existence check still prevents publication.
#[test]
fn concurrent_name_claim_keeps_the_first_record() -> TestResult {
    let home = tempfile::tempdir()?;
    let ring = Keyring::new(home.path(), Backend::File);
    let path = ring.dir().join("alice.info");
    let mut ring = ring.with_password_source(Box::new(move |prompt| {
        if prompt == Prompt::Confirm {
            fs::write(&path, b"winner").map_err(|e| Error::Io(e.to_string()))?;
        }
        Ok("password".to_owned())
    }));
    assert!(matches!(
        ring.add_secret("alice", [7; 32]),
        Err(Error::AlreadyExists(_))
    ));
    assert_eq!(fs::read(ring.dir().join("alice.info"))?, b"winner");
    assert_eq!(fs::read_dir(ring.dir())?.count(), 2);
    Ok(())
}

// Go keeps both named records and resolves their address to the newest name.
#[test]
fn address_index_can_be_replaced() -> TestResult {
    let home = tempfile::tempdir()?;
    let mut ring = Keyring::new(home.path(), Backend::Test);
    let first = ring.add_secret("alice", [7; 32])?;
    ring.add_secret("bob", [7; 32])?;
    assert_eq!(ring.key_by_address(&first.address())?.name, "bob");
    assert_eq!(ring.key("alice")?.address(), first.address());
    Ok(())
}
