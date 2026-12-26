//! Simulated attacks by miners who break the habits of honest ones, but not the
//! rules.

use primitive_types::U256;
use zero1_consensus::{
    dag::{BlockDag, Depths, K},
    headers::{HeaderDag, HeaderError, KeyedPow, MAX_FUTURE_MS},
};
use zero1_core::{
    block::{BLOCK_VERSION, BlockHeader},
    hash::Hash256,
    pow::CompactTarget,
};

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

    /// Seconds until the next block, at one per second.
    fn wait(&mut self) -> f64 {
        -(1.0 - self.fraction()).ln()
    }

    fn id(&mut self) -> Hash256 {
        let mut id = [0; 32];
        id.chunks_mut(8).for_each(|part| part.copy_from_slice(&self.next().to_le_bytes()));
        Hash256(id)
    }
}

fn insert(dag: &mut BlockDag, id: Hash256, parents: &[Hash256]) {
    dag.insert(id, parents, U256::from(1_000)).unwrap();
}

/// Mines without telling anyone and without merging what others mine. If the
/// secret chain wins, honest blocks earn nothing. If it falls behind, the
/// attacker publishes it in time to be paid for it.
///
/// That happens once there are `limit` honest blocks, unless the secret chain is
/// `lead` blocks ahead. Returns the attacker's share of all rewards.
fn withhold(
    power: f64,
    (limit, lead): (usize, usize),
    delay: f64,
    seed: u64,
    blocks: usize,
) -> f64 {
    let mut random = Random(seed);
    let genesis = Hash256::default();
    let mut dag = BlockDag::new(genesis);
    let mut now = 0.0;
    // Honest blocks on their way, and since the secret chain began.
    let mut travelling: Vec<(f64, Hash256, Vec<Hash256>)> = Vec::new();
    let mut honest_since = 0;
    let mut secret: Vec<Hash256> = Vec::new();
    let mut start = vec![genesis];
    let mut attackers = std::collections::HashSet::new();
    for _ in 0..blocks {
        now += random.wait();
        while travelling.first().is_some_and(|(arrives, ..)| *arrives <= now) {
            let (_, id, parents) = travelling.remove(0);
            insert(&mut dag, id, &parents);
            honest_since += 1;
        }
        let id = random.id();
        if random.fraction() < power {
            if secret.is_empty() {
                (start, honest_since) = (dag.parents_for_new_block(), 0);
            }
            secret.push(id);
            attackers.insert(id);
        } else {
            travelling.push((now + delay, id, dag.parents_for_new_block()));
        }
        let pays = secret.len() > K + 1 && honest_since >= secret.len() - 1;
        let hopeless = honest_since >= limit && secret.len() < honest_since + lead;
        if !secret.is_empty() && (pays || hopeless) {
            for id in secret.drain(..) {
                insert(&mut dag, id, &start);
                start = vec![id];
            }
        }
    }
    let chain: Vec<_> = dag.selected_chain(&dag.selected_tip()).collect();
    let paid: Vec<_> =
        chain.iter().filter_map(|id| dag.placement(id)).flat_map(|place| place.blues).collect();
    paid.iter().filter(|id| attackers.contains(id)).count() as f64 / paid.len() as f64
}

/// With a third of the power, withholding never pays. With more it does, but
/// less than on Bitcoin, where the same attack turns 40% of the power into 48%
/// of the rewards, and 45% into 65% (Eyal and Sirer, 2014).
#[test]
fn withholding_blocks_gains_little() {
    for (power, most) in [(0.2, 0.205), (0.33, 0.335), (0.4, 0.425), (0.45, 0.55)] {
        for plan in [(1, 99), (8, 99), (12, 0), (12, 3), (14, 3), (14, 6), (16, 3)] {
            let shares = (0..3).map(|seed| withhold(power, plan, 1.0, seed, 20_000));
            let share = shares.sum::<f64>() / 3.0;
            assert!(share < most, "{power} of the power got {share} with {plan:?}");
        }
    }
}

