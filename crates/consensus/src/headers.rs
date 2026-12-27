//! Checks block headers against the headers before them.

use std::{collections::HashMap, sync::Arc};

use primitive_types::U256;
use thiserror::Error;
use zero1_core::{
    block::{BlockError, BlockHeader},
    hash::Hash256,
    pow::{CompactTarget, PowHasher},
};

use crate::{
    dag::{BlockDag, DagError, Depths, Placement, Pruned, Record},
    difficulty::Schedule,
};

/// How far ahead of a node's clock a block may be.
pub const MAX_FUTURE_MS: u64 = 60_000;

/// A block must be later than the median time of this many blocks on its
/// selected chain. Miners with a slightly slow clock are still accepted, while
/// a dishonest minority cannot turn back time.
pub const MEDIAN_BLOCKS: usize = 61;

/// On a branch that forked off too long ago to be merged, blocks must take at
/// least this fraction of the usual work.
///
/// Difficulty falls when a chain is behind schedule. So whoever builds on a
/// block from hours ago and claims the current time could mine there almost for
/// free, and make every node check and store tens of thousands of blocks.
///
/// A block that could be merged in time must never be refused later, or whoever
/// sees it late would also refuse everything built on it, for good. For such
/// blocks, the schedule itself allows a factor of about 8, or 16 if almost a
/// quarter of all blocks are red. So this must not be lower.
///
/// A branch that this refuses could hardly win, since each of its blocks adds so
/// little work. If it does win elsewhere, the nodes that refused it will soon
/// overtake it with their own blocks, because those weigh more.
const MIN_WORK_FRACTION: u64 = 16;

/// Miners may have merged a branch a while ago when it was still recent enough,
/// so it counts as recent for this many more positions.
const RECENT_EXTRA: u64 = 600;

/// The mining hash for any key. A node keeps the most recent keys ready.
pub trait KeyedPow {
    fn pow_hash(&self, key: &Hash256, header: &[u8]) -> Hash256;
}

impl<P: KeyedPow + ?Sized> KeyedPow for Arc<P> {
    fn pow_hash(&self, key: &Hash256, header: &[u8]) -> Hash256 {
        (**self).pow_hash(key, header)
    }
}

/// A [`KeyedPow`] with its key filled in.
struct WithKey<'a, P>(&'a P, Hash256);

impl<P: KeyedPow> PowHasher for WithKey<'_, P> {
    fn pow_hash(&self, header: &[u8]) -> Hash256 {
        self.0.pow_hash(&self.1, header)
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
    /// Like [`DagError::AgainstFinality`], this depends on what the node knows.
    #[error("the block is on an old branch that is too easy to mine to matter")]
    TooEasy,
}

