use std::{
    collections::{BTreeSet, HashSet},
    sync::LazyLock,
};

use zero1_consensus::{
    genesis::Genesis,
    headers::KeyedPow,
    state::{ChainStep, Change, REWARD_INDEX},
};
use zero1_core::{
    amount::{Amount, COIN},
    block::{
        BLOCK_VERSION, Block, BlockHeader, Coinbase, MAX_BLOCK_COINS, MAX_EXTRA_BYTES, MAX_PARENTS,
        tx_root, witness_root,
    },
    encoding::Encode,
    hash::Hash256,
    keys::{KeySet, Seed},
    network::Network,
    pow::CompactTarget,
    transaction::{KeyChoice, OutPoint, Transaction, TxOutput, Witness},
    utxo::{UtxoEntry, UtxoSet, UtxoStore, UtxoView},
    validation::{COINBASE_MATURITY, SpendContext, TxError, check_spend},
};
use zero1_pool::{FeeRate, Limits, Pool, PoolError, RESERVED_BYTES, room};
use zero1_storage::Chain;

const CONTEXT: SpendContext =
    SpendContext { network: Network::Local, position: 10, primary_keys_enabled: true };
const START: u64 = 1_800_000_000_000;

static KEYS: LazyLock<KeySet> = LazyLock::new(|| Seed::from_bytes([1; 32]).derive(0));
/// The lowest fee for an ordinary payment.
static LOWEST: LazyLock<u64> =
    LazyLock::new(|| Limits::default().min_rate.fee(room(&pay(&[0], 1, 0))).units());

fn units(units: u64) -> Amount {
    Amount::from_units(units).unwrap()
}

fn output(amount: u64) -> TxOutput {
    TxOutput { amount: units(amount), address: KEYS.address() }
}

fn point(n: u32) -> OutPoint {
    OutPoint { source: Hash256([7; 32]), index: n }
}

/// A hundred outputs of one coin each, see [`point`].
fn coins() -> UtxoSet {
    let mut utxos = UtxoSet::default();
    for n in 0..100 {
        let entry = UtxoEntry { output: output(COIN), created_at: 0, is_coinbase: false };
        utxos.insert(point(n), entry);
    }
    utxos
}

fn signed(inputs: Vec<OutPoint>, amount: u64, outputs: Vec<TxOutput>) -> Transaction {
    let spent = vec![output(amount); inputs.len()];
    let mut tx = Transaction::payment(inputs, outputs);
    tx.sign(Network::Local, &spent, &[&*KEYS], KeyChoice::Primary).unwrap();
    tx
}

/// Spends some of [`coins`], leaves `fee` to the miner and splits the rest.
fn pay(inputs: &[u32], outputs: u64, fee: u64) -> Transaction {
    let each = (inputs.len() as u64 * COIN - fee) / outputs;
    let mut to = vec![output(each); outputs as usize];
    to[0] = output(inputs.len() as u64 * COIN - fee - each * (outputs - 1));
    signed(inputs.iter().map(|n| point(*n)).collect(), COIN, to)
}

fn required(result: Result<Hash256, PoolError>) -> u64 {
    match result {
        Err(PoolError::FeeTooLow { required }) => required.units(),
        other => panic!("{other:?}"),
    }
}

fn waiting(pool: &Pool) -> BTreeSet<Hash256> {
    pool.iter().map(|(txid, _)| *txid).collect()
}

/// Checks that the pool holds only what could be mined together right now.
fn assert_sound(pool: &Pool, utxos: &impl UtxoView, context: &SpendContext) {
    let mut spent = HashSet::new();
    let mut bytes = 0;
    for (txid, tx) in pool.iter() {
        assert_eq!(*txid, tx.txid());
        assert!(check_spend(tx, utxos, context).is_ok());
        assert!(tx.inputs.iter().all(|input| spent.insert(*input)));
        bytes += tx.to_bytes().len();
    }
    assert_eq!(pool.bytes(), bytes);
}

#[test]
fn a_payment_pays_for_the_room_it_takes() {
    let utxos = coins();
    let mut pool = Pool::new(Limits::default());
    let mut add = |tx| pool.add(tx, &utxos, &CONTEXT);

    assert_eq!(*LOWEST, 7_343 * 20);
    assert_eq!(required(add(pay(&[0], 1, *LOWEST - 1))), *LOWEST);
    let good = pay(&[0], 1, *LOWEST);
    assert_eq!(add(good.clone()), Ok(good.txid()));
    assert_eq!(add(good), Err(PoolError::Known));

    // 499 outputs take up half of what a block can create, so they cost as much
    // as half a block.
    let wide = pay(&[1], 499, 0);
    assert!(wide.to_bytes().len() < 30_000);
    assert_eq!(required(add(wide)), 500_000 * 20);

    let missing = signed(vec![point(100)], COIN, vec![output(1)]);
    assert_eq!(add(missing), Err(TxError::MissingInput.into()));
}

