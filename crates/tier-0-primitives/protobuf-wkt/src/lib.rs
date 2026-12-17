//! The `google.protobuf` well-known types with [`serde`] implementations
//! that follow the protobuf JSON mapping.
//!
//! This is `pbjson-types` 0.7.0 (MIT, Copyright (c) 2020 InfluxData; see
//! `LICENSE-MIT-pbjson`) brought in-house so the workspace no longer
//! depends on Chrono (RUSTSEC-2026-0543). `src/gen/` is pbjson-types'
//! build-script output, committed unchanged. Every module except
//! `timestamp` is copied unchanged. `timestamp` reimplements Chrono's
//! RFC 3339 formatting and parsing as pbjson-types used them, so JSON
//! output and accepted input are the same as before (see
//! `tests/timestamp_vectors.rs`).

#![allow(
    missing_docs,
    clippy::all,
    clippy::pedantic,
    rustdoc::all,
    reason = "copied unchanged from pbjson-types, kept as upstream wrote it"
)]

#[allow(
    unused_imports,
    clippy::redundant_static_lifetimes,
    clippy::redundant_closure,
    clippy::redundant_field_names,
    clippy::clone_on_ref_ptr,
    clippy::enum_variant_names,
    clippy::use_self,
    clippy::allow_attributes_without_reason,
    reason = "src/gen is pbjson-types build-script output, committed unchanged"
)]
mod pb {
    pub mod google {
        pub mod protobuf {
            include!("gen/google.protobuf.rs");
            include!("gen/google.protobuf.serde.rs");
        }
    }
}

mod duration;
mod list_value;
mod null_value;
mod r#struct;
mod timestamp;
pub mod value;
mod wrappers;

pub use pb::google::protobuf::*;
