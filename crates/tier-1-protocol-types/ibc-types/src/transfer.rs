//! ICS-20 wire identifiers, store keys and denomination traces.

use celestia_proto::ibc::applications::transfer::v1::DenomTrace;

/// Default port ID.
pub const PORT_ID: &str = "transfer";
/// ICS-20 version.
pub const VERSION: &str = "ics20-1";
/// IBC denom prefix.
pub const DENOM_PREFIX: &str = "ibc";
/// Key of the bound port ID.
pub const PORT_KEY: &[u8] = &[0x01];
/// Prefix of denom traces.
pub const DENOM_TRACE_KEY: &[u8] = &[0x02];
/// Params key.
pub const PARAMS_KEY: &[u8] = b"params";
/// Prefix of total escrow amounts.
pub const KEY_TOTAL_ESCROW_PREFIX: &str = "totalEscrowForDenom";

/// `TotalEscrowForDenomKey`: `totalEscrowForDenom/<denom>`.
#[must_use]
pub fn total_escrow_for_denom_key(denom: &str) -> Vec<u8> {
    format!("{KEY_TOTAL_ESCROW_PREFIX}/{denom}").into_bytes()
}

/// `GetEscrowAddress`: `sha256("ics20-1" || 0x00 || "<port>/<channel>")[:20]`.
#[must_use]
pub fn escrow_address(port_id: &str, channel_id: &str) -> [u8; 20] {
    let mut pre = VERSION.as_bytes().to_vec();
    pre.push(0);
    pre.extend_from_slice(format!("{port_id}/{channel_id}").as_bytes());
    let h = hash::sha256(&pre);
    let mut out = [0u8; 20];
    out.copy_from_slice(&h[..20]);
    out
}

/// `DenomTrace.GetFullDenomPath`.
#[must_use]
pub fn full_denom_path(t: &DenomTrace) -> String {
    if t.path.is_empty() {
        t.base_denom.clone()
    } else {
        format!("{}/{}", t.path, t.base_denom)
    }
}

/// `DenomTrace.Hash`: sha256 of the full denom path.
#[must_use]
pub fn denom_trace_hash(t: &DenomTrace) -> [u8; 32] {
    hash::sha256(full_denom_path(t).as_bytes())
}

/// `DenomTrace.IBCDenom`: `ibc/<HASH>` for traced denoms, else the base.
#[must_use]
pub fn ibc_denom(t: &DenomTrace) -> String {
    if t.path.is_empty() {
        return t.base_denom.clone();
    }
    let hex = denom_trace_hash(t)
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02X}");
            s
        });
    format!("{DENOM_PREFIX}/{hex}")
}
