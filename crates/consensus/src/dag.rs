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

use std::collections::{HashMap, HashSet};

use primitive_types::U256;
use thiserror::Error;
use zero1_core::{block::MAX_PARENTS, hash::Hash256};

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
}

impl Default for Depths {
    /// One hour to merge, twelve hours to finality.
    ///
    /// A shorter finality limits what a miner with most of the power can
    /// rewrite, but makes it more likely that a long network failure leaves
    /// two halves that need people to reunite them. Monero's deepest
    /// reorganization, in September 2025, went back 36 minutes.
    fn default() -> Self {
        Self { merge: 3_600, finality: 43_200 }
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
    parents: Vec<Index>,
    work: U256,

    // GHOSTDAG results. The genesis block is its own selected parent.
    selected_parent: Index,
    blues: Vec<Index>,
    reds: Vec<Index>,
    /// For each blue block whose count changed here: how many blue blocks are
    /// parallel to it, as seen from this block.
    parallel_blues: HashMap<Index, usize>,
    blue_score: u64,
    blue_work: U256,
    pace: u64,

    // Fast ancestor lookup.
    /// Distance to genesis along selected parents.
    depth: u64,
    /// A selected-chain ancestor further back, chosen so that any depth can be
    /// reached in a logarithmic number of steps.
    jump: Index,
    /// The blocks that have merged this one.
    merged_by: Vec<Index>,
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
}

const GENESIS: Index = 0;

impl BlockDag {
    pub fn new(genesis: Hash256) -> Self {
        Self::with_depths(genesis, Depths::default())
    }

    pub fn with_depths(genesis: Hash256, depths: Depths) -> Self {
        let node = Node {
            id: genesis,
            parents: Vec::new(),
            // Not zero, or the first block would weigh no more than genesis and
            // their ids would decide which of them is the tip.
            work: U256::one(),
            selected_parent: GENESIS,
            blues: Vec::new(),
            reds: Vec::new(),
            parallel_blues: HashMap::new(),
            blue_score: 0,
            blue_work: U256::zero(),
            pace: 0,
            depth: 0,
            jump: GENESIS,
            merged_by: Vec::new(),
        };
        Self {
            nodes: vec![node],
            index: HashMap::from([(genesis, GENESIS)]),
            tips: HashSet::from([GENESIS]),
            depths,
            best: GENESIS,
            final_block: GENESIS,
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Always false, since there is always a genesis block.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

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
        let index = *self.index.get(id)?;
        if index == GENESIS {
            return None;
        }
        let node = &self.nodes[index];
        Some(self.describe(Draft {
            selected_parent: node.selected_parent,
            blues: node.blues.clone(),
            reds: node.reds.clone(),
            parallel_blues: HashMap::new(),
            blue_score: node.blue_score,
            blue_work: node.blue_work,
            pace: node.pace,
        }))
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

        let new = self.nodes.len();
        for &merged in draft.blues.iter().chain(&draft.reds) {
            if merged != draft.selected_parent {
                self.nodes[merged].merged_by.push(new);
            }
        }
        for parent in &parents {
            self.tips.remove(parent);
        }
        self.tips.insert(new);
        self.index.insert(id, new);

        let above = &self.nodes[draft.selected_parent];
        let (depth, jump) = (above.depth + 1, self.jump_from(draft.selected_parent));
        self.nodes.push(Node {
            id,
            parents,
            work,
            selected_parent: draft.selected_parent,
            blues: draft.blues.clone(),
            reds: draft.reds.clone(),
            parallel_blues: draft.parallel_blues.clone(),
            blue_score: draft.blue_score,
            blue_work: draft.blue_work,
            pace: draft.pace,
            depth,
            jump,
            merged_by: Vec::new(),
        });
        if self.weight(new) > self.weight(self.best) && self.is_on_chain_of(self.final_block, new) {
            self.best = new;
        }
        Ok(self.describe(draft))
    }

    /// A block and its selected chain back to genesis, newest first. Empty if
    /// the block is unknown.
    pub fn selected_chain(&self, from: &Hash256) -> impl Iterator<Item = Hash256> {
        let above = |&at: &Index| (at != GENESIS).then(|| self.nodes[at].selected_parent);
        std::iter::successors(self.index.get(from).copied(), above).map(|at| self.nodes[at].id)
    }

    /// The last block at or before `position` on the selected chain of `from`,
    /// which may be `from` itself. Returns `None` if `from` is unknown.
    pub fn chain_block_at(&self, from: &Hash256, position: u64) -> Option<Hash256> {
        let from = *self.index.get(from)?;
        Some(self.nodes[self.chain_index_at(from, position)].id)
    }

    fn chain_index_at(&self, from: Index, position: u64) -> Index {
        let mut at = from;
        while self.nodes[at].blue_score > position {
            let node = &self.nodes[at];
            let far = self.nodes[node.jump].blue_score > position;
            at = if far { node.jump } else { node.selected_parent };
        }
        at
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
        let position = self.nodes[self.best].blue_score.saturating_sub(self.depths.finality);
        let candidate = self.chain_index_at(self.best, position);
        if self.nodes[candidate].depth > self.nodes[self.final_block].depth {
            self.final_block = candidate;
        }
        self.final_block()
    }

    /// Continues with a block that was final before, after inserting every known
    /// block again. Returns false if the block is unknown.
    pub fn restore_final(&mut self, block: &Hash256) -> bool {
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
        (self.nodes[block].blue_work, self.nodes[block].id)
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
            parent == self.final_block || self.is_before(self.final_block, parent)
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
            match self.parallel_blues_if_blue(&draft, candidate) {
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

        let above = &self.nodes[selected_parent];
        let in_time =
            |&&block: &&Index| self.nodes[block].blue_score + MAX_PACE_LAG >= above.blue_score;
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
        let oldest = self.nodes[above].blue_score.saturating_sub(self.depths.merge);
        let root = self.chain_index_at(above, oldest);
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
    /// in order and without the selected parent itself.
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
    ) -> Option<Vec<(Index, usize)>> {
        // The selected parent and K others. Any more could not all be blue.
        if draft.blues.len() > K {
            return None;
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
                let count = self.parallel_blue_count(draft, blue);
                if parallel.len() == K || count == K {
                    return None;
                }
                parallel.push((blue, count));
            }
            // Everything behind this chain block is behind the candidate too.
            if self.is_before(next, candidate) {
                return Some(parallel);
            }
            blues = &self.nodes[next].blues;
            next = self.nodes[next].selected_parent;
        }
    }

    /// How many blue blocks are parallel to a blue block, as seen from `draft`:
    /// the most recent count recorded along the selected chain.
    fn parallel_blue_count(&self, draft: &Draft, blue: Index) -> usize {
        let mut counts = &draft.parallel_blues;
        let mut next = draft.selected_parent;
        loop {
            if let Some(&count) = counts.get(&blue) {
                return count;
            }
            assert_ne!(next, GENESIS, "every blue block has a recorded count");
            counts = &self.nodes[next].parallel_blues;
            next = self.nodes[next].selected_parent;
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
            let node = &self.nodes[at];
            at =
                if self.nodes[node.jump].depth >= depth { node.jump } else { node.selected_parent };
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
