//! Blocks and the checks each must pass on its own.

use std::collections::HashSet;

use thiserror::Error;

use crate::{
    address::Address,
    encoding::{Decode, DecodeError, Encode, Reader, encode_byte_list, encode_list},
    hash::{Domain, Hash256, hash256, hash512},
    keys::{self, KeySet, PRIMARY_KEY_LEN, PrimarySignature, RandomnessError},
    merkle::merkle_root,
    pow::{CompactTarget, PowHasher, proof_number},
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

/// The part of a block that is linked to and quickly checked. Its format is final: tests compare it
/// with a fixed example.
///
/// It carries no height or position. Those are always worked out from the
/// parents, because trusting a height written by the miner is what allowed the
/// August 2026 attack on Ravencoin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockHeader {
    pub version: u16,
    /// Ids of the blocks this one builds on, in ascending order.
    pub parents: Vec<Hash256>,
    /// Where the reward goes. The miner must own this address, see [`Seal`].
    ///
    /// There is no amount. What a block earns depends on its place in the
    /// order, which its miner cannot know yet. Every node works it out later,
    /// so there is no claim that could be too high.
    pub miner: Address,
    /// Commits to the payments and the miner's extra data.
    pub tx_root: Hash256,
    /// Commits to the signatures separately, so they can be discarded later.
    pub witness_root: Hash256,
    /// The unspent outputs as they were a while ago, see
    /// [`crate::state_root::state_position`]. A block that states this wrongly is
    /// still valid, but its miner is not paid.
    pub state_root: Hash256,
    /// Milliseconds since the start of 1970, UTC.
    pub timestamp_ms: u64,
    pub target: CompactTarget,
    pub nonce: u64,
    /// The mining hash of everything above and the miner's signature of it.
    pub mining_hash: Hash256,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub header: BlockHeader,
    pub seal: Seal,
    /// Anything the miner likes, up to [`MAX_EXTRA_BYTES`].
    pub extra: Vec<u8>,
    pub payments: Vec<Transaction>,
}

/// Shows that the miner holds the key of the reward address.
///
/// Every mining attempt needs a new signature. A pool would have to give its
/// workers the key, and then any of them could take the rewards. Or it would
/// have to sign every attempt itself and send each worker
/// megabytes of signatures per second.
///
/// The signature is an input of the mining hash and not a stamp on the result.
/// ML-DSA can sign the same thing in many ways, so a miner could otherwise look
/// for a good signature and skip the mining hash.
///
/// The header is complete without the seal, and new nodes can leave out the
/// seals of old blocks. The header still allows only one: the address fixes the
/// keys, and the mining hash fixes the signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seal {
    pub key: Box<[u8; PRIMARY_KEY_LEN]>,
    pub backup_hash: Hash256,
    /// Of [`BlockHeader::signing_message`].
    pub signature: Box<PrimarySignature>,
}

impl Seal {
    pub fn new(keys: &KeySet, header: &BlockHeader) -> Result<Self, RandomnessError> {
        Ok(Self {
            key: Box::new(*keys.primary_public()),
            backup_hash: keys.backup_hash(),
            signature: Box::new(keys.sign_primary(&header.signing_message())?),
        })
    }

    pub fn address(&self) -> Address {
        Address::from_key_hashes(&keys::primary_key_hash(&self.key), &self.backup_hash)
    }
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
    #[error("the block is signed with a key that does not own the reward")]
    WrongMinerKey,
    #[error("the miner's signature is not valid")]
    MinerSignature,
    #[error("the block states a false mining hash")]
    FalseMiningHash,
    #[error("the block is too large")]
    TooLarge,
    #[error("the block carries too much extra data")]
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

    /// The bytes to compute the mining hash of.
    pub fn mining_input(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_mining_input(&mut out);
        out
    }

