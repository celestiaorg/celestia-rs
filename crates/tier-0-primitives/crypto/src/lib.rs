//! Public-key cryptography primitives for celestia-rs.
//!
//! This crate centralizes Ed25519, ML-DSA-65, secp256k1, and BLS12-381 behavior used by
//! downstream protocol crates, and the X25519 and Merlin primitives of the
//! `CometBFT` secret connection.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// BLS12-381 signature helpers.
pub mod bls12381;
/// `CometBFT` Ed25519 consensus signature helpers.
pub mod ed25519;
/// Merlin transcripts for the `CometBFT` secret connection handshake.
pub mod merlin;
/// `CometBFT` ML-DSA-65 (FIPS 204) consensus signature helpers.
pub mod mldsa65;
/// Order-preserving parallel checks for signature batches.
pub mod parallel;
/// Cosmos SDK secp256k1 account signature helpers.
pub mod secp256k1;
/// X25519 Diffie-Hellman for the `CometBFT` secret connection handshake.
pub mod x25519;
