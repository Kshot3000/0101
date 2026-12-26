//! Payments that wait to be mined.
//!
//! These are rules that each node follows on its own, not rules of the chain.
//! A block may contain payments that the pool would refuse.
//!
//! - A payment must pay a minimum fee for the room that it takes in a block.
//!   This makes a flood expensive.
//! - A payment can only spend what is unspent as of the tip, not the outputs of
//!   another waiting payment. With a block every second, that is a short wait,
//!   and no payment in the pool depends on another.
//! - Of two payments that spend the same output, the first one stays, unless the
//!   other pays clearly more. So a payment with too low a fee can be replaced.
//! - When the pool is full, the payments with the lowest fees make room.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    hash::{BuildHasher, RandomState},
};

use thiserror::Error;
use zero1_consensus::state::Change;
use zero1_core::{
    amount::{Amount, MAX_SUPPLY},
    block::{MAX_BLOCK_BYTES, MAX_BLOCK_COINS},
    encoding::Encode,
    hash::Hash256,
    transaction::{OutPoint, Transaction},
    utxo::UtxoView,
    validation::{SpendContext, TxError, check_signatures, check_without_signatures},
};

/// Room that a block needs for everything but its payments.
pub const RESERVED_BYTES: usize = 1_000;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub min_rate: FeeRate,
    /// How large all waiting payments can be together. Must have room for at
    /// least one payment of any size.
    pub max_bytes: usize,
}

impl Default for Limits {
    /// An ordinary payment costs at least 0.0015 coins. Filling every block for
    /// a day at this rate costs about 17,000 coins, or 0.24% of what is mined in
    /// a day at first. The pool holds more than two minutes of full blocks.
    fn default() -> Self {
        Self { min_rate: FeeRate(20_000), max_bytes: 128_000_000 }
    }
}

/// A fee in smallest units for every 1,000 bytes of room in a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FeeRate(pub u64);

impl FeeRate {
    pub fn new(fee: Amount, room: u64) -> Self {
        let rate = u128::from(fee.units()) * 1_000 / u128::from(room);
        Self(rate.try_into().unwrap_or(u64::MAX))
    }

    /// The lowest fee that reaches this rate.
    pub fn fee(self, room: u64) -> Amount {
        let units = (u128::from(self.0) * u128::from(room)).div_ceil(1_000);
        units.try_into().ok().and_then(Amount::from_units).unwrap_or(MAX_SUPPLY)
    }

    fn plus(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }
}

/// How much of a block a payment uses up, in bytes. Blocks have a limit on
/// inputs and outputs too. A payment with very many of them uses that up first,
/// so it counts as if it were larger.
pub fn room(tx: &Transaction) -> u64 {
    room_for(tx.to_bytes().len(), tx.inputs.len() + tx.outputs.len())
}

