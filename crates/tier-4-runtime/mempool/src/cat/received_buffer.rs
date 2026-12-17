//! `mempool/cat/received_buffer.go`: requested txs that arrived ahead of
//! their signer's expected sequence, held until the gap closes.
//!
//! Buffered txs have not been through CheckTx, so the buffer is bounded:
//! total bytes are capped by `max_bytes`, each peer's bytes are capped by
//! `max_bytes_per_peer`, and entries are dropped once they expire
//! (`prune_older_than`) or fall below the signer's expected sequence
//! (`remove_below`). An entry stays charged to the peer that delivered it
//! until it leaves the buffer, also after that peer disconnects, so
//! reconnecting does not give a peer a fresh budget. This is the buffer of
//! celestia-core v0.42.11 (byte cap, expiry and `removeBelow` are from
//! v0.42.9; the per-peer byte budget is from v0.42.11).

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;

use super::{MAX_RECEIVED_BUFFER_SIZE, MAX_REQUESTS_PER_PEER};
use crate::types::{CachedTx, TxInfo, TxKey};

/// `receivedBufferPeerShare`: each peer's byte budget in the buffer is
/// `max_bytes / RECEIVED_BUFFER_PEER_SHARE`, so that no single peer can
/// take the whole buffer and starve out-of-order txs from other peers. The
/// budget is raised to hold at least one max-size tx (see
/// [`ReceivedTxBuffer::new`]).
pub const RECEIVED_BUFFER_PEER_SHARE: i64 = 10;

/// `bufferedTx`.
#[derive(Debug, Clone)]
pub struct BufferedTx {
    /// The tx.
    pub tx: CachedTx,
    /// Its key.
    pub tx_key: TxKey,
    /// Sender info.
    pub tx_info: TxInfo,
    /// Sending peer (P2P ID).
    pub peer_id: String,
    /// Signer sequence.
    pub sequence: u64,
    /// When it was buffered.
    pub added_at: SystemTime,
}

#[derive(Debug, Default)]
struct Inner {
    buffers: HashMap<Vec<u8>, HashMap<u64, BufferedTx>>,
    /// `countByPeer`: txs buffered from each peer.
    count_by_peer: HashMap<String, usize>,
    /// `bytesByPeer`: summed size of the txs buffered from each peer.
    bytes_by_peer: HashMap<String, i64>,
    /// `totalBytes`: summed size of all buffered txs.
    total_bytes: i64,
}

fn tx_size(tx: &CachedTx) -> i64 {
    i64::try_from(tx.len()).unwrap_or(i64::MAX)
}

impl Inner {
    /// `removeIfLocked`: deletes the signer's buffered txs that match and
    /// returns their keys.
    fn remove_if(&mut self, signer: &[u8], matches: impl Fn(&BufferedTx) -> bool) -> Vec<TxKey> {
        let Self {
            buffers,
            count_by_peer,
            bytes_by_peer,
            total_bytes,
        } = self;
        let Some(buf) = buffers.get_mut(signer) else {
            return Vec::new();
        };
        let mut removed = Vec::new();
        buf.retain(|_, entry| {
            if !matches(entry) {
                return true;
            }
            // Release the peer's count and bytes.
            let size = tx_size(&entry.tx);
            if let Some(c) = count_by_peer.get_mut(&entry.peer_id) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    count_by_peer.remove(&entry.peer_id);
                }
            }
            if let Some(b) = bytes_by_peer.get_mut(&entry.peer_id) {
                *b = b.saturating_sub(size);
                if *b <= 0 {
                    bytes_by_peer.remove(&entry.peer_id);
                }
            }
            *total_bytes = total_bytes.saturating_sub(size);
            removed.push(entry.tx_key);
            false
        });
        if buf.is_empty() {
            buffers.remove(signer);
        }
        removed
    }
}

/// `receivedTxBuffer`.
#[derive(Debug)]
pub struct ReceivedTxBuffer {
    inner: Mutex<Inner>,
    /// `maxBytes`: caps the total bytes.
    max_bytes: i64,
    /// `maxBytesPerPeer`: caps each peer's bytes.
    max_bytes_per_peer: i64,
}

