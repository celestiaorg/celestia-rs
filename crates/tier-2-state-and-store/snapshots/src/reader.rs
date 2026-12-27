//! Checked chunk files for SDK restores and unpacked snapshot dumps.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use prost::Message as _;

use super::{
    CHUNK_SIZE, CURRENT_FORMAT, Error, Item, ItemStream, Result, Snapshot, check_format, proto,
    read_item_buffered,
};

/// Descriptor in an unpacked SDK `snapshots dump` archive.
pub const DUMP_DESCRIPTOR_FILE: &str = "_snapshot";
/// The state-sync snapshot channel carries at most 4 MB per descriptor.
pub(super) const METADATA_BYTES_MAX: usize = 4_000_000;
/// Each SHA-256 in Metadata takes one tag, a length and 32 bytes.
const HASH_BYTES: usize = 32;
const HASH_ENCODED_BYTES: usize = HASH_BYTES + 2;

/// Read at most the length observed on disk, even if the file grows. Check
/// the file type before opening it so a pipe cannot block a snapshot reader.
pub(super) fn read_file(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular snapshot file",
        ));
    }
    let len = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    if !(1..=limit).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid snapshot file size",
        ));
    }
    let mut file = fs::File::open(path)?;
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes)?;
    if file.read(&mut [0])? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot file grew during read",
        ));
    }
    Ok(bytes)
}

impl Snapshot {
    pub(super) fn validate(&self) -> Result<()> {
        check_format(self.format)?;
        if self.height == 0 || i64::try_from(self.height).is_err() {
            return Err(Error::InvalidMetadata("invalid snapshot height".into()));
        }
        if self.chunks == 0 {
            return Err(Error::InvalidMetadata("no chunks".into()));
        }
        if usize::try_from(self.chunks).ok() != Some(self.chunk_hashes.len()) {
            return Err(Error::InvalidMetadata(format!(
                "snapshot has {} chunk hashes, but {} chunks",
                self.chunk_hashes.len(),
                self.chunks
            )));
        }
        if self.chunk_hashes.len() > METADATA_BYTES_MAX / HASH_ENCODED_BYTES {
            return Err(Error::InvalidMetadata("too many chunk hashes".into()));
        }
        if self.hash.len() != HASH_BYTES
            || self
                .chunk_hashes
                .iter()
                .any(|hash| hash.len() != HASH_BYTES)
        {
            return Err(Error::InvalidMetadata("expected SHA-256 hashes".into()));
        }
        Ok(())
    }

    pub(super) fn read_descriptor(path: &Path, limit: usize) -> Result<Self> {
        let bytes = read_file(path, limit)?;
        let proto = proto::Snapshot::decode(bytes.as_slice())
            .map_err(|e| Error::InvalidMetadata(e.to_string()))?;
        let snapshot = Self::from_proto(proto);
        snapshot.validate()?;
        Ok(snapshot)
    }
}

/// Reads each chunk only after checking it against the descriptor. The final
/// chunk also completes the digest of the concatenation, including any
/// duplicated zlib trailer. The signed app hash remains the trust anchor.
struct Chunks {
    dir: PathBuf,
    hashes: std::iter::Enumerate<std::vec::IntoIter<Vec<u8>>>,
    expected: Vec<u8>,
    total: hash::Sha256Hasher,
    current: io::Cursor<Vec<u8>>,
}

impl Read for Chunks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.current.read(buf)?;
        if n != 0 || buf.is_empty() {
            return Ok(n);
        }
        let Some((index, expected)) = self.hashes.next() else {
            return Ok(0);
        };
        self.current = io::Cursor::default();
        let bytes = read_file(&self.dir.join(index.to_string()), CHUNK_SIZE)?;
        if hash::sha256(&bytes).as_slice() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("chunk {index} hash mismatch"),
            ));
        }
        self.total.update(&bytes);
        if self.hashes.len() == 0
            && std::mem::take(&mut self.total).finalize().as_slice() != self.expected
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "snapshot hash mismatch",
            ));
        }
        self.current = io::Cursor::new(bytes);
        self.current.read(buf)
    }
}

/// Length-delimited SDK snapshot items, including application extensions.
/// Read through the final `Ok(None)` before committing a restore. Hashes
/// establish internal consistency only. Check the restored application's
/// root against the trusted header at the following height.
pub struct SnapshotItems {
    input: Option<ItemStream<Chunks>>,
    buffer: Vec<u8>,
}

impl SnapshotItems {
    /// Opens an unpacked format-3 SDK dump at the expected height. The
    /// caller sets the byte budget for the decompressed item stream.
    /// A dump holds at most 16,384 chunks (over 160 GB at SDK chunk size).
    pub fn open_dump(dir: &Path, height: u64, decoded_bytes_max: u64) -> Result<Self> {
        let snapshot = Snapshot::read_descriptor(&dir.join(DUMP_DESCRIPTOR_FILE), 1 << 20)?;
        if snapshot.format != CURRENT_FORMAT {
            return Err(Error::UnknownFormat(snapshot.format));
        }
        if snapshot.height != height {
            return Err(Error::InvalidMetadata(format!(
                "expected height {height}, got {}",
                snapshot.height
            )));
        }
        if snapshot.chunks > 16_384 {
            return Err(Error::InvalidMetadata("too many dump chunks".into()));
        }
        Ok(Self::new(dir, snapshot, Some(decoded_bytes_max)))
    }

    pub(super) fn new(dir: &Path, snapshot: Snapshot, limit: Option<u64>) -> Self {
        let chunks = Chunks {
            dir: dir.to_owned(),
            hashes: snapshot.chunk_hashes.into_iter().enumerate(),
            expected: snapshot.hash,
            total: hash::Sha256Hasher::new(),
            current: io::Cursor::default(),
        };
        Self {
            input: Some(ItemStream::with_limit(limit, chunks)),
            buffer: Vec::new(),
        }
    }

    /// Reads one item. At the end, verifies the zlib trailer and exhaustion
    /// of the declared chunks. Discard this reader and the restore on error.
    pub fn next_item(&mut self) -> Result<Option<Item>> {
        let Some(input) = &mut self.input else {
            return Ok(None);
        };
        if let Some(item) = read_item_buffered(input, &mut self.buffer)? {
            return item
                .item
                .map(Some)
                .ok_or_else(|| Error::Decode("unexpected snapshot item".into()));
        }
        if let Some(input) = self.input.take() {
            input.finish()?;
        }
        Ok(None)
    }
}
