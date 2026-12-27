//! The graph of blocks and its GHOSTDAG order.
//!
//! Blocks may have several parents, so blocks mined at the same moment all
//! count. GHOSTDAG (Sompolinsky, Wyborski and Zohar, 2021) sorts them out:
//!
//! 1. Each block follows its heaviest parent, its *selected parent*. These
//!    links form a tree, and one path through it is the *selected chain*.
//! 2. The blocks a block sees that its selected parent does not are its
//!    *merge set*.
//! 3. A merged block is *blue* if it is well connected: at most `K` blue
//!    blocks may be neither before nor after it. Otherwise it is *red*. Honest
//!    blocks are nearly always blue. A chain mined in secret is not.
//! 4. The heaviest block is the one with the most blue work behind it. Red
//!    blocks add no weight, so hiding blocks does not help an attacker.
//!
//! Two limits keep old history in place, see [`Depths`]. The first is a rule
//! for every block. The second is each node's own memory of what it saw.
//!
//! Once history is final, a node needs its details only for a while. After
//! that, [`BlockDag::prune`] forgets the oldest blocks, so that memory use does
//! not grow with the chain. The oldest block left is on the selected chain, and
//! all others left build on it.
//!
//! This does not change which blocks are accepted. A new block must have the
//! final block behind it, and may merge only a few. So its selected parent has
//! the oldest block behind it too, and so does everything that it merges. The
//! exception would be a rival chain that ran next to this one for hours while
//! both kept merging each other. That takes about as much mining power as all
//! others have. If a check would need blocks that are gone, the new block is
//! refused as contradicting final history.

use std::collections::{HashMap, HashSet};

use primitive_types::U256;
use thiserror::Error;
use zero1_core::{
    block::MAX_PARENTS,
    encoding::{Decode, DecodeError, Encode, Reader, encode_list},
    hash::Hash256,
    pow::{KEY_INTERVAL, key_position},
    state_root::{STATE_INTERVAL, state_position},
};

/// How many blue blocks may be parallel to a blue block.
///
/// At one block per second and a network delay of up to 5 seconds, about 10
/// blocks are mined in parallel to any block. More than 18 has a chance below
/// 1%, assuming blocks arrive at random (a Poisson distribution).
pub const K: usize = 18;

/// The most blocks that one block may merge. This bounds the work needed to
/// check a block.
pub const MAX_MERGE_SET: usize = 10 * K;

/// Merged blocks further behind than this do not count towards the pace of
/// mining. Otherwise anyone could mine blocks onto an old part of the graph,
/// where it was still easy, and drive up the difficulty for everyone.
pub const MAX_PACE_LAG: u64 = 600;

/// How old blocks can be before they are left out, counted in blue blocks on
/// the selected chain. That is about one per second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Depths {
    /// A block that forked off further back than this can no longer be merged.
    pub merge: u64,
    /// A node never gives up a selected chain block this far behind its tip.
    /// This must be much larger than `merge`, so that nodes which agree on the
    /// tip never disagree on whether a new block is acceptable.
    pub finality: u64,
    /// How much final history a node keeps in memory to check new blocks.
    pub history: u64,
}

impl Depths {
    /// `history` follows from the other limits. A new block can fall behind the
    /// final block by what it merges, what it merges can be `merge` older, and
    /// so on. See the start of this file.
    pub const fn new(merge: u64, finality: u64) -> Self {
        Self { merge, finality, history: 3 * merge + 5_000 }
    }
}

