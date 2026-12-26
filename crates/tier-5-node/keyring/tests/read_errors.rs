//! Missing files are normal on first use. Other read failures must reach the caller.

use keyring::{Backend, Error, Keyring};

// A prompt would return WrongPassword and mask the original I/O failure.
#[test]
fn unreadable_keyhash_does_not_prompt_for_a_new_password() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let mut ring = Keyring::new(home.path(), Backend::File)
        .with_password_source(Box::new(|_| Err(Error::WrongPassword)));
    // A directory reliably fails a file read even when the tests run as root.
    std::fs::create_dir_all(ring.dir().join("keyhash"))?;
    assert!(matches!(
        ring.add_secret("alice", [7; 32]),
        Err(Error::Io(_))
    ));
    assert!(!ring.dir().join("alice.info").try_exists()?);
    Ok(())
}

// A failed lookup must not trigger fallback to an address lookup.
#[test]
fn only_missing_items_are_reported_as_absent() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let mut ring = Keyring::new(home.path(), Backend::Test);
    assert!(matches!(ring.key("alice"), Err(Error::NotFound(_))));
    std::fs::create_dir_all(ring.dir().join("alice.info"))?;
    assert!(matches!(ring.key("alice"), Err(Error::Io(_))));
    Ok(())
}

// First use is empty, but a file in place of the directory must fail.
#[test]
fn only_missing_directories_are_listed_as_empty() -> Result<(), Box<dyn std::error::Error>> {
    let home = tempfile::tempdir()?;
    let mut ring = Keyring::new(home.path(), Backend::Test);
    assert!(ring.list()?.is_empty());
    std::fs::write(ring.dir(), b"not a directory")?;
    assert!(matches!(ring.list(), Err(Error::Io(_))));
    Ok(())
}
