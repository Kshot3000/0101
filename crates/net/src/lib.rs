//! Encrypted connections between nodes.
//!
//! Blocks and payments are public, but who sends what is not. Encryption keeps
//! those in between from seeing or changing it. Someone who records it today
//! cannot read it with a quantum computer later either.
//!
//! The one who connects sends a new ML-KEM-1024 key. The other one answers with
//! a secret that only the owner of that key can open. The keys for
//! ChaCha20-Poly1305 come from that secret and from everything sent until then,
//! one for each direction. Then each side proves that it has them. All keys
//! exist only for one connection.
//!
//! This does not prove who the other side is. Nodes don't trust each other and
//! check everything themselves. So someone who can redirect the traffic could
//! pose as the other node, but would only learn what any node would.

mod link;

pub use link::{LinkError, MAX_MESSAGE_BYTES, Receiver, Sender, accept, connect};
