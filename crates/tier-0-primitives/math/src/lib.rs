//! Consensus-compatible port of Go's [`cosmossdk.io/math`] v1.5.3.
//!
//! The Cosmos SDK state machine stores amounts and rates as
//! [`Int`] (256-bit bounded signed integers), [`Uint`] (256-bit bounded
//! unsigned integers) and [`LegacyDec`] (18-decimal fixed point). Rounding,
//! range checks, string formatting and the gogoproto `customtype` binary
//! encoding all affect state and therefore the app hash, so this crate mirrors
//! the Go implementation operation-for-operation.
//!
//! The shared SDK owns these types and their JSON and protobuf codecs.
//! Re-export them here so every keeper uses the same Rust types. The local
//! conformance and property tests still exercise this public interface.
//!
//! [`cosmossdk.io/math`]: https://pkg.go.dev/cosmossdk.io/math@v1.5.3
#![warn(missing_docs)]

pub use cosmos_sdk_math::{
    Int, LEGACY_PRECISION, LegacyDec, MAX_BIT_LEN, MathError, Result, Uint,
    int_json_to_proto_bytes, legacy_dec_json_to_proto_bytes, parse_big_int_text,
};
