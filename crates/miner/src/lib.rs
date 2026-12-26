//! Mines 0101 coins for a node on the same computer.
//!
//! The [`Miner`] asks the node what to mine and hands in what it finds. A
//! [`Crew`] of threads does the hashing, in [`Memory`] made for one mining key.

mod crew;
mod memory;
mod miner;

pub use crew::Crew;
pub use memory::{Memory, Mode, spare_memory};
pub use miner::{Error, Event, Miner, Settings};