/// Mines in secret from the moment of a payment, to undo it later. Honest
/// miners see each other's blocks after a delay. The receiver waits for
/// `wait` seconds. Returns how often the attacker gets ahead after that.
fn undo(power: f64, wait: f64, delay: f64, tries: u64) -> f64 {
    let mut successes = 0;
    for seed in 0..tries {
        let mut random = Random(seed);
        let genesis = Hash256::default();
        let mut dag = BlockDag::new(genesis);
        let (mut now, mut secret) = (0.0, 0u64);
        let mut travelling: Vec<(f64, Hash256, Vec<Hash256>)> = Vec::new();
        // Whoever is this far behind has as good as lost.
        while now < wait + 3_000.0 {
            now += random.wait();
            while travelling.first().is_some_and(|(arrives, ..)| *arrives <= now) {
                let (_, id, parents) = travelling.remove(0);
                insert(&mut dag, id, &parents);
            }
            if random.fraction() < power {
                secret += 1;
            } else {
                travelling.push((now + delay, random.id(), dag.parents_for_new_block()));
            }
            let public = dag.position(&dag.selected_tip()).unwrap();
            if now > wait && secret > public {
                successes += 1;
                break;
            }
            if now > wait && secret + 150 < public {
                break;
            }
        }
    }
    successes as f64 / tries as f64
}

/// This is where the numbers in docs/DESIGN.md come from.
#[test]
fn a_payment_is_hard_to_undo() {
    for (power, wait, most) in [(0.1, 10.0, 0.01), (0.3, 60.0, 0.005), (0.4, 180.0, 0.015)] {
        let share = undo(power, wait, 1.0, 3_000);
        println!("{power} of the power undid {share} after {wait} seconds");
        assert!(share < most, "{share}");
    }
}

/// Two groups of honest miners hear of each other late. The attacker sees
/// everything at once, and always helps the group that is behind, so that both
/// stay on their own chain. Returns the longest time in seconds for which the
/// two disagreed about a block of the selected chain.
fn balance(power: f64, delay: f64, seed: u64, blocks: usize) -> u64 {
    let mut random = Random(seed);
    let mut dags = [0, 1].map(|_| BlockDag::new(Hash256::default()));
    let mut now = 0.0;
    let mut travelling: Vec<(f64, usize, Hash256, Vec<Hash256>)> = Vec::new();
    let mut longest = 0;
    for _ in 0..blocks {
        now += random.wait();
        while travelling.first().is_some_and(|(arrives, ..)| *arrives <= now) {
            let (_, to, id, parents) = travelling.remove(0);
            insert(&mut dags[to], id, &parents);
        }
        let work = |dag: &BlockDag| dag.position(&dag.selected_tip()).unwrap();
        let group = if random.fraction() >= power {
            usize::from(random.fraction() < 0.5)
        } else {
            usize::from(work(&dags[1]) < work(&dags[0]))
        };
        let parents = dags[group].parents_for_new_block();
        let id = random.id();
        insert(&mut dags[group], id, &parents);
        travelling.push((now + delay, 1 - group, id, parents));

        let [a, b] = [&dags[0], &dags[1]];
        let (tip_a, tip_b) = (a.selected_tip(), b.selected_tip());
        let shared = a
            .selected_chain(&tip_a)
            .find(|id| b.position(id).is_some_and(|at| b.chain_block_at(&tip_b, at) == Some(*id)));
        longest = longest.max(work(a) - a.position(&shared.unwrap()).unwrap());
    }
    longest
}

#[test]
fn nobody_can_keep_two_groups_apart() {
    for (power, delay, most) in [(0.0, 1.0, 30), (0.3, 1.0, 40), (0.3, 5.0, 400), (0.4, 5.0, 600)] {
        let longest = (0..3).map(|seed| balance(power, delay, seed, 10_000)).max().unwrap();
        println!("{power} of the power, {delay} s of delay: apart for {longest} blocks");
        assert!(longest < most, "{longest}");
    }
}