impl Default for Depths {
    /// One hour to merge, twelve hours to finality.
    ///
    /// A shorter finality limits what a miner with most of the power can
    /// rewrite, but makes it more likely that a long network failure leaves
    /// two halves that need people to reunite them. Monero's deepest
    /// reorganization, in September 2025, went back 36 minutes.
    fn default() -> Self {
        Self::new(3_600, 43_200)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum DagError {
    #[error("the block is already known")]
    Duplicate,
    #[error("the block has no parents")]
    NoParents,
    #[error("parent {0} is not known")]
    UnknownParent(Hash256),
    #[error("parent {0} is already behind another parent")]
    RedundantParent(Hash256),
    #[error("the block merges more than {MAX_MERGE_SET} blocks")]
    MergeSetTooLarge,
    #[error("a block must contain some work")]
    NoWork,
    #[error("the block merges {0}, which forked off too long ago")]
    MergesTooOld(Hash256),
    /// If this happens to a block with a lot of work behind it, the network
    /// has split, and people need to look at it.
    #[error("the block contradicts history that is already final")]
    AgainstFinality,
}

/// Where a block stands, worked out from its parents alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub selected_parent: Hash256,
    /// Newly merged blue blocks in order, starting with the selected parent.
    pub blues: Vec<Hash256>,
    /// Newly merged red blocks, in order.
    pub reds: Vec<Hash256>,
    /// Every newly merged block, blue and red, in the order in which their
    /// payments take effect.
    pub order: Vec<Hash256>,
    /// How many blue blocks lie behind this one. This is the block's position.
    pub blue_score: u64,
    /// The total work of those blue blocks.
    pub blue_work: U256,
    /// How many blocks lie behind this one, blue or red, leaving out those
    /// that were merged very late. Difficulty is set from this count. If red
    /// blocks were left out, a slow network would lower the difficulty, which
    /// makes even more parallel and red blocks, and so on.
    pub pace: u64,
}

/// Index of a block in [`BlockDag::nodes`].
type Index = usize;

struct Node {
    id: Hash256,
    /// Lists of blocks leave out those that are no longer in memory.
    parents: Vec<Index>,
    work: U256,

    // GHOSTDAG results.
    place: Placement,
    /// The block itself if there is none, or if it is no longer in memory.
    selected_parent: Index,
    blues: Vec<Index>,
    /// For each blue block whose count changed here: how many blue blocks are
    /// parallel to it, as seen from this block.
    parallel_blues: HashMap<Index, usize>,

    // Fast ancestor lookup.
    /// Distance to genesis along selected parents.
    depth: u64,
    /// A selected-chain ancestor further back, chosen so that any depth can be
    /// reached in a logarithmic number of steps.
    jump: Index,
    /// The blocks that have merged this one.
    merged_by: Vec<Index>,
    marks: [Marks; 2],
}

/// The last blocks on a chain at or before the last two multiples of an
/// interval, the later one first. They are needed long after they are gone from
/// memory.
type Marks = [Hash256; 2];

/// What the two [`Marks`] of a block are for.
const INTERVALS: [u64; 2] = [KEY_INTERVAL, STATE_INTERVAL];

/// The marks of a block, given those of its selected parent.
fn next_marks(
    interval: u64,
    marks: Marks,
    (parent, parent_position): (Hash256, u64),
    (block, position): (Hash256, u64),
) -> Marks {
    if position / interval == parent_position / interval {
        return marks;
    }
    let is_exact = position.is_multiple_of(interval);
    [if is_exact { block } else { parent }, marks[0]]
}

/// Everything about a block that a node needs to go on after a restart. It
/// cannot be worked out again without all the blocks before it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    id: Hash256,
    parents: Vec<Hash256>,
    work: U256,
    place: Placement,
    parallel_blues: Vec<(Hash256, u32)>,
    depth: u64,
    marks: [Marks; 2],
}

impl Record {
    /// Records must be restored in this order.
    pub fn weight(&self) -> (U256, Hash256) {
        (self.place.blue_work, self.id)
    }
}

/// A block of the selected chain that [`BlockDag::prune`] has forgotten.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OldBlock {
    pub id: Hash256,
    pub position: u64,
    /// What comes just before it in the agreed order, after the chain block
    /// before.
    pub merged: Vec<Hash256>,
}

/// What [`BlockDag::prune`] has done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pruned {
    /// The part of the selected chain up to the oldest block left, which is
    /// the last one here.
    pub chain: Vec<OldBlock>,
    /// The blocks that are no longer in memory.
    pub removed: Vec<Hash256>,
}

/// GHOSTDAG results for a block that is not stored yet.
struct Draft {
    selected_parent: Index,
    blues: Vec<Index>,
    reds: Vec<Index>,
    parallel_blues: HashMap<Index, usize>,
    blue_score: u64,
    blue_work: U256,
    pace: u64,
}

/// Every known block and its place in the order.
///
/// The result depends only on which blocks are known, never on the sequence in
/// which they arrived, so all nodes agree. The one exception is history that a
/// node has declared final with [`BlockDag::finalize`].
pub struct BlockDag {
    nodes: Vec<Node>,
    index: HashMap<Hash256, Index>,
    /// Blocks that no other block builds on yet.
    tips: HashSet<Index>,
    depths: Depths,
    /// The heaviest block whose selected chain keeps all final history. This is
    /// normally a tip, but a rival chain can build on it without replacing it.
    best: Index,
    /// The newest block that can no longer be undone.
    final_block: Index,
    /// Whether to accept blocks that do not have the final block behind them. See
    /// [`BlockDag::accept_parallel_to_final`].
    accepts_parallel: bool,
}

