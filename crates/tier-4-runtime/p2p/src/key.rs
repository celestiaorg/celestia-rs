//! Node identity: `node_key.json` and node IDs (port of `p2p/key.go`).

use std::fmt;
use std::io::{ErrorKind, Write as _};
use std::path::Path;
use std::str::FromStr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};

/// Byte length of a node ID (a CometBFT address).
pub const ID_BYTE_LENGTH: usize = 20;

/// Amino type name of an Ed25519 private key in `node_key.json`.
const PRIV_KEY_TYPE: &str = "tendermint/PrivKeyEd25519";

/// A node ID: the first 20 bytes of `sha256(ed25519 pubkey)`, shown as
/// lowercase hex.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub [u8; ID_BYTE_LENGTH]);

impl NodeId {
    /// The ID of an Ed25519 public key (`p2p.PubKeyToID`).
    #[must_use]
    pub fn from_pubkey(pubkey: &[u8; 32]) -> Self {
        Self(crypto::ed25519::address(pubkey))
    }
}

/// Error for a malformed node ID (`validateID`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidId(pub String);

impl fmt::Display for InvalidId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidId {}

impl FromStr for NodeId {
    type Err = InvalidId;

    /// Mirrors Go's `validateID`: non-empty, hex, 20 bytes.
    fn from_str(s: &str) -> Result<Self, InvalidId> {
        if s.is_empty() {
            return Err(InvalidId("no ID".into()));
        }
        let bytes = hex::decode(s).map_err(|e| InvalidId(format!("encoding/hex: {e}")))?;
        let arr: [u8; ID_BYTE_LENGTH] = bytes.as_slice().try_into().map_err(|_| {
            InvalidId(format!(
                "invalid hex length - got {}, expected {ID_BYTE_LENGTH}",
                bytes.len()
            ))
        })?;
        Ok(Self(arr))
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NodeId({self})")
    }
}

impl Serialize for NodeId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for NodeId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Errors loading or saving a node key.
#[derive(Debug)]
pub enum NodeKeyError {
    /// Filesystem error.
    Io(std::io::Error),
    /// The JSON was malformed or not an Ed25519 key.
    Format(String),
}

impl fmt::Display for NodeKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "node key io: {e}"),
            Self::Format(e) => write!(f, "node key format: {e}"),
        }
    }
}

impl std::error::Error for NodeKeyError {}

impl From<std::io::Error> for NodeKeyError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// The node's persistent Ed25519 key (`p2p.NodeKey`).
#[derive(Clone)]
pub struct NodeKey {
    private_key: crypto::ed25519::PrivateKeyBytes,
}

impl fmt::Debug for NodeKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NodeKey({})", self.id())
    }
}

#[derive(Serialize, Deserialize)]
struct TypedValue {
    #[serde(rename = "type")]
    ty: String,
    value: String,
}

#[derive(Serialize, Deserialize)]
struct NodeKeyJson {
    priv_key: TypedValue,
}

