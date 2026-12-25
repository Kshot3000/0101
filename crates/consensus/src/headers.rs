//! Checks block headers against the headers before them.

use std::collections::HashMap;

use primitive_types::U256;
use thiserror::Error;
use zero1_core::{
    block::{BlockError, BlockHeader, Seal},
    hash::Hash256,
    keys::PrimarySignature,
    pow::{CompactTarget, PowHasher, key_position},
    state_root::state_position,
};

use crate::{
    dag::{BlockDag, DagError, Depths, Placement},
    difficulty::Schedule,
};

/// How far ahead of a node's clock a block may be.
pub const MAX_FUTURE_MS: u64 = 60_000;

/// A block must be later than the median time of this many blocks on its
/// selected chain. Miners with a slightly slow clock are still accepted, while
/// a dishonest minority cannot turn back time.
pub const MEDIAN_BLOCKS: usize = 61;

/// The mining hash for any key. A node keeps the most recent keys ready.
pub trait KeyedPow {
    fn pow_hash(&self, key: &Hash256, input: &[u8], signature: &PrimarySignature) -> Hash256;
}

/// A [`KeyedPow`] with its key filled in.
struct WithKey<'a, P>(&'a P, Hash256);

impl<P: KeyedPow> PowHasher for WithKey<'_, P> {
    fn pow_hash(&self, input: &[u8], signature: &PrimarySignature) -> Hash256 {
        self.0.pow_hash(&self.1, input, signature)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum HeaderError {
    #[error(transparent)]
    Block(#[from] BlockError),
    #[error(transparent)]
    Dag(#[from] DagError),
    #[error("the block is older than the blocks before it")]
    TooOld,
    /// Not a fault of the block. It may be tried again later.
    #[error("the block is ahead of this computer's clock")]
    TooNew,
}

/// What a block with certain parents must look like.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requirements {
    pub placement: Placement,
    pub target: CompactTarget,
    /// The earliest timestamp allowed.
    pub min_timestamp_ms: u64,
    /// The key for the mining hash.
    pub pow_key: Hash256,
    /// The block whose view of the unspent outputs the header must state. See
    /// [`crate::state::ChainState::root_at`].
    pub state_block: Hash256,
}

impl Requirements {
    /// The timestamp a miner should use. Normally that is the current time. If
    /// many recent blocks claim to be from the future, the current time may
    /// not be allowed yet, and the block would be refused.
    pub fn timestamp(&self, now_ms: u64) -> u64 {
        now_ms.max(self.min_timestamp_ms)
    }
}

/// All known headers, checked and in order.
pub struct HeaderDag {
    dag: BlockDag,
    timestamps: HashMap<Hash256, u64>,
    schedule: Schedule,
}

impl HeaderDag {
    /// Starts from a genesis header, which is trusted. Returns `None` if one of
    /// the targets is invalid.
    pub fn new(genesis: &BlockHeader, easiest: CompactTarget, depths: Depths) -> Option<Self> {
        let schedule = Schedule {
            genesis_time_ms: genesis.timestamp_ms,
            genesis_target: genesis.target.expand()?,
            easiest_target: easiest.expand()?,
        };
        let id = genesis.id();
        Some(Self {
            dag: BlockDag::with_depths(id, depths),
            timestamps: HashMap::from([(id, genesis.timestamp_ms)]),
            schedule,
        })
    }

    pub fn dag(&self) -> &BlockDag {
        &self.dag
    }

    /// See [`BlockDag::finalize`].
    pub fn finalize(&mut self) -> Hash256 {
        self.dag.finalize()
    }

    /// Works out what a block with these parents must look like. Everything
    /// comes from earlier blocks, nothing from the new block's own claims.
    pub fn requirements(&self, parents: &[Hash256]) -> Result<Requirements, HeaderError> {
        let placement = self.dag.place(parents)?;
        let parent = &placement.selected_parent;

        // `pace` counts genesis, which was not mined.
        let target = self.schedule.target(self.timestamps[parent], placement.pace - 1);

        let mut times: Vec<u64> = self
            .dag
            .selected_chain(parent)
            .take(MEDIAN_BLOCKS)
            .map(|id| self.timestamps[&id])
            .collect();
        times.sort_unstable();
        let min_timestamp_ms = times[times.len() / 2] + 1;

        let chain_block = |position| {
            self.dag.chain_block_at(parent, position).expect("the selected parent is known")
        };
        let pow_key = chain_block(key_position(placement.blue_score));
        let state_block = chain_block(state_position(placement.blue_score));
        Ok(Requirements { placement, target, min_timestamp_ms, pow_key, state_block })
    }

    /// Checks a header and adds it. `now_ms` is this computer's clock. The
    /// costly mining hash is checked last.
    pub fn add(
        &mut self,
        header: &BlockHeader,
        seal: &Seal,
        now_ms: u64,
        pow: &impl KeyedPow,
    ) -> Result<Placement, HeaderError> {
        self.add_if(header, now_ms, |required| {
            header.check(seal, required.target, &WithKey(pow, required.pow_key))
        })
    }

    /// Adds a header without checking that its mining hash is true and that its
    /// miner holds the right key. This is for old headers of which a random
    /// sample is checked in full.
    pub fn add_quickly(
        &mut self,
        header: &BlockHeader,
        now_ms: u64,
    ) -> Result<Placement, HeaderError> {
        self.add_if(header, now_ms, |required| header.check_quickly(required.target))
    }

    fn add_if(
        &mut self,
        header: &BlockHeader,
        now_ms: u64,
        check: impl FnOnce(&Requirements) -> Result<(), BlockError>,
    ) -> Result<Placement, HeaderError> {
        let id = header.id();
        if self.dag.contains(&id) {
            return Err(DagError::Duplicate.into());
        }
        let required = self.requirements(&header.parents)?;
        if header.timestamp_ms < required.min_timestamp_ms {
            return Err(HeaderError::TooOld);
        }
        if header.timestamp_ms > now_ms.saturating_add(MAX_FUTURE_MS) {
            return Err(HeaderError::TooNew);
        }
        check(&required)?;

        let work = header.target.work().unwrap_or(U256::zero());
        let placement = self.dag.insert(id, &header.parents, work)?;
        self.timestamps.insert(id, header.timestamp_ms);
        Ok(placement)
    }
}