#[test]
fn a_rate_and_its_fee_agree() {
    for rate in [0, 1, 999, 20_000, 1_234_567] {
        for room in [1, 7_343, 7_384, 500_000] {
            let fee = FeeRate(rate).fee(room);
            assert!(FeeRate::new(fee, room) >= FeeRate(rate));
            if let Some(less) = fee.checked_sub(units(1)) {
                assert!(FeeRate::new(less, room) < FeeRate(rate));
            }
        }
    }
    assert_eq!(FeeRate(u64::MAX).fee(u64::MAX), zero1_core::amount::MAX_SUPPLY);
}

#[test]
fn a_higher_fee_replaces_a_payment() {
    let utxos = coins();
    let mut pool = Pool::new(Limits::default());
    let first = pool.add(pay(&[0, 1], 1, 2 * *LOWEST), &utxos, &CONTEXT).unwrap();
    let second = pool.add(pay(&[2], 1, *LOWEST), &utxos, &CONTEXT).unwrap();
    let other = pool.add(pay(&[3], 1, *LOWEST), &utxos, &CONTEXT).unwrap();

    // It conflicts with two others, so it must beat both together.
    let price = required(pool.add(pay(&[1, 2], 1, *LOWEST), &utxos, &CONTEXT));
    assert!((4 * *LOWEST..4 * *LOWEST + 2_000).contains(&price), "{price}");
    assert_eq!(required(pool.add(pay(&[1, 2], 1, price - 1), &utxos, &CONTEXT)), price);
    assert_eq!(waiting(&pool), [first, second, other].into());

    // A bad signature must not push anything out.
    let mut forged = pay(&[1, 2], 1, price);
    let Witness::Primary { signature, .. } = &mut forged.witnesses[0] else { unreachable!() };
    signature[0] ^= 1;
    let result = pool.add(forged, &utxos, &CONTEXT);
    assert_eq!(result, Err(TxError::BadSignature.into()));
    assert_eq!(waiting(&pool), [first, second, other].into());

    let new = pool.add(pay(&[1, 2], 1, price), &utxos, &CONTEXT).unwrap();
    assert_eq!(waiting(&pool), [other, new].into());
    assert_sound(&pool, &utxos, &CONTEXT);

    // The first input is free again.
    pool.add(pay(&[0], 1, *LOWEST), &utxos, &CONTEXT).unwrap();
    // A large fee is not enough if the rate is lower than before.
    let slow = pay(&[3, 4], 400, 3 * *LOWEST);
    assert!(required(pool.add(slow, &utxos, &CONTEXT)) > 100 * *LOWEST / 2);
}

#[test]
fn a_full_pool_keeps_the_highest_fees() {
    let utxos = coins();
    let max_bytes = 100_000;
    let mut pool = Pool::new(Limits { max_bytes, ..Limits::default() });
    // 13 payments fit. They pay 1 to 13 times the lowest fee.
    let ids: Vec<_> = (1..=13)
        .map(|n| pool.add(pay(&[n], 1, u64::from(n) * *LOWEST), &utxos, &CONTEXT).unwrap())
        .collect();
    assert!(pool.bytes() + 7_343 > max_bytes);

    assert_eq!(required(pool.add(pay(&[20], 1, *LOWEST), &utxos, &CONTEXT)), 2 * *LOWEST);
    let new = pool.add(pay(&[20], 1, 2 * *LOWEST), &utxos, &CONTEXT).unwrap();
    let mut expected: BTreeSet<_> = ids[1..].iter().copied().collect();
    expected.insert(new);
    assert_eq!(waiting(&pool), expected);

    // Replacing a payment frees its room, so nobody else has to leave.
    let new = pool.add(pay(&[13], 1, 20 * *LOWEST), &utxos, &CONTEXT).unwrap();
    expected.remove(&ids[12]);
    expected.insert(new);
    assert_eq!(waiting(&pool), expected);

    // A larger one would push out the lowest three, and must beat each of them.
    let result = pool.add(pay(&[21], 300, 0), &utxos, &CONTEXT);
    assert_eq!(required(result), 4 * 20 * 301_000);
    assert_eq!(waiting(&pool), expected);
    assert_sound(&pool, &utxos, &CONTEXT);
}

