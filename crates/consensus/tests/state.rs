//! Payments and rewards in a graph of parallel blocks.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock},
};

use proptest::prelude::*;
use zero1_consensus::{
    dag::{BlockDag, K},
    state::{BlockSource, ChainState, MoveError, RED_FEES_INDEX, REWARD_INDEX, StateError},
};
use zero1_core::{
    amount::{Amount, COIN},
    block::{BLOCK_VERSION, Block, BlockHeader, Coinbase, tx_root, witness_root},
    emission::block_reward,
    hash::Hash256,
    keys::{KeySet, Seed},
    network::Network,
    pow::CompactTarget,
    state_root::{STATE_INTERVAL, state_root},
    transaction::{KeyChoice, OutPoint, Transaction, TxOutput},
    utxo::{UtxoSet, UtxoStore, UtxoView},
    validation::{COINBASE_MATURITY, SpendContext, check_spend},
};

const REWARD: u64 = 84 * COIN;

static KEYS: LazyLock<Vec<KeySet>> = LazyLock::new(|| {
    let seed = Seed::from_bytes([1; 32]);
    (0..3).map(|index| seed.derive(index)).collect()
});

#[derive(Clone, Default)]
struct Blocks(HashMap<Hash256, Arc<Block>>);

impl BlockSource for Blocks {
    fn block(&self, id: &Hash256) -> Option<Arc<Block>> {
        self.0.get(id).cloned()
    }
}

#[derive(Clone, Copy)]
struct Coin(OutPoint, TxOutput);

struct Chain {
    dag: BlockDag,
    blocks: Blocks,
    genesis: Hash256,
    nonce: u64,
    /// Stated by the next blocks. The first 8,192 blocks have to state the
    /// empty set of genesis, which is all zeros.
    state_root: Hash256,
}

impl Chain {
    fn new() -> Self {
        let genesis = Hash256([0; 32]);
        Self {
            dag: BlockDag::new(genesis),
            blocks: Blocks::default(),
            genesis,
            nonce: 0,
            state_root: Hash256::default(),
        }
    }

    /// Adds a block mined by one of the [`KEYS`].
    fn add(&mut self, parents: &[Hash256], miner: usize, payments: Vec<Transaction>) -> Hash256 {
        let mut parents = parents.to_vec();
        parents.sort_unstable();
        let coinbase = Coinbase { address: KEYS[miner].address(), extra: vec![] };
        self.nonce += 1;
        let header = BlockHeader {
            version: BLOCK_VERSION,
            parents,
            tx_root: tx_root(&coinbase, &payments),
            witness_root: witness_root(&payments),
            state_root: self.state_root,
            timestamp_ms: 0,
            target: CompactTarget(0),
            nonce: self.nonce,
            mining_hash: Hash256::default(),
        };
        let id = header.id();
        self.dag.insert(id, &header.parents, 1.into()).unwrap();
        self.blocks.0.insert(id, Arc::new(Block { header, coinbase, payments }));
        id
    }

    fn extend(&mut self, mut tip: Hash256, count: u64) -> Hash256 {
        for _ in 0..count {
            tip = self.add(&[tip], 0, vec![]);
        }
        tip
    }

    /// A chain on which the reward of the returned number of first blocks can
    /// be spent, and those rewards.
    fn with_coins(count: u64) -> (Self, Hash256, Vec<Coin>) {
        let mut chain = Self::new();
        let tip = chain.extend(chain.genesis, COINBASE_MATURITY + count + 1);
        let mut coins: Vec<Hash256> = chain.dag.selected_chain(&tip).collect();
        coins.reverse();
        let output = TxOutput { amount: units(REWARD), address: KEYS[0].address() };
        let coin = |&source: &Hash256| Coin(OutPoint { source, index: REWARD_INDEX }, output);
        let coins = coins[1..=count as usize].iter().map(coin).collect();
        (chain, tip, coins)
    }

    /// The state as seen from a block, worked out from nothing.
    fn state_at(&self, tip: &Hash256) -> ChainState {
        let mut state = ChainState::new(Network::Local, self.genesis);
        state.move_to(tip, &self.dag, &self.blocks).unwrap();
        state
    }
}

fn units(units: u64) -> Amount {
    Amount::from_units(units).unwrap()
}