/// The oldest block in memory. Before anything is forgotten, this is genesis.
const OLDEST: Index = 0;

impl BlockDag {
    pub fn new(genesis: Hash256) -> Self {
        Self::with_depths(genesis, Depths::default())
    }

    pub fn with_depths(genesis: Hash256, depths: Depths) -> Self {
        let genesis = Record {
            id: genesis,
            parents: Vec::new(),
            // Not zero, or the first block would weigh no more than genesis and
            // their ids would decide which of them is the tip.
            work: U256::one(),
            place: Placement {
                selected_parent: genesis,
                blues: Vec::new(),
                reds: Vec::new(),
                order: Vec::new(),
                blue_score: 0,
                blue_work: U256::zero(),
                pace: 0,
            },
            parallel_blues: Vec::new(),
            depth: 0,
            marks: [[genesis; 2]; 2],
        };
        Self::link_all([genesis], depths)
    }

    /// Continues from the records of all blocks that were in memory, sorted by
    /// [`Record::weight`]. Returns `None` if they do not fit together.
    pub fn restore(records: Vec<Record>, final_block: &Hash256, depths: Depths) -> Option<Self> {
        let mut dag = Self::link_all(records, depths);
        let builds_on_oldest = |block: Index| dag.is_before(OLDEST, block);
        let fits = !dag.nodes.is_empty() && (1..dag.nodes.len()).all(builds_on_oldest);
        (fits && dag.restore_final(final_block)).then_some(dag)
    }

    fn link_all(records: impl IntoIterator<Item = Record>, depths: Depths) -> Self {
        let mut dag = Self {
            nodes: Vec::new(),
            index: HashMap::new(),
            tips: HashSet::new(),
            depths,
            best: OLDEST,
            final_block: OLDEST,
            accepts_parallel: false,
        };
        records.into_iter().for_each(|record| dag.link(record));
        dag
    }

    /// Adds a block for which everything is worked out.
    fn link(&mut self, record: Record) {
        let new = self.nodes.len();
        let find = |ids: &[Hash256]| -> Vec<Index> {
            ids.iter().filter_map(|id| self.index.get(id).copied()).collect()
        };
        let place = record.place;
        let (parents, blues, merged) =
            (find(&record.parents), find(&place.blues), find(&place.order));
        let parallel_blues = record
            .parallel_blues
            .iter()
            .filter_map(|(id, count)| Some((*self.index.get(id)?, *count as usize)))
            .collect();
        let above = self.index.get(&place.selected_parent).copied();
        for merged in merged.into_iter().filter(|merged| Some(*merged) != above) {
            self.nodes[merged].merged_by.push(new);
        }
        for parent in &parents {
            self.tips.remove(parent);
        }
        self.tips.insert(new);
        self.index.insert(record.id, new);
        self.nodes.push(Node {
            id: record.id,
            parents,
            work: record.work,
            place,
            selected_parent: above.unwrap_or(new),
            blues,
            parallel_blues,
            depth: record.depth,
            jump: above.map_or(new, |above| self.jump_from(above)),
            merged_by: Vec::new(),
            marks: record.marks,
        });
    }

    /// What to store about a block, see [`BlockDag::restore`]. `None` if it is
    /// not in memory.
    pub fn record(&self, id: &Hash256) -> Option<Record> {
        Some(self.record_at(*self.index.get(id)?))
    }

    /// The records of a block and of everything in memory behind it. With these,
    /// [`BlockDag::restore`] goes back to when it was the only tip. `None` if it
    /// is not in memory.
    pub fn records_behind(&self, id: &Hash256) -> Option<Vec<Record>> {
        let block = *self.index.get(id)?;
        // A block always comes after those behind it.
        let behind = (0..=block).filter(|&other| other == block || self.is_before(other, block));
        Some(behind.map(|block| self.record_at(block)).collect())
    }

    fn record_at(&self, block: Index) -> Record {
        let node = &self.nodes[block];
        let counts = node.parallel_blues.iter();
        let mut parallel_blues: Vec<_> =
            counts.map(|(&blue, &count)| (self.nodes[blue].id, count as u32)).collect();
        parallel_blues.sort_unstable();
        Record {
            id: node.id,
            parents: node.parents.iter().map(|&parent| self.nodes[parent].id).collect(),
            work: node.work,
            place: node.place.clone(),
            parallel_blues,
            depth: node.depth,
            marks: node.marks,
        }
    }

