//! Publish a complete private file in an existing, trusted directory.
//! On Unix, sync the directory after publication. If that sync fails, the file
//! can already be visible even though durability could not be confirmed.

use std::io::{self, Write as _};
use std::path::Path;

/// Create a private file without replacing a concurrent writer's file.
pub fn create(path: &Path, bytes: &[u8]) -> io::Result<()> {
    publish(path, bytes, Mode::Create)
}

/// Atomically replace the address index, or create it if absent.
pub(super) fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    publish(path, bytes, Mode::Replace)
}

enum Mode {
    Create,
    Replace,
}

fn publish(path: &Path, bytes: &[u8], mode: Mode) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    #[cfg(unix)]
    let directory = std::fs::File::open(dir)?;
    // NamedTempFile uses exclusive creation and mode 0600 on Unix.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    let published = match mode {
        Mode::Create => file.persist_noclobber(path),
        Mode::Replace => file.persist(path),
    }
    .map_err(|error| error.error)?;
    // As in privval, Apple's F_FULLFSYNC is for regular files only.
    #[cfg(unix)]
    rustix::fs::fsync(&directory)?;
    #[cfg(target_vendor = "apple")]
    published.sync_all()?;
    drop(published);
    Ok(())
}
