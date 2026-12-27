//! ICS-02 height ordering and ICS-04 timeout checks.

use celestia_proto::ibc::core::client::v1::Height;

/// `Height.Compare` (revision number first).
#[must_use]
pub fn cmp(a: &Height, b: &Height) -> std::cmp::Ordering {
    (a.revision_number, a.revision_height).cmp(&(b.revision_number, b.revision_height))
}

/// `LT`.
#[must_use]
pub fn lt(a: &Height, b: &Height) -> bool {
    cmp(a, b).is_lt()
}

/// `LTE`.
#[must_use]
pub fn lte(a: &Height, b: &Height) -> bool {
    cmp(a, b).is_le()
}

/// `GT`.
#[must_use]
pub fn gt(a: &Height, b: &Height) -> bool {
    cmp(a, b).is_gt()
}

/// `GTE`.
#[must_use]
pub fn gte(a: &Height, b: &Height) -> bool {
    cmp(a, b).is_ge()
}

/// `IsZero`.
#[must_use]
pub fn is_zero(h: &Height) -> bool {
    h.revision_number == 0 && h.revision_height == 0
}

/// `Timeout.Elapsed` / packet timeout check: a zero height or timestamp
/// never times out; otherwise elapsed once `height >= timeout_height` or
/// `timestamp >= timeout_timestamp`.
#[must_use]
pub fn timeout_elapsed(
    timeout_height: &Height,
    timeout_timestamp: u64,
    height: &Height,
    timestamp: u64,
) -> bool {
    let height_elapsed = !is_zero(timeout_height) && gte(height, timeout_height);
    let ts_elapsed = timeout_timestamp != 0 && timestamp >= timeout_timestamp;
    height_elapsed || ts_elapsed
}
