//! Store keys for the ICS-07 Tendermint light client.

use celestia_proto::ibc::core::client::v1::Height;

/// `KeyIterateConsensusStatePrefix`.
pub const KEY_ITERATE_CONSENSUS_STATE_PREFIX: &str = "iterateConsensusStates";

/// Prefix a relative key with the client store path.
#[must_use]
pub fn client_key(client_id: &str, suffix: &[u8]) -> Vec<u8> {
    [
        crate::host::client_store_prefix(client_id).as_bytes(),
        suffix,
    ]
    .concat()
}

/// Relative key of a consensus state. Also stored as the iteration index value.
#[must_use]
pub fn consensus_state_key(h: &Height) -> Vec<u8> {
    format!(
        "{}/{}",
        crate::host::KEY_CONSENSUS_STATE_PREFIX,
        crate::host::height_string(h)
    )
    .into_bytes()
}

/// Relative key for the host time when this consensus state was processed.
#[must_use]
pub fn processed_time_key(h: &Height) -> Vec<u8> {
    [consensus_state_key(h).as_slice(), b"/processedTime"].concat()
}

/// Relative key for the host height when this consensus state was processed.
#[must_use]
pub fn processed_height_key(h: &Height) -> Vec<u8> {
    [consensus_state_key(h).as_slice(), b"/processedHeight"].concat()
}

fn big_endian_height(h: &Height) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&h.revision_number.to_be_bytes());
    out[8..].copy_from_slice(&h.revision_height.to_be_bytes());
    out
}

/// Relative index key. Big-endian heights preserve revision and height order.
#[must_use]
pub fn iteration_key(h: &Height) -> Vec<u8> {
    [
        KEY_ITERATE_CONSENSUS_STATE_PREFIX.as_bytes(),
        &big_endian_height(h),
    ]
    .concat()
}