impl NodeKey {
    /// A node key from a 32-byte Ed25519 seed.
    #[must_use]
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self {
            private_key: crypto::ed25519::private_key_from_seed(seed),
        }
    }

    /// A fresh random node key (`ed25519.GenPrivKey`).
    #[must_use]
    pub fn generate() -> Self {
        let seed: [u8; 32] = rand::random();
        Self::from_seed(&seed)
    }

    /// The 64-byte `seed || pubkey` private key.
    #[must_use]
    pub fn private_key(&self) -> &crypto::ed25519::PrivateKeyBytes {
        &self.private_key
    }

    /// The Ed25519 public key.
    #[must_use]
    pub fn public_key(&self) -> [u8; 32] {
        let mut pk = [0u8; 32];
        pk.copy_from_slice(&self.private_key[32..]);
        pk
    }

    /// The node ID.
    #[must_use]
    pub fn id(&self) -> NodeId {
        NodeId::from_pubkey(&self.public_key())
    }

    /// Sign `msg` (deterministic Ed25519, as Go).
    #[must_use]
    pub fn sign(&self, msg: &[u8]) -> [u8; 64] {
        // The private key is always well-formed (built from a seed or
        // validated on load), so signing cannot fail.
        crypto::ed25519::sign(&self.private_key, msg).unwrap_or([0u8; 64])
    }

    /// Parse the `node_key.json` format written by celestia-core.
    pub fn from_json(json: &[u8]) -> Result<Self, NodeKeyError> {
        let parsed: NodeKeyJson =
            serde_json::from_slice(json).map_err(|e| NodeKeyError::Format(e.to_string()))?;
        if parsed.priv_key.ty != PRIV_KEY_TYPE {
            return Err(NodeKeyError::Format(format!(
                "unsupported key type {}",
                parsed.priv_key.ty
            )));
        }
        let raw = B64
            .decode(parsed.priv_key.value.as_bytes())
            .map_err(|e| NodeKeyError::Format(e.to_string()))?;
        let private_key: crypto::ed25519::PrivateKeyBytes = raw
            .as_slice()
            .try_into()
            .map_err(|_| NodeKeyError::Format(format!("private key length {}", raw.len())))?;
        crypto::ed25519::public_key_from_private_key(&private_key)
            .map_err(|e| NodeKeyError::Format(e.to_string()))?;
        Ok(Self { private_key })
    }

    /// Serialize exactly as Go's `cmtjson.Marshal(nodeKey)`.
    #[must_use]
    pub fn to_json(&self) -> String {
        let j = NodeKeyJson {
            priv_key: TypedValue {
                ty: PRIV_KEY_TYPE.into(),
                value: B64.encode(self.private_key),
            },
        };
        serde_json::to_string(&j).unwrap_or_default()
    }

    /// Load `node_key.json`.
    pub fn load(path: &Path) -> Result<Self, NodeKeyError> {
        Self::from_json(&std::fs::read(path)?)
    }

    /// Save as `node_key.json` (mode 0600 like Go).
    pub fn save(&self, path: &Path) -> Result<(), NodeKeyError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.set_len(0)?;
        file.write_all(self.to_json().as_bytes())?;
        Ok(())
    }

    /// `LoadOrGenNodeKey`.
    pub fn load_or_generate(path: &Path) -> Result<Self, NodeKeyError> {
        match Self::load(path) {
            Err(NodeKeyError::Io(e)) if e.kind() == ErrorKind::NotFound => {
                Self::generate().publish_initial(path)
            }
            result => result,
        }
    }

    // Unlike an explicit save, a first start must never replace another
    // process's identity. Publish only a complete key and load the winner.
    fn publish_initial(self, path: &Path) -> Result<Self, NodeKeyError> {
        let dir = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        let directory = std::fs::File::open(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(self.to_json().as_bytes())?;
        file.as_file().sync_all()?;
        let published = match file.persist_noclobber(path) {
            Ok(file) => file,
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => return Self::load(path),
            Err(e) => return Err(e.error.into()),
        };
        // As in privval, use fsync for directory metadata and flush the
        // device through the regular file on Apple. Propagate sync failures
        // even though the key may already be visible.
        #[cfg(unix)]
        rustix::fs::fsync(&directory).map_err(std::io::Error::from)?;
        #[cfg(target_vendor = "apple")]
        published.sync_all()?;
        drop(published);
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_parsing() {
        let id: NodeId = "DEADBEEFdeadbeefdeadbeefdeadbeefdeadbeef".parse().unwrap();
        assert_eq!(id.to_string(), "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
        assert!("".parse::<NodeId>().is_err());
        assert!("dead".parse::<NodeId>().is_err());
        assert!("zz".parse::<NodeId>().is_err());
    }

    #[test]
    fn json_roundtrip() {
        let k = NodeKey::from_seed(&[7; 32]);
        let back = NodeKey::from_json(k.to_json().as_bytes()).unwrap();
        assert_eq!(back.id(), k.id());
        // The seed, then the public key.
        assert_eq!(k.private_key()[..32], [7; 32]);
        assert_eq!(k.private_key()[32..], k.public_key());
    }

    /// A node key file that cannot be used is an error with the reason.
    /// An existing file is never replaced by a new key: the node ID that
    /// peers and signers know must not change behind the operator's back.
    #[test]
    fn unusable_key_files_are_refused_and_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node_key.json");
        let key = NodeKey::from_seed(&[7; 32]);
        let good = key.to_json();
        let value = B64.encode(key.private_key);
        let mut mismatched = key.private_key;
        mismatched[63] ^= 1;
        let cases = [
            (
                good.replace(PRIV_KEY_TYPE, "tendermint/PrivKeySecp256k1"),
                "node key format: unsupported key type tendermint/PrivKeySecp256k1",
            ),
            (
                good.replace(&value, &B64.encode(&key.private_key[..32])),
                "node key format: private key length 32",
            ),
            (
                good.replace(&value, &B64.encode(mismatched)),
                "node key format: malformed Ed25519 private key",
            ),
            (good.replace(&value, "not base64!"), "node key format: "),
            (good[..good.len() / 2].to_owned(), "node key format: "),
            (String::new(), "node key format: "),
            ("{}".to_owned(), "node key format: "),
        ];
        for (bad, want) in cases {
            std::fs::write(&path, &bad).unwrap();
            for error in [
                NodeKey::load(&path).unwrap_err(),
                NodeKey::load_or_generate(&path).unwrap_err(),
            ] {
                assert!(matches!(error, NodeKeyError::Format(_)), "{error}");
                assert!(error.to_string().starts_with(want), "{error} (want {want})");
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
        // A missing file is an I/O error for `load`.
        std::fs::remove_file(&path).unwrap();
        let error = NodeKey::load(&path).unwrap_err();
        assert!(matches!(error, NodeKeyError::Io(_)), "{error}");
        assert!(error.to_string().starts_with("node key io: "), "{error}");
        assert!(!path.exists());
    }

    /// The first start writes a key and later starts load the same one.
    #[test]
    fn load_or_generate_keeps_the_generated_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config").join("node_key.json");
        let first = NodeKey::load_or_generate(&path).unwrap();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert_eq!(on_disk, first.to_json());
        let second = NodeKey::load_or_generate(&path).unwrap();
        assert_eq!(second.id(), first.id());
        assert_eq!(second.public_key(), first.public_key());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), on_disk);
        // Two generated keys differ.
        assert_ne!(NodeKey::generate().id(), first.id());
        // The ID is the address of the public key, and signatures verify.
        assert_eq!(first.id(), NodeId::from_pubkey(&first.public_key()));
        let signature = first.sign(b"challenge");
        assert!(crypto::ed25519::verify(
            &first.public_key(),
            b"challenge",
            &signature
        ));
    }

    /// Both starters saw an absent file. Even if both reach publication,
    /// they must return the same identity and leave only that key on disk.
    #[test]
    fn concurrent_initial_publications_share_one_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node_key.json");
        let first = NodeKey::from_seed(&[1; 32]);
        let second = NodeKey::from_seed(&[2; 32]);
        let expected = [first.id(), second.id()];
        let (left, right) = std::thread::scope(|scope| {
            let other = scope.spawn(|| first.publish_initial(&path).unwrap());
            let local = second.publish_initial(&path).unwrap();
            (other.join().unwrap(), local)
        });
        assert!(expected.contains(&left.id()));
        assert_eq!(left.id(), right.id());
        assert_eq!(NodeKey::load(&path).unwrap().id(), left.id());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// A malformed file appearing after the initial read is still an error.
    #[test]
    fn late_corrupt_key_cannot_be_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node_key.json");
        std::fs::write(&path, b"invalid").unwrap();
        assert!(matches!(
            NodeKey::generate().publish_initial(&path),
            Err(NodeKeyError::Format(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), b"invalid");
    }

    /// A dangling link cannot redirect generation into an unrelated path.
    #[cfg(unix)]
    #[test]
    fn first_start_refuses_dangling_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node_key.json");
        let target = dir.path().join("absent");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(matches!(
            NodeKey::load_or_generate(&path),
            Err(NodeKeyError::Io(_))
        ));
        assert!(path.is_symlink());
        assert!(!target.try_exists().unwrap());
    }

    /// The key file is private to its owner, also when it replaces a file
    /// that was not, and no old bytes remain after a shorter write.
    #[cfg(unix)]
    #[test]
    fn saved_key_file_is_owner_only_and_fully_replaced() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("node_key.json");
        let key = NodeKey::from_seed(&[7; 32]);
        std::fs::write(&path, "x".repeat(4096)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        key.save(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), key.to_json());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(NodeKey::load(&path).unwrap().id(), key.id());
        // A directory in the file's place is an I/O error.
        let blocked = dir.path().join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        assert!(matches!(key.save(&blocked), Err(NodeKeyError::Io(_))));
    }

    /// Log output names the node ID, never the private key.
    #[test]
    fn debug_output_never_contains_the_private_key() {
        let key = NodeKey::from_seed(&[7; 32]);
        let debug = format!("{key:?}");
        assert_eq!(debug, format!("NodeKey({})", key.id()));
        assert_eq!(format!("{:?}", key.id()), format!("NodeId({})", key.id()));
        for secret in [
            B64.encode(key.private_key),
            hex::encode(&key.private_key[..32]),
            hex::encode_upper(&key.private_key[..32]),
        ] {
            assert!(!debug.contains(&secret));
        }
    }

    /// Node IDs in JSON are 40 hex characters; anything else is refused.
    #[test]
    fn node_id_json() {
        let id = NodeKey::from_seed(&[7; 32]).id();
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, format!("\"{id}\""));
        assert_eq!(serde_json::from_str::<NodeId>(&json).unwrap(), id);
        for bad in [
            "\"\"",
            "\"abcd\"",
            "\"zz45672041203730a6b339f884ce6d91bb4cc163a7\"",
            "\"724567204120373 a6b339f884ce6d91bb4cc163a7\"",
            "12",
            "null",
        ] {
            assert!(serde_json::from_str::<NodeId>(bad).is_err(), "{bad}");
        }
    }
}