    /// Forgets blocks that are no longer needed to check new ones. This happens
    /// for many at a time, so it mostly returns `None`.
    pub fn prune(&mut self) -> Option<Pruned> {
        let position = |block: Index| self.nodes[block].place.blue_score;
        let history = self.depths.history;
        if position(self.final_block) - position(OLDEST) < history + history / 4 {
            return None;
        }
        let oldest = self.chain_index_at(self.final_block, position(self.final_block) - history)?;

        let mut chain = Vec::new();
        let mut at = oldest;
        while at != OLDEST {
            let Node { id, place, selected_parent, .. } = &self.nodes[at];
            let merged = place.order[1..].to_vec();
            chain.push(OldBlock { id: *id, position: place.blue_score, merged });
            at = *selected_parent;
        }
        chain.reverse();

        let (kept, removed): (Vec<Index>, Vec<Index>) = (0..self.nodes.len())
            .partition(|&block| block == oldest || self.is_before(oldest, block));
        let removed = removed.into_iter().map(|block| self.nodes[block].id).collect();
        let records: Vec<_> = kept.into_iter().map(|block| self.record_at(block)).collect();
        let (best, final_block) = (self.selected_tip(), self.final_block());
        let accepts_parallel = self.accepts_parallel;
        *self = Self { accepts_parallel, ..Self::link_all(records, self.depths) };
        (self.best, self.final_block) = (self.index[&best], self.index[&final_block]);
        Some(Pruned { chain, removed })
    }

    /// Changes [`Depths::history`]. It must not get less.
    pub(crate) fn set_history(&mut self, history: u64) {
        self.depths.history = history;
    }

    /// How many blocks are in memory.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Always false, since there is always a genesis block.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Whether a block is in memory.
    pub fn contains(&self, id: &Hash256) -> bool {
        self.index.contains_key(id)
    }

    /// Whether `ancestor` can be reached from `block` by following parents.
    /// A block is not its own ancestor. Returns `None` if either is unknown.
    pub fn is_ancestor(&self, ancestor: &Hash256, block: &Hash256) -> Option<bool> {
        Some(self.is_before(*self.index.get(ancestor)?, *self.index.get(block)?))
    }

    /// Where a block with these parents would stand, or why it would be refused.
    /// Miners use this to prepare a new block.
    pub fn place(&self, parents: &[Hash256]) -> Result<Placement, DagError> {
        let parents = self.resolve(parents)?;
        let draft = self.draft(&parents)?;
        self.check_finality(&parents)?;
        Ok(self.describe(draft))
    }

    /// The stored placement of a block. `None` if it is unknown or genesis.
    pub fn placement(&self, id: &Hash256) -> Option<Placement> {
        let node = &self.nodes[*self.index.get(id)?];
        (node.depth > 0).then(|| node.place.clone())
    }

    /// The position of a block, which is 0 for genesis.
    pub fn position(&self, id: &Hash256) -> Option<u64> {
        Some(self.nodes[*self.index.get(id)?].place.blue_score)
    }

    /// The work of a block. `None` if it is not in memory.
    pub fn work(&self, id: &Hash256) -> Option<U256> {
        Some(self.nodes[*self.index.get(id)?].work)
    }

    /// The last block of the current selected chain on the selected chain of
    /// another block. `None` if it is no longer in memory.
    pub fn fork_of(&self, block: &Hash256) -> Option<Hash256> {
        let mut at = *self.index.get(block)?;
        // Once a block is on the current chain, so is everything before it.
        while !self.is_on_chain_of(at, self.best) {
            let above = self.above(at)?;
            let jump = self.nodes[at].jump;
            at = if self.is_on_chain_of(jump, self.best) { above } else { jump };
        }
        Some(self.nodes[at].id)
    }

    /// Whether new blocks could still merge a block with these parents, or
    /// could do so until about `extra` positions ago.
    pub fn is_recent(&self, parents: &[Hash256], extra: u64) -> bool {
        let tip = self.selected_tip();
        let depth = self.depths.merge + extra;
        let oldest = self.position(&tip).unwrap_or(0).saturating_sub(depth);
        let Some(root) = self.chain_block_at(&tip, oldest) else { return false };
        parents
            .iter()
            .any(|parent| *parent == root || self.is_ancestor(&root, parent) == Some(true))
    }

