//! Merlin transcripts for the secret connection handshake:
//! `crypto::merlin` against the `merlin` 3 crate it replaced.
//!
//! Input: an app label, then a script of operations, each
//! `[kind, label length, label..., length (u16 le), message...]`: kind
//! bit 0 picks `append_message` (the message bytes follow) or
//! `challenge_bytes` (of `length` bytes, at most 2048); kind bit 1 clones
//! the transcripts first and continues with the clones. Lengths cross the
//! STROBE block boundary (166 bytes) freely.
//!
//! Checked beyond "does not panic": every challenge has the same bytes
//! as `merlin` 3's.
#![no_main]

use crypto::merlin::Transcript;
use libfuzzer_sys::fuzz_target;

/// The most operations one input runs.
const OPS_MAX: usize = 64;
/// The longest challenge one operation asks for.
const CHALLENGE_BYTES_MAX: usize = 2048;

/// `merlin` 3 takes `&'static [u8]` labels; the fuzzer's labels come from
/// a fixed table of every length up to 255, cut from one static buffer.
static LABELS: [u8; 255] = {
    let mut b = [0u8; 255];
    let mut i = 0;
    while i < 255 {
        b[i] = i as u8;
        i += 1;
    }
    b
};

fn take<'a>(data: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if data.len() < n {
        return None;
    }
    let (head, tail) = data.split_at(n);
    *data = tail;
    Some(head)
}

fuzz_target!(|input: &[u8]| {
    let mut data = input;
    let Some(&[app_len]) = take(&mut data, 1) else {
        return;
    };
    // App labels and op labels are slices of LABELS, so both sides see the
    // same bytes; the start offset varies the content as well as length.
    let app_label = &LABELS[..usize::from(app_len) % 255];
    let mut ours = Transcript::new(app_label);
    let mut theirs = merlin::Transcript::new(app_label);
    for _ in 0..OPS_MAX {
        let Some(&[kind, label_len]) = take(&mut data, 2) else {
            return;
        };
        let start = usize::from(kind >> 2) % 64;
        let end = (start + usize::from(label_len)).min(LABELS.len());
        let label: &'static [u8] = &LABELS[start..end];
        let Some(len) = take(&mut data, 2) else {
            return;
        };
        let len = usize::from(u16::from_le_bytes([len[0], len[1]]));
        if kind & 2 != 0 {
            ours = ours.clone();
            theirs = theirs.clone();
        }
        if kind & 1 == 0 {
            let n = len.min(data.len());
            let msg = take(&mut data, n).unwrap_or_default();
            ours.append_message(label, msg);
            theirs.append_message(label, msg);
        } else {
            let n = len % (CHALLENGE_BYTES_MAX + 1);
            let mut a = vec![0u8; n];
            let mut b = vec![0u8; n];
            ours.challenge_bytes(label, &mut a);
            theirs.challenge_bytes(label, &mut b);
            assert_eq!(a, b);
        }
    }
});
