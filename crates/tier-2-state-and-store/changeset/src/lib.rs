//! Hybrid genesis sync: replays celestia-app changeset bundles into a
//! celestia-rs multi-store and checks the app hash of every height against
//! trusted headers (celestia-app ADR 034, "Hybrid path: verified
//! changesets").
//!
//! A changeset is the ordered list of store writes one block made, as a
//! full node recorded it (`CELESTIA_CHANGESET_OUT`). Replaying the writes
//! in the same order into the same IAVL trees reproduces the same trees and
//! so the same app hash. The applier accepts a height only when that hash
//! equals the app hash of the verified header `h+1`, so the bundle and its
//! host need not be trusted.
//!
//! - [`format`]: the Go recorder's file format (`CSET1`).
//! - [`stream()`]: height-ordered iteration over a bundle directory.
//! - [`expected`]: `expected.tsv`, the trusted app hash per height.
//! - [`applier`]: replays blocks into a [`multistore::Store`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod applier;
pub mod expected;
pub mod format;
mod stream;

pub use format::{
    Block, DecodeError, FILE_MAGIC, FileReader, MAX_FRAME_SIZE, Op, ReadError, StoreDecl,
    StoreInfo, StoreOps, StoreType, Upgrade, decode_block, encode_block, valid_store_name,
    write_frame,
};
pub use stream::{StreamError, apply_upgrade, list_files, stream};