/// Sends a whole coin except for a fee.
fn pay(coin: Coin, from: usize, to: usize, fee: u64) -> Transaction {
    let amount = units(coin.1.amount.units() - fee);
    let output = TxOutput { amount, address: KEYS[to].address() };
    let mut tx = Transaction::payment(vec![coin.0], vec![output]);
    tx.sign(Network::Local, &[coin.1], &[&KEYS[from]], KeyChoice::Primary).unwrap();
    tx
}

/// The coin created by such a payment.
fn received(tx: &Transaction) -> Coin {
    Coin(OutPoint { source: tx.txid(), index: 0 }, tx.outputs[0])
}

fn total(utxos: &UtxoSet) -> u64 {
    utxos.iter().map(|(_, entry)| entry.output.amount.units()).sum()
}

fn earned(state: &ChainState, block: Hash256, index: u32) -> Option<u64> {
    let entry = state.utxos().get(&OutPoint { source: block, index })?;
    assert!(entry.is_coinbase);
    Some(entry.output.amount.units())
}

#[test]
fn miners_are_paid_by_the_next_block() {
    let mut chain = Chain::new();
    let first = chain.add(&[chain.genesis], 1, vec![]);
    assert!(chain.state_at(&first).utxos().is_empty());
    let second = chain.add(&[first], 0, vec![]);
    let state = chain.state_at(&second);
    assert_eq!(state.utxos().len(), 1);
    assert_eq!(earned(&state, first, REWARD_INDEX), Some(REWARD));
    let entry = state.utxos().iter().next().unwrap().1;
    assert_eq!(entry.output.address, KEYS[1].address());
}

#[test]
fn rewards_mature_before_they_can_be_spent() {
    let mut chain = Chain::new();
    let mined = chain.add(&[chain.genesis], 0, vec![]);
    let output = TxOutput { amount: units(REWARD), address: KEYS[0].address() };
    let coin = Coin(OutPoint { source: mined, index: REWARD_INDEX }, output);
    let tx = pay(coin, 0, 1, 0);
    // The reward is credited at position 2 and usable 1,000 positions later. A
    // payment takes effect one position after the block that carries it.
    let mut tip = chain.extend(mined, COINBASE_MATURITY - 2);
    for expected in [vec![], vec![tx.txid()]] {
        tip = chain.add(&[tip], 0, vec![tx.clone()]);
        let next = chain.add(&[tip], 0, vec![]);
        let mut state = chain.state_at(&tip);
        let change = state.move_to(&next, &chain.dag, &chain.blocks).unwrap();
        assert_eq!(change.applied[0].payments, expected);
    }
}

#[test]
fn a_payment_and_its_fee_take_effect_once() {
    let (mut chain, tip, coins) = Chain::with_coins(1);
    let tx = pay(coins[0], 0, 1, 500);
    // Two miners include the same payment at the same time.
    let blocks = [chain.add(&[tip], 1, vec![tx.clone()]), chain.add(&[tip], 2, vec![tx.clone()])];
    let merge = chain.add(&blocks, 0, vec![]);

    let mut state = chain.state_at(&tip);
    let change = state.move_to(&merge, &chain.dag, &chain.blocks).unwrap();
    let applied: Vec<_> = change.applied.iter().flat_map(|step| &step.payments).collect();
    assert_eq!(applied, [&tx.txid()]);
    assert!(state.utxos().get(&received(&tx).0).is_some());
    let first = chain.dag.placement(&merge).unwrap().selected_parent;
    for block in blocks {
        let expected = REWARD + if block == first { 500 } else { 0 };
        assert_eq!(earned(&state, block, REWARD_INDEX), Some(expected));
    }
}

#[test]
fn only_the_first_of_two_conflicting_payments_counts() {
    let (mut chain, tip, coins) = Chain::with_coins(1);
    let rivals = [pay(coins[0], 0, 1, 5), pay(coins[0], 0, 2, 7)];
    // The second rival is followed by a payment that depends on it.
    let follow_up = pay(received(&rivals[1]), 2, 0, 0);
    let a = chain.add(&[tip], 1, vec![rivals[0].clone()]);
    let b = chain.add(&[tip], 2, vec![rivals[1].clone(), follow_up.clone()]);
    let merge = chain.add(&[a, b], 0, vec![]);

    let state = chain.state_at(&merge);
    let a_first = chain.dag.placement(&merge).unwrap().selected_parent == a;
    let has = |tx: &Transaction| state.utxos().get(&received(tx).0).is_some();
    assert_eq!(has(&rivals[0]), a_first);
    assert_eq!(has(&follow_up), !a_first);
    // Fees went to the block whose payment counted, and no coin was lost.
    assert_eq!(total(state.utxos()), (COINBASE_MATURITY + 2 + 2) * REWARD);
}

