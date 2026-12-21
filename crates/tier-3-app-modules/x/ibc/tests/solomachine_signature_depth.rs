//! Solo machine signature data nests `Multi` messages to any depth. Go
//! (gogoproto) decodes them without a depth limit, so Rust must too, and
//! must not overflow its stack on a deep input.
#![expect(clippy::unwrap_used, reason = "test code: failures panic")]

use x_ante::pubkey::PubKey;
use x_ante::txview::SigData;
use x_ibc::lightclients::solomachine::{unmarshal_signature_data, verify_signature};

/// Appends a length-delimited field (wire type 2).
fn field(out: &mut Vec<u8>, number: u64, value: &[u8]) {
    let mut key = (number << 3) | 2;
    let mut len = value.len() as u64;
    loop {
        let byte = u8::try_from(key & 0x7f).unwrap();
        key >>= 7;
        if key == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
    loop {
        let byte = u8::try_from(len & 0x7f).unwrap();
        len >>= 7;
        if len == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
    out.extend_from_slice(value);
}

/// `SignatureDescriptor.Data` with `levels` nested `Multi` messages around
/// one `Single` signature.
fn nested(levels: usize) -> Vec<u8> {
    // Single { mode: SIGN_MODE_DIRECT, signature: [7] }
    let single = [0x08, 0x01, 0x12, 0x01, 0x07];
    let mut data = Vec::new();
    field(&mut data, 1, &single);
    for _ in 0..levels {
        let mut multi = Vec::new();
        field(&mut multi, 2, &data); // Multi.signatures
        data.clear();
        field(&mut data, 2, &multi); // Data.multi
    }
    data
}

/// The number of `Multi` levels above the innermost signature.
fn depth(sig: &SigData) -> usize {
    let mut levels = 0;
    let mut current = sig;
    loop {
        match current {
            SigData::Single { signature, .. } => {
                assert_eq!(signature, &[7]);
                return levels;
            }
            SigData::Multi { signatures, .. } => {
                assert_eq!(signatures.len(), 1);
                current = signatures[0].as_ref().unwrap();
                levels += 1;
            }
        }
    }
}

/// Runs `f` on a thread with a 2 MiB stack, the default for Rust threads.
fn on_small_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn_scoped(s, f)
            .unwrap()
            .join()
            .unwrap()
    })
}

// prost's default recursion limit (100 messages, two per level) rejected
// this; Go decodes it.
#[test]
fn signature_data_nested_99_levels_decodes_like_go() {
    let sig = unmarshal_signature_data(&nested(99)).unwrap();
    assert_eq!(depth(&sig), 99);
}

// About 600 KB of input. Decoding, checking and dropping it must not
// overflow a 2 MiB stack.
#[test]
fn deep_signature_data_does_not_overflow_the_stack() {
    let levels = 100_000;
    let bytes = nested(levels);
    on_small_stack(|| {
        let sig = unmarshal_signature_data(&bytes).unwrap();
        assert_eq!(depth(&sig), levels);
        // A single key rejects multi signature data, like Go.
        let key = PubKey::Ed25519(vec![1; 32]);
        assert!(verify_signature(&key, b"sign bytes", &sig).is_err());
    });
}
