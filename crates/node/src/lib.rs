//! The node: follows the chain, shares blocks and payments with other nodes,
//! and serves wallets and miners on the same computer.
//!
//! - [`Hub`] decides what to do with what a node hears. It does no input or
//!   output.
//! - [`Node`] is the running program around it: connections, finding other
//!   nodes, and the control interface.
//! - [`control::Client`] talks to a running node.

mod book;
pub mod command;
mod confine;
pub mod control;
mod directory;
mod hub;
mod incoming;
mod invitation;
mod keys;
mod message;
mod partners;
mod peer;
mod places;
mod program;
mod router;

pub use book::Book;
pub use confine::{Confined, confine};
pub use directory::{Directory, Findings, entrances};
pub use hub::{Action, ChainFiles, Hub, Joining, PeerId, Reason};
pub use invitation::{Invitation, InvitationError, Membership};
pub use keys::{MiningKeys, Pow};
pub use message::{MAX_IDS, Message};
pub use places::{
    DEFAULT_NETWORK, default_listen, first_nodes, network_option, node_folder, wallet_file,
    yes_or_no,
};
pub use program::{Config, KEEP_SIGNATURES, Node, NodeError, start_time};
