//! `mempool/cat/block_limits.go` (celestia-core v0.43): what the txs reaped
//! so far use of the app's per-block limits, so that a reap passes over a tx
//! that the app would skip when it builds the proposal.

use celestia_core_proto::abci::{BlockLimits, TxUsage};

/// `reapUsage`.
#[derive(Debug)]
pub(crate) struct ReapUsage {
    limits: BlockLimits,
    total: TxUsage,
}

impl ReapUsage {
    /// `newReapUsage`.
    pub(crate) fn new(limits: BlockLimits) -> Self {
        Self {
            limits,
            total: TxUsage::default(),
        }
    }

    /// Counts `tx` if it stays within every limit, and reports whether it
    /// did. A limit of zero is not checked.
    pub(crate) fn add(&mut self, tx: &TxUsage) -> bool {
        let (total, limits) = (&self.total, &self.limits);
        let next = (|| {
            Some(TxUsage {
                sdk_gas: add_within(total.sdk_gas, tx.sdk_gas, limits.max_sdk_gas)?,
                sdk_messages: add_within(
                    total.sdk_messages,
                    tx.sdk_messages,
                    limits.max_sdk_messages,
                )?,
                zk_proof_messages: add_within(
                    total.zk_proof_messages,
                    tx.zk_proof_messages,
                    limits.max_zk_proof_messages,
                )?,
                ism_signatures: add_within(
                    total.ism_signatures,
                    tx.ism_signatures,
                    limits.max_ism_signatures,
                )?,
            })
        })();
        if let Some(next) = next {
            self.total = next;
        }
        next.is_some()
    }
}

/// `withinLimit`: `used + add`, or `None` past `limit` (zero: no limit, and
/// the sum wraps like Go's).
fn add_within(used: u64, add: u64, limit: u64) -> Option<u64> {
    if limit == 0 {
        return Some(used.wrapping_add(add));
    }
    used.checked_add(add).filter(|sum| *sum <= limit)
}
