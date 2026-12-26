//! The set of unspent outputs: who owns what.

use std::collections::HashMap;

use thiserror::Error;

use crate::{
    encoding::{Decode, DecodeError, Encode, Reader, encode_list},
    transaction::{MAX_TX_COINS, OutPoint, Transaction, TxOutput},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UtxoEntry {
    pub output: TxOutput,
    /// The blue score of the block whose order created the output.
    pub created_at: u64,
    pub is_coinbase: bool,
}

impl Encode for UtxoEntry {
    fn encode(&self, out: &mut Vec<u8>) {
        self.output.encode(out);
        self.created_at.encode(out);
        u8::from(self.is_coinbase).encode(out);
    }
}

impl Decode for UtxoEntry {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            output: TxOutput::decode(input)?,
            created_at: u64::decode(input)?,
            is_coinbase: match u8::decode(input)? {
                0 => false,
                1 => true,
                _ => return Err(DecodeError::Invalid("coinbase mark")),
            },
        })
    }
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

/// What a payment or credit changed, so that it can be reversed exactly when the
/// network settles on a different block order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Undo {
    spent: Vec<(OutPoint, UtxoEntry)>,
    created: Vec<OutPoint>,
}

impl Undo {
    /// The outputs that were spent.
    pub fn spent(&self) -> impl Iterator<Item = OutPoint> {
        self.spent.iter().map(|(outpoint, _)| *outpoint)
    }
}

/// A set of unspent outputs that can change, whatever stores it.
pub trait UtxoStore: UtxoView {
    fn insert(&mut self, outpoint: OutPoint, entry: UtxoEntry);

    fn remove(&mut self, outpoint: &OutPoint) -> Option<UtxoEntry>;

    /// Spends the inputs and adds the outputs. On an error nothing changes.
    /// The payment must already have passed validation.
    fn apply(&mut self, tx: &Transaction, position: u64) -> Result<Undo, UtxoError> {
        let txid = tx.txid();
        let created: Vec<OutPoint> =
            (0..).take(tx.outputs.len()).map(|index| OutPoint { source: txid, index }).collect();
        if created.iter().any(|outpoint| self.get(outpoint).is_some()) {
            return Err(UtxoError::DuplicateOutput);
        }

        let mut undo = Undo { spent: Vec::with_capacity(tx.inputs.len()), created: Vec::new() };
        for outpoint in &tx.inputs {
            let Some(entry) = self.remove(outpoint) else {
                self.revert(undo);
                return Err(UtxoError::MissingInput);
            };
            undo.spent.push((*outpoint, entry));
        }
        for (outpoint, output) in created.iter().zip(&tx.outputs) {
            let entry = UtxoEntry { output: *output, created_at: position, is_coinbase: false };
            self.insert(*outpoint, entry);
        }
        undo.created = created;
        Ok(undo)
    }

    /// Adds what a miner earned. On an error nothing changes.
    fn credit(
        &mut self,
        outpoint: OutPoint,
        output: TxOutput,
        position: u64,
    ) -> Result<Undo, UtxoError> {
        if self.get(&outpoint).is_some() {
            return Err(UtxoError::DuplicateOutput);
        }
        self.insert(outpoint, UtxoEntry { output, created_at: position, is_coinbase: true });
        Ok(Undo { spent: Vec::new(), created: vec![outpoint] })
    }

    /// Reverses [`UtxoStore::apply`] and [`UtxoStore::credit`]. Undo the most recent change first.
    fn revert(&mut self, undo: Undo) {
        for outpoint in &undo.created {
            self.remove(outpoint);
        }
        for (outpoint, entry) in undo.spent {
            self.insert(outpoint, entry);
        }
    }
}

impl Encode for Undo {
    fn encode(&self, out: &mut Vec<u8>) {
        encode_list(&self.spent, out);
        encode_list(&self.created, out);
    }
}

impl Decode for Undo {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self { spent: input.list(MAX_TX_COINS)?, created: input.list(MAX_TX_COINS)? })
    }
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

    /// Every entry, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (&OutPoint, &UtxoEntry)> {
        self.0.iter()
    }
}

impl UtxoStore for UtxoSet {
    fn insert(&mut self, outpoint: OutPoint, entry: UtxoEntry) {
        self.0.insert(outpoint, entry);
    }

    fn remove(&mut self, outpoint: &OutPoint) -> Option<UtxoEntry> {
        self.0.remove(outpoint)
    }
}
