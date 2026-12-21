//! Authenticated encryption for peer connections (port of
//! `p2p/conn/secret_connection.go`, the STS protocol).
//!
//! Handshake: exchange X25519 ephemeral keys (delimited `BytesValue`s), sort
//! them into a Merlin transcript, derive the ChaCha20-Poly1305 send/receive
//! keys with HKDF-SHA256 from the DH secret, extract a 32-byte challenge from
//! the transcript, and exchange `AuthSigMessage`s (ed25519 signature over the
//! challenge) over the encrypted channel. Data then flows in sealed frames of
//! `4-byte LE length || up to 1024 bytes || zero padding` (1028 bytes) plus a
//! 16-byte tag.

use std::fmt;
use std::io;

use celestia_core_proto::tendermint::{crypto as pbcrypto, p2p as pb};
use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};
use crypto::merlin::Transcript;
use crypto::x25519::SecretKey as XSecretKey;
use hkdf::Hkdf;
use sha2::Sha256;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};

use crate::key::{NodeId, NodeKey};

/// Length prefix inside a frame.
pub const DATA_LEN_SIZE: usize = 4;
/// Maximum plaintext bytes per frame.
pub const DATA_MAX_SIZE: usize = 1024;
/// Plaintext frame size (length prefix + data).
pub const TOTAL_FRAME_SIZE: usize = DATA_MAX_SIZE + DATA_LEN_SIZE;
/// Poly1305 tag size.
pub const AEAD_SIZE_OVERHEAD: usize = 16;
/// Sealed frame size on the wire.
pub const SEALED_FRAME_SIZE: usize = TOTAL_FRAME_SIZE + AEAD_SIZE_OVERHEAD;

/// Max size of a handshake message (Go uses `1024*1024`).
const HANDSHAKE_MAX_MSG: usize = 1024;

const KEY_AND_CHALLENGE_GEN: &[u8] = b"TENDERMINT_SECRET_CONNECTION_KEY_AND_CHALLENGE_GEN";

/// Errors from the SecretConnection handshake or framing.
#[derive(Debug)]
pub enum SecretConnectionError {
    /// I/O error on the underlying stream.
    Io(io::Error),
    /// The remote ephemeral key is a low-order point.
    SmallOrderRemotePubKey,
    /// A handshake message did not decode.
    Decode(String),
    /// The remote key is not ed25519.
    UnsupportedKey(String),
    /// The remote signature over the challenge did not verify.
    ChallengeVerificationFailed,
    /// The remote identity key is unsafe to admit as a new authority.
    InvalidRemoteAuthenticationKey(crypto::ed25519::Error),
}

impl fmt::Display for SecretConnectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::SmallOrderRemotePubKey => {
                f.write_str("detected low order point from remote peer")
            }
            Self::Decode(e) => write!(f, "handshake decode: {e}"),
            Self::UnsupportedKey(e) => write!(f, "expected ed25519 pubkey, got {e}"),
            Self::ChallengeVerificationFailed => f.write_str("challenge verification failed"),
            Self::InvalidRemoteAuthenticationKey(e) => {
                write!(f, "invalid remote authentication key: {e}")
            }
        }
    }
}

impl std::error::Error for SecretConnectionError {}

impl From<io::Error> for SecretConnectionError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn verify_remote_auth(
    public_key: &[u8; 32],
    challenge: &[u8; 32],
    signature: &[u8],
) -> Result<(), SecretConnectionError> {
    crypto::ed25519::validate_authority_key(public_key)
        .map_err(SecretConnectionError::InvalidRemoteAuthenticationKey)?;
    let signature = <[u8; 64]>::try_from(signature)
        .map_err(|_| SecretConnectionError::ChallengeVerificationFailed)?;
    if !crypto::ed25519::verify(public_key, challenge, &signature) {
        return Err(SecretConnectionError::ChallengeVerificationFailed);
    }
    Ok(())
}

/// `google.protobuf.BytesValue`.
#[derive(Clone, PartialEq, prost::Message)]
struct BytesValue {
    #[prost(bytes = "vec", tag = "1")]
    value: Vec<u8>,
}

/// Append a protobuf uvarint.
pub fn put_uvarint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "truncation intended: low 7 bits plus continuation bit"
        )]
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "v is below 0x80 here, so it fits in a byte"
    )]
    buf.push(v as u8);
}

