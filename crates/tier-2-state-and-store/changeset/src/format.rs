//! The changeset file format of the celestia-app recorder
//! (`celestiaorg/cosmos-sdk` `store/changeset/format.go`).
//!
//! ```text
//! file    = "CSET1\n" frame*
//! frame   = u32le len | u32le crc32c(payload) | payload
//! payload = uvarint height
//!           byte flags
//!           [manifest]        uvarint n, n x (string name, byte type)
//!           [initial version] uvarint
//!           [upgrade]         strings added, strings deleted,
//!                             uvarint n, n x (string old, string new)
//!           uvarint nstores, nstores x (string name, uvarint nops, nops x op)
//!             op = byte kind (0 set, 1 delete) | bytes key | [bytes value]
//!           bytes app hash
//!           [store infos]     uvarint n, n x (string name, uvarint version, bytes hash)
//! ```
//!
//! Strings and byte strings are uvarint length-prefixed. A file may be zstd
//! compressed as a whole (suffix `.zst`). A frame cut short at the end of a
//! file (a recorder that crashed while writing) ends the file.

use std::fmt;
use std::fs::File;
use std::io::{BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};

/// The first bytes of every changeset file.
pub const FILE_MAGIC: &[u8] = b"CSET1\n";

/// Largest block payload a reader accepts (Go `MaxFrameSize`).
pub const MAX_FRAME_SIZE: usize = 64 << 20;

const FLAG_MANIFEST: u8 = 1 << 0;
const FLAG_UPGRADE: u8 = 1 << 1;
const FLAG_INITIAL_VERSION: u8 = 1 << 2;
const FLAG_STORE_INFOS: u8 = 1 << 3;
const FLAG_UPGRADE_AT_LOAD: u8 = 1 << 4;
const FLAG_STORE_V1: u8 = 1 << 5;
const KNOWN_FLAGS: u8 = FLAG_MANIFEST
    | FLAG_UPGRADE
    | FLAG_INITIAL_VERSION
    | FLAG_STORE_INFOS
    | FLAG_UPGRADE_AT_LOAD
    | FLAG_STORE_V1;

const CRC32C: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISCSI);

/// Store type of a manifest entry (Go `storetypes.StoreType` subset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreType {
    /// IAVL store: committed, in the app hash.
    Iavl,
    /// Memory store: in the cosmos-sdk v0.46 commit info with an empty
    /// hash; not in the v0.50 one.
    Memory,
    /// Transient store: never committed.
    Transient,
    /// Plain DB store (not used by celestia-app).
    Db,
}

impl StoreType {
    fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::Iavl),
            2 => Some(Self::Memory),
            3 => Some(Self::Transient),
            4 => Some(Self::Db),
            _ => None,
        }
    }

    fn to_byte(self) -> u8 {
        match self {
            Self::Iavl => 1,
            Self::Memory => 2,
            Self::Transient => 3,
            Self::Db => 4,
        }
    }
}

/// A mounted store, as a manifest declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreDecl {
    /// Store name.
    pub name: String,
    /// Store type.
    pub kind: StoreType,
}

/// A store upgrade (Go `storetypes.StoreUpgrades`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Upgrade {
    /// Stores the upgrade mounts.
    pub added: Vec<String>,
    /// Stores the upgrade deletes.
    pub deleted: Vec<String>,
    /// `(old, new)` renamed stores.
    pub renamed: Vec<(String, String)>,
}

/// One mutation of an IAVL tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Set key to value.
    Set(Vec<u8>, Vec<u8>),
    /// Delete key.
    Delete(Vec<u8>),
}

/// The ordered ops one store committed at a height.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreOps {
    /// Store name.
    pub name: String,
    /// Ops in the order they reached the tree.
    pub ops: Vec<Op>,
}

/// One entry of a recorded commit info.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreInfo {
    /// Store name.
    pub name: String,
    /// Committed version.
    pub version: i64,
    /// Store root hash.
    pub hash: Vec<u8>,
}

