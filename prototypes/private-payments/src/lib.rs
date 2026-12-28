//! Prototype of a private payment: sender, receiver and amounts are hidden, and
//! a proof shows that the payment follows the rules. See the README.

pub mod circuit;
pub mod hash;
pub mod note;
pub mod payment;
pub mod pool;
pub mod proof;