/// Length-delimited protobuf encoding (`protoio.NewDelimitedWriter`).
#[must_use]
pub fn encode_delimited<M: prost::Message>(m: &M) -> Vec<u8> {
    let body = m.encode_to_vec();
    let mut out = Vec::with_capacity(body.len() + 5);
    put_uvarint(&mut out, body.len() as u64);
    out.extend_from_slice(&body);
    out
}

fn uvarint_overflow() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "binary: varint overflows a 64-bit integer",
    )
}

/// Read a uvarint byte by byte (Go's `binary.ReadUvarint`); returns the value
/// and the number of bytes consumed.
pub async fn read_uvarint<R: ByteRead + ?Sized>(r: &mut R) -> io::Result<(u64, usize)> {
    let mut x: u64 = 0;
    let mut s: u32 = 0;
    for i in 0..10 {
        let mut b = [0u8; 1];
        r.read_exact_bytes(&mut b).await?;
        let b = b[0];
        if b < 0x80 {
            if i == 9 && b > 1 {
                return Err(uvarint_overflow());
            }
            return Ok((x | (u64::from(b) << s), i + 1));
        }
        x |= u64::from(b & 0x7f) << s;
        s += 7;
    }
    Err(uvarint_overflow())
}

/// Read one length-delimited message body of at most `max` bytes
/// (`protoio.NewDelimitedReader(r, max).ReadMsg`). Returns the body and the
/// total number of bytes read.
pub async fn read_delimited<R: ByteRead + ?Sized>(
    r: &mut R,
    max: usize,
) -> io::Result<(Vec<u8>, usize)> {
    let (len, n) = read_uvarint(r).await?;
    let len = usize::try_from(len)
        .ok()
        .filter(|l| i64::try_from(*l).is_ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid out-of-range message length {len}"),
            )
        })?;
    if len > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("message exceeds max size ({len} > {max})"),
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact_bytes(&mut body).await?;
    Ok((body, n + len))
}

/// A byte source with `read_exact`.
pub trait ByteRead: Send {
    /// Fill `buf` completely.
    fn read_exact_bytes(&mut self, buf: &mut [u8]) -> impl Future<Output = io::Result<()>> + Send;
}

/// A byte sink with `write_all` and `flush`.
pub trait ByteWrite: Send {
    /// Write all of `buf`.
    fn write_all_bytes(&mut self, buf: &[u8]) -> impl Future<Output = io::Result<()>> + Send;
    /// Flush buffered data.
    fn flush_bytes(&mut self) -> impl Future<Output = io::Result<()>> + Send;
    /// Close the write side.
    fn shutdown_bytes(&mut self) -> impl Future<Output = io::Result<()>> + Send;
    /// Close without delivering data still queued. Sinks that cannot reset
    /// their transport close the write side as [`Self::shutdown_bytes`] does.
    fn abort_bytes(&mut self) -> impl Future<Output = io::Result<()>> + Send {
        self.shutdown_bytes()
    }
}

/// A [`ByteWrite`] whose [`ByteWrite::abort_bytes`] resets its TCP socket.
///
/// A graceful close queues a FIN behind the unsent data. When the peer has
/// stopped reading, the kernel then keeps the socket and its send buffer
/// (macOS holds them in `LAST_ACK` / `FIN_WAIT_1` with no time limit), so
/// connection churn exhausts the network buffer pool. A zero linger makes
/// the final close send a RST and free the buffer at once.
#[derive(Debug)]
pub struct Abortable<W> {
    inner: W,
    socket: Option<socket2::Socket>,
}

impl<W> Abortable<W> {
    /// Wrap `inner`. `socket` is a handle to the same TCP socket (for
    /// example from [`socket2::SockRef::try_clone`]); `None` makes
    /// `abort_bytes` a plain shutdown.
    #[must_use]
    pub fn new(inner: W, socket: Option<socket2::Socket>) -> Self {
        Self { inner, socket }
    }
}

impl<W: ByteWrite> ByteWrite for Abortable<W> {
    async fn write_all_bytes(&mut self, buf: &[u8]) -> io::Result<()> {
        self.inner.write_all_bytes(buf).await
    }
    async fn flush_bytes(&mut self) -> io::Result<()> {
        self.inner.flush_bytes().await
    }
    async fn shutdown_bytes(&mut self) -> io::Result<()> {
        self.inner.shutdown_bytes().await
    }
    async fn abort_bytes(&mut self) -> io::Result<()> {
        match self.socket.take() {
            // The RST goes out when the last handle to the socket closes.
            Some(socket) => socket.set_linger(Some(std::time::Duration::ZERO)),
            None => self.inner.shutdown_bytes().await,
        }
    }
}