/// The changeset of one height.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Block {
    /// Height (store version) the block commits.
    pub height: i64,
    /// Store set before the block: set on the first block of each file
    /// (and by [`crate::stream`] on the first block it delivers).
    pub manifest: Option<Vec<StoreDecl>>,
    /// Non-zero when the block called `SetInitialVersion`.
    pub initial_version: i64,
    /// Store upgrade of the block.
    pub upgrade: Option<Upgrade>,
    /// Ops per store, sorted by store name.
    pub stores: Vec<StoreOps>,
    /// Recorded app hash after the block (not trusted).
    pub app_hash: Vec<u8>,
    /// Recorded per-store commit info (optional, not trusted).
    pub store_infos: Option<Vec<StoreInfo>>,
    /// The upgrade ran when the stores were loaded, before the block's
    /// ops (cosmos-sdk v0.50 `UpgradeStoreLoader`). Otherwise it ran inside
    /// the block's Commit, after its ops (cosmos-sdk v0.46).
    pub upgrade_at_load: bool,
    /// Recorded by the cosmos-sdk v0.50 store (app version 4 and later).
    pub store_v1: bool,
}

impl Block {
    /// Total number of ops in the block.
    #[must_use]
    pub fn num_ops(&self) -> usize {
        self.stores.iter().map(|s| s.ops.len()).sum()
    }
}

/// A malformed block payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError(pub String);

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "changeset: {}", self.0)
    }
}

impl std::error::Error for DecodeError {}

/// Whether `s` is a valid store name: 1 to 64 bytes of `[A-Za-z0-9_.:-]`.
/// Never `/`, so no store's database prefix lies inside another's.
#[must_use]
pub fn valid_store_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':'))
}

struct Dec<'a> {
    b: &'a [u8],
}

type DResult<T> = Result<T, DecodeError>;

fn fail<T>(msg: impl Into<String>) -> DResult<T> {
    Err(DecodeError(msg.into()))
}

impl Dec<'_> {
    fn uv(&mut self) -> DResult<u64> {
        let mut x: u64 = 0;
        for (i, &c) in self.b.iter().enumerate().take(10) {
            if i == 9 && c > 1 {
                break;
            }
            x |= u64::from(c & 0x7f) << (7 * i);
            if c < 0x80 {
                self.b = &self.b[i + 1..];
                return Ok(x);
            }
        }
        fail("bad uvarint")
    }

    fn i64(&mut self) -> DResult<i64> {
        i64::try_from(self.uv()?).or_else(|_| fail("value exceeds int64"))
    }

    /// An element count; each element takes at least `min_size` bytes, so
    /// a count the payload cannot hold is corruption.
    fn count(&mut self, what: &str, min_size: usize) -> DResult<usize> {
        let n = self.uv()?;
        match usize::try_from(n) {
            Ok(n) if n <= self.b.len() / min_size => Ok(n),
            _ => fail(format!("bad {what} count {n}")),
        }
    }

    fn bytes(&mut self) -> DResult<Vec<u8>> {
        let n = self.uv()?;
        let n = match usize::try_from(n) {
            Ok(n) if n <= self.b.len() => n,
            _ => return fail("short buffer"),
        };
        let (head, tail) = self.b.split_at(n);
        self.b = tail;
        Ok(head.to_vec())
    }

    fn byte1(&mut self) -> DResult<u8> {
        let Some((&c, tail)) = self.b.split_first() else {
            return fail("short buffer");
        };
        self.b = tail;
        Ok(c)
    }

    fn name(&mut self, what: &str) -> DResult<String> {
        let raw = self.bytes()?;
        match String::from_utf8(raw) {
            Ok(s) if valid_store_name(&s) => Ok(s),
            Ok(s) => fail(format!("invalid {what} name {s:?}")),
            Err(_) => fail(format!("invalid {what} name")),
        }
    }

    fn names(&mut self, what: &str) -> DResult<Vec<String>> {
        let n = self.count(what, 1)?;
        let mut out: Vec<String> = Vec::with_capacity(n.min(64));
        for _ in 0..n {
            let s = self.name(what)?;
            if out.contains(&s) {
                return fail(format!("duplicate {what} {s:?}"));
            }
            out.push(s);
        }
        Ok(out)
    }
}