    /// The block that sets the mining key for a position after `from`, which
    /// must be less than [`KEY_INTERVAL`] ahead. `None` if `from` is unknown.
    pub fn key_block(&self, from: &Hash256, position: u64) -> Option<Hash256> {
        self.marked(0, from, key_position(position))
    }

    /// The block whose view of the unspent outputs a block must state if it is
    /// at `position`, and is `from` itself or comes shortly after it.
    pub fn state_block(&self, from: &Hash256, position: u64) -> Option<Hash256> {
        self.marked(1, from, state_position(position))
    }

    /// Like [`BlockDag::chain_block_at`] for the last two multiples of an
    /// interval.
    fn marked(&self, which: usize, from: &Hash256, position: u64) -> Option<Hash256> {
        let node = &self.nodes[*self.index.get(from)?];
        let interval = INTERVALS[which];
        let back = (node.place.blue_score / interval).checked_sub(position / interval)?;
        node.marks[which].get(usize::try_from(back).ok()?).copied()
    }

    /// Adds a block whose contents have already been checked. `work` is the
    /// work its target stands for.
    pub fn insert(
        &mut self,
        id: Hash256,
        parents: &[Hash256],
        work: U256,
    ) -> Result<Placement, DagError> {
        if self.contains(&id) {
            return Err(DagError::Duplicate);
        }
        // Order relies on every block being heavier than those behind it.
        if work.is_zero() {
            return Err(DagError::NoWork);
        }
        let parents = self.resolve(parents)?;
        let draft = self.draft(&parents)?;
        self.check_finality(&parents)?;

        let above = &self.nodes[draft.selected_parent];
        let ids = |list: &[Index]| list.iter().map(|&i| self.nodes[i].id).collect();
        let counts = draft.parallel_blues.iter();
        let parallel_blues =
            counts.map(|(&blue, &count)| (self.nodes[blue].id, count as u32)).collect();
        let (parent, block) = ((above.id, above.place.blue_score), (id, draft.blue_score));
        let marks = [0, 1].map(|i| next_marks(INTERVALS[i], above.marks[i], parent, block));
        let (parents, depth) = (ids(&parents), above.depth + 1);
        let place = self.describe(draft);

        let new = self.nodes.len();
        self.link(Record { id, parents, work, place: place.clone(), parallel_blues, depth, marks });
        if self.weight(new) > self.weight(self.best) && self.is_on_chain_of(self.final_block, new) {
            self.best = new;
        }
        Ok(place)
    }

    /// A block and its selected chain as far back as it is in memory, newest
    /// first. Empty if the block is unknown.
    pub fn selected_chain(&self, from: &Hash256) -> impl Iterator<Item = Hash256> {
        std::iter::successors(self.index.get(from).copied(), |&at| self.above(at))
            .map(|at| self.nodes[at].id)
    }

    /// The selected parent, if it is in memory.
    fn above(&self, block: Index) -> Option<Index> {
        Some(self.nodes[block].selected_parent).filter(|&above| above != block)
    }

    /// The last block at or before `position` on the selected chain of `from`,
    /// which may be `from` itself. Returns `None` if `from` is unknown or the
    /// block is no longer in memory.
    pub fn chain_block_at(&self, from: &Hash256, position: u64) -> Option<Hash256> {
        let from = *self.index.get(from)?;
        Some(self.nodes[self.chain_index_at(from, position)?].id)
    }

    fn chain_index_at(&self, from: Index, position: u64) -> Option<Index> {
        let mut at = from;
        while self.nodes[at].place.blue_score > position {
            let above = self.above(at)?;
            let jump = self.nodes[at].jump;
            at = if self.nodes[jump].place.blue_score > position { jump } else { above };
        }
        Some(at)
    }

    /// The tip that the whole network should build on.
    pub fn selected_tip(&self) -> Hash256 {
        self.nodes[self.best].id
    }

    /// The newest block that can no longer be undone. At first, genesis.
    pub fn final_block(&self) -> Hash256 {
        self.nodes[self.final_block].id
    }

    /// Makes everything final that is deep enough behind the selected tip, and
    /// returns the newest final block.
    ///
    /// A node should call this after every block, but not while it is catching
    /// up. Until it has compared what several others offer, it cannot know
    /// that the chain it is reading is the heaviest.
    pub fn finalize(&mut self) -> Hash256 {
        let position = self.nodes[self.best].place.blue_score.saturating_sub(self.depths.finality);
        // What is no longer in memory was final before.
        if let Some(candidate) = self.chain_index_at(self.best, position)
            && self.nodes[candidate].depth > self.nodes[self.final_block].depth
        {
            self.final_block = candidate;
            self.accepts_parallel = false;
        }
        self.final_block()
    }

