//! Header rules, and simulations of a whole network of miners.

use primitive_types::U256;
use zero1_consensus::{
    dag::{DagError, Depths, MAX_PACE_LAG},
    headers::{HeaderDag, HeaderError, KeyedPow, MAX_FUTURE_MS, MEDIAN_BLOCKS},
};
use zero1_core::{
    block::{BLOCK_VERSION, BlockError, BlockHeader},
    hash::Hash256,
    pow::{CompactTarget, KEY_DELAY, KEY_INTERVAL},
    state_root::STATE_INTERVAL,
};

const START: u64 = 1_800_000_000_000;

/// A mining hash that costs nothing. The simulations decide who finds blocks
/// when, and use a low difficulty so that [`mine`] is quick.
struct FreePow;

impl KeyedPow for FreePow {
    fn pow_hash(&self, _key: &Hash256, _header: &[u8]) -> Hash256 {
        Hash256::default()
    }
}

/// Must not be used at all.
struct NoPow;

impl KeyedPow for NoPow {
    fn pow_hash(&self, _key: &Hash256, _header: &[u8]) -> Hash256 {
        panic!("the slow hash was computed for junk")
    }
}

/// Like [`FreePow`] with one particular key, and different with any other.
struct OnlyKey(Hash256);

impl KeyedPow for OnlyKey {
    fn pow_hash(&self, key: &Hash256, _header: &[u8]) -> Hash256 {
        Hash256(if *key == self.0 { [0; 32] } else { [0xff; 32] })
    }
}

fn header(parents: Vec<Hash256>, target: CompactTarget, timestamp_ms: u64) -> BlockHeader {
    BlockHeader {
        version: BLOCK_VERSION,
        parents,
        tx_root: Hash256::default(),
        witness_root: Hash256::default(),
        state_root: Hash256::default(),
        timestamp_ms,
        target,
        nonce: 0,
        mining_hash: Hash256::default(),
    }
}

/// Finds a nonce with which the header passes with [`FreePow`].
fn mine(mut header: BlockHeader) -> BlockHeader {
    while header.check_quickly(header.target).is_err() {
        header.nonce += 1;
    }
    header
}

/// A target that takes this many hashes on average.
fn target_for(hashes: u64) -> CompactTarget {
    CompactTarget::from_target(U256::MAX / hashes)
}

fn new_dag(hashes: u64) -> HeaderDag {
    HeaderDag::new(&header(vec![], target_for(hashes), START), target_for(1), Depths::default())
        .unwrap()
}

/// Adds a valid block on top of the current tips.
fn extend(dag: &mut HeaderDag, timestamp_ms: u64) -> Hash256 {
    let parents = dag.dag().parents_for_new_block();
    let target = dag.requirements(&parents).unwrap().target;
    let block = mine(header(parents, target, timestamp_ms));
    dag.add(&block, timestamp_ms, &FreePow).unwrap();
    block.id()
}