fn increasing(what: &str, prev: Option<&str>, name: &str) -> DResult<()> {
    match prev {
        Some(p) if name <= p => fail(format!(
            "{what} {name:?} out of order or duplicate (after {p:?})"
        )),
        _ => Ok(()),
    }
}

/// Decodes one block payload. The payload is untrusted: unknown flag bits
/// or store types, store names out of order or repeated, counts the
/// payload cannot hold and trailing bytes are errors (as in Go
/// `DecodeBlock`).
#[expect(
    clippy::too_many_lines,
    clippy::many_single_char_names,
    reason = "one decoder walk in Go's DecodeBlock field order; short names follow Go"
)]
pub fn decode_block(payload: &[u8]) -> Result<Block, DecodeError> {
    let mut d = Dec { b: payload };
    let mut b = Block {
        height: d.i64()?,
        ..Block::default()
    };
    let flags = d.byte1()?;
    if flags & !KNOWN_FLAGS != 0 {
        return fail(format!(
            "block {}: unknown flag bits {:#x}",
            b.height,
            flags & !KNOWN_FLAGS
        ));
    }
    b.upgrade_at_load = flags & FLAG_UPGRADE_AT_LOAD != 0;
    b.store_v1 = flags & FLAG_STORE_V1 != 0;
    if flags & FLAG_MANIFEST != 0 {
        let n = d.count("manifest", 2)?;
        let mut m: Vec<StoreDecl> = Vec::with_capacity(n.min(256));
        for _ in 0..n {
            let name = d.name("manifest store")?;
            let t = d.byte1()?;
            let Some(kind) = StoreType::from_byte(t) else {
                return fail(format!(
                    "block {}: store {name:?} has unknown type {t}",
                    b.height
                ));
            };
            increasing("manifest store", m.last().map(|x| x.name.as_str()), &name)?;
            m.push(StoreDecl { name, kind });
        }
        b.manifest = Some(m);
    }
    if flags & FLAG_INITIAL_VERSION != 0 {
        b.initial_version = d.i64()?;
    }
    if flags & FLAG_UPGRADE != 0 {
        let added = d.names("added store")?;
        let deleted = d.names("deleted store")?;
        let mut used: Vec<String> = added.clone();
        for n in &deleted {
            if used.contains(n) {
                return fail(format!("store {n:?} both added and deleted"));
            }
            used.push(n.clone());
        }
        let n = d.count("rename", 2)?;
        let mut renamed = Vec::new();
        for _ in 0..n {
            let old = d.name("renamed store")?;
            let new = d.name("renamed store")?;
            if used.contains(&old) || used.contains(&new) || old == new {
                return fail(format!(
                    "rename {old:?} -> {new:?} reuses a store name of the upgrade"
                ));
            }
            used.push(old.clone());
            used.push(new.clone());
            renamed.push((old, new));
        }
        b.upgrade = Some(Upgrade {
            added,
            deleted,
            renamed,
        });
    }
    let ns = d.count("store", 2)?;
    for _ in 0..ns {
        let name = d.name("store")?;
        increasing("store", b.stores.last().map(|s| s.name.as_str()), &name)?;
        let nops = d.count("op", 2)?;
        let mut ops = Vec::with_capacity(nops.min(4096));
        for _ in 0..nops {
            let kind = d.byte1()?;
            let key = d.bytes()?;
            ops.push(match kind {
                0 => Op::Set(key, d.bytes()?),
                1 => Op::Delete(key),
                k => return fail(format!("bad op kind {k}")),
            });
        }
        b.stores.push(StoreOps { name, ops });
    }
    b.app_hash = d.bytes()?;
    if flags & FLAG_STORE_INFOS != 0 {
        let n = d.count("store info", 3)?;
        let mut infos: Vec<StoreInfo> = Vec::with_capacity(n.min(256));
        for _ in 0..n {
            let name = d.name("store info")?;
            let version = d.i64()?;
            let hash = d.bytes()?;
            increasing("store info", infos.last().map(|x| x.name.as_str()), &name)?;
            infos.push(StoreInfo {
                name,
                version,
                hash,
            });
        }
        b.store_infos = Some(infos);
    }
    if !d.b.is_empty() {
        return fail(format!(
            "{} trailing bytes in block {}",
            d.b.len(),
            b.height
        ));
    }
    Ok(b)
}

