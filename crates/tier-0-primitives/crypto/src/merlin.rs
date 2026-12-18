//! Merlin transcripts (<https://merlin.cool>) for the `CometBFT` secret
//! connection.
//!
//! celestia-core binds the handshake with curve25519-voi's
//! `primitives/merlin`: a STROBE-128 duplex over Keccak-f\[1600\]. This
//! module implements the three operations the handshake uses
//! (`NewTranscript`, `AppendMessage`, `ExtractBytes`) and the STROBE
//! subset under them (`meta-AD`, `AD`, `PRF`), over RustCrypto's
//! `keccak` permutation.
//!
//! Evidence of equivalence: merlin's published transcripts, vectors from
//! Go (`conformance/fixtures/crypto/merlin.json`), property tests against
//! the `merlin` 3 crate (`tests/merlin_reference.rs`), a libFuzzer target
//! (`fuzz/fuzz_targets/merlin.rs`) and the `c_merlin` differential op
//! against the Go oracle (`crates/fuzz-diff`).

use zeroize::{Zeroize, ZeroizeOnDrop};

/// STROBE-128's rate in bytes: `200 - 2 * 128 / 8 - 2`.
const STROBE_R: u8 = 166;
const _: () = assert!(STROBE_R as usize + 2 <= STATE_BYTES);

/// Size in bytes of the Keccak-f\[1600\] state: 25 lanes of 8 bytes.
const STATE_BYTES: usize = 200;
const _: () = assert!(STATE_BYTES == 25 * 8);

const FLAG_I: u8 = 1;
const FLAG_A: u8 = 1 << 1;
const FLAG_C: u8 = 1 << 2;
const FLAG_M: u8 = 1 << 4;

/// Merlin's protocol label (`merlinProtocolLabel`).
const MERLIN_PROTOCOL_LABEL: &[u8] = b"Merlin v1.0";
/// The label of the domain separator message (`domainSeparatorLabel`).
const DOMAIN_SEPARATOR_LABEL: &[u8] = b"dom-sep";

/// The STROBE-128 operations a Merlin transcript uses. `T` (transport)
/// and `K` (key) operations are not used and not implemented.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
struct Strobe128 {
    state: [u8; STATE_BYTES],
    /// Next byte of the rate to absorb into or squeeze from.
    pos: u8,
    /// `pos + 1` at the start of the current operation (0 after a block).
    pos_begin: u8,
}

impl Strobe128 {
    fn new(protocol_label: &[u8]) -> Self {
        let mut state = [0u8; STATE_BYTES];
        state[0..6].copy_from_slice(&[1, STROBE_R + 2, 1, 0, 1, 96]);
        state[6..18].copy_from_slice(b"STROBEv1.0.2");
        permute(&mut state);
        let mut strobe = Self {
            state,
            pos: 0,
            pos_begin: 0,
        };
        strobe.meta_ad(protocol_label);
        strobe
    }

    /// Start a `meta-AD` operation and absorb `data`.
    fn meta_ad(&mut self, data: &[u8]) {
        self.begin_op(FLAG_M | FLAG_A);
        self.absorb(data);
    }

    /// Continue the current `meta-AD` operation with more `data`.
    fn meta_ad_more(&mut self, data: &[u8]) {
        self.absorb(data);
    }

    /// Start an `AD` operation and absorb `data`.
    fn ad(&mut self, data: &[u8]) {
        self.begin_op(FLAG_A);
        self.absorb(data);
    }

    /// Start a `PRF` operation and squeeze `out.len()` bytes.
    fn prf(&mut self, out: &mut [u8]) {
        self.begin_op(FLAG_I | FLAG_A | FLAG_C);
        self.squeeze(out);
    }

    fn begin_op(&mut self, flags: u8) {
        let old_begin = self.pos_begin;
        // `pos < STROBE_R` between operations, so `pos + 1` fits a byte.
        self.pos_begin = self.pos + 1;
        self.absorb(&[old_begin, flags]);
        // `C` operations start on a fresh block.
        if flags & FLAG_C != 0 && self.pos != 0 {
            self.run_f();
        }
    }

