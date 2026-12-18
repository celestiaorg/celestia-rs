//! Height-ordered iteration over a directory of changeset files (Go
//! `ListFiles` and `Stream`).

use std::fmt;
use std::path::{Path, PathBuf};

use crate::format::{Block, FileReader, ReadError, StoreDecl, StoreType, Upgrade};

/// Streaming changesets failed.
#[derive(Debug)]
pub enum StreamError {
    /// Reading the directory or a file failed.
    Read(ReadError),
    /// A height is missing.
    Gap {
        /// The height needed next.
        need: i64,
        /// The next height found.
        found: i64,
        /// The file it was found in.
        file: PathBuf,
    },
    /// No store set is known for the first delivered block.
    NoManifest(i64),
    /// No block at or after the requested height.
    NoBlock(i64),
    /// The callback stopped the stream.
    Callback(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(e) => write!(f, "{e}"),
            Self::Gap { need, found, file } => write!(
                f,
                "changeset: gap: need height {need}, next block in {} is {found}",
                file.display()
            ),
            Self::NoManifest(h) => write!(f, "changeset: no manifest known for height {h}"),
            Self::NoBlock(h) => write!(f, "changeset: no block at or after height {h}"),
            Self::Callback(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for StreamError {}

/// Parses `cs-<height>[-<seq>].bin[.zst]` into `(height, seq)`.
fn parse_name(name: &str) -> Option<(i64, i64)> {
    let base = name.strip_suffix(".zst").unwrap_or(name);
    let base = base.strip_prefix("cs-")?.strip_suffix(".bin")?;
    let (h, seq) = match base.split_once('-') {
        Some((h, s)) => (h, s.parse().ok()?),
        None => (base, 0),
    };
    if h.is_empty() || !h.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((h.parse().ok()?, seq))
}

/// The changeset files in `dir`, ordered by first height (from the file
/// name `cs-<height>[-<seq>].bin[.zst]`), later-written (higher `seq`)
/// last for equal heights. Of `x.bin` and `x.bin.zst` only the `.zst` is
/// listed (compression finished, the `.bin` not removed yet).
pub fn list_files(dir: &Path) -> Result<Vec<PathBuf>, ReadError> {
    let io = |e| ReadError::Io(dir.to_path_buf(), e);
    let mut files: Vec<(i64, i64, PathBuf)> = Vec::new();
    for e in std::fs::read_dir(dir).map_err(io)? {
        let e = e.map_err(io)?;
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((h, seq)) = parse_name(name) else {
            continue;
        };
        #[expect(
            clippy::case_sensitive_file_extension_comparisons,
            reason = "Go's suffix rule compares the .zst extension case-sensitively"
        )]
        if !name.ends_with(".zst") && dir.join(format!("{name}.zst")).exists() {
            continue;
        }
        files.push((h, seq, dir.join(name)));
    }
    files.sort();
    Ok(files.into_iter().map(|(_, _, p)| p).collect())
}

/// The store set after `u` (Go `ApplyUpgrade`): deleted and renamed-old
/// stores leave, added and renamed-new stores join as IAVL stores.
#[must_use]
pub fn apply_upgrade(decls: &[StoreDecl], u: &Upgrade) -> Vec<StoreDecl> {
    let gone = |n: &str| u.deleted.iter().any(|d| d == n) || u.renamed.iter().any(|(o, _)| o == n);
    let mut out: Vec<StoreDecl> = decls.iter().filter(|d| !gone(&d.name)).cloned().collect();
    for name in u.added.iter().chain(u.renamed.iter().map(|(_, n)| n)) {
        if !out.iter().any(|d| &d.name == name) {
            out.push(StoreDecl {
                name: name.clone(),
                kind: StoreType::Iavl,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Calls `f` with every block of the files in `dir`, in height order from
/// `from` (`from <= 0`: the first recorded block). Heights already
/// delivered (files that overlap after a recorder restart) are skipped; a
/// missing height is an error. The first delivered block always carries a
/// manifest: the store set before it.
pub fn stream<F>(dir: &Path, from: i64, mut f: F) -> Result<(), StreamError>
where
    F: FnMut(Block) -> Result<(), Box<dyn std::error::Error + Send + Sync>>,
{
    let files = list_files(dir).map_err(StreamError::Read)?;
    let mut last = from - 1;
    let mut delivered = false;
    let mut cur: Option<Vec<StoreDecl>> = None;
    for path in files {
        let mut r = FileReader::open(&path).map_err(StreamError::Read)?;
        loop {
            let mut b = match r.next_block() {
                Ok(Some(b)) => b,
                Ok(None) | Err(ReadError::Truncated) => break,
                Err(e) => return Err(StreamError::Read(e)),
            };
            if let Some(m) = &b.manifest {
                cur = Some(m.clone());
            }
            let pre = cur.clone();
            if let (Some(u), Some(c)) = (&b.upgrade, &cur) {
                cur = Some(apply_upgrade(c, u));
            }
            if (from > 0 || delivered) && b.height <= last {
                continue;
            }
            if (from > 0 || delivered) && b.height != last + 1 {
                return Err(StreamError::Gap {
                    need: last + 1,
                    found: b.height,
                    file: path,
                });
            }
            if !delivered && b.manifest.is_none() {
                b.manifest = Some(pre.ok_or(StreamError::NoManifest(b.height))?);
            }
            delivered = true;
            last = b.height;
            f(b).map_err(StreamError::Callback)?;
        }
    }
    if from > 0 && !delivered {
        return Err(StreamError::NoBlock(from));
    }
    Ok(())
}