/// Wraps a plain tokio stream half as a [`ByteRead`] / [`ByteWrite`]
/// (unencrypted; used for tests and Go MConnection vectors).
#[derive(Debug)]
pub struct Plain<T>(pub T);

impl<T: AsyncRead + Unpin + Send> ByteRead for Plain<T> {
    async fn read_exact_bytes(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_exact(buf).await.map(|_| ())
    }
}

impl<T: AsyncWrite + Unpin + Send> ByteWrite for Plain<T> {
    async fn write_all_bytes(&mut self, buf: &[u8]) -> io::Result<()> {
        self.0.write_all(buf).await
    }
    async fn flush_bytes(&mut self) -> io::Result<()> {
        self.0.flush().await
    }
    async fn shutdown_bytes(&mut self) -> io::Result<()> {
        self.0.shutdown().await
    }
}

/// A 96-bit nonce whose last 8 bytes are a little-endian counter.
#[derive(Debug, Default)]
struct NonceCounter(u64);

impl NonceCounter {
    fn next(&mut self) -> io::Result<Nonce> {
        let mut n = [0u8; 12];
        n[4..].copy_from_slice(&self.0.to_le_bytes());
        // Go panics on overflow to terminate the session; we error out.
        self.0 = self
            .0
            .checked_add(1)
            .ok_or_else(|| io::Error::other("can't increase nonce without overflow"))?;
        Ok(*Nonce::from_slice(&n))
    }
}

/// The receiving half of a SecretConnection.
pub struct SecretReader<R> {
    inner: R,
    cipher: ChaCha20Poly1305,
    nonce: NonceCounter,
    buf: Vec<u8>,
    pos: usize,
}

impl<R> fmt::Debug for SecretReader<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretReader")
            .field("nonce", &self.nonce.0)
            .finish_non_exhaustive()
    }
}

impl<R: AsyncRead + Unpin + Send> SecretReader<R> {
    /// Read and decrypt one frame into the internal buffer.
    async fn fill(&mut self) -> io::Result<()> {
        let mut sealed = [0u8; SEALED_FRAME_SIZE];
        self.inner.read_exact(&mut sealed).await?;
        let (frame, tag) = sealed.split_at_mut(TOTAL_FRAME_SIZE);
        // Like Go, keep the receive nonce when a frame fails: every later
        // frame then fails too, and a damaged frame cannot be skipped.
        let mut advanced = NonceCounter(self.nonce.0);
        let nonce = advanced.next()?;
        self.cipher
            .decrypt_in_place_detached(&nonce, &[], frame, Tag::from_slice(tag))
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "failed to decrypt SecretConnection",
                )
            })?;
        self.nonce = advanced;
        let len = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
        if len > DATA_MAX_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "chunkLength is greater than dataMaxSize",
            ));
        }
        self.buf.clear();
        self.buf
            .extend_from_slice(&frame[DATA_LEN_SIZE..DATA_LEN_SIZE + len]);
        self.pos = 0;
        Ok(())
    }

    /// Read up to `out.len()` decrypted bytes (one frame at most), like Go's
    /// `SecretConnection.Read`. Returns 0 only for an empty frame.
    pub async fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.buf.len() {
            self.fill().await?;
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl<R: AsyncRead + Unpin + Send> ByteRead for SecretReader<R> {
    async fn read_exact_bytes(&mut self, out: &mut [u8]) -> io::Result<()> {
        let mut filled = 0;
        while filled < out.len() {
            filled += self.read(&mut out[filled..]).await?;
        }
        Ok(())
    }
}

/// The sending half of a SecretConnection.
pub struct SecretWriter<W> {
    inner: W,
    cipher: ChaCha20Poly1305,
    nonce: NonceCounter,
    /// Plaintext frame buffer, reused without zeroing: like Go's
    /// `sendFrame`, the padding after a short chunk keeps stale bytes from
    /// earlier frames (receivers ignore it; kept for byte-exact output).
    frame: [u8; TOTAL_FRAME_SIZE],
}

impl<W> fmt::Debug for SecretWriter<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretWriter")
            .field("nonce", &self.nonce.0)
            .finish_non_exhaustive()
    }
}