impl ReceivedTxBuffer {
    /// `newReceivedTxBuffer`: holds at most `max_bytes` of tx data. Each
    /// peer may buffer `max_bytes / RECEIVED_BUFFER_PEER_SHARE` bytes, but
    /// at least `max_tx_bytes` (one max-size tx) and at most `max_bytes`.
    #[must_use]
    pub fn new(max_bytes: i64, max_tx_bytes: i64) -> Self {
        Self {
            inner: Mutex::default(),
            max_bytes,
            max_bytes_per_peer: (max_bytes / RECEIVED_BUFFER_PEER_SHARE)
                .max(max_tx_bytes)
                .min(max_bytes),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `add`: false for an empty signer, a peer at capacity, a peer's or
    /// the total byte limit exceeded, a duplicate sequence or a full
    /// signer buffer.
    pub fn add(
        &self,
        signer: &[u8],
        seq: u64,
        tx: CachedTx,
        tx_key: TxKey,
        tx_info: TxInfo,
        peer_id: &str,
    ) -> bool {
        if signer.is_empty() {
            return false;
        }
        let mut s = self.lock();
        if s.count_by_peer.get(peer_id).copied().unwrap_or(0) >= MAX_REQUESTS_PER_PEER {
            return false;
        }
        let size = tx_size(&tx);
        let peer_bytes = s.bytes_by_peer.get(peer_id).copied().unwrap_or(0);
        if peer_bytes.saturating_add(size) > self.max_bytes_per_peer {
            return false;
        }
        if s.total_bytes.saturating_add(size) > self.max_bytes {
            return false;
        }
        if let Some(buf) = s.buffers.get(signer)
            && (buf.contains_key(&seq) || buf.len() >= MAX_RECEIVED_BUFFER_SIZE)
        {
            return false;
        }
        s.buffers.entry(signer.to_vec()).or_default().insert(
            seq,
            BufferedTx {
                tx,
                tx_key,
                tx_info,
                peer_id: peer_id.to_owned(),
                sequence: seq,
                added_at: SystemTime::now(),
            },
        );
        *s.count_by_peer.entry(peer_id.to_owned()).or_default() += 1;
        *s.bytes_by_peer.entry(peer_id.to_owned()).or_default() += size;
        s.total_bytes += size;
        true
    }

    /// `get`.
    #[must_use]
    pub fn get(&self, signer: &[u8], seq: u64) -> Option<BufferedTx> {
        if signer.is_empty() {
            return None;
        }
        self.lock()
            .buffers
            .get(signer)
            .and_then(|b| b.get(&seq))
            .cloned()
    }

    /// `removeLowerSeqs`: drops every buffered tx with sequence `<= seq`.
    pub fn remove_lower_seqs(&self, signer: &[u8], seq: u64) {
        if signer.is_empty() {
            return;
        }
        self.lock().remove_if(signer, |e| e.sequence <= seq);
    }

    /// `removeBelow`: drops every buffered tx with sequence `< seq` and
    /// returns their keys. Such txs can never be applied once the signer's
    /// expected sequence has reached `seq`.
    pub fn remove_below(&self, signer: &[u8], seq: u64) -> Vec<TxKey> {
        if signer.is_empty() {
            return Vec::new();
        }
        self.lock().remove_if(signer, |e| e.sequence < seq)
    }

    /// `pruneOlderThan`: drops every tx buffered before `cutoff` and
    /// returns their keys.
    pub fn prune_older_than(&self, cutoff: SystemTime) -> Vec<TxKey> {
        let mut s = self.lock();
        let signers: Vec<Vec<u8>> = s.buffers.keys().cloned().collect();
        let mut removed = Vec::new();
        for signer in signers {
            removed.extend(s.remove_if(&signer, |e| e.added_at < cutoff));
        }
        removed
    }

    /// `signerKeys`.
    #[must_use]
    pub fn signer_keys(&self) -> Vec<Vec<u8>> {
        self.lock().buffers.keys().cloned().collect()
    }

    /// `countForPeer`.
    #[must_use]
    pub fn count_for_peer(&self, peer_id: &str) -> usize {
        self.lock().count_by_peer.get(peer_id).copied().unwrap_or(0)
    }

    /// `bytesForPeer`.
    #[must_use]
    pub fn bytes_for_peer(&self, peer_id: &str) -> i64 {
        self.lock().bytes_by_peer.get(peer_id).copied().unwrap_or(0)
    }

    /// `size`: the number of buffered txs and their total bytes.
    #[must_use]
    pub fn size(&self) -> (usize, i64) {
        let s = self.lock();
        (s.buffers.values().map(HashMap::len).sum(), s.total_bytes)
    }

    /// Makes every entry `by` older.
    #[cfg(test)]
    pub(crate) fn age_all(&self, by: std::time::Duration) {
        for buf in self.lock().buffers.values_mut() {
            for e in buf.values_mut() {
                e.added_at -= by;
            }
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::type_complexity,
    clippy::needless_range_loop,
    reason = "test code ported from Go: keeps Go's int casts, nested types and index loops"
)]
mod tests {
    use super::*;

    fn mk(name: &str) -> (CachedTx, TxKey) {
        let tx = CachedTx::new(name.as_bytes().to_vec());
        let k = tx.key();
        (tx, k)
    }

    #[test]
    fn add_and_get() {
        let buf = ReceivedTxBuffer::new(i64::MAX, i64::MAX);
        let (tx, key) = mk("tx1");
        let info = TxInfo {
            sender_id: 1,
            ..TxInfo::default()
        };
        assert!(buf.add(b"signer1", 5, tx.clone(), key, info, "peer1"));
        let got = buf.get(b"signer1", 5).unwrap();
        assert_eq!(got.tx, tx);
        assert_eq!(got.tx_key, key);
        assert_eq!(got.sequence, 5);
        assert_eq!(got.peer_id, "peer1");
        assert!(buf.get(b"signer2", 5).is_none());
        assert!(buf.get(b"signer1", 6).is_none());
        assert!(buf.get(b"", 5).is_none());
    }

    #[test]
    fn duplicates_and_empty_signer() {
        let buf = ReceivedTxBuffer::new(i64::MAX, i64::MAX);
        let (tx1, k1) = mk("tx1");
        let (tx2, k2) = mk("tx2");
        assert!(buf.add(b"signer1", 5, tx1.clone(), k1, TxInfo::default(), "peer1"));
        assert!(!buf.add(b"signer1", 5, tx2, k2, TxInfo::default(), "peer2"));
        assert_eq!(buf.get(b"signer1", 5).unwrap().tx, tx1);
        assert!(!buf.add(b"", 5, tx1, k1, TxInfo::default(), "peer1"));
    }

    #[test]
    fn max_buffer_per_signer() {
        let buf = ReceivedTxBuffer::new(i64::MAX, i64::MAX);
        for i in 0..MAX_RECEIVED_BUFFER_SIZE as u64 {
            let (tx, k) = mk(&format!("tx{i}"));
            let peer = format!("peer{}", i % 10);
            assert!(buf.add(b"signer1", i + 100, tx, k, TxInfo::default(), &peer));
        }
        let (tx, k) = mk("overflow");
        assert!(!buf.add(
            b"signer1",
            200,
            tx.clone(),
            k,
            TxInfo::default(),
            "peer-new"
        ));
        assert!(buf.add(b"signer2", 100, tx, k, TxInfo::default(), "peer-new"));
    }

    #[test]
    fn max_buffer_per_peer() {
        let buf = ReceivedTxBuffer::new(i64::MAX, i64::MAX);
        for i in 0..MAX_REQUESTS_PER_PEER as u64 {
            let (tx, k) = mk(&format!("tx{i}"));
            let signer = format!("signer{i}");
            assert!(buf.add(
                signer.as_bytes(),
                i + 100,
                tx,
                k,
                TxInfo::default(),
                "peer1"
            ));
        }
        assert_eq!(buf.count_for_peer("peer1"), MAX_REQUESTS_PER_PEER);
        let (tx, k) = mk("overflow");
        assert!(!buf.add(
            b"new-signer",
            200,
            tx.clone(),
            k,
            TxInfo::default(),
            "peer1"
        ));
        assert!(buf.add(b"new-signer", 200, tx, k, TxInfo::default(), "peer2"));
    }

    #[test]
    fn remove_lower_seqs() {
        let buf = ReceivedTxBuffer::new(i64::MAX, i64::MAX);
        for seq in [5u64, 6, 7, 10] {
            let (tx, k) = mk(&format!("tx{seq}"));
            assert!(buf.add(b"signer1", seq, tx, k, TxInfo::default(), "peer1"));
        }
        buf.remove_lower_seqs(b"signer1", 6);
        assert!(buf.get(b"signer1", 5).is_none());
        assert!(buf.get(b"signer1", 6).is_none());
        assert!(buf.get(b"signer1", 7).is_some());
        assert_eq!(buf.count_for_peer("peer1"), 2);
        buf.remove_lower_seqs(b"signer1", 10);
        assert!(buf.signer_keys().is_empty());
        assert_eq!(buf.count_for_peer("peer1"), 0);
    }

    fn sized(tag: u8, len: usize) -> (CachedTx, TxKey) {
        let mut bytes = vec![0u8; len];
        bytes[0] = tag;
        let tx = CachedTx::new(bytes);
        let k = tx.key();
        (tx, k)
    }

    #[test]
    fn total_bytes_are_capped_over_all_signers_and_peers() {
        // Per-peer budget: max(250 / 10, 100) = 100.
        let buf = ReceivedTxBuffer::new(250, 100);
        for i in 0..2u8 {
            let (tx, k) = sized(i, 100);
            let signer = [b's', i];
            let peer = format!("peer{i}");
            assert!(buf.add(&signer, 1, tx, k, TxInfo::default(), &peer));
        }
        assert_eq!(buf.size(), (2, 200));
        // 100 more bytes do not fit, whoever sends them for whichever signer.
        let (tx, k) = sized(9, 100);
        assert!(!buf.add(b"s9", 1, tx, k, TxInfo::default(), "peer9"));
        assert_eq!(buf.size(), (2, 200));
        assert_eq!(buf.count_for_peer("peer9"), 0);
        assert_eq!(buf.bytes_for_peer("peer9"), 0);
        assert!(!buf.signer_keys().contains(&b"s9".to_vec()));
        // 50 bytes do: the limit is inclusive.
        let (tx, k) = sized(9, 50);
        assert!(buf.add(b"s9", 1, tx, k, TxInfo::default(), "peer9"));
        assert_eq!(buf.size(), (3, 250));
        // Released bytes can be used again.
        buf.remove_lower_seqs(&[b's', 0], 1);
        assert_eq!(buf.size(), (2, 150));
        let (tx, k) = sized(7, 100);
        assert!(buf.add(b"s7", 1, tx, k, TxInfo::default(), "peer7"));
        assert_eq!(buf.size(), (3, 250));
    }

    #[test]
    fn peer_byte_budget_is_a_share_of_the_buffer() {
        // Per-peer budget: 1000 / 10 = 100 (more than one 40-byte tx).
        let buf = ReceivedTxBuffer::new(1000, 40);
        for i in 0..2u8 {
            let (tx, k) = sized(i, 40);
            assert!(buf.add(&[b's', i], 1, tx, k, TxInfo::default(), "greedy"));
        }
        assert_eq!(buf.bytes_for_peer("greedy"), 80);
        let (tx, k) = sized(2, 40);
        assert!(!buf.add(b"s2", 1, tx.clone(), k, TxInfo::default(), "greedy"));
        assert_eq!(buf.bytes_for_peer("greedy"), 80);
        // Another peer still has its own budget.
        assert!(buf.add(b"s2", 1, tx, k, TxInfo::default(), "other"));
        assert_eq!(buf.size(), (3, 120));
        // Entries that leave the buffer release the peer's budget.
        buf.remove_below(&[b's', 0], 2);
        assert_eq!(buf.bytes_for_peer("greedy"), 40);
        let (tx, k) = sized(3, 40);
        assert!(buf.add(b"s3", 1, tx, k, TxInfo::default(), "greedy"));
    }

    #[test]
    fn peer_byte_budget_bounds() {
        // At least one max-size tx: max(100 / 10, 60) = 60.
        let buf = ReceivedTxBuffer::new(100, 60);
        let (tx, k) = sized(1, 60);
        assert!(buf.add(b"a", 1, tx, k, TxInfo::default(), "peer"));
        let (tx, k) = sized(2, 1);
        assert!(!buf.add(b"b", 1, tx, k, TxInfo::default(), "peer"));
        // At most the whole buffer: min(max(5, 500), 50) = 50.
        let buf = ReceivedTxBuffer::new(50, 500);
        let (tx, k) = sized(1, 51);
        assert!(!buf.add(b"a", 1, tx, k, TxInfo::default(), "peer"));
        let (tx, k) = sized(1, 50);
        assert!(buf.add(b"a", 1, tx, k, TxInfo::default(), "peer"));
    }

    #[test]
    fn rejected_add_leaves_no_empty_signer_entry() {
        let buf = ReceivedTxBuffer::new(10, 100);
        let (tx, k) = sized(1, 11);
        assert!(!buf.add(b"s", 1, tx, k, TxInfo::default(), "peer"));
        assert!(buf.signer_keys().is_empty());
    }

    #[test]
    fn remove_below_keeps_the_given_sequence() {
        let buf = ReceivedTxBuffer::new(1000, 100);
        let mut keys = Vec::new();
        for seq in [5u64, 6, 7] {
            let (tx, k) = sized(seq as u8, 10);
            keys.push(k);
            assert!(buf.add(b"s", seq, tx, k, TxInfo::default(), "peer"));
        }
        assert_eq!(buf.remove_below(b"s", 6), vec![keys[0]]);
        assert!(buf.get(b"s", 5).is_none());
        assert!(buf.get(b"s", 6).is_some());
        assert!(buf.get(b"s", 7).is_some());
        assert_eq!(buf.size(), (2, 20));
        assert_eq!(buf.count_for_peer("peer"), 2);
        assert_eq!(buf.bytes_for_peer("peer"), 20);
        let mut rest = buf.remove_below(b"s", 100);
        rest.sort_unstable();
        let mut want = keys[1..].to_vec();
        want.sort_unstable();
        assert_eq!(rest, want);
        assert!(buf.signer_keys().is_empty());
        assert_eq!(buf.size(), (0, 0));
        assert_eq!(buf.count_for_peer("peer"), 0);
        assert_eq!(buf.bytes_for_peer("peer"), 0);
        // Unknown and empty signers are ignored.
        assert!(buf.remove_below(b"nobody", 1).is_empty());
        assert!(buf.remove_below(b"", 1).is_empty());
    }

    #[test]
    fn prune_older_than_drops_only_old_entries() {
        let buf = ReceivedTxBuffer::new(1000, 100);
        let (tx, old_key) = sized(1, 10);
        assert!(buf.add(b"old", 1, tx, old_key, TxInfo::default(), "peer1"));
        buf.age_all(std::time::Duration::from_secs(60));
        let (tx, k) = sized(2, 20);
        assert!(buf.add(b"new", 1, tx, k, TxInfo::default(), "peer2"));
        let cutoff = SystemTime::now() - std::time::Duration::from_secs(30);
        assert_eq!(buf.prune_older_than(cutoff), vec![old_key]);
        assert_eq!(buf.signer_keys(), vec![b"new".to_vec()]);
        assert_eq!(buf.size(), (1, 20));
        assert_eq!(buf.count_for_peer("peer1"), 0);
        assert_eq!(buf.bytes_for_peer("peer1"), 0);
        assert_eq!(buf.count_for_peer("peer2"), 1);
        assert!(buf.prune_older_than(cutoff).is_empty());
    }
}
