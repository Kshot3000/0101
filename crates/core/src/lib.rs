//! Consensus rules of the 0101 chain.
//!
//! This crate holds the rules every node must agree on: keys and addresses,
//! payments, the supply schedule and the checks a block must pass on its own.
//! It does no networking, storage or block ordering.

pub mod address;
pub mod amount;
pub mod block;
pub mod emission;
pub mod encoding;
pub mod hash;
pub mod keys;
pub mod merkle;
pub mod network;
pub mod pow;
pub mod state_root;
pub mod transaction;
pub mod utxo;
pub mod validation;