/// Whether the mining hash that a header states is the true one.
pub fn states_true_hash(header: &BlockHeader, key: &Hash256, pow: &impl KeyedPow) -> bool {
    pow.pow_hash(key, &header.mining_input()) == header.mining_hash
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

/// The headers that a node keeps in memory, checked and in order.
pub struct HeaderDag {
    dag: BlockDag,
    timestamps: HashMap<Hash256, u64>,
    schedule: Schedule,
    genesis: Hash256,
    depths: Depths,
}

/// A header's place in the graph, and its timestamp.
pub type HeaderRecord = (Record, u64);

impl HeaderDag {
    /// Starts from a genesis header, which is trusted. Returns `None` if one of
    /// the targets is invalid.
    pub fn new(genesis: &BlockHeader, easiest: CompactTarget, depths: Depths) -> Option<Self> {
        let id = genesis.id();
        let timestamps = HashMap::from([(id, genesis.timestamp_ms)]);
        let dag = BlockDag::with_depths(id, depths);
        let schedule = Schedule {
            genesis_time_ms: genesis.timestamp_ms,
            genesis_target: genesis.target.expand()?,
            easiest_target: easiest.expand()?,
        };
        Some(Self { dag, timestamps, schedule, genesis: id, depths })
    }

    /// What to store about a header, see [`HeaderDag::restore`]. `None` if it is
    /// not in memory.
    pub fn record(&self, id: &Hash256) -> Option<HeaderRecord> {
        Some((self.dag.record(id)?, *self.timestamps.get(id)?))
    }

    /// Goes back to where a node was when it had these headers in memory. The
    /// order of the records does not matter. Returns `None` if they do not fit
    /// together.
    pub fn restore(self, mut records: Vec<HeaderRecord>, final_block: &Hash256) -> Option<Self> {
        records.sort_by_cached_key(|(record, _)| record.weight());
        let timestamps = records.iter().map(|(record, time)| (record.weight().1, *time)).collect();
        let records = records.into_iter().map(|(record, _)| record).collect();
        let dag = BlockDag::restore(records, final_block, self.depths)?;
        Some(Self { dag, timestamps, ..self })
    }

    /// See [`BlockDag::records_behind`].
    pub fn records_behind(&self, id: &Hash256) -> Option<Vec<HeaderRecord>> {
        let with_time = |record: Record| {
            let time = self.timestamps[&record.weight().1];
            (record, time)
        };
        Some(self.dag.records_behind(id)?.into_iter().map(with_time).collect())
    }

    /// Accepts blocks parallel to the final block, until a later one is final. A
    /// node that starts with that block needs this, because the next blocks merge
    /// some of those.
    pub fn accept_parallel_to_final(&mut self) {
        self.dag.accept_parallel_to_final();
    }

    /// Keeps this many more positions in memory than it takes to check new
    /// blocks.
    pub fn remember_more(&mut self, positions: u64) {
        self.depths.history += positions;
        self.dag.set_history(self.depths.history);
    }

    /// See [`BlockDag::prune`].
    pub fn prune(&mut self) -> Option<Pruned> {
        let pruned = self.dag.prune()?;
        for id in &pruned.removed {
            self.timestamps.remove(id);
        }
        Some(pruned)
    }

    /// When a block in memory says it was mined.
    pub fn timestamp(&self, id: &Hash256) -> Option<u64> {
        self.timestamps.get(id).copied()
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

        let recent: Vec<Hash256> = self.dag.selected_chain(parent).take(MEDIAN_BLOCKS).collect();
        if recent.len() < MEDIAN_BLOCKS && recent.last() != Some(&self.genesis) {
            // The rest is no longer in memory.
            return Err(DagError::AgainstFinality.into());
        }
        let mut times: Vec<u64> = recent.iter().map(|id| self.timestamps[id]).collect();
        times.sort_unstable();
        let min_timestamp_ms = times[times.len() / 2] + 1;

        let position = placement.blue_score;
        let known = "the selected parent is known and just before the new block";
        let pow_key = self.dag.key_block(parent, position).expect(known);
        let state_block = self.dag.state_block(parent, position).expect(known);
        Ok(Requirements { placement, target, min_timestamp_ms, pow_key, state_block })
    }

    /// Checks a header and adds it.
    pub fn add(
        &mut self,
        header: &BlockHeader,
        now_ms: u64,
        pow: &impl KeyedPow,
    ) -> Result<Placement, HeaderError> {
        self.check(header, now_ms, pow)?;
        self.insert_checked(header)
    }

    /// The checks that cost next to nothing. A header that passes has the right
    /// target and some work behind it, though maybe not the slow hash.
    pub fn check_quickly(&self, header: &BlockHeader) -> Result<Requirements, HeaderError> {
        let required = self.requirements(&header.parents)?;
        header.check_quickly(required.target)?;
        self.check_worth(&header.parents, &required)?;
        Ok(required)
    }

    /// Refuses almost free blocks, see [`MIN_WORK_FRACTION`].
    fn check_worth(&self, parents: &[Hash256], required: &Requirements) -> Result<(), HeaderError> {
        let work = required.target.work().unwrap_or_default();
        let is_easy = |than: Option<U256>| {
            than.is_some_and(|than| work.saturating_mul(MIN_WORK_FRACTION.into()) < than)
        };
        if !is_easy(self.dag.work(&self.dag.selected_tip()))
            || self.dag.is_recent(parents, RECENT_EXTRA)
        {
            return Ok(());
        }
        // Both ends of the chain count. If only the tip did, someone could make
        // the real chain look easy with a few very hard blocks.
        let fork = self.dag.fork_of(&required.placement.selected_parent);
        let fork = fork.ok_or(DagError::AgainstFinality)?;
        if is_easy(self.dag.work(&fork)) { Err(HeaderError::TooEasy) } else { Ok(()) }
    }

    /// Checks a new header. `now_ms` is this computer's clock. The costly
    /// mining hash is checked last.
    pub fn check(
        &self,
        header: &BlockHeader,
        now_ms: u64,
        pow: &impl KeyedPow,
    ) -> Result<(), HeaderError> {
        let required = self.check_all_but_hash(header, now_ms)?;
        header.check(required.target, &WithKey(pow, required.pow_key))?;
        Ok(())
    }

    /// Like [`HeaderDag::check`], but takes the header's word for the mining
    /// hash. Faking one still takes as many ordinary hashes as mining takes slow
    /// ones, see [`zero1_core::pow::proof_number`].
    pub fn check_all_but_hash(
        &self,
        header: &BlockHeader,
        now_ms: u64,
    ) -> Result<Requirements, HeaderError> {
        if self.dag.contains(&header.id()) {
            return Err(DagError::Duplicate.into());
        }
        let required = self.check_quickly(header)?;
        if header.timestamp_ms < required.min_timestamp_ms {
            return Err(HeaderError::TooOld);
        }
        if header.timestamp_ms > now_ms.saturating_add(MAX_FUTURE_MS) {
            return Err(HeaderError::TooNew);
        }
        Ok(required)
    }

    /// Adds a header that passed [`HeaderDag::check`], now or in an earlier run.
    pub fn insert_checked(&mut self, header: &BlockHeader) -> Result<Placement, HeaderError> {
        let id = header.id();
        let work = header.target.work().unwrap_or(U256::zero());
        let placement = self.dag.insert(id, &header.parents, work)?;
        self.timestamps.insert(id, header.timestamp_ms);
        Ok(placement)
    }
}