fn put_uv(out: &mut Vec<u8>, mut x: u64) {
    while x >= 0x80 {
        out.push(u8::try_from(x & 0x7f).unwrap_or(0) | 0x80);
        x >>= 7;
    }
    out.push(u8::try_from(x).unwrap_or(0));
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_uv(out, b.len() as u64);
    out.extend_from_slice(b);
}

fn put_i64(out: &mut Vec<u8>, x: i64) {
    put_uv(out, u64::try_from(x).unwrap_or(0));
}

/// Encodes `b` as a block payload (Go `AppendBlock`).
#[must_use]
pub fn encode_block(b: &Block) -> Vec<u8> {
    let mut out = Vec::new();
    put_i64(&mut out, b.height);
    let mut flags = 0;
    for (bit, on) in [
        (FLAG_MANIFEST, b.manifest.is_some()),
        (FLAG_UPGRADE, b.upgrade.is_some()),
        (FLAG_INITIAL_VERSION, b.initial_version != 0),
        (FLAG_STORE_INFOS, b.store_infos.is_some()),
        (FLAG_UPGRADE_AT_LOAD, b.upgrade_at_load),
        (FLAG_STORE_V1, b.store_v1),
    ] {
        if on {
            flags |= bit;
        }
    }
    out.push(flags);
    if let Some(m) = &b.manifest {
        put_uv(&mut out, m.len() as u64);
        for d in m {
            put_bytes(&mut out, d.name.as_bytes());
            out.push(d.kind.to_byte());
        }
    }
    if b.initial_version != 0 {
        put_i64(&mut out, b.initial_version);
    }
    if let Some(u) = &b.upgrade {
        for list in [&u.added, &u.deleted] {
            put_uv(&mut out, list.len() as u64);
            for s in list {
                put_bytes(&mut out, s.as_bytes());
            }
        }
        put_uv(&mut out, u.renamed.len() as u64);
        for (old, new) in &u.renamed {
            put_bytes(&mut out, old.as_bytes());
            put_bytes(&mut out, new.as_bytes());
        }
    }
    put_uv(&mut out, b.stores.len() as u64);
    for s in &b.stores {
        put_bytes(&mut out, s.name.as_bytes());
        put_uv(&mut out, s.ops.len() as u64);
        for op in &s.ops {
            match op {
                Op::Set(k, v) => {
                    out.push(0);
                    put_bytes(&mut out, k);
                    put_bytes(&mut out, v);
                }
                Op::Delete(k) => {
                    out.push(1);
                    put_bytes(&mut out, k);
                }
            }
        }
    }
    put_bytes(&mut out, &b.app_hash);
    if let Some(infos) = &b.store_infos {
        put_uv(&mut out, infos.len() as u64);
        for si in infos {
            put_bytes(&mut out, si.name.as_bytes());
            put_i64(&mut out, si.version);
            put_bytes(&mut out, &si.hash);
        }
    }
    out
}

