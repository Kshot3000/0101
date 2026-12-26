//! A wallet for 0101 coins.
//!
//! It keeps the secret from which all keys are derived, and asks a node on the
//! same computer which coins they own. The node never gets to see a key.

mod phrase;
mod plan;
mod secret;
mod wallet;

pub use phrase::{PhraseError, WORDS, from_phrase, to_phrase};
pub use plan::{GAP, Plan, PlanError, Target};
pub use secret::Cost;
pub use wallet::{Error, NodeLink, READY, Sent, State, View, Wallet, new_secret};