#[test]
fn red_blocks_earn_nothing_and_their_fees_go_to_the_merger() {
    let (mut chain, fork, coins) = Chain::with_coins(1);
    let tip = chain.extend(fork, K as u64 + 5);
    let tx = pay(coins[0], 0, 1, 900);
    let red = chain.add(&[fork], 1, vec![tx.clone()]);
    let merge = chain.add(&[tip, red], 2, vec![]);
    assert_eq!(chain.dag.placement(&merge).unwrap().reds, [red]);

    let state = chain.state_at(&merge);
    assert!(state.utxos().get(&received(&tx).0).is_some());
    assert_eq!(earned(&state, red, REWARD_INDEX), None);
    assert_eq!(earned(&state, merge, RED_FEES_INDEX), Some(900));
    let entry = state.utxos().get(&OutPoint { source: merge, index: RED_FEES_INDEX }).unwrap();
    assert_eq!(entry.output.address, KEYS[2].address());
}

#[test]
fn a_false_statement_of_the_unspent_outputs_is_not_paid() {
    let (mut chain, tip, coins) = Chain::with_coins(1);
    let tx = pay(coins[0], 0, 1, 900);
    let before = total(chain.state_at(&tip).utxos());
    chain.state_root = Hash256([1; 32]);
    let liar = chain.add(&[tip], 1, vec![tx.clone()]);
    chain.state_root = Hash256::default();
    let next = chain.add(&[liar], 2, vec![]);

    // Its payment counts, the fee goes to the next block and the reward to nobody.
    let state = chain.state_at(&next);
    assert!(state.utxos().get(&received(&tx).0).is_some());
    assert_eq!(earned(&state, liar, REWARD_INDEX), None);
    assert_eq!(earned(&state, next, RED_FEES_INDEX), Some(900));
    assert_eq!(total(state.utxos()), before + REWARD);
}

/// From position 8,192 on, blocks must state the outputs as of position 4,096.
#[test]
fn stated_outputs_advance_with_the_chain() {
    let mut chain = Chain::new();
    let settled = chain.extend(chain.genesis, STATE_INTERVAL);
    let tip = chain.extend(settled, STATE_INTERVAL - 1);
    let root = state_root(chain.state_at(&settled).utxos().iter());
    let mut state = chain.state_at(&tip);
    assert_eq!(state.root_at(&settled), Some(root));
    assert_eq!(state.root_at(&chain.genesis), Some(Hash256::default()));
    assert_eq!(state.root_at(&tip), None);

    for (stated, reward) in [(Hash256::default(), None), (root, Some(REWARD))] {
        chain.state_root = stated;
        let block = chain.add(&[tip], 0, vec![]);
        let next = chain.add(&[block], 0, vec![]);
        state.move_to(&next, &chain.dag, &chain.blocks).unwrap();
        assert_eq!(earned(&state, block, REWARD_INDEX), reward);
        // The tip is the last block that states the outputs of genesis.
        assert_eq!(earned(&state, tip, REWARD_INDEX), Some(REWARD));
    }

    // Going back over the settled block and up another branch replaces it.
    let fork = chain.dag.placement(&settled).unwrap().selected_parent;
    chain.state_root = Hash256::default();
    let rival = chain.add(&[fork], 1, vec![]);
    let rival_tip = chain.extend(rival, 1);
    state.move_to(&rival_tip, &chain.dag, &chain.blocks).unwrap();
    assert_eq!(state.root_at(&settled), None);
    let expected = state_root(chain.state_at(&rival).utxos().iter());
    assert_eq!(state.root_at(&rival), Some(expected));
}

#[test]
fn invalid_payments_are_skipped_without_harm() {
    let (mut chain, tip, coins) = Chain::with_coins(2);
    let mut forged = pay(coins[0], 0, 1, 0);
    forged.outputs[0].address = KEYS[2].address();
    let good = pay(coins[1], 0, 1, 0);
    let block = chain.add(&[tip], 0, vec![forged, good.clone()]);
    let next = chain.add(&[block], 0, vec![]);
    let mut state = chain.state_at(&tip);
    let change = state.move_to(&next, &chain.dag, &chain.blocks).unwrap();
    assert_eq!(change.applied[1].payments, [good.txid()]);
    assert_eq!(earned(&state, block, REWARD_INDEX), Some(REWARD));
}

