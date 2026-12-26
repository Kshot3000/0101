//! Who owns what, following the block order.
//!
//! Blocks mined in parallel do not know about each other, so they may contain
//! the same payment, or two that spend the same coins. Such blocks are still
//! valid. Their payments are tried one by one in the agreed order, and those
//! that no longer work are skipped.
//!
//! All this happens when a block on the selected chain merges others:
//!
//! * The payments in the merged blocks take effect. The block's own payments
//!   wait for the next block on the chain.
//! * Every merged blue block earns the block reward and the fees of its
//!   payments that took effect.
//! * Red blocks earn nothing. Their fees go to the merging block, so there is
//!   a reason to include their payments and none to mine in secret.
//! * Blocks also state a hash of the unspent outputs, for the benefit of new
//!   nodes. A blue block that states it wrongly is treated like a red one when
//!   it comes to payment. Its reward is never created.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use thiserror::Error;
use zero1_core::{
    amount::Amount,
    block::Block,
    emission::block_reward,
    encoding::{Decode, DecodeError, Encode, Reader, encode_list},
    hash::Hash256,
    network::Network,
    state_root::{STATE_INTERVAL, state_position, state_root},
    transaction::{OutPoint, TxOutput},
    utxo::{Undo, UtxoEntry, UtxoSet, UtxoStore, UtxoView},
    validation::{SpendContext, check_spend},
};

use crate::dag::BlockDag;

/// Which of a block's earnings an [`OutPoint`] means.
pub const REWARD_INDEX: u32 = 0;
pub const RED_FEES_INDEX: u32 = 1;

/// Access to whole blocks, whatever stores them.
pub trait BlockSource {
    /// Every block returned must have passed [`Block::check`].
    fn block(&self, id: &Hash256) -> Option<Arc<Block>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum StateError {
    #[error("block {0} is not in the block order")]
    UnknownBlock(Hash256),
    #[error("block {0} would undo history that is already final")]
    AgainstFinality(Hash256),
    #[error("the contents of block {0} are missing")]
    MissingContents(Hash256),
    #[error("the stored state is damaged")]
    Damaged,
}

/// Why [`ChainState::move_to`] stopped, and what it had changed by then.
///
/// The changes are real and stay in place. Whoever keeps track of payments must
/// take them into account, or payments that were undone would be forgotten.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{error}")]
pub struct MoveError {
    pub error: StateError,
    pub change: Change,
}

impl From<StateError> for MoveError {
    /// An error before anything changed.
    fn from(error: StateError) -> Self {
        Self { error, change: Change::default() }
    }
}

/// What changed when one block of the selected chain took effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainStep {
    pub block: Hash256,
    /// The ids of the payments that took effect, in order.
    pub payments: Vec<Hash256>,
    /// Everything that those payments spent.
    pub spent: Vec<OutPoint>,
}

/// How the state got from one block to another. Undo comes first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    /// Newest first.
    pub undone: Vec<ChainStep>,
    /// Oldest first.
    pub applied: Vec<ChainStep>,
}

/// What a block changed, which is what it takes to undo it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    parent: Hash256,
    payments: Vec<Hash256>,
    undo: Vec<Undo>,
}

impl Encode for Applied {
    fn encode(&self, out: &mut Vec<u8>) {
        self.parent.encode(out);
        encode_list(&self.payments, out);
        encode_list(&self.undo, out);
    }
}

impl Decode for Applied {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        // Never comes from strangers, so there is no need for a tight limit.
        let max = u32::MAX as usize;
        Ok(Self {
            parent: Hash256::decode(input)?,
            payments: input.list(max)?,
            undo: input.list(max)?,
        })
    }
}

/// Where a [`ChainState`] is kept.
///
/// Reading cannot report an error here. A store that can fail must remember
/// that it did, and its user must then throw away everything since the last
/// good point.
pub trait StateStore: UtxoStore {
    /// The block whose view this is.
    fn tip(&self) -> Hash256;
    fn set_tip(&mut self, block: Hash256);

    /// Nothing at or before this block can be undone.
    fn base(&self) -> Hash256;
    fn set_base(&mut self, block: Hash256);

    /// What each block between the base and the tip changed.
    fn is_applied(&self, block: &Hash256) -> bool;
    fn insert_applied(&mut self, block: Hash256, applied: Applied);
    fn take_applied(&mut self, block: &Hash256) -> Option<Applied>;

    /// The hash of the unspent outputs at each chain block that others state,
    /// see [`state_position`]. There are about 21 a day.
    fn root_at(&self, block: &Hash256) -> Option<Hash256>;
    fn insert_root(&mut self, block: Hash256, root: Hash256);
    fn remove_root(&mut self, block: &Hash256);