impl<W: AsyncWrite + Unpin + Send> SecretWriter<W> {
    /// Seal `data` into frames (Go's `SecretConnection.Write`). Empty data
    /// writes nothing.
    pub fn seal(&mut self, data: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(data.len().div_ceil(DATA_MAX_SIZE) * SEALED_FRAME_SIZE);
        for chunk in data.chunks(DATA_MAX_SIZE) {
            let mut frame = self.frame;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "chunk.len() is at most DATA_MAX_SIZE (1024), so it fits in u32"
            )]
            frame[..DATA_LEN_SIZE].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
            frame[DATA_LEN_SIZE..DATA_LEN_SIZE + chunk.len()].copy_from_slice(chunk);
            self.frame = frame;
            let nonce = self.nonce.next()?;
            let tag = self
                .cipher
                .encrypt_in_place_detached(&nonce, &[], &mut frame)
                .map_err(|_| io::Error::other("encrypt"))?;
            out.extend_from_slice(&frame);
            out.extend_from_slice(&tag);
        }
        Ok(out)
    }
}

impl<W: AsyncWrite + Unpin + Send> ByteWrite for SecretWriter<W> {
    async fn write_all_bytes(&mut self, data: &[u8]) -> io::Result<()> {
        let sealed = self.seal(data)?;
        self.inner.write_all(&sealed).await
    }
    async fn flush_bytes(&mut self) -> io::Result<()> {
        self.inner.flush().await
    }
    async fn shutdown_bytes(&mut self) -> io::Result<()> {
        self.inner.shutdown().await
    }
}

/// An authenticated, encrypted connection.
pub struct SecretConnection<S> {
    /// Receiving half.
    pub reader: SecretReader<ReadHalf<S>>,
    /// Sending half.
    pub writer: SecretWriter<WriteHalf<S>>,
    remote_pubkey: [u8; 32],
}

impl<S> fmt::Debug for SecretConnection<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SecretConnection(remote={})",
            NodeId::from_pubkey(&self.remote_pubkey)
        )
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> SecretConnection<S> {
    /// Perform the handshake with a fresh random ephemeral key
    /// (`MakeSecretConnection`).
    pub async fn handshake(stream: S, node_key: &NodeKey) -> Result<Self, SecretConnectionError> {
        let eph: [u8; 32] = rand::random();
        Self::handshake_with_ephemeral(stream, node_key, eph).await
    }

    /// Perform the handshake with a given X25519 ephemeral private key (test
    /// hook for deterministic vectors; production code uses
    /// [`Self::handshake`]).
    pub async fn handshake_with_ephemeral(
        stream: S,
        node_key: &NodeKey,
        eph_secret: [u8; 32],
    ) -> Result<Self, SecretConnectionError> {
        let (rd, mut wr) = tokio::io::split(stream);

        let secret = XSecretKey::from_bytes(eph_secret);
        let loc_eph_pub = secret.public_key();

        // Exchange ephemeral public keys concurrently.
        let out = encode_delimited(&BytesValue {
            value: loc_eph_pub.to_vec(),
        });
        // `Plain` owns the read half here and gives it back after. A
        // `Plain(&mut rd)` makes this future fail the `Send` check on
        // nightly rustc 2026-12-17 ("higher-ranked lifetime error").
        let mut src = Plain(rd);
        let (w, r) = tokio::join!(
            wr.write_all(&out),
            read_delimited(&mut src, HANDSHAKE_MAX_MSG)
        );
        let Plain(rd) = src;
        w?;
        let (body, _) = r?;
        let bv = celestia_core_proto::gogo_decode::<BytesValue>(body.as_slice())
            .map_err(|e| SecretConnectionError::Decode(e.to_string()))?;
        let mut rem_eph_pub = [0u8; 32];
        let n = bv.value.len().min(32);
        rem_eph_pub[..n].copy_from_slice(&bv.value[..n]);

        let (lo, hi) = if loc_eph_pub < rem_eph_pub {
            (loc_eph_pub, rem_eph_pub)
        } else {
            (rem_eph_pub, loc_eph_pub)
        };
        let mut transcript = Transcript::new(b"TENDERMINT_SECRET_CONNECTION_TRANSCRIPT_HASH");
        transcript.append_message(b"EPHEMERAL_LOWER_PUBLIC_KEY", &lo);
        transcript.append_message(b"EPHEMERAL_UPPER_PUBLIC_KEY", &hi);
        let loc_is_least = loc_eph_pub == lo;

        // Go: `curve25519.X25519` refuses an all-zero secret (a low-order
        // remote key).
        let shared = secret
            .diffie_hellman(&rem_eph_pub)
            .map_err(|_| SecretConnectionError::SmallOrderRemotePubKey)?;
        drop(secret);
        let dh = shared.as_bytes();
        transcript.append_message(b"DH_SECRET", dh);

        let (recv_key, send_key) = derive_secrets(dh, loc_is_least)?;
        let mut challenge = [0u8; 32];
        transcript.challenge_bytes(b"SECRET_CONNECTION_MAC", &mut challenge);

        let mut reader = SecretReader {
            inner: rd,
            cipher: ChaCha20Poly1305::new(Key::from_slice(&recv_key)),
            nonce: NonceCounter::default(),
            buf: Vec::new(),
            pos: 0,
        };
        let mut writer = SecretWriter {
            inner: wr,
            cipher: ChaCha20Poly1305::new(Key::from_slice(&send_key)),
            nonce: NonceCounter::default(),
            frame: [0u8; TOTAL_FRAME_SIZE],
        };

        let sig = node_key.sign(&challenge);
        let auth = pb::AuthSigMessage {
            pub_key: Some(pbcrypto::PublicKey {
                sum: Some(pbcrypto::public_key::Sum::Ed25519(
                    node_key.public_key().to_vec(),
                )),
            }),
            sig: sig.to_vec(),
        };
        let out = encode_delimited(&auth);
        let (w, r) = tokio::join!(
            writer.write_all_bytes(&out),
            read_delimited(&mut reader, HANDSHAKE_MAX_MSG)
        );
        w?;
        let (body, _) = r?;
        let rem = celestia_core_proto::gogo_decode::<pb::AuthSigMessage>(body.as_slice())
            .map_err(|e| SecretConnectionError::Decode(e.to_string()))?;
        let remote_pubkey: [u8; 32] = match rem.pub_key.and_then(|k| k.sum) {
            Some(pbcrypto::public_key::Sum::Ed25519(k)) => {
                k.as_slice().try_into().map_err(|_| {
                    SecretConnectionError::Decode(format!("invalid ed25519 key size {}", k.len()))
                })?
            }
            Some(other) => {
                let name = go_key_type(&other);
                return Err(SecretConnectionError::UnsupportedKey(name.into()));
            }
            None => return Err(SecretConnectionError::Decode("nil PublicKey".into())),
        };
        verify_remote_auth(&remote_pubkey, &challenge, &rem.sig)?;
        Ok(Self {
            reader,
            writer,
            remote_pubkey,
        })
    }
}