#[test]
fn a_change_of_chain_reports_what_was_undone() {
    let (mut chain, fork, coins) = Chain::with_coins(1);
    let tx = pay(coins[0], 0, 1, 0);
    let short = chain.add(&[fork], 0, vec![tx.clone()]);
    let short = chain.add(&[short], 0, vec![]);
    let long = chain.extend(fork, 4);

    let mut state = chain.state_at(&fork);
    let before: UtxoSet = state.utxos().clone();
    let forward = state.move_to(&short, &chain.dag, &chain.blocks).unwrap();
    assert_eq!(forward.undone, []);
    let back = state.move_to(&fork, &chain.dag, &chain.blocks).unwrap();
    assert_eq!(back.applied, []);
    assert_eq!(back.undone, forward.applied.iter().rev().cloned().collect::<Vec<_>>());
    assert_eq!(*state.utxos(), before);

    state.move_to(&short, &chain.dag, &chain.blocks).unwrap();
    let change = state.move_to(&long, &chain.dag, &chain.blocks).unwrap();
    assert_eq!((change.undone.len(), change.applied.len()), (2, 4));
    assert!(change.undone[0].payments.contains(&tx.txid()));
    assert!(state.utxos().get(&coins[0].0).is_some());
}

#[test]
fn final_blocks_cannot_be_undone() {
    let mut chain = Chain::new();
    let fork = chain.extend(chain.genesis, 5);
    let last = chain.extend(fork, 1);
    let tip = chain.extend(last, 5);
    let rival = chain.extend(fork, 20);

    let mut state = chain.state_at(&tip);
    assert!(!state.finalize(&rival));
    assert!(state.finalize(&last) && state.finalize(&last));
    assert!(!state.finalize(&fork));
    for target in [rival, fork] {
        let result = state.move_to(&target, &chain.dag, &chain.blocks);
        assert_eq!(result, Err(StateError::AgainstFinality(target).into()));
        assert_eq!(state.tip(), tip);
    }
    // Everything after it still works in both directions.
    let next = chain.extend(last, 7);
    for target in [last, tip, next] {
        state.move_to(&target, &chain.dag, &chain.blocks).unwrap();
        assert_eq!(state.utxos(), chain.state_at(&target).utxos());
    }
}

#[test]
fn missing_blocks_stop_the_state_at_a_correct_point() {
    let mut chain = Chain::new();
    let middle = chain.extend(chain.genesis, 5);
    let lost = chain.add(&[middle], 0, vec![]);
    let tip = chain.extend(lost, 3);
    let kept = chain.blocks.clone();
    chain.blocks.0.remove(&lost);

    // The state comes from another branch, whose block is undone first.
    let side = chain.add(&[chain.genesis], 1, vec![]);
    let mut state = chain.state_at(&side);
    let MoveError { error, change } = state.move_to(&tip, &chain.dag, &chain.blocks).unwrap_err();
    assert_eq!(error, StateError::MissingContents(lost));
    // What did change is still reported.
    assert_eq!(change.undone.iter().map(|step| step.block).collect::<Vec<_>>(), [side]);
    assert_eq!(change.applied.len(), 5);
    assert_eq!(change.applied[4].block, middle);
    assert_eq!(state.tip(), middle);
    assert_eq!(state.utxos(), chain.state_at(&middle).utxos());

    chain.blocks = kept;
    state.move_to(&tip, &chain.dag, &chain.blocks).unwrap();
    assert_eq!(state.utxos(), chain.state_at(&tip).utxos());

    let unknown = Hash256([5; 32]);
    let result = state.move_to(&unknown, &chain.dag, &chain.blocks);
    assert_eq!(result, Err(StateError::UnknownBlock(unknown).into()));
}

