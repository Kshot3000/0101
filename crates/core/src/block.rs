//! Blocks and the checks each must pass on its own.

use std::collections::HashSet;

use thiserror::Error;

use crate::{
    address::Address,
    encoding::{Decode, DecodeError, Encode, Reader, encode_byte_list, encode_list},
    hash::{Domain, Hash256, hash256},
    merkle::merkle_root,
    pow::{CompactTarget, PowHasher},
    transaction::Transaction,
    validation::{TxError, check_payment},
};

pub const BLOCK_VERSION: u16 = 1;
pub const MAX_BLOCK_BYTES: usize = 1_000_000;
/// How many earlier blocks one block may build on.
pub const MAX_PARENTS: usize = 10;
/// Free space for the miner's own use.
pub const MAX_EXTRA_BYTES: usize = 128;
const MAX_BLOCK_TXS: usize = 20_000;

/// The part of a block that is mined.
///
/// It carries no height or position. Those are always worked out from the
/// parents, because trusting a height written by the miner is what allowed the
/// August 2026 attack on Ravencoin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockHeader {
    pub version: u16,
    /// Ids of the blocks this one builds on, in ascending order.
    pub parents: Vec<Hash256>,
    /// Commits to the coinbase and the payments.
    pub tx_root: Hash256,
    /// Commits to the signatures separately, so they can be discarded later.
    pub witness_root: Hash256,
    /// Milliseconds since the start of 1970, UTC.
    pub timestamp_ms: u64,
    pub target: CompactTarget,
    pub nonce: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub header: BlockHeader,
    pub coinbase: Coinbase,
    pub payments: Vec<Transaction>,
}

/// Whom to pay for mining the block.
///
/// There is no amount in it. What a block earns depends on its place in the
/// order, which its miner cannot know yet. Every node works it out later, so
/// there is no claim that could be too high.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coinbase {
    pub address: Address,
    /// Anything the miner likes, up to [`MAX_EXTRA_BYTES`].
    pub extra: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum BlockError {
    #[error("unknown block version")]
    Version,
    #[error("a block needs between 1 and {MAX_PARENTS} parents")]
    ParentCount,
    #[error("parents must be unique and in ascending order")]
    ParentOrder,
    #[error("the block has the wrong difficulty")]
    WrongTarget,
    #[error("the block does not contain enough mining work")]
    InsufficientWork,
    #[error("the block is too large")]
    TooLarge,
    #[error("the coinbase carries too much extra data")]
    ExtraTooLong,
    #[error("the header does not match the transactions")]
    TxRoot,
    #[error("the header does not match the signatures")]
    WitnessRoot,
    #[error("two payments in the block spend the same output")]
    DoubleSpend,
    #[error("payment {index}: {error}")]
    Payment { index: usize, error: TxError },
}

impl BlockHeader {
    pub fn id(&self) -> Hash256 {
        hash256(Domain::BlockId, &[&self.to_bytes()])
    }

    /// Checks the header alone. `expected_target` must come from the node's own
    /// difficulty calculation, never from the header.
    pub fn check(
        &self,
        expected_target: CompactTarget,
        pow: &impl PowHasher,
    ) -> Result<(), BlockError> {
        if self.version != BLOCK_VERSION {
            return Err(BlockError::Version);
        }
        if self.parents.is_empty() || self.parents.len() > MAX_PARENTS {
            return Err(BlockError::ParentCount);
        }
        if !self.parents.is_sorted_by(|a, b| a < b) {
            return Err(BlockError::ParentOrder);
        }
        if self.target != expected_target {
            return Err(BlockError::WrongTarget);
        }
        if !self.target.is_met_by(&pow.pow_hash(&self.to_bytes())) {
            return Err(BlockError::InsufficientWork);
        }
        Ok(())
    }
}

impl Coinbase {
    fn hash(&self) -> Hash256 {
        hash256(Domain::Coinbase, &[&self.to_bytes()])
    }
}

pub fn tx_root(coinbase: &Coinbase, payments: &[Transaction]) -> Hash256 {
    let ids = payments.iter().map(Transaction::txid);
    merkle_root(&std::iter::once(coinbase.hash()).chain(ids).collect::<Vec<_>>())
}

pub fn witness_root(payments: &[Transaction]) -> Hash256 {
    merkle_root(&payments.iter().map(Transaction::witness_hash).collect::<Vec<_>>())
}

impl Block {
    /// Checks everything that does not depend on other blocks. The header is
    /// checked first, so a flood of fake blocks costs real mining work.
    pub fn check(
        &self,
        expected_target: CompactTarget,
        pow: &impl PowHasher,
    ) -> Result<(), BlockError> {
        self.header.check(expected_target, pow)?;
        if self.payments.len() > MAX_BLOCK_TXS || self.to_bytes().len() > MAX_BLOCK_BYTES {
            return Err(BlockError::TooLarge);
        }
        if self.coinbase.extra.len() > MAX_EXTRA_BYTES {
            return Err(BlockError::ExtraTooLong);
        }
        if tx_root(&self.coinbase, &self.payments) != self.header.tx_root {
            return Err(BlockError::TxRoot);
        }
        if witness_root(&self.payments) != self.header.witness_root {
            return Err(BlockError::WitnessRoot);
        }
        let mut spent = HashSet::new();
        for (index, payment) in self.payments.iter().enumerate() {
            check_payment(payment).map_err(|error| BlockError::Payment { index, error })?;
            if !payment.inputs.iter().all(|input| spent.insert(input)) {
                return Err(BlockError::DoubleSpend);
            }
        }
        Ok(())
    }
}

impl Encode for BlockHeader {
    fn encode(&self, out: &mut Vec<u8>) {
        self.version.encode(out);
        encode_list(&self.parents, out);
        self.tx_root.encode(out);
        self.witness_root.encode(out);
        self.timestamp_ms.encode(out);
        self.target.0.encode(out);
        self.nonce.encode(out);
    }
}

impl Decode for BlockHeader {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            version: u16::decode(input)?,
            parents: input.list(MAX_PARENTS)?,
            tx_root: Hash256::decode(input)?,
            witness_root: Hash256::decode(input)?,
            timestamp_ms: u64::decode(input)?,
            target: CompactTarget(u32::decode(input)?),
            nonce: u64::decode(input)?,
        })
    }
}

impl Encode for Block {
    fn encode(&self, out: &mut Vec<u8>) {
        self.header.encode(out);
        self.coinbase.encode(out);
        encode_list(&self.payments, out);
    }
}

impl Encode for Coinbase {
    fn encode(&self, out: &mut Vec<u8>) {
        self.address.encode(out);
        encode_byte_list(&self.extra, out);
    }
}

impl Decode for Coinbase {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self { address: Address::decode(input)?, extra: input.byte_list(MAX_EXTRA_BYTES)? })
    }
}

impl Decode for Block {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            header: BlockHeader::decode(input)?,
            coinbase: Coinbase::decode(input)?,
            payments: input.list(MAX_BLOCK_TXS)?,
        })
    }
}