    /// See [`state_root`].
    fn hash_utxos(&mut self) -> Hash256;
}

/// Keeps everything in memory.
pub struct MemoryState {
    utxos: UtxoSet,
    tip: Hash256,
    base: Hash256,
    applied: HashMap<Hash256, Applied>,
    roots: HashMap<Hash256, Hash256>,
}

impl UtxoView for MemoryState {
    fn get(&self, outpoint: &OutPoint) -> Option<UtxoEntry> {
        self.utxos.get(outpoint)
    }
}

impl UtxoStore for MemoryState {
    fn insert(&mut self, outpoint: OutPoint, entry: UtxoEntry) {
        self.utxos.insert(outpoint, entry);
    }

    fn remove(&mut self, outpoint: &OutPoint) -> Option<UtxoEntry> {
        self.utxos.remove(outpoint)
    }
}

impl StateStore for MemoryState {
    fn tip(&self) -> Hash256 {
        self.tip
    }

    fn set_tip(&mut self, block: Hash256) {
        self.tip = block;
    }

    fn base(&self) -> Hash256 {
        self.base
    }

    fn set_base(&mut self, block: Hash256) {
        self.base = block;
    }

    fn is_applied(&self, block: &Hash256) -> bool {
        self.applied.contains_key(block)
    }

    fn insert_applied(&mut self, block: Hash256, applied: Applied) {
        self.applied.insert(block, applied);
    }

    fn take_applied(&mut self, block: &Hash256) -> Option<Applied> {
        self.applied.remove(block)
    }

    fn root_at(&self, block: &Hash256) -> Option<Hash256> {
        self.roots.get(block).copied()
    }

    fn insert_root(&mut self, block: Hash256, root: Hash256) {
        self.roots.insert(block, root);
    }

    fn remove_root(&mut self, block: &Hash256) {
        self.roots.remove(block);
    }

    fn hash_utxos(&mut self) -> Hash256 {
        state_root(self.utxos.iter())
    }
}

/// The unspent outputs as seen from one block on the selected chain.
pub struct ChainState<S = MemoryState> {
    network: Network,
    genesis: Hash256,
    store: S,
}

impl ChainState {
    /// Starts at genesis in memory. Nobody owns anything yet.
    pub fn new(network: Network, genesis: Hash256) -> Self {
        let store = MemoryState {
            utxos: UtxoSet::default(),
            tip: genesis,
            base: genesis,
            applied: HashMap::new(),
            roots: HashMap::new(),
        };
        Self::with_store(network, genesis, store)
    }

    pub fn utxos(&self) -> &UtxoSet {
        &self.store.utxos
    }
}

impl<S: StateStore> ChainState<S> {
    /// Continues with what is in the store. An empty store must have genesis as
    /// its tip and its base.
    pub fn with_store(network: Network, genesis: Hash256, store: S) -> Self {
        Self { network, genesis, store }
    }

    pub fn into_store(self) -> S {
        self.store
    }

    /// The block whose view this is.
    pub fn tip(&self) -> Hash256 {
        self.store.tip()
    }

    /// The hash of the unspent outputs as seen from a block on the selected
    /// chain, if it is one that later blocks have to state.
    pub fn root_at(&self, block: &Hash256) -> Option<Hash256> {
        self.store.root_at(block)
    }

    /// Whether a block states the right unspent outputs.
    fn states_correctly(&self, id: &Hash256, block: &Block, dag: &BlockDag) -> bool {
        let Some(place) = dag.placement(id) else { return false };
        dag.chain_block_at(&place.selected_parent, state_position(place.blue_score))
            .and_then(|at| self.root_at(&at))
            .is_some_and(|root| root == block.header.state_root)
    }

    /// Moves to the view of another block, normally the selected tip. Blocks
    /// that are no longer on the selected chain are undone first.
    ///
    /// After an error the state is still correct, but for the block that
    /// [`ChainState::tip`] then names. Calling again carries on from there.
    pub fn move_to(
        &mut self,
        target: &Hash256,
        dag: &BlockDag,
        blocks: &impl BlockSource,
    ) -> Result<Change, MoveError> {
        if !dag.contains(target) {
            return Err(StateError::UnknownBlock(*target).into());
        }
        let base = self.store.base();
        let mut ahead = Vec::new();
        let mut fork = None;
        for id in dag.selected_chain(target) {
            if id == base || self.store.is_applied(&id) {
                fork = Some(id);
                break;
            }
            ahead.push(id);
        }
        let fork = fork.ok_or(StateError::AgainstFinality(*target))?;

        let mut change = Change::default();
        while self.store.tip() != fork {
            match self.undo_tip() {
                Ok(step) => change.undone.push(step),
                Err(error) => return Err(MoveError { error, change }),
            }
        }
        for id in ahead.into_iter().rev() {
            match self.apply(id, dag, blocks) {
                Ok(step) => change.applied.push(step),
                Err(error) => return Err(MoveError { error, change }),
            }
        }
        Ok(change)
    }

