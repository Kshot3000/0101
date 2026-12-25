//! The set of unspent outputs: who owns what.

use std::collections::HashMap;

use thiserror::Error;

use crate::transaction::{OutPoint, Transaction, TxOutput};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UtxoEntry {
    pub output: TxOutput,
    /// Position in the block order at which the output was created.
    pub created_at: u64,
    pub is_coinbase: bool,
}

/// Read access to unspent outputs, whatever stores them.
pub trait UtxoView {
    fn get(&self, outpoint: &OutPoint) -> Option<UtxoEntry>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum UtxoError {
    #[error("an input is missing or already spent")]
    MissingInput,
    #[error("an output with this id already exists")]
    DuplicateOutput,
}

/// What a transaction changed, so that it can be reversed exactly when the
/// network settles on a different block order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Undo {
    spent: Vec<(OutPoint, UtxoEntry)>,
    created: Vec<OutPoint>,
}

/// An in-memory set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UtxoSet(HashMap<OutPoint, UtxoEntry>);

impl UtxoView for UtxoSet {
    fn get(&self, outpoint: &OutPoint) -> Option<UtxoEntry> {
        self.0.get(outpoint).copied()
    }
}

impl UtxoSet {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Spends the inputs and adds the outputs. On an error nothing changes.
    /// The transaction must already have passed validation.
    pub fn apply(&mut self, tx: &Transaction, position: u64) -> Result<Undo, UtxoError> {
        let txid = tx.txid();
        let created: Vec<OutPoint> =
            (0..).take(tx.outputs.len()).map(|index| OutPoint { txid, index }).collect();
        if created.iter().any(|outpoint| self.0.contains_key(outpoint)) {
            return Err(UtxoError::DuplicateOutput);
        }

        let mut undo = Undo { spent: Vec::with_capacity(tx.inputs.len()), created: Vec::new() };
        for outpoint in &tx.inputs {
            let Some(entry) = self.0.remove(outpoint) else {
                self.revert(undo);
                return Err(UtxoError::MissingInput);
            };
            undo.spent.push((*outpoint, entry));
        }
        for (outpoint, output) in created.iter().zip(&tx.outputs) {
            let entry =
                UtxoEntry { output: *output, created_at: position, is_coinbase: tx.is_coinbase() };
            self.0.insert(*outpoint, entry);
        }
        undo.created = created;
        Ok(undo)
    }

    /// Reverses [`UtxoSet::apply`]. Undo the most recent change first.
    pub fn revert(&mut self, undo: Undo) {
        for outpoint in &undo.created {
            self.0.remove(outpoint);
        }
        self.0.extend(undo.spent);
    }
}
