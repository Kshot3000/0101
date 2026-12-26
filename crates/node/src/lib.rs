//! What a node does with what it hears from others.

mod hub;
mod message;

pub use hub::{Action, Hub, PeerId, Reason};
pub use message::{MAX_IDS, Message};