    /// Accepts blocks parallel to the final block, until a later one is final.
    ///
    /// A node that starts with a final block and has nothing after it needs this.
    /// The next blocks merge some that were mined at the same time as that block.
    /// Other nodes got those long before it was final. The final block itself
    /// still stays on the selected chain.
    pub(crate) fn accept_parallel_to_final(&mut self) {
        self.accepts_parallel = true;
    }

    /// Continues with a block that was final before. Returns false if the block
    /// is unknown.
    fn restore_final(&mut self, block: &Hash256) -> bool {
        let Some(&block) = self.index.get(block) else { return false };
        self.final_block = block;
        self.best = (block..self.nodes.len())
            .filter(|&other| self.is_on_chain_of(block, other))
            .max_by_key(|&other| self.weight(other))
            .expect("the final block is on its own chain");
        true
    }

    /// The parents for a new block: the selected tip and as many other tips as
    /// the limits allow, in ascending order of id as headers require.
    pub fn parents_for_new_block(&self) -> Vec<Hash256> {
        let mut chosen = vec![self.best];
        for tip in self.sorted_tips() {
            if chosen.len() == MAX_PARENTS {
                break;
            }
            // A heavier tip contradicts final history. As a parent it would
            // become the selected one.
            if self.weight(tip) >= self.weight(self.best) {
                continue;
            }
            chosen.push(tip);
            if self.draft(&chosen).is_err() {
                chosen.pop();
            }
        }
        let mut ids: Vec<Hash256> = chosen.into_iter().map(|i| self.nodes[i].id).collect();
        ids.sort_unstable();
        ids
    }

    /// Tips from heaviest to lightest.
    fn sorted_tips(&self) -> Vec<Index> {
        let mut tips: Vec<Index> = self.tips.iter().copied().collect();
        tips.sort_unstable_by_key(|&tip| std::cmp::Reverse(self.weight(tip)));
        tips
    }

    /// Sorts blocks by the work behind them, then by id. A block always sorts
    /// after everything it builds on.
    fn weight(&self, block: Index) -> (U256, Hash256) {
        (self.nodes[block].place.blue_work, self.nodes[block].id)
    }

    fn resolve(&self, parents: &[Hash256]) -> Result<Vec<Index>, DagError> {
        parents
            .iter()
            .map(|id| self.index.get(id).copied().ok_or(DagError::UnknownParent(*id)))
            .collect()
    }

    /// Refuses a block that does not have the final block behind it.
    ///
    /// No block that is still acceptable can merge such a block, so there is no
    /// reason to keep it. It could be junk made with old, low difficulty.
    fn check_finality(&self, parents: &[Index]) -> Result<(), DagError> {
        let knows_final = |&parent: &Index| {
            self.accepts_parallel
                || parent == self.final_block
                || self.is_before(self.final_block, parent)
        };
        if parents.iter().any(knows_final) { Ok(()) } else { Err(DagError::AgainstFinality) }
    }

    fn describe(&self, draft: Draft) -> Placement {
        let ids = |list: &[Index]| list.iter().map(|&i| self.nodes[i].id).collect();
        let mut rest: Vec<Index> = draft.blues[1..].iter().chain(&draft.reds).copied().collect();
        rest.sort_unstable_by_key(|&block| self.weight(block));
        let order = [&[draft.selected_parent], &rest[..]].concat();
        Placement {
            selected_parent: self.nodes[draft.selected_parent].id,
            blues: ids(&draft.blues),
            reds: ids(&draft.reds),
            order: ids(&order),
            blue_score: draft.blue_score,
            blue_work: draft.blue_work,
            pace: draft.pace,
        }
    }