    /// Forgets how to undo `block` and everything before it, once it is final.
    /// Returns false if the block is not between the last one and the tip.
    pub fn finalize(&mut self, block: &Hash256) -> bool {
        let base = self.store.base();
        let mut at = *block;
        while at != base {
            let Some(applied) = self.store.take_applied(&at) else { return false };
            at = applied.parent;
        }
        self.store.set_base(*block);
        true
    }

    fn undo_tip(&mut self) -> Result<ChainStep, StateError> {
        let block = self.store.tip();
        let applied = self.store.take_applied(&block).ok_or(StateError::Damaged)?;
        let spent = applied.undo.iter().flat_map(Undo::spent).collect();
        for undo in applied.undo.into_iter().rev() {
            self.store.revert(undo);
        }
        self.store.set_tip(applied.parent);
        self.store.remove_root(&applied.parent);
        Ok(ChainStep { block, payments: applied.payments, spent })
    }

    /// Applies the next block on the selected chain.
    fn apply(
        &mut self,
        id: Hash256,
        dag: &BlockDag,
        blocks: &impl BlockSource,
    ) -> Result<ChainStep, StateError> {
        let placement = dag.placement(&id).ok_or(StateError::UnknownBlock(id))?;
        let load = |id: Hash256| blocks.block(&id).ok_or(StateError::MissingContents(id));
        // Everything is loaded before anything changes. Genesis has nothing to
        // apply and earns nothing.
        let own = load(id)?;
        let merged = placement
            .order
            .iter()
            .filter(|merged| **merged != self.genesis)
            .map(|&merged| Ok((merged, load(merged)?)))
            .collect::<Result<Vec<_>, StateError>>()?;

        let position = placement.blue_score;
        let parent = placement.selected_parent;
        // Is the parent the last chain block up to a multiple of the interval?
        let reached = dag.placement(&parent).map_or(0, |place| place.blue_score);
        let last_multiple = (position - 1) / STATE_INTERVAL * STATE_INTERVAL;
        if reached <= last_multiple {
            let root = self.store.hash_utxos();
            self.store.insert_root(parent, root);
        }

        let context = SpendContext {
            network: self.network,
            position,
            // A future release would set the position from which ML-DSA is off.
            primary_keys_enabled: true,
        };
        let mut payments = Vec::new();
        let mut undo = Vec::new();
        let mut fees = HashMap::new();
        for (merged, block) in &merged {
            let mut total = Amount::ZERO;
            for payment in &block.payments {
                let Ok(fee) = check_spend(payment, &self.store, &context) else { continue };
                undo.push(self.store.apply(payment, position).map_err(|_| StateError::Damaged)?);
                payments.push(payment.txid());
                total = add(total, fee);
            }
            fees.insert(*merged, total);
        }

        // Rewards are numbered by position among all blue blocks. The first
        // blue block here comes right after those behind the selected parent.
        let first = placement.blue_score - placement.blues.len() as u64;
        let rewards: HashMap<Hash256, u64> = placement.blues.iter().copied().zip(first..).collect();
        let paid: HashSet<Hash256> = merged
            .iter()
            .filter(|(id, block)| rewards.contains_key(id) && self.states_correctly(id, block, dag))
            .map(|(id, _)| *id)
            .collect();
        let mut credit = |block: Hash256, index: u32, contents: &Block, amount: Amount| {
            if amount == Amount::ZERO {
                return;
            }
            let output = TxOutput { amount, address: contents.coinbase.address };
            let outpoint = OutPoint { source: block, index };
            let done = self.store.credit(outpoint, output, position);
            undo.push(done.expect("a block is merged once on a chain"));
        };
        let mut red_fees = Amount::ZERO;
        for (merged, block) in &merged {
            match rewards.get(merged).filter(|_| paid.contains(merged)) {
                // Genesis has number 0 and is not paid.
                Some(number) => {
                    let earned = add(block_reward(number - 1), fees[merged]);
                    credit(*merged, REWARD_INDEX, block, earned);
                }
                None => red_fees = add(red_fees, fees[merged]),
            }
        }
        credit(id, RED_FEES_INDEX, &own, red_fees);

        let spent = undo.iter().flat_map(Undo::spent).collect();
        self.store.insert_applied(id, Applied { parent, payments: payments.clone(), undo });
        self.store.set_tip(id);
        Ok(ChainStep { block: id, payments, spent })
    }
}

fn add(a: Amount, b: Amount) -> Amount {
    a.checked_add(b).expect("there are never more coins than the supply schedule creates")
}