/// A small, repeatable random number generator (SplitMix64).
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Between 0 and 1.
    fn fraction(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Miners who see each other's blocks only after a delay.
struct Network {
    dag: HeaderDag,
    random: Random,
    now_ms: f64,
    delay_ms: f64,
    /// Blocks that are mined but not yet visible to others.
    in_flight: Vec<(f64, BlockHeader)>,
    /// The share of blocks whose miner claims the latest time allowed.
    liars: f64,
    nonce: u64,
}

impl Network {
    fn new(hashes: u64, delay_ms: f64) -> Self {
        Self {
            dag: new_dag(hashes),
            random: Random(1),
            now_ms: START as f64,
            delay_ms,
            in_flight: Vec::new(),
            liars: 0.0,
            nonce: 0,
        }
    }

    /// Mines for a while and returns the number of blocks found per second.
    fn run(&mut self, seconds: f64, hashes_per_second: f64) -> f64 {
        let end = self.now_ms + seconds * 1_000.0;
        let mut found = 0;
        loop {
            // Waiting times are random. If the target changes before the block
            // is found, start over: past waiting does not count in mining.
            let parents = self.dag.dag().parents_for_new_block();
            let required = self.dag.requirements(&parents).unwrap();
            let target = required.target;
            let hashes = target.work().unwrap().as_u128() as f64;
            let wait = -(1.0 - self.random.fraction()).ln() * hashes / hashes_per_second * 1e3;
            let arrival = self.in_flight.first().map_or(f64::MAX, |(time, _)| *time);

            if self.now_ms + wait >= arrival.min(end) {
                if end <= arrival {
                    self.now_ms = end;
                    return f64::from(found) / seconds;
                }
                let (_, block) = self.in_flight.remove(0);
                self.now_ms = arrival;
                self.dag.add(&block, arrival as u64, &FreePow).unwrap();
                continue;
            }

            self.now_ms += wait;
            let lie = self.random.fraction() < self.liars;
            let mut block = header(parents, target, required.timestamp(self.now_ms as u64));
            if lie {
                block.timestamp_ms = self.now_ms as u64 + MAX_FUTURE_MS;
            }
            self.nonce += 1;
            // Room for the search, so that no two blocks are the same.
            block.nonce = self.nonce << 32;
            self.in_flight.push((self.now_ms + self.delay_ms, mine(block)));
            found += 1;
        }
    }
}

fn assert_close(actual: f64, expected: f64, tolerance: f64) {
    assert!((actual / expected - 1.0).abs() < tolerance, "{actual}, expected about {expected}");
}

#[test]
fn steady_mining_gives_one_block_per_second() {
    let mut network = Network::new(128, 500.0);
    assert_close(network.run(3_600.0, 128.0), 1.0, 0.05);
}

#[test]
fn difficulty_follows_miners_who_join_and_leave() {
    let mut network = Network::new(128, 500.0);
    network.run(600.0, 128.0);

    // Ten times the power: a burst at first, back to normal within 90 minutes.
    assert!(network.run(60.0, 1280.0) > 5.0);
    network.run(5_400.0, 1280.0);
    assert_close(network.run(1_800.0, 1280.0), 1.0, 0.1);

    // Nine in ten miners leave: a block every 10 seconds or so at first, but
    // never stuck, and back to normal in a little over two hours.
    let slow = network.run(120.0, 128.0);
    assert!(slow > 0.02 && slow < 0.3, "{slow}");
    network.run(8_400.0, 128.0);
    assert_close(network.run(1_800.0, 128.0), 1.0, 0.1);
}

/// With 15 seconds of delay many blocks are red. They must still count, or
/// the difficulty would fall without end.
#[test]
fn a_very_slow_network_does_not_run_away() {
    let mut network = Network::new(128, 15_000.0);
    network.run(3_600.0, 128.0);
    assert_close(network.run(3_600.0, 128.0), 1.0, 0.1);
    let tip = network.dag.dag().selected_tip();
    let place = network.dag.dag().placement(&tip).unwrap();
    assert!(place.blue_score + 100 < place.pace, "the test needs red blocks");
}

#[test]
fn lying_about_the_time_gains_little() {
    for seed in 1..=6 {
        for liars in [0.4, 0.6, 1.0] {
            let mut network = Network::new(128, 500.0);
            network.random = Random(seed);
            network.liars = liars;
            network.run(1_800.0, 128.0);
            assert_close(network.run(3_600.0, 128.0), 1.0, 0.06);
        }
    }
}

/// If most recent blocks claim to be from the future, an honest miner's clock
/// can be behind the earliest time allowed. They must still be able to mine.
#[test]
fn honest_miners_are_not_shut_out_by_liars() {
    let mut dag = new_dag(1);
    let now = START + 100_000;
    for n in 1..=100 {
        extend(&mut dag, START + n * 1_000 + MAX_FUTURE_MS);
    }
    let parents = dag.dag().parents_for_new_block();
    let required = dag.requirements(&parents).unwrap();
    let mut add =
        |time| dag.add(&mine(header(parents.clone(), required.target, time)), now, &FreePow);
    assert_eq!(add(now), Err(HeaderError::TooOld));
    assert!(add(required.timestamp(now)).is_ok());
}

#[test]
fn timestamps_are_limited_on_both_sides() {
    let mut dag = new_dag(1);
    for n in 1..=100 {
        extend(&mut dag, START + n * 1_000);
    }
    let parents = dag.dag().parents_for_new_block();
    let required = dag.requirements(&parents).unwrap();
    let middle = 100 - (MEDIAN_BLOCKS as u64 / 2);
    assert_eq!(required.min_timestamp_ms, START + middle * 1_000 + 1);

    let now = START + 100_000;
    let mut add =
        |time| dag.add(&mine(header(parents.clone(), required.target, time)), now, &FreePow);
    assert_eq!(add(required.min_timestamp_ms - 1), Err(HeaderError::TooOld));
    assert_eq!(add(now + MAX_FUTURE_MS + 1), Err(HeaderError::TooNew));
    assert!(add(required.min_timestamp_ms).is_ok());
    assert!(add(now + MAX_FUTURE_MS).is_ok());
}

#[test]
fn a_miner_cannot_pick_the_difficulty_or_skip_the_work() {
    let mut dag = new_dag(1_000);
    let genesis = dag.dag().selected_tip();
    let easy = mine(header(vec![genesis], target_for(1), START + 1_000));
    let wrong = HeaderError::Block(BlockError::WrongTarget);
    assert_eq!(dag.add(&easy, START, &FreePow), Err(wrong));

    let good = header(vec![genesis], target_for(1_000), START + 1_000);
    let no_work = HeaderError::Block(BlockError::InsufficientWork);
    assert_eq!(dag.add(&good, START, &NoPow), Err(no_work));

    // Work on an invented mining hash, or with the wrong key, is found out.
    let good = mine(good);
    let false_hash = HeaderError::Block(BlockError::FalseMiningHash);
    assert_eq!(dag.add(&good, START, &OnlyKey(Hash256([9; 32]))), Err(false_hash));
    assert!(dag.add(&good, START, &OnlyKey(genesis)).is_ok());
    assert_eq!(dag.add(&good, START, &FreePow), Err(DagError::Duplicate.into()));
}

/// Mining many cheap blocks onto genesis must not raise the difficulty.
#[test]
fn old_easy_blocks_do_not_affect_the_pace() {
    let mut dag = new_dag(1);
    let genesis = dag.dag().selected_tip();
    for n in 1..=MAX_PACE_LAG + 200 {
        extend(&mut dag, START + n * 1_000);
    }
    let main = dag.dag().selected_tip();
    let before = dag.requirements(&[main]).unwrap();

    let mut side = genesis;
    for n in 1..=100 {
        let target = dag.requirements(&[side]).unwrap().target;
        let block = mine(header(vec![side], target, START + n));
        dag.add(&block, START, &FreePow).unwrap();
        side = block.id();
    }
    let after = dag.requirements(&[main, side]).unwrap();
    assert_eq!(after.placement.order.len(), 101);
    assert_eq!(after.placement.pace, before.placement.pace);
    assert_eq!(after.target, before.target);
}

#[test]
fn the_mining_key_comes_from_the_right_block() {
    let mut dag = new_dag(1);
    let genesis = dag.dag().selected_tip();
    let first_change = KEY_INTERVAL + KEY_DELAY;
    let mut parent = genesis;
    let mut key_block = genesis;
    // Position n is mined on top of the block at position n - 1.
    for position in 1..=first_change {
        let required = dag.requirements(&[parent]).unwrap();
        assert_eq!(required.placement.blue_score, position);
        let expected = if position < first_change { genesis } else { key_block };
        assert_eq!(required.pow_key, expected);
        let block = mine(header(vec![parent], required.target, START + position * 1_000));
        dag.add(&block, block.timestamp_ms, &FreePow).unwrap();
        parent = block.id();
        if position == KEY_INTERVAL {
            key_block = parent;
        }
    }
    assert_ne!(key_block, genesis);
}

#[test]
fn headers_state_the_unspent_outputs_of_a_settled_block() {
    let mut dag = new_dag(1);
    let mut chain = vec![dag.dag().selected_tip()];
    for position in 1..=2 * STATE_INTERVAL + 1 {
        let required = dag.requirements(&chain[chain.len() - 1..]).unwrap();
        let expected = if position < 2 * STATE_INTERVAL { 0 } else { STATE_INTERVAL };
        assert_eq!(required.state_block, chain[expected as usize]);
        chain.push(extend(&mut dag, START + position * 1_000));
    }
}

/// Old blocks were easy to mine, so junk built on them is almost free. It must
/// be refused without computing the slow hash.
#[test]
fn junk_on_final_history_is_refused_cheaply() {
    let easiest = target_for(1);
    let depths = Depths { merge: 5, finality: 10 };
    let mut dag = HeaderDag::new(&header(vec![], easiest, START), easiest, depths).unwrap();
    let genesis = dag.dag().selected_tip();
    let target = dag.requirements(&[genesis]).unwrap().target;
    let junk = mine(header(vec![genesis], target, START + 1));
    for n in 1..=20 {
        extend(&mut dag, START + n * 1_000);
    }
    assert_ne!(dag.finalize(), genesis);
    assert_eq!(dag.add(&junk, START, &NoPow), Err(DagError::AgainstFinality.into()));
}
