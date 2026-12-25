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

use std::{collections::HashMap, sync::Arc};

use thiserror::Error;
use zero1_core::{
    amount::Amount,
    block::Block,
    emission::block_reward,
    hash::Hash256,
    network::Network,
    transaction::{OutPoint, TxOutput},
    utxo::{Undo, UtxoSet},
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
}

/// What changed when one block of the selected chain took effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChainStep {
    pub block: Hash256,
    /// The ids of the payments that took effect, in order.
    pub payments: Vec<Hash256>,
}

/// How the state got from one block to another. Undo comes first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    /// Newest first.
    pub undone: Vec<ChainStep>,
    /// Oldest first.
    pub applied: Vec<ChainStep>,
}

struct Applied {
    parent: Hash256,
    payments: Vec<Hash256>,
    undo: Vec<Undo>,
}

/// The unspent outputs as seen from one block on the selected chain.
pub struct ChainState {
    network: Network,
    genesis: Hash256,
    /// Nothing at or before this block can be undone.
    base: Hash256,
    tip: Hash256,
    utxos: UtxoSet,
    /// What each block between `base` and `tip` changed.
    applied: HashMap<Hash256, Applied>,
}

impl ChainState {
    /// Starts at genesis, where nobody owns anything.
    pub fn new(network: Network, genesis: Hash256) -> Self {
        Self {
            network,
            genesis,
            base: genesis,
            tip: genesis,
            utxos: UtxoSet::default(),
            applied: HashMap::new(),
        }
    }

    /// The block whose view this is.
    pub fn tip(&self) -> Hash256 {
        self.tip
    }

    pub fn utxos(&self) -> &UtxoSet {
        &self.utxos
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
    ) -> Result<Change, StateError> {
        if !dag.contains(target) {
            return Err(StateError::UnknownBlock(*target));
        }
        let is_applied = |id: &Hash256| *id == self.base || self.applied.contains_key(id);
        let mut ahead = Vec::new();
        let mut fork = None;
        for id in dag.selected_chain(target) {
            if is_applied(&id) {
                fork = Some(id);
                break;
            }
            ahead.push(id);
        }
        let fork = fork.ok_or(StateError::AgainstFinality(*target))?;

        let mut change = Change::default();
        while self.tip != fork {
            change.undone.push(self.undo_tip());
        }
        for id in ahead.into_iter().rev() {
            change.applied.push(self.apply(id, dag, blocks)?);
        }
        Ok(change)
    }

    /// Forgets how to undo `block` and everything before it, once it is final.
    /// Returns false if the block is not between the last one and the tip.
    pub fn finalize(&mut self, block: &Hash256) -> bool {
        if !self.applied.contains_key(block) {
            return *block == self.base;
        }
        let mut at = *block;
        while at != self.base {
            at = self.applied.remove(&at).expect("the chain leads back to the base").parent;
        }
        self.base = *block;
        true
    }

    fn undo_tip(&mut self) -> ChainStep {
        let block = self.tip;
        let applied = self.applied.remove(&block).expect("every block after the base has a record");
        for undo in applied.undo.into_iter().rev() {
            self.utxos.revert(undo);
        }
        self.tip = applied.parent;
        ChainStep { block, payments: applied.payments }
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
                let Ok(fee) = check_spend(payment, &self.utxos, &context) else { continue };
                undo.push(self.utxos.apply(payment, position).expect("the payment was checked"));
                payments.push(payment.txid());
                total = add(total, fee);
            }
            fees.insert(*merged, total);
        }

        // Rewards are numbered by position among all blue blocks. The first
        // blue block here comes right after those behind the selected parent.
        let first = placement.blue_score - placement.blues.len() as u64;
        let mut credit = |block: Hash256, index: u32, contents: &Block, amount: Amount| {
            if amount == Amount::ZERO {
                return;
            }
            let output = TxOutput { amount, address: contents.coinbase.address };
            let outpoint = OutPoint { source: block, index };
            let done = self.utxos.credit(outpoint, output, position);
            undo.push(done.expect("a block is merged once on a chain"));
        };
        let rewards: HashMap<Hash256, u64> = placement.blues.iter().copied().zip(first..).collect();
        let mut red_fees = Amount::ZERO;
        for (merged, block) in &merged {
            match rewards.get(merged) {
                // Genesis has number 0 and is not paid.
                Some(number) => {
                    let earned = add(block_reward(number - 1), fees[merged]);
                    credit(*merged, REWARD_INDEX, block, earned);
                }
                None => red_fees = add(red_fees, fees[merged]),
            }
        }
        credit(id, RED_FEES_INDEX, &own, red_fees);

        let parent = placement.selected_parent;
        self.applied.insert(id, Applied { parent, payments: payments.clone(), undo });
        self.tip = id;
        Ok(ChainStep { block: id, payments })
    }
}

fn add(a: Amount, b: Amount) -> Amount {
    a.checked_add(b).expect("there are never more coins than the supply schedule creates")
}