    fn encode_mining_input(&self, out: &mut Vec<u8>) {
        self.version.encode(out);
        encode_list(&self.parents, out);
        self.miner.encode(out);
        self.tx_root.encode(out);
        self.witness_root.encode(out);
        self.state_root.encode(out);
        self.timestamp_ms.encode(out);
        self.target.0.encode(out);
        self.nonce.encode(out);
    }

    /// What the miner signs with the everyday key of the reward address.
    pub fn signing_message(&self) -> [u8; 64] {
        hash512(Domain::MinerSignature, &[&self.mining_input()])
    }

    /// Checks everything about the header alone except that its mining hash is
    /// true. This takes about a microsecond. `expected_target` must come from
    /// the node's own difficulty calculation, never from the header.
    pub fn check_quickly(&self, expected_target: CompactTarget) -> Result<(), BlockError> {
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
        if !self.target.is_met_by(&proof_number(&self.mining_input(), &self.mining_hash)) {
            return Err(BlockError::InsufficientWork);
        }
        Ok(())
    }

    /// The full check, with the slow mining hash last.
    ///
    /// If it fails after the quick check, the header may still be good: anyone
    /// passing it on could have replaced the seal.
    pub fn check(
        &self,
        seal: &Seal,
        expected_target: CompactTarget,
        pow: &impl PowHasher,
    ) -> Result<(), BlockError> {
        self.check_quickly(expected_target)?;
        if seal.address() != self.miner {
            return Err(BlockError::WrongMinerKey);
        }
        if !keys::verify_primary(&seal.key, &self.signing_message(), &seal.signature) {
            return Err(BlockError::MinerSignature);
        }
        if pow.pow_hash(&self.mining_input(), &seal.signature) != self.mining_hash {
            return Err(BlockError::FalseMiningHash);
        }
        Ok(())
    }
}

pub fn tx_root(extra: &[u8], payments: &[Transaction]) -> Hash256 {
    let ids = payments.iter().map(Transaction::txid);
    merkle_root(
        &std::iter::once(hash256(Domain::MinerExtra, &[extra])).chain(ids).collect::<Vec<_>>(),
    )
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
        self.header.check(&self.seal, expected_target, pow)?;
        if self.payments.len() > MAX_BLOCK_TXS || self.to_bytes().len() > MAX_BLOCK_BYTES {
            return Err(BlockError::TooLarge);
        }
        if self.extra.len() > MAX_EXTRA_BYTES {
            return Err(BlockError::ExtraTooLong);
        }
        if tx_root(&self.extra, &self.payments) != self.header.tx_root {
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
        self.encode_mining_input(out);
        self.mining_hash.encode(out);
    }
}

impl Decode for BlockHeader {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            version: u16::decode(input)?,
            parents: input.list(MAX_PARENTS)?,
            miner: Address::decode(input)?,
            tx_root: Hash256::decode(input)?,
            witness_root: Hash256::decode(input)?,
            state_root: Hash256::decode(input)?,
            timestamp_ms: u64::decode(input)?,
            target: CompactTarget(u32::decode(input)?),
            nonce: u64::decode(input)?,
            mining_hash: Hash256::decode(input)?,
        })
    }
}

impl Encode for Block {
    fn encode(&self, out: &mut Vec<u8>) {
        self.header.encode(out);
        self.seal.encode(out);
        encode_byte_list(&self.extra, out);
        encode_list(&self.payments, out);
    }
}

impl Encode for Seal {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&*self.key);
        self.backup_hash.encode(out);
        out.extend_from_slice(&*self.signature);
    }
}

impl Decode for Seal {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            key: Box::new(input.array()?),
            backup_hash: Hash256::decode(input)?,
            signature: Box::new(input.array()?),
        })
    }
}

impl Decode for Block {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            header: BlockHeader::decode(input)?,
            seal: Seal::decode(input)?,
            extra: input.byte_list(MAX_EXTRA_BYTES)?,
            payments: input.list(MAX_BLOCK_TXS)?,
        })
    }
}