#[test]
fn miners_choose_different_payments_when_there_are_too_many() {
    let utxos = coins();
    let mut pool = Pool::new(Limits { min_rate: FeeRate(1), ..Limits::default() });
    // Each takes a tenth of a block. The first ten pay twice as much.
    let ids: Vec<_> = (0..40)
        .map(|n| {
            let fee = if n < 10 { 400_000 } else { 200_000 };
            pool.add(pay(&[n], 99, fee), &utxos, &CONTEXT).unwrap()
        })
        .collect();
    let mut counts = vec![0; ids.len()];
    for _ in 0..500 {
        let chosen = pool.choose([]);
        let coins: usize = chosen.iter().map(|tx| tx.inputs.len() + tx.outputs.len()).sum();
        assert_eq!(coins, MAX_BLOCK_COINS);
        for tx in chosen {
            counts[ids.iter().position(|txid| *txid == tx.txid()).unwrap()] += 1;
        }
    }
    let high: usize = counts[..10].iter().sum();
    assert!((3_000..4_700).contains(&high), "{high}");
    assert!(counts.iter().all(|count| *count > 0 && *count < 500), "{counts:?}");

    // Nothing that a block ahead contains or contradicts is chosen.
    let ahead = [pay(&[0], 1, 5), pay(&[1, 2, 3], 1, 5)];
    let gone: HashSet<_> = ids[..4].iter().copied().collect();
    let chosen: HashSet<_> =
        (0..50).flat_map(|_| pool.choose(&ahead)).map(|tx| tx.txid()).collect();
    assert!(chosen.is_disjoint(&gone));
    assert!(chosen.len() > 30);
}

#[test]
fn a_full_block_is_valid() {
    let mut utxos = coins();
    for n in 100..150 {
        let entry = UtxoEntry { output: output(COIN), created_at: 0, is_coinbase: false };
        utxos.insert(point(n), entry);
    }
    let mut pool = Pool::new(Limits::default());
    for n in 0..150 {
        pool.add(pay(&[n], 2, 2 * *LOWEST), &utxos, &CONTEXT).unwrap();
    }
    let payments = pool.choose([]);
    let coinbase = Coinbase { address: KEYS.address(), extra: vec![0; MAX_EXTRA_BYTES] };
    let header = BlockHeader {
        version: BLOCK_VERSION,
        parents: vec![Hash256::default(); MAX_PARENTS],
        tx_root: tx_root(&coinbase, &payments),
        witness_root: witness_root(&payments),
        state_root: Hash256::default(),
        timestamp_ms: 0,
        target: CompactTarget(0),
        nonce: 0,
        mining_hash: Hash256::default(),
    };
    let block = Block { header, coinbase, payments };
    assert_eq!(block.check_contents(), Ok(()));
    assert_eq!(block.payments.len(), 135);
    let payments: usize = block.payments.iter().map(|tx| tx.to_bytes().len()).sum();
    assert!(block.to_bytes().len() - payments <= RESERVED_BYTES);
}

#[test]
fn the_pool_follows_the_chain() {
    let mut utxos = coins();
    let reward = UtxoEntry { output: output(COIN), created_at: 0, is_coinbase: true };
    utxos.insert(point(100), reward);
    let context = |position| SpendContext { position, ..CONTEXT };
    let before = context(COINBASE_MATURITY);
    let mut pool = Pool::new(Limits::default());
    let ids: Vec<_> = [0, 1, 2, 3, 100]
        .iter()
        .map(|n| pool.add(pay(&[*n], 1, *LOWEST), &utxos, &before).unwrap())
        .collect();

    // One payment took effect, and so did a rival of another, which this node
    // had never seen.
    let rival = pay(&[1, 50], 1, 5);
    let step = |payments: &[&Transaction]| ChainStep {
        block: Hash256([1; 32]),
        payments: payments.iter().map(|tx| tx.txid()).collect(),
        spent: payments.iter().flat_map(|tx| tx.inputs.clone()).collect(),
    };
    let first = pool.get(&ids[0]).unwrap().clone();
    let undo = utxos.apply(&first, 5).unwrap();
    utxos.apply(&rival, 5).unwrap();
    let change = Change { undone: vec![], applied: vec![step(&[&first, &rival])] };
    pool.update(&change, vec![], &utxos, &before);
    assert_eq!(waiting(&pool), ids[2..].iter().copied().collect());
    assert_sound(&pool, &utxos, &before);

    // The order changes: the first payment is undone, what another spends is
    // gone, and the reward is too new again.
    let after = context(COINBASE_MATURITY - 1);
    utxos.revert(undo);
    utxos.remove(&point(2));
    let change = Change { undone: vec![step(&[&first])], applied: vec![] };
    pool.update(&change, vec![first], &utxos, &after);
    assert_eq!(waiting(&pool), [ids[0], ids[3]].into());
    assert_sound(&pool, &utxos, &after);
}

struct FreePow;

impl KeyedPow for FreePow {
    fn pow_hash(&self, _key: &Hash256, _header: &[u8]) -> Hash256 {
        Hash256::default()
    }
}

struct Node {
    chain: Chain,
    pool: Pool,
    mined: u64,
}