/// Like [`room`], for a payment that is not signed yet. `bytes` is its size with
/// signatures, and `coins` how many inputs and outputs it has.
pub fn room_for(bytes: usize, coins: usize) -> u64 {
    bytes.max(coins * (MAX_BLOCK_BYTES / MAX_BLOCK_COINS)) as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum PoolError {
    #[error("the payment is already waiting")]
    Known,
    /// If an input is missing, the sender may just know a newer block.
    #[error(transparent)]
    Invalid(#[from] TxError),
    /// This also covers payments that spend the same as another, and those that
    /// come when the pool is full.
    #[error("the payment needs a fee of at least {required}")]
    FeeTooLow { required: Amount },
}

struct Entry {
    tx: Transaction,
    fee: Amount,
    rate: FeeRate,
    bytes: usize,
}

pub struct Pool {
    limits: Limits,
    entries: HashMap<Hash256, Entry>,
    /// Which payment spends what. No two spend the same.
    spenders: HashMap<OutPoint, Hash256>,
    by_rate: BTreeSet<(FeeRate, Hash256)>,
    bytes: usize,
}

impl Pool {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            entries: HashMap::new(),
            spenders: HashMap::new(),
            by_rate: BTreeSet::new(),
            bytes: 0,
        }
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The size of all waiting payments together.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn get(&self, txid: &Hash256) -> Option<&Transaction> {
        self.entries.get(txid).map(|entry| &entry.tx)
    }

    /// Every waiting payment, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (&Hash256, &Transaction)> {
        self.entries.iter().map(|(txid, entry)| (txid, &entry.tx))
    }

    /// Checks a payment against the unspent outputs as of the tip and lets it
    /// wait. Returns its id. On an error nothing changes.
    pub fn add(
        &mut self,
        tx: Transaction,
        utxos: &impl UtxoView,
        context: &SpendContext,
    ) -> Result<Hash256, PoolError> {
        let txid = tx.txid();
        if self.entries.contains_key(&txid) {
            return Err(PoolError::Known);
        }
        let (fee, spent) = check_without_signatures(&tx, utxos, context)?;
        let bytes = tx.to_bytes().len();
        let room = room(&tx);
        let rate = FeeRate::new(fee, room);
        let leaving = self.make_way(&tx, fee, bytes, room)?;
        // The costly check comes last, so that only payments that would get in
        // cause any work.
        check_signatures(&tx, context.network, &spent)?;

        for other in leaving {
            self.remove(&other);
        }
        self.spenders.extend(tx.inputs.iter().map(|input| (*input, txid)));
        self.by_rate.insert((rate, txid));
        self.bytes += bytes;
        self.entries.insert(txid, Entry { tx, fee, rate, bytes });
        Ok(txid)
    }

    /// Which payments have to leave for a new one, if its fee is high enough.
    fn make_way(
        &self,
        tx: &Transaction,
        fee: Amount,
        bytes: usize,
        room: u64,
    ) -> Result<HashSet<Hash256>, PoolError> {
        let min_rate = self.limits.min_rate;
        let mut required = min_rate.fee(room);

        // A replacement also pays for having sent the others around.
        let mut leaving: HashSet<Hash256> =
            tx.inputs.iter().filter_map(|input| self.spenders.get(input)).copied().collect();
        let mut replaced = Amount::ZERO;
        for other in leaving.iter().map(|txid| &self.entries[txid]) {
            replaced = replaced.checked_add(other.fee).unwrap_or(MAX_SUPPLY);
            required = required.max(other.rate.plus(min_rate).fee(room));
        }
        if !leaving.is_empty() {
            let total = replaced.checked_add(min_rate.fee(room)).unwrap_or(MAX_SUPPLY);
            required = required.max(total);
        }

        let mut left =
            self.bytes - leaving.iter().map(|txid| self.entries[txid].bytes).sum::<usize>();
        for (lowest, txid) in &self.by_rate {
            if left + bytes <= self.limits.max_bytes {
                break;
            }
            if leaving.insert(*txid) {
                left -= self.entries[txid].bytes;
                required = required.max(lowest.plus(min_rate).fee(room));
            }
        }
        if fee < required {
            return Err(PoolError::FeeTooLow { required });
        }
        Ok(leaving)
    }

    fn remove(&mut self, txid: &Hash256) {
        let Some(entry) = self.entries.remove(txid) else { return };
        for input in &entry.tx.inputs {
            self.spenders.remove(input);
        }
        self.by_rate.remove(&(entry.rate, *txid));
        self.bytes -= entry.bytes;
    }

    /// Follows the chain to a new tip. `undone` has the payments that `change`
    /// undid, and `utxos` and `context` belong to the new tip.
    pub fn update(
        &mut self,
        change: &Change,
        undone: Vec<Transaction>,
        utxos: &impl UtxoView,
        context: &SpendContext,
    ) {
        // These took effect, or can no longer do so.
        for input in change.applied.iter().flat_map(|step| &step.spent) {
            if let Some(txid) = self.spenders.get(input).copied() {
                self.remove(&txid);
            }
        }
        if change.undone.is_empty() {
            return;
        }
        // What a payment spends may no longer exist, or be too new again.
        let is_bad = |entry: &Entry| check_without_signatures(&entry.tx, utxos, context).is_err();
        let bad: Vec<Hash256> =
            self.entries.iter().filter(|(_, entry)| is_bad(entry)).map(|(txid, _)| *txid).collect();
        for txid in bad {
            self.remove(&txid);
        }
        for tx in undone {
            // Most have taken effect again in another order. The rest must
            // follow the same rules as new payments.
            let _ = self.add(tx, utxos, context);
        }
    }

    /// Chooses payments for a new block. `ahead` has the payments of all blocks
    /// that will take effect just before it, which are those that it merges.
    ///
    /// Blocks are often mined at the same moment. If all miners took the
    /// payments with the highest fees, such blocks would hold the same ones and
    /// waste their room. So the choice is random, and a payment with twice the
    /// fee rate is eight times as likely to go first.
    pub fn choose<'a>(&self, ahead: impl IntoIterator<Item = &'a Transaction>) -> Vec<Transaction> {
        let gone: HashSet<&OutPoint> = ahead.into_iter().flat_map(|tx| &tx.inputs).collect();
        let random = RandomState::new();
        let mut waiting: Vec<(f64, &Entry)> = self
            .entries
            .iter()
            .filter(|(_, entry)| !entry.tx.inputs.iter().any(|input| gone.contains(input)))
            .map(|(txid, entry)| {
                // Whoever draws the shortest time goes first.
                let draw = (random.hash_one(txid) as f64 + 1.0) / 2f64.powi(64);
                (-draw.ln() / (entry.rate.0 as f64).powi(3), entry)
            })
            .collect();
        waiting.sort_unstable_by(|(a, _), (b, _)| a.total_cmp(b));

        let (mut bytes, mut coins) = (MAX_BLOCK_BYTES - RESERVED_BYTES, MAX_BLOCK_COINS);
        let mut chosen = Vec::new();
        for (_, entry) in waiting {
            let entry_coins = entry.tx.inputs.len() + entry.tx.outputs.len();
            if entry.bytes <= bytes && entry_coins <= coins {
                bytes -= entry.bytes;
                coins -= entry_coins;
                chosen.push(entry.tx.clone());
            }
        }
        chosen
    }
}
