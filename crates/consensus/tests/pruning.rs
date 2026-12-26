//! Forgetting old blocks must not change any decision.

use primitive_types::U256;
use zero1_consensus::dag::{BlockDag, DagError, Depths, Record};
use zero1_core::{
    block::MAX_PARENTS,
    encoding::{Decode, Encode},
    hash::{Domain, Hash256, hash256},
};

fn id(number: u64) -> Hash256 {
    hash256(Domain::BlockId, &[&number.to_le_bytes()])
}

/// The same numbers on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (self.0 >> 33) % limit
    }
}

fn restore(dag: &BlockDag, ids: &[Hash256], depths: Depths) -> BlockDag {
    let bytes = ids.iter().filter_map(|id| dag.record(id)).map(|record| record.to_bytes());
    let mut records: Vec<_> = bytes.map(|bytes| Record::from_bytes(&bytes).unwrap()).collect();
    records.sort_by_key(Record::weight);
    assert_eq!(records.len(), dag.len());
    BlockDag::restore(records, &dag.final_block(), depths).unwrap()
}

/// Grows the same random graph in a node that forgets and in one that does not.
/// Miners know only what is older than a random delay, some blocks come very
/// late, and some build on old blocks.
fn compare(seed: u64, depths: Depths, blocks: u64) {
    let mut random = Random(seed);
    let mut full = BlockDag::with_depths(id(0), depths);
    let mut small = BlockDag::with_depths(id(0), depths);
    let (mut known, mut order) = (vec![id(0)], vec![id(0)]);
    let (mut prunings, mut refused) = (0, 0);
    for number in 1..=blocks {
        let delay = if random.below(50) == 0 { random.below(400) } else { random.below(12) };
        let seen = known.len().saturating_sub(delay as usize).max(1);
        // Starts from the newest block seen and adds others in parallel to it.
        let mut parents = vec![known[seen - 1]];
        for _ in 0..random.below(6) {
            let back = if random.below(30) == 0 { 600 } else { 25 };
            let other = known[seen - 1 - random.below(back.min(seen as u64)) as usize];
            let is_related = |parent: &Hash256| {
                *parent == other
                    || full.is_ancestor(parent, &other).unwrap()
                    || full.is_ancestor(&other, parent).unwrap()
            };
            if parents.len() < MAX_PARENTS && !parents.iter().any(is_related) {
                parents.push(other);
            }
        }
        let work = U256::from(100 + random.below(20));
        let expected = full.insert(id(number), &parents, work);
        let found = small.insert(id(number), &parents, work);
        match (&expected, &found) {
            (Ok(expected), Ok(found)) => {
                assert_eq!(expected, found);
                known.push(id(number));
                for back in [0, 1, 40, 100] {
                    let position = expected.blue_score.saturating_sub(back);
                    let block = full.chain_block_at(&id(number), position);
                    assert_eq!(small.chain_block_at(&id(number), position), block);
                }
            }
            (Err(_), Err(_)) => refused += 1,
            _ => panic!("seed {seed}, block {number}: {expected:?} but {found:?}"),
        }
        assert_eq!(full.finalize(), small.finalize());
        assert_eq!(full.selected_tip(), small.selected_tip());
        assert_eq!(full.parents_for_new_block(), small.parents_for_new_block());

        if let Some(pruned) = small.prune() {
            prunings += 1;
            assert!(pruned.removed.iter().all(|id| !small.contains(id)));
            let last = pruned.chain.last().unwrap().id;
            assert!(small.contains(&last));
            for old in pruned.chain {
                let place = full.placement(&old.id).unwrap();
                assert_eq!(old.position, place.blue_score);
                assert_eq!(order.last(), Some(&place.selected_parent));
                assert_eq!(old.merged, place.order[1..]);
                order.extend(old.merged);
                order.push(old.id);
            }
            if prunings % 2 == 0 {
                small = restore(&small, &known, depths);
            }
        }
        let longest = depths.finality + 2 * depths.history;
        assert!(small.len() as u64 <= 2 * longest, "{} blocks", small.len());
    }
    assert!(prunings > 1 && refused > 0, "seed {seed}: {prunings} {refused}");
    assert!(small.len() * 4 < full.len() * 3, "{} of {}", small.len(), full.len());
}

#[test]
fn a_node_that_forgets_decides_the_same() {
    // Much shorter than the real limits, so that late blocks reach them.
    for seed in 0..12 {
        compare(seed, Depths { merge: 60, finality: 100, history: 500 }, 6_000);
    }
}

#[test]
fn the_real_formula_works_too() {
    compare(100, Depths::new(60, 100), 20_000);
}

#[test]
fn forgotten_blocks_are_unknown() {
    let depths = Depths { merge: 60, finality: 100, history: 500 };
    let mut dag = BlockDag::with_depths(id(0), depths);
    let work = U256::one();
    // A fork that nobody ever merged goes too.
    dag.insert(id(9_999), &[id(0)], work).unwrap();
    for number in 1..1_000 {
        dag.insert(id(number), &[id(number - 1)], work).unwrap();
        dag.finalize();
        dag.prune();
    }
    assert!(!dag.contains(&id(9_999)) && !dag.contains(&id(0)));
    let result = dag.insert(id(5_000), &[id(3)], work);
    assert_eq!(result, Err(DagError::UnknownParent(id(3))));
    assert_eq!(dag.chain_block_at(&dag.selected_tip(), 3), None);
    assert_eq!(dag.key_block(&dag.selected_tip(), 1_000), Some(id(0)));
    let oldest = dag.selected_chain(&dag.selected_tip()).last().unwrap();
    assert_eq!(dag.placement(&oldest).unwrap().order.len(), 1);

    // A gap in the records is noticed.
    let ids: Vec<_> = (0..1_000).map(id).filter(|id| dag.contains(id)).collect();
    let records = || ids.iter().map(|id| dag.record(id).unwrap());
    assert!(BlockDag::restore(records().collect(), &dag.final_block(), depths).is_some());
    let gap = records().enumerate().filter(|(i, _)| *i != 50).map(|(_, record)| record);
    assert!(BlockDag::restore(gap.collect(), &dag.final_block(), depths).is_none());
    assert!(BlockDag::restore(vec![], &dag.final_block(), depths).is_none());
}
