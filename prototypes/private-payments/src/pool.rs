//! What every node would keep about private coins. A stand-in for tests: it
//! holds everything in memory and does not know about blocks.

use std::collections::BTreeSet;

use crate::{
    circuit::DEPTH,
    hash::{Digest, compress, to_bytes},
    payment::PrivatePayment,
};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PoolError {
    #[error("the tree of notes that the payment refers to is not known")]
    UnknownRoot,
    #[error("a note was already spent")]
    Spent,
    #[error("the proof is wrong")]
    Proof,
    #[error("more coins would leave the pool than are in it")]
    Empty,
    #[error("the tree of notes is full")]
    Full,
}

#[derive(Default)]
pub struct Pool {
    notes: Vec<Digest>,
    roots: BTreeSet<[u8; 32]>,
    spent: BTreeSet<[u8; 32]>,
    /// All coins inside. Everyone can see this number, and no more can ever leave.
    /// So even a mistake in the proofs cannot raise the number of coins overall.
    balance: u64,
}

impl Pool {
    pub fn balance(&self) -> u64 {
        self.balance
    }

    pub fn notes(&self) -> &[Digest] {
        &self.notes
    }

    /// The hashes next to the way from a note to the root, and the root.
    pub fn path(&self, position: u32) -> ([Digest; DEPTH], Digest) {
        let mut index = position as usize;
        let mut level = self.notes.clone();
        let mut empty = Digest::default();
        let siblings = std::array::from_fn(|_| {
            let sibling = level.get(index ^ 1).copied().unwrap_or(empty);
            level = level
                .chunks(2)
                .map(|pair| compress(&pair[0], pair.get(1).unwrap_or(&empty)))
                .collect();
            empty = compress(&empty, &empty);
            index /= 2;
            sibling
        });
        (siblings, level.first().copied().unwrap_or(empty))
    }

    pub fn root(&self) -> Digest {
        self.path(0).1
    }

    /// For a test of the balance: accepts a tree that this pool never had.
    pub fn trust_root(&mut self, root: Digest) {
        self.roots.insert(to_bytes(&root));
    }

    pub fn add(&mut self, payment: &PrivatePayment) -> Result<(), PoolError> {
        // Every root the pool ever had counts, including the empty tree's.
        let root = to_bytes(&payment.root);
        if !self.roots.contains(&root) && payment.root != self.root() {
            return Err(PoolError::UnknownRoot);
        }
        let spent = payment.nullifiers.each_ref().map(to_bytes);
        if spent.iter().any(|nullifier| self.spent.contains(nullifier)) {
            return Err(PoolError::Spent);
        }
        if !payment.is_valid() {
            return Err(PoolError::Proof);
        }
        let balance = self.balance.checked_add(payment.value_in);
        let leaving = payment.value_out.checked_add(payment.fee);
        let balance = balance
            .zip(leaving)
            .and_then(|(balance, leaving)| balance.checked_sub(leaving))
            .ok_or(PoolError::Empty)?;
        if self.notes.len() as u64 + 2 > 1 << DEPTH {
            return Err(PoolError::Full);
        }
        self.balance = balance;
        self.spent.extend(spent);
        self.roots.insert(to_bytes(&self.root()));
        self.notes.extend(payment.commitments);
        self.roots.insert(to_bytes(&self.root()));
        Ok(())
    }
}