/// Appends one framed payload to `out` (Go `WriteFrame`).
pub fn write_frame(out: &mut Vec<u8>, payload: &[u8]) -> Result<(), DecodeError> {
    if payload.len() > MAX_FRAME_SIZE {
        return fail(format!(
            "block payload of {} bytes exceeds {MAX_FRAME_SIZE}",
            payload.len()
        ));
    }
    let len = u32::try_from(payload.len()).or_else(|_| fail("payload too large"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&CRC32C.checksum(payload).to_le_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

/// Reading a changeset file failed.
#[derive(Debug)]
pub enum ReadError {
    /// The file could not be opened or read.
    Io(PathBuf, std::io::Error),
    /// The file does not start with [`FILE_MAGIC`].
    BadMagic(PathBuf),
    /// The last frame is cut short or its checksum fails at the end of the
    /// file: a recorder that crashed while writing. Ends the file.
    Truncated,
    /// The file is damaged before its end.
    Corrupt(String),
    /// A frame passed its checksum but does not decode.
    Decode(DecodeError),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(p, e) => write!(f, "changeset: {}: {e}", p.display()),
            Self::BadMagic(p) => write!(f, "changeset: {}: bad magic", p.display()),
            Self::Truncated => write!(f, "changeset: truncated last frame"),
            Self::Corrupt(m) => write!(f, "changeset: corrupt file: {m}"),
            Self::Decode(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ReadError {}

/// Reads the blocks of one `.bin` or `.bin.zst` changeset file.
pub struct FileReader {
    path: PathBuf,
    r: Box<dyn Read + Send>,
    /// One byte read ahead to detect the end of the file.
    peeked: Option<u8>,
}

impl fmt::Debug for FileReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileReader")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl FileReader {
    /// Opens `path` and checks its magic.
    pub fn open(path: &Path) -> Result<Self, ReadError> {
        let io = |e| ReadError::Io(path.to_path_buf(), e);
        let f = File::open(path).map_err(io)?;
        let r: Box<dyn Read + Send> = if path.extension().is_some_and(|e| e == "zst") {
            let mut z = zstd::stream::read::Decoder::new(f).map_err(io)?;
            z.window_log_max(26).map_err(io)?; // Go: WithDecoderMaxWindow(64 MiB)
            Box::new(BufReader::with_capacity(1 << 20, z))
        } else {
            Box::new(BufReader::with_capacity(1 << 20, f))
        };
        let mut fr = Self {
            path: path.to_path_buf(),
            r,
            peeked: None,
        };
        let mut magic = [0u8; 6];
        match fr.read_full(&mut magic) {
            Ok(6) if magic == FILE_MAGIC => Ok(fr),
            Ok(_) => Err(ReadError::BadMagic(fr.path)),
            Err(e) => Err(io(e)),
        }
    }

    /// Reads up to `buf.len()` bytes; fewer only at the end of the file.
    fn read_full(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut n = 0;
        if let Some(c) = self.peeked.take()
            && !buf.is_empty()
        {
            buf[0] = c;
            n = 1;
        }
        while n < buf.len() {
            match self.r.read(&mut buf[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(n)
    }

    fn at_eof(&mut self) -> std::io::Result<bool> {
        if self.peeked.is_some() {
            return Ok(false);
        }
        let mut c = [0u8; 1];
        let n = self.read_full(&mut c)?;
        if n == 1 {
            self.peeked = Some(c[0]);
        }
        Ok(n == 0)
    }

    /// The next block, or `None` at the end of the file.
    /// [`ReadError::Truncated`] reports a cut-short last frame.
    pub fn next_block(&mut self) -> Result<Option<Block>, ReadError> {
        let io = |p: &Path, e| ReadError::Io(p.to_path_buf(), e);
        let mut hdr = [0u8; 8];
        match self.read_full(&mut hdr).map_err(|e| io(&self.path, e))? {
            0 => return Ok(None),
            8 => {}
            _ => return Err(ReadError::Truncated),
        }
        let [l0, l1, l2, l3, c0, c1, c2, c3] = hdr;
        let n = u32::from_le_bytes([l0, l1, l2, l3]) as usize;
        let crc = u32::from_le_bytes([c0, c1, c2, c3]);
        if n > MAX_FRAME_SIZE {
            if self.at_eof().map_err(|e| io(&self.path, e))? {
                return Err(ReadError::Truncated);
            }
            return Err(ReadError::Corrupt(format!(
                "{}: frame of {n} bytes exceeds {MAX_FRAME_SIZE}",
                self.path.display()
            )));
        }
        // Grow with the bytes present, not with the (untrusted) length.
        // (The header read consumed any peeked byte.)
        let mut buf = Vec::with_capacity(n.min(1 << 20));
        (&mut self.r)
            .take(n as u64)
            .read_to_end(&mut buf)
            .map_err(|e| io(&self.path, e))?;
        if buf.len() != n {
            return Err(ReadError::Truncated);
        }
        if CRC32C.checksum(&buf) != crc {
            if self.at_eof().map_err(|e| io(&self.path, e))? {
                return Err(ReadError::Truncated);
            }
            return Err(ReadError::Corrupt(format!(
                "{}: crc mismatch",
                self.path.display()
            )));
        }
        decode_block(&buf).map(Some).map_err(ReadError::Decode)
    }
}
