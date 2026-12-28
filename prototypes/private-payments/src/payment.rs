//! A whole private payment, as it would travel through the network.

use sha3::{Digest as _, Sha3_256};

use crate::{
    circuit::{Public, Spend},
    hash::Digest,
    note::{Note, PrivateAddress, SEALED_NOTE, SealedNote},
    proof::Settings,
};

/// An amount and who gets it.
pub struct Output {
    pub to: PrivateAddress,
    pub value: u64,
}

#[derive(Clone, Debug)]
pub struct PrivatePayment {
    pub root: Digest,
    pub nullifiers: [Digest; 2],
    pub commitments: [Digest; 2],
    pub value_in: u64,
    pub value_out: u64,
    pub fee: u64,
    /// Whoever gets the public coins, for example an ordinary address.
    pub public_receiver: [u8; 32],
    pub sealed: [SealedNote; 2],
    pub proof: Vec<u8>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BuildError {
    #[error("the amounts do not add up")]
    Amounts,
}

impl PrivatePayment {
    /// `value_out` is what becomes public, and the fee comes on top of it.
    pub fn build(
        root: Digest,
        spends: [Spend; 2],
        outputs: [Output; 2],
        value_in: u64,
        value_out: u64,
        fee: u64,
        public_receiver: [u8; 32],
    ) -> Result<Self, BuildError> {
        let notes = outputs.each_ref().map(|output| Note::new(output.to.owner, output.value));
        let mut payment = Self {
            root,
            nullifiers: spends.each_ref().map(Spend::nullifier),
            commitments: notes.each_ref().map(Note::commitment),
            value_in,
            value_out,
            fee,
            public_receiver,
            sealed: std::array::from_fn(|i| SealedNote::seal(&notes[i], &outputs[i].to)),
            proof: Vec::new(),
        };
        let public = payment.public().ok_or(BuildError::Amounts)?;
        payment.proof =
            Settings::DEFAULT.prove(&spends, &notes, &public).ok_or(BuildError::Amounts)?;
        Ok(payment)
    }

    fn public(&self) -> Option<Public> {
        let mut hash = Sha3_256::new();
        hash.update(b"0101 private payment prototype: binding");
        hash.update(self.fee.to_le_bytes());
        hash.update(self.public_receiver);
        for sealed in &self.sealed {
            // Both have the same length, which `is_valid` checks.
            hash.update(&sealed.0);
        }
        Some(Public {
            root: self.root,
            nullifiers: self.nullifiers,
            commitments: self.commitments,
            value_in: self.value_in,
            value_out: self.value_out.checked_add(self.fee)?,
            binding: hash.finalize().into(),
        })
    }

    /// Whether the proof holds. Whether the root is known and the notes are still
    /// unspent is for the `Pool` to say.
    pub fn is_valid(&self) -> bool {
        self.nullifiers[0] != self.nullifiers[1]
            && self.sealed.iter().all(|sealed| sealed.0.len() == SEALED_NOTE)
            && self.public().is_some_and(|public| Settings::DEFAULT.verify(&self.proof, &public))
    }

    /// Bytes that have to stay for good: nullifiers and commitments.
    pub const PERMANENT: usize = 4 * 32;

    /// Bytes of the whole payment.
    pub fn size(&self) -> usize {
        // The root, three amounts and the public receiver.
        32 + 3 * 8 + 32 + Self::PERMANENT + 2 * SEALED_NOTE + self.proof.len()
    }
}