    fn run_f(&mut self) {
        self.state[usize::from(self.pos)] ^= self.pos_begin;
        self.state[usize::from(self.pos) + 1] ^= 0x04;
        self.state[usize::from(STROBE_R) + 1] ^= 0x80;
        permute(&mut self.state);
        self.pos = 0;
        self.pos_begin = 0;
    }

    fn absorb(&mut self, data: &[u8]) {
        for byte in data {
            self.state[usize::from(self.pos)] ^= byte;
            self.advance();
        }
    }

    fn squeeze(&mut self, out: &mut [u8]) {
        for byte in out {
            let i = usize::from(self.pos);
            *byte = self.state[i];
            self.state[i] = 0;
            self.advance();
        }
    }

    fn advance(&mut self) {
        self.pos += 1;
        if self.pos == STROBE_R {
            self.run_f();
        }
        debug_assert!(self.pos < STROBE_R);
    }
}

/// Keccak-f\[1600\] over the state's bytes, read as 25 little-endian lanes.
fn permute(state: &mut [u8; STATE_BYTES]) {
    let mut lanes = [0u64; 25];
    for (lane, bytes) in lanes.iter_mut().zip(state.as_chunks::<8>().0) {
        *lane = u64::from_le_bytes(*bytes);
    }
    keccak::f1600(&mut lanes);
    for (lane, bytes) in lanes.iter().zip(state.as_chunks_mut::<8>().0) {
        *bytes = lane.to_le_bytes();
    }
    lanes.zeroize();
}

/// The little-endian 32-bit length Merlin frames every message and
/// challenge with. Go panics past `u32::MAX` bytes; so does this.
fn le32_len(len: usize) -> [u8; 4] {
    let len = u32::try_from(len);
    assert!(len.is_ok(), "merlin: length exceeds 32 bits");
    len.unwrap_or(u32::MAX).to_le_bytes()
}

/// A Merlin transcript (curve25519-voi `merlin.Transcript`).
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct Transcript {
    strobe: Strobe128,
}

impl Transcript {
    /// `merlin.NewTranscript(label)`.
    #[must_use]
    pub fn new(label: &[u8]) -> Self {
        let mut t = Self {
            strobe: Strobe128::new(MERLIN_PROTOCOL_LABEL),
        };
        t.append_message(DOMAIN_SEPARATOR_LABEL, label);
        t
    }

    /// `AppendMessage(label, message)`:
    /// `meta-AD(label || le32(len(message)))`, then `AD(message)`.
    pub fn append_message(&mut self, label: &[u8], message: &[u8]) {
        let len = le32_len(message.len());
        self.strobe.meta_ad(label);
        self.strobe.meta_ad_more(&len);
        self.strobe.ad(message);
    }

    /// `ExtractBytes(out, label)`:
    /// `meta-AD(label || le32(len(out)))`, then `PRF` into `out`.
    pub fn challenge_bytes(&mut self, label: &[u8], out: &mut [u8]) {
        let len = le32_len(out.len());
        self.strobe.meta_ad(label);
        self.strobe.meta_ad_more(&len);
        self.strobe.prf(out);
    }
}

impl core::fmt::Debug for Transcript {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Transcript(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// merlin's `equivalence_simple`, also curve25519-voi's
    /// `TestSimpleTranscript`.
    #[test]
    fn simple_transcript() {
        let mut t = Transcript::new(b"test protocol");
        t.append_message(b"some label", b"some data");
        let mut c = [0u8; 32];
        t.challenge_bytes(b"challenge", &mut c);
        assert_eq!(
            hex::encode(c),
            "d5a21972d0d5fe320c0d263fac7fffb8145aa640af6e9bca177c03c7efcf0615"
        );
    }

    /// merlin's `equivalence_complex`, also curve25519-voi's
    /// `TestComplexTranscript`: crosses many STROBE blocks.
    #[test]
    fn complex_transcript() {
        let mut t = Transcript::new(b"test protocol");
        t.append_message(b"step1", b"some data");
        let data = [99u8; 1024];
        let mut c = [0u8; 32];
        for _ in 0..32 {
            t.challenge_bytes(b"challenge", &mut c);
            t.append_message(b"bigdata", &data);
            t.append_message(b"challengedata", &c);
        }
        assert_eq!(
            hex::encode(c),
            "a8c933f54fae76e3f9bea93648c1308e7dfa2152dd51674ff3ca438351cf003c"
        );
    }
}