impl Node {
    /// Mines on the given parents with payments from the pool.
    fn mine(&mut self, mut parents: Vec<Hash256>) -> Block {
        parents.sort_unstable();
        let required = self.chain.headers().requirements(&parents).unwrap();
        let ahead: Vec<_> = required
            .placement
            .order
            .iter()
            .filter_map(|id| self.chain.block(id).unwrap())
            .collect();
        let payments = self.pool.choose(ahead.iter().flat_map(|block| &block.payments));
        self.mined += 1;
        let coinbase = Coinbase { address: KEYS.address(), extra: self.mined.to_bytes() };
        let mut header = BlockHeader {
            version: BLOCK_VERSION,
            tx_root: tx_root(&coinbase, &payments),
            witness_root: witness_root(&payments),
            state_root: Hash256::default(),
            // Slow, so that mining gets easy at once.
            timestamp_ms: START + required.placement.blue_score * 100_000,
            target: required.target,
            parents,
            nonce: 0,
            mining_hash: Hash256::default(),
        };
        while header.check_quickly(header.target).is_err() {
            header.nonce += 1;
        }
        Block { header, coinbase, payments }
    }

    /// Returns the payments that were undone and took effect.
    fn add(&mut self, block: &Block) -> (Vec<Hash256>, Vec<Hash256>) {
        let change = self.chain.add(block, block.header.timestamp_ms, &FreePow).unwrap();
        let undone = self.chain.undone_payments(&change).unwrap();
        let ids = undone.iter().map(Transaction::txid).collect();
        let steps = change.undone.iter().rev().flat_map(|step| step.payments.clone());
        assert_eq!(ids, steps.collect::<Vec<_>>());
        let context = self.chain.next_context();
        let pool = &mut self.pool;
        self.chain.with_utxos(|utxos| pool.update(&change, undone, utxos, &context)).unwrap();
        (ids, change.applied.into_iter().flat_map(|step| step.payments).collect())
    }

    fn tip(&self) -> Hash256 {
        self.chain.headers().dag().selected_tip()
    }
}

/// Mines payments into a graph with many forks. Each payment takes effect in the
/// end, although the pool drops them once they are on the chain.
#[test]
fn no_payment_is_lost_when_the_order_changes() {
    let folder = tempfile::tempdir().unwrap();
    let genesis = Genesis::new(Network::Local, START, "").unwrap();
    let chain = Chain::open(folder.path().join("chain"), genesis).unwrap();
    let mut node = Node { chain, pool: Pool::new(Limits::default()), mined: 0 };
    let mut rewards = Vec::new();
    for _ in 0..COINBASE_MATURITY + 210 {
        let block = node.mine(vec![node.tip()]);
        node.add(&block);
        rewards.push(block.header.id());
    }

    // A small, repeatable random number generator.
    let mut state = 5u64;
    let mut random = |limit: usize| {
        state =
            state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as usize % limit
    };
    let mut effective = BTreeSet::new();
    let mut sent = Vec::new();
    let mut returned = 0;
    let mut unspent = rewards[..200].iter();
    for _ in 0..60 {
        // Either follows the tip, or forks off up to seven blocks back.
        let dag = node.chain.headers().dag();
        let mut parents = match random(3) {
            0 => dag.selected_chain(&node.tip()).skip(random(8)).take(1).collect(),
            1 => dag.parents_for_new_block(),
            _ => vec![node.tip()],
        };
        for _ in 0..1 + random(9) {
            if let Some(reward) = unspent.next() {
                let input = OutPoint { source: *reward, index: REWARD_INDEX };
                let amount = 84 * COIN;
                let tx = signed(vec![input], amount, vec![output(amount - 2 * *LOWEST)]);
                let context = node.chain.next_context();
                let pool = &mut node.pool;
                let result = node.chain.with_utxos(|utxos| pool.add(tx, utxos, &context)).unwrap();
                sent.push(result.unwrap());
            }
            let block = node.mine(parents);
            parents = vec![block.header.id()];
            let (undone, applied) = node.add(&block);
            for txid in &undone {
                assert!(effective.remove(txid));
            }
            returned += undone.iter().filter(|txid| node.pool.get(txid).is_some()).count();
            effective.extend(applied);
            let context = node.chain.next_context();
            let pool = &node.pool;
            node.chain.with_utxos(|utxos| assert_sound(pool, utxos, &context)).unwrap();
            // Every payment is either waiting or done.
            let mut all = waiting(pool);
            assert!(all.is_disjoint(&effective));
            all.extend(&effective);
            assert_eq!(all, sent.iter().copied().collect());
        }
    }
    assert!(returned > 10, "{returned}");
    while !node.pool.is_empty() {
        let block = node.mine(vec![node.tip()]);
        effective.extend(node.add(&block).1);
    }
    assert_eq!(effective, sent.into_iter().collect());
}
