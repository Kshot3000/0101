//! The first block of each network, and the settings that go with it.
//!
//! A network's genesis is made for one start time. Difficulty follows a
//! schedule that begins at that time, so a network that started mining long
//! after it would hand out its first blocks almost for free until it caught up.
//!
//! Nobody can mine before the start, because blocks must be later than genesis
//! and nodes refuse blocks from the future. They could still prepare blocks in
//! secret. The note prevents that on a public network: it should hold something
//! nobody could know in advance, such as the id of a Bitcoin block found just
//! before the start.

use primitive_types::U256;
use thiserror::Error;
use zero1_core::{
    address::Address,
    block::{BLOCK_VERSION, Block, BlockHeader, Coinbase, MAX_EXTRA_BYTES, tx_root, witness_root},
    hash::Hash256,
    network::Network,
    pow::CompactTarget,
    state_root::state_root,
};

use crate::{dag::Depths, headers::HeaderDag, state::ChainState};

/// How hard mining is, in average hashes per block.
struct Difficulty {
    /// For the first block. If it is too high, the first blocks are slow. If it
    /// is too low, they come in a burst that nodes must cope with. Too high is
    /// the safer mistake: it halves every 20 minutes.
    first: u64,
    lowest: u64,
}

/// The start of the public test network and its note, once they are announced.
/// Afterwards, changing them would make another network.
const TEST_NETWORK: Option<(u64, &str)> = None;

/// `None` for the main network, whose settings follow from the test network.
const fn difficulty(network: Network) -> Option<Difficulty> {
    match network {
        Network::Main => None,
        // About 70 four-core computers. One alone gets close to a block per
        // second in about three hours, and can always keep that up.
        Network::Test => Some(Difficulty { first: 1 << 17, lowest: 1 << 10 }),
        // One computer, even without the 2 GB that fast mining needs.
        Network::Local => Some(Difficulty { first: 1 << 8, lowest: 1 }),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum GenesisError {
    #[error("the main network has no settings yet")]
    NotReady,
    #[error("the note is too long")]
    NoteTooLong,
    #[error("the start time makes no sense")]
    TooLate,
}

/// The start of a network. Nodes with the same genesis id are on the same one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Genesis {
    network: Network,
    block: Block,
    easiest: CompactTarget,
    depths: Depths,
}

impl Genesis {
    /// Always gives the same block for the same network, time and note.
    pub fn new(network: Network, start_ms: u64, note: &str) -> Result<Self, GenesisError> {
        let difficulty = difficulty(network).ok_or(GenesisError::NotReady)?;
        // Leaves room to add to it.
        if start_ms > u64::MAX / 2 {
            return Err(GenesisError::TooLate);
        }
        let extra = format!("0101 {}: {note}", network.name()).into_bytes();
        if extra.len() > MAX_EXTRA_BYTES {
            return Err(GenesisError::NoteTooLong);
        }
        // Genesis earns nothing, and no key belongs to this address.
        let address = Address::from_key_hashes(&Hash256::default(), &Hash256::default());
        let coinbase = Coinbase { address, extra };
        let header = BlockHeader {
            version: BLOCK_VERSION,
            parents: vec![],
            tx_root: tx_root(&coinbase, &[]),
            witness_root: witness_root(&[]),
            state_root: state_root(std::iter::empty()),
            timestamp_ms: start_ms,
            target: target_for(difficulty.first),
            nonce: 0,
            // Nobody mines genesis. Nodes make it themselves.
            mining_hash: Hash256::default(),
        };
        let block = Block { header, coinbase, payments: vec![] };
        Ok(Self {
            network,
            block,
            easiest: target_for(difficulty.lowest),
            depths: Depths::default(),
        })
    }

    /// The public test network, once its start is announced.
    pub fn test_network() -> Option<Self> {
        let (start_ms, note) = TEST_NETWORK?;
        Some(Self::new(Network::Test, start_ms, note).expect("the note is short enough"))
    }

    /// Uses other limits than the real networks, so that tests need fewer
    /// blocks to reach them. Nodes with different limits don't agree.
    pub fn with_depths(self, depths: Depths) -> Self {
        Self { depths, ..self }
    }

    pub fn network(&self) -> Network {
        self.network
    }

    pub fn block(&self) -> &Block {
        &self.block
    }

    pub fn id(&self) -> Hash256 {
        self.block.header.id()
    }

    /// The header rules of this network, with genesis as the only block.
    pub fn header_dag(&self) -> HeaderDag {
        HeaderDag::new(&self.block.header, self.easiest, self.depths)
            .expect("the targets are valid")
    }

    /// The chain state of this network, in which nobody owns anything.
    pub fn chain_state(&self) -> ChainState {
        ChainState::new(self.network, self.id())
    }
}

/// A target that takes this many hashes on average.
fn target_for(hashes: u64) -> CompactTarget {
    CompactTarget::from_target(U256::MAX / hashes)
}