    fn draft(&self, parents: &[Index]) -> Result<Draft, DagError> {
        let selected_parent = parents
            .iter()
            .copied()
            .max_by_key(|&parent| self.weight(parent))
            .ok_or(DagError::NoParents)?;
        for (i, &parent) in parents.iter().enumerate() {
            let behind = |&other: &Index| self.is_before(parent, other);
            if parents[..i].contains(&parent) || parents.iter().any(behind) {
                return Err(DagError::RedundantParent(self.nodes[parent].id));
            }
        }

        let mut draft = Draft {
            selected_parent,
            blues: vec![selected_parent],
            reds: Vec::new(),
            parallel_blues: HashMap::from([(selected_parent, 0)]),
            blue_score: 0,
            blue_work: U256::zero(),
            pace: 0,
        };
        for candidate in self.merge_set(selected_parent, parents)? {
            match self.parallel_blues_if_blue(&draft, candidate)? {
                Some(parallel) => {
                    draft.blues.push(candidate);
                    draft.parallel_blues.insert(candidate, parallel.len());
                    for (block, count) in parallel {
                        draft.parallel_blues.insert(block, count + 1);
                    }
                }
                None => draft.reds.push(candidate),
            }
        }
        self.check_merge_depth(&draft)?;

        let above = &self.nodes[selected_parent].place;
        let in_time = |&&block: &&Index| {
            self.nodes[block].place.blue_score + MAX_PACE_LAG >= above.blue_score
        };
        let merged = draft.blues.iter().chain(&draft.reds);
        draft.pace = above.pace + merged.filter(in_time).count() as u64;
        draft.blue_score = above.blue_score + draft.blues.len() as u64;
        draft.blue_work = draft
            .blues
            .iter()
            .fold(above.blue_work, |sum, &blue| sum.saturating_add(self.nodes[blue].work));
        Ok(draft)
    }

    /// Refuses blocks that forked off too long ago.
    ///
    /// Whether a block is too old changes from one second to the next. Someone
    /// could release a block at the last moment, so that some miners merge it
    /// and the others cannot merge those miners' blocks any more. An old block
    /// is therefore still accepted together with a recent blue block that has
    /// already merged it.
    fn check_merge_depth(&self, draft: &Draft) -> Result<(), DagError> {
        let above = draft.selected_parent;
        let oldest = self.nodes[above].place.blue_score.saturating_sub(self.depths.merge);
        let root = self.chain_index_at(above, oldest).ok_or(DagError::AgainstFinality)?;
        let recent = |&block: &Index| self.is_before(root, block);
        let merged_blues = &draft.blues[1..];
        let recent_blues: Vec<Index> = merged_blues.iter().copied().filter(recent).collect();
        for &block in merged_blues.iter().chain(&draft.reds) {
            let vouched_for = || recent_blues.iter().any(|&blue| self.is_before(block, blue));
            if !recent(&block) && !vouched_for() {
                return Err(DagError::MergesTooOld(self.nodes[block].id));
            }
        }
        Ok(())
    }

    /// Everything behind `parents` that is not behind the selected parent,
    /// in order and without the selected parent itself. What is no longer in
    /// memory is behind the selected parent.
    fn merge_set(&self, selected: Index, parents: &[Index]) -> Result<Vec<Index>, DagError> {
        let mut found = HashSet::new();
        let mut queue: Vec<Index> = parents.to_vec();
        while let Some(block) = queue.pop() {
            if block == selected || found.contains(&block) || self.is_before(block, selected) {
                continue;
            }
            if found.len() == MAX_MERGE_SET {
                return Err(DagError::MergeSetTooLarge);
            }
            found.insert(block);
            queue.extend(&self.nodes[block].parents);
        }
        let mut merge_set: Vec<Index> = found.into_iter().collect();
        merge_set.sort_unstable_by_key(|&block| self.weight(block));
        Ok(merge_set)
    }

    /// Decides whether `candidate` can join the blue blocks of `draft`. If so,
    /// returns the blue blocks parallel to it, each with its current count.
    fn parallel_blues_if_blue(
        &self,
        draft: &Draft,
        candidate: Index,
    ) -> Result<Option<Vec<(Index, usize)>>, DagError> {
        // The selected parent and K others. Any more could not all be blue.
        if draft.blues.len() > K {
            return Ok(None);
        }
        let mut parallel = Vec::new();
        let mut blues = &draft.blues;
        let mut next = draft.selected_parent;
        loop {
            // The candidate is not behind the selected parent, so a blue block
            // is parallel to it unless it is behind the candidate.
            for &blue in blues {
                if self.is_before(blue, candidate) {
                    continue;
                }
                let count = self.parallel_blue_count(draft, blue)?;
                if parallel.len() == K || count == K {
                    return Ok(None);
                }
                parallel.push((blue, count));
            }
            // Everything behind this chain block is behind the candidate too.
            if self.is_before(next, candidate) {
                return Ok(Some(parallel));
            }
            blues = &self.nodes[next].blues;
            next = self.above(next).ok_or(DagError::AgainstFinality)?;
        }
    }