/// The rules in their simplest form: list every block behind `tip` in order and
/// go through them once, without undo.
fn reference(chain: &Chain, tip: &Hash256) -> UtxoSet {
    let mut utxos = UtxoSet::default();
    let mut rewarded = 0;
    let mut path: Vec<Hash256> = chain.dag.selected_chain(tip).collect();
    path.pop();
    for merger in path.into_iter().rev() {
        let place = chain.dag.placement(&merger).unwrap();
        let is_honest = |id: &Hash256| chain.blocks.0[id].header.state_root == Hash256::default();
        let paid: HashSet<_> =
            place.blues.iter().filter(|id| **id != chain.genesis && is_honest(id)).collect();
        let position = place.blue_score;
        let context =
            SpendContext { network: Network::Local, position, primary_keys_enabled: true };
        let mut earnings: HashMap<OutPoint, (u64, Hash256)> = HashMap::new();
        for id in place.order.iter().filter(|id| **id != chain.genesis) {
            for payment in &chain.blocks.0[id].payments {
                if let Ok(fee) = check_spend(payment, &utxos, &context) {
                    utxos.apply(payment, position).unwrap();
                    let (source, index) = if paid.contains(id) { (*id, 0) } else { (merger, 1) };
                    earnings.entry(OutPoint { source, index }).or_insert((0, source)).0 +=
                        fee.units();
                }
            }
        }
        for source in place.blues.iter().copied().filter(|id| *id != chain.genesis) {
            if paid.contains(&source) {
                let reward = block_reward(rewarded).units();
                earnings.entry(OutPoint { source, index: 0 }).or_insert((0, source)).0 += reward;
            }
            rewarded += 1;
        }
        for (outpoint, (amount, block)) in earnings.into_iter().filter(|(_, e)| e.0 > 0) {
            let address = chain.blocks.0[&block].coinbase.address;
            utxos.credit(outpoint, TxOutput { amount: units(amount), address }, position).unwrap();
        }
    }
    utxos
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(40))]

    /// Random graphs full of conflicts, chained payments and red blocks. The
    /// state jumps between random blocks and must always match the reference.
    #[test]
    fn any_route_gives_the_reference_state(
        steps in prop::collection::vec((any::<u32>(), any::<u32>(), 0usize..4, any::<u32>()), 30..90),
        jumps in prop::collection::vec(any::<prop::sample::Index>(), 12),
    ) {
        let (mut chain, base, coins) = Chain::with_coins(3);
        let mut coins: Vec<(Coin, usize)> = coins.into_iter().map(|coin| (coin, 0)).collect();
        let mut ids = vec![base];
        for (a, b, count, pick) in steps {
            // A recent block and any other, or one if they are not parallel. Old
            // blocks left behind by the others turn red.
            let recent = |n: u32, window| ids[ids.len() - 1 - n as usize % ids.len().min(window)];
            let mut parents = vec![recent(a, 4), recent(b, 100)];
            parents.dedup();
            if parents.len() == 2 {
                if chain.dag.is_ancestor(&parents[0], &parents[1]).unwrap() {
                    parents.remove(0);
                } else if chain.dag.is_ancestor(&parents[1], &parents[0]).unwrap() {
                    parents.remove(1);
                }
            }
            let mut payments: Vec<Transaction> = Vec::new();
            for i in 0..count {
                let (coin, owner) = coins[(pick as usize).wrapping_add(i * 7) % coins.len()];
                let to = (pick as usize + i) % 3;
                let tx = pay(coin, owner, to, u64::from(pick) % 1_000);
                coins.push((received(&tx), to));
                payments.push(tx);
            }
            // Some miners state false unspent outputs.
            chain.state_root = Hash256([u8::from(pick % 5 == 0); 32]);
            ids.push(chain.add(&parents, pick as usize % 3, payments));
        }

        let mut state = ChainState::new(Network::Local, chain.genesis);
        for jump in jumps {
            let target = *jump.get(&ids);
            state.move_to(&target, &chain.dag, &chain.blocks).unwrap();
            prop_assert_eq!(state.tip(), target);
            prop_assert_eq!(state.utxos(), &reference(&chain, &target));
            // No coin is ever lost or created outside the schedule. Genesis is
            // counted in the blue score and is not paid, and neither are liars.
            let places = chain.dag.selected_chain(&target).filter_map(|id| chain.dag.placement(&id));
            let blues = places.flat_map(|place| place.blues);
            let is_honest = |id: &Hash256| {
                *id != chain.genesis
                    && chain.blocks.0[id].header.state_root == Hash256::default()
            };
            let mined = blues.filter(is_honest).count() as u64;
            prop_assert_eq!(total(state.utxos()), mined * REWARD);
        }
    }
}