impl<S> SecretConnection<S> {
    /// The authenticated remote ed25519 public key.
    #[must_use]
    pub fn remote_pubkey(&self) -> [u8; 32] {
        self.remote_pubkey
    }

    /// The remote node ID.
    #[must_use]
    pub fn remote_id(&self) -> NodeId {
        NodeId::from_pubkey(&self.remote_pubkey)
    }

    /// Split into the receiving and sending halves.
    #[must_use]
    pub fn into_split(self) -> (SecretReader<ReadHalf<S>>, SecretWriter<WriteHalf<S>>) {
        (self.reader, self.writer)
    }
}

/// Go's `%T` name for a key type (`ed25519.PubKey`), as in the
/// unsupported-key error.
fn go_key_type(sum: &pbcrypto::public_key::Sum) -> &'static str {
    match sum {
        pbcrypto::public_key::Sum::Ed25519(_) => "ed25519.PubKey",
        pbcrypto::public_key::Sum::Secp256k1(_) => "secp256k1.PubKey",
        pbcrypto::public_key::Sum::Mldsa65(_) => "mldsa65.PubKey",
    }
}

/// HKDF-SHA256 over the DH secret: 32-byte receive key, 32-byte send key
/// (order swapped when the local ephemeral key is the larger one).
fn derive_secrets(dh: &[u8; 32], loc_is_least: bool) -> io::Result<([u8; 32], [u8; 32])> {
    let hk = Hkdf::<Sha256>::new(None, dh);
    let mut keys: [[u8; 32]; 2] = Default::default();
    hk.expand(KEY_AND_CHALLENGE_GEN, keys.as_flattened_mut())
        .map_err(|_| io::Error::other("invalid HKDF key material length"))?;
    let [a, b] = keys;
    Ok(if loc_is_least { (a, b) } else { (b, a) })
}
#[cfg(test)]
#[path = "secret_connection_tests.rs"]
mod tests;