    /// How many blue blocks are parallel to a blue block, as seen from `draft`:
    /// the most recent count recorded along the selected chain.
    fn parallel_blue_count(&self, draft: &Draft, blue: Index) -> Result<usize, DagError> {
        let mut counts = &draft.parallel_blues;
        let mut next = draft.selected_parent;
        loop {
            if let Some(&count) = counts.get(&blue) {
                return Ok(count);
            }
            counts = &self.nodes[next].parallel_blues;
            next = self.above(next).ok_or(DagError::AgainstFinality)?;
        }
    }

    /// Whether `a` can be reached from `b` by following parents.
    ///
    /// Everything behind `b` was either on its selected chain or merged by a
    /// block on that chain, so it is enough to look at those two cases.
    fn is_before(&self, a: Index, b: Index) -> bool {
        a != b
            && (self.is_on_chain_of(a, b)
                || self.nodes[a].merged_by.iter().any(|&merger| self.is_on_chain_of(merger, b)))
    }

    /// Whether `a` is `b` or on the selected chain behind it.
    fn is_on_chain_of(&self, a: Index, b: Index) -> bool {
        let depth = self.nodes[a].depth;
        let mut at = b;
        while self.nodes[at].depth > depth {
            // Whatever is in memory comes after what is not.
            let Some(above) = self.above(at) else { return false };
            let jump = self.nodes[at].jump;
            at = if self.nodes[jump].depth >= depth { jump } else { above };
        }
        at == a
    }

    /// The jump target for a child of `parent` (Myers, 1983).
    fn jump_from(&self, parent: Index) -> Index {
        let near = self.nodes[parent].jump;
        let far = self.nodes[near].jump;
        let depth = |i: Index| self.nodes[i].depth;
        if depth(parent) - depth(near) == depth(near) - depth(far) { far } else { parent }
    }
}

impl Encode for Record {
    fn encode(&self, out: &mut Vec<u8>) {
        self.id.encode(out);
        encode_list(&self.parents, out);
        encode_work(&self.work, out);
        let place = &self.place;
        place.selected_parent.encode(out);
        for list in [&place.blues, &place.reds, &place.order] {
            encode_list(list, out);
        }
        place.blue_score.encode(out);
        encode_work(&place.blue_work, out);
        place.pace.encode(out);
        encode_list(&self.parallel_blues, out);
        self.depth.encode(out);
        self.marks.iter().flatten().for_each(|mark| mark.encode(out));
    }
}

impl Decode for Record {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        const MAX_LIST: usize = MAX_MERGE_SET + 1;
        let work = |input: &mut Reader<'_>| Ok(U256::from_little_endian(&input.array::<32>()?));
        let marks = |input: &mut Reader<'_>| Ok([Hash256::decode(input)?, Hash256::decode(input)?]);
        Ok(Self {
            id: Hash256::decode(input)?,
            parents: input.list(MAX_PARENTS)?,
            work: work(input)?,
            place: Placement {
                selected_parent: Hash256::decode(input)?,
                blues: input.list(MAX_LIST)?,
                reds: input.list(MAX_LIST)?,
                order: input.list(MAX_LIST)?,
                blue_score: u64::decode(input)?,
                blue_work: work(input)?,
                pace: u64::decode(input)?,
            },
            parallel_blues: input.list(MAX_LIST * MAX_LIST)?,
            depth: u64::decode(input)?,
            marks: [marks(input)?, marks(input)?],
        })
    }
}

fn encode_work(work: &U256, out: &mut Vec<u8>) {
    out.extend_from_slice(&work.to_little_endian());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Marks are only a shortcut for looking back along the chain.
    #[test]
    fn marks_agree_with_the_chain() {
        const INTERVAL: u64 = 32;
        let id = |position: u64| Hash256([position as u8 + 1; 32]);
        for seed in 0..50u64 {
            let mut chain = vec![(id(0), 0)];
            let mut marks = [id(0); 2];
            while let Some(&parent) = chain.last()
                && parent.1 < 200
            {
                let position = parent.1 + 1 + (seed * 31 + parent.1 * 17) % (K as u64 + 1);
                let block = (id(position), position);
                marks = next_marks(INTERVAL, marks, parent, block);
                chain.push(block);
                for (back, mark) in (0..).zip(marks) {
                    let Some(multiple) = (position / INTERVAL).checked_sub(back) else { continue };
                    let at = |(_, at): &&(Hash256, u64)| *at <= multiple * INTERVAL;
                    assert_eq!(chain.iter().rev().find(at).unwrap().0, mark);
                }
            }
        }
    }
}