// False difficulty.

const START: u64 = 1_800_000_000_000;

/// A mining hash that costs nothing.
struct FreePow;

impl KeyedPow for FreePow {
    fn pow_hash(&self, _key: &Hash256, _header: &[u8]) -> Hash256 {
        Hash256::default()
    }
}

fn target_for(hashes: u64) -> CompactTarget {
    CompactTarget::from_target(U256::MAX / hashes)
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

fn new_dag(hashes: u64) -> HeaderDag {
    let genesis = header(vec![], target_for(hashes), START);
    HeaderDag::new(&genesis, target_for(1), Depths::default()).unwrap()
}

/// Mines on one block, whether or not `dag` accepts the result.
fn mine(dag: &HeaderDag, parent: Hash256, timestamp_ms: u64) -> BlockHeader {
    merge(dag, vec![parent], timestamp_ms)
}

/// Like [`mine`] with several parents.
fn merge(dag: &HeaderDag, mut parents: Vec<Hash256>, timestamp_ms: u64) -> BlockHeader {
    parents.sort_unstable();
    let required = dag.requirements(&parents).unwrap();
    let time = required.timestamp(timestamp_ms);
    let mut block = header(parents, required.target, time);
    while block.check_quickly(block.target).is_err() {
        block.nonce += 1;
    }
    block
}

/// Mines `count` blocks, `step_ms` apart, on top of `parent`.
fn extend(
    dag: &mut HeaderDag,
    mut parent: Hash256,
    start_ms: u64,
    step_ms: u64,
    count: u64,
) -> Vec<BlockHeader> {
    let mut blocks = Vec::new();
    for n in 1..=count {
        let block = mine(dag, parent, start_ms + n * step_ms);
        dag.add(&block, block.timestamp_ms, &FreePow).unwrap();
        parent = block.id();
        blocks.push(block);
    }
    blocks
}

fn hashes(block: &BlockHeader) -> u64 {
    block.target.work().unwrap().as_u64()
}

/// Someone builds on a block from hours ago and claims the current time. By the
/// schedule that branch is far behind, so mining on it is almost free. Without
/// a limit, everyone would have to store tens of thousands of such blocks.
#[test]
fn easy_branches_cannot_flood_the_network() {
    let mut dag = new_dag(256);
    let start = dag.dag().selected_tip();
    let main = extend(&mut dag, start, START, 1_000, 30_000);
    let now = main.last().unwrap().timestamp_ms;
    for fork in [100, 15_000, 25_000] {
        let (mut parent, mut cost) = (main[fork].id(), 0);
        let mut accepted = 0;
        for _ in 0..100 {
            let block = mine(&dag, parent, now);
            match dag.add(&block, now, &FreePow) {
                Ok(_) => (accepted, cost) = (accepted + 1, cost + hashes(&block)),
                Err(error) => {
                    assert_eq!(error, HeaderError::TooEasy);
                    break;
                }
            }
            parent = block.id();
        }
        assert!(accepted <= 16 && cost >= accepted * 256 / 16, "{accepted} for {cost} hashes");
    }
    // What is recent enough to be merged is always accepted, since others may
    // have merged it already.
    let mut parent = main[30_000 - 4_000].id();
    for n in 0..50 {
        let block = mine(&dag, parent, now);
        dag.add(&block, now, &FreePow).unwrap();
        // It is not free either. The first one still has the usual difficulty.
        assert!(n == 0 || (256 / 13..256 / 8).contains(&hashes(&block)), "{}", hashes(&block));
        parent = block.id();
    }
}

/// The limit must not keep apart two halves of a network that lost contact for
/// hours, one of them much weaker.
#[test]
fn halves_of_unequal_power_reunite() {
    let mut strong = new_dag(256);
    let start = strong.dag().selected_tip();
    let shared = extend(&mut strong, start, START, 1_000, 500);
    let mut weak = new_dag(256);
    for block in &shared {
        weak.add(block, block.timestamp_ms, &FreePow).unwrap();
    }
    let (fork, time) = (shared[499].id(), shared[499].timestamp_ms);
    // Six hours, in which the weak half finds fewer blocks at first.
    let ours = extend(&mut strong, fork, time, 1_000, 21_600);
    let mut theirs = extend(&mut weak, fork, time, 20_000, 400);
    let last = theirs.last().unwrap();
    theirs.extend(extend(&mut weak, last.id(), last.timestamp_ms, 1_000, 13_600));
    let now = ours.last().unwrap().timestamp_ms;
    assert!(hashes(&theirs[1_000]) < 256 / 8, "the test needs easy blocks");

    for block in &ours {
        weak.add(block, now, &FreePow).unwrap();
    }
    // The strong half has no use for easy blocks, but nothing breaks.
    let refused = theirs.iter().filter(|block| strong.add(block, now, &FreePow).is_err()).count();
    assert!(refused > 1_000);
    assert_eq!(weak.dag().selected_tip(), strong.dag().selected_tip());
    let parents = weak.dag().parents_for_new_block();
    assert_eq!(parents, strong.dag().parents_for_new_block());
}

/// While the network is split, someone gives one half the easiest block that it
/// may still merge. When the halves meet, that block is too old to be merged by
/// the other half. If it were refused, so would everything built on it, and the
/// two would never agree again.
#[test]
fn an_easy_block_cannot_keep_two_halves_apart() {
    let mut ours = new_dag(256);
    let start = ours.dag().selected_tip();
    let mut blocks = extend(&mut ours, start, START, 1_000, 5_000);
    let mut theirs = new_dag(256);
    for block in &blocks {
        theirs.add(block, block.timestamp_ms, &FreePow).unwrap();
    }
    let (tip, now) = (blocks[4_999].id(), blocks[4_999].timestamp_ms);

    // The first one still has the usual difficulty.
    let first = mine(&ours, blocks[4_999 - 3_600].id(), now + MAX_FUTURE_MS);
    ours.add(&first, now, &FreePow).unwrap();
    let easy = mine(&ours, first.id(), now + MAX_FUTURE_MS);
    assert!(hashes(&easy) < 256 / 8, "the test needs an easy block");
    ours.add(&easy, now, &FreePow).unwrap();
    let merging = merge(&ours, vec![tip, easy.id()], now + 1_000);
    ours.add(&merging, now + 1_000, &FreePow).unwrap();
    let later = extend(&mut ours, merging.id(), now + 1_000, 1_000, 1_000);
    blocks = [vec![first, easy, merging], later].concat();

    extend(&mut theirs, tip, now, 1_000, 900);
    let now = blocks.last().unwrap().timestamp_ms;
    for block in &blocks {
        theirs.add(block, now, &FreePow).unwrap();
    }
    assert_eq!(theirs.dag().selected_tip(), ours.dag().selected_tip());
}

/// Someone works hard on a short chain with a high difficulty and shows it to a
/// node that has been away. The node must still accept the real chain, even
/// though its blocks are much easier.
#[test]
fn a_hard_branch_cannot_hide_the_real_chain() {
    let mut real = new_dag(4);
    let start = real.dag().selected_tip();
    let blocks = extend(&mut real, start, START, 1_000, 30_000);
    let mut victim = new_dag(4);
    for block in &blocks[..100] {
        victim.add(block, block.timestamp_ms, &FreePow).unwrap();
    }
    let fork = blocks[99].id();
    let hard = extend(&mut victim, fork, blocks[99].timestamp_ms, 1, 4_800);
    assert!(hashes(hard.last().unwrap()) > 8 * 4 + 8, "the test needs hard blocks");
    assert_eq!(victim.dag().selected_tip(), hard.last().unwrap().id());

    let now = blocks.last().unwrap().timestamp_ms;
    for block in &blocks[100..] {
        victim.add(block, now, &FreePow).unwrap();
    }
    assert_eq!(victim.dag().selected_tip(), real.dag().selected_tip());
}
