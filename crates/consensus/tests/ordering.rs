//! Compares the block order with a slow version that follows the definitions
//! word for word, and simulates an attack.

use std::collections::{BTreeSet, HashMap};

use primitive_types::U256;
use proptest::prelude::*;
use zero1_consensus::dag::{BlockDag, DagError, Depths, K, MAX_MERGE_SET, Placement};
use zero1_core::{block::MAX_PARENTS, hash::Hash256};

/// Scrambled, so that ids do not follow the sequence of creation.
fn id(n: usize) -> Hash256 {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&(n as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
    bytes[24..].copy_from_slice(&(n as u64).to_be_bytes());
    Hash256(bytes)
}

#[derive(Debug)]
struct Block {
    parents: Vec<usize>,
    work: u64,
}

/// Block 0 is genesis. Every other block comes after its parents.
type Graph = Vec<Block>;

type Set = BTreeSet<usize>;

/// GHOSTDAG with complete sets instead of shortcuts.
struct Reference {
    past: Vec<Set>,
    /// All blue blocks behind each block.
    blue: Vec<Set>,
    blue_work: Vec<u64>,
    selected_parent: Vec<usize>,
}

impl Reference {
    fn new(graph: &Graph) -> Self {
        let mut this = Self {
            past: vec![Set::new()],
            blue: vec![Set::new()],
            blue_work: vec![0],
            selected_parent: vec![0],
        };
        for block in &graph[1..] {
            let mut past = Set::new();
            for &parent in &block.parents {
                past.insert(parent);
                past.extend(&this.past[parent]);
            }
            let weight = |b: usize| (this.blue_work[b], id(b));
            let selected = *block.parents.iter().max_by_key(|&&p| weight(p)).unwrap();
            let mut merge_set: Vec<usize> = past
                .iter()
                .copied()
                .filter(|&b| b != selected && !this.past[selected].contains(&b))
                .collect();
            merge_set.sort_by_key(|&b| weight(b));

            let mut blue = this.blue[selected].clone();
            blue.insert(selected);
            for candidate in merge_set {
                let mut with = blue.clone();
                with.insert(candidate);
                if this.is_k_cluster(&with) {
                    blue = with;
                }
            }
            this.blue_work.push(blue.iter().map(|&b| graph[b].work).sum());
            this.past.push(past);
            this.blue.push(blue);
            this.selected_parent.push(selected);
        }
        this
    }

    /// Whether block `n` merges only blocks that know the selected chain up to
    /// `depth` behind its selected parent, or that a recent blue block merged.
    fn merges_in_time(&self, n: usize, depth: u64) -> bool {
        let selected = self.selected_parent[n];
        let score = |b: usize| self.blue[b].len() as u64;
        let mut root = selected;
        while score(root) > score(selected).saturating_sub(depth) {
            root = self.selected_parent[root];
        }
        let new = |set: &Set| -> Set {
            set.iter()
                .copied()
                .filter(|b| *b != selected && !self.past[selected].contains(b))
                .collect()
        };
        let recent = |b: usize| self.past[b].contains(&root);
        let blues = new(&self.blue[n]);
        new(&self.past[n]).into_iter().all(|b| {
            recent(b) || blues.iter().any(|&blue| recent(blue) && self.past[blue].contains(&b))
        })
    }

    fn is_k_cluster(&self, set: &Set) -> bool {
        set.iter().all(|&a| {
            let parallel =
                |&&b: &&usize| a != b && !self.past[a].contains(&b) && !self.past[b].contains(&a);
            set.iter().filter(parallel).count() <= K
        })
    }
}

fn build(graph: &Graph, sequence: &[usize]) -> BlockDag {
    let mut dag = BlockDag::new(id(0));
    for &n in sequence {
        let parents: Vec<Hash256> = graph[n].parents.iter().map(|&p| id(p)).collect();
        dag.insert(id(n), &parents, graph[n].work.into()).unwrap();
    }
    dag
}

fn check_against_reference(graph: &Graph) {
    let reference = Reference::new(graph);
    let sequence: Vec<usize> = (1..graph.len()).collect();
    let dag = build(graph, &sequence);
    let ids = |set: &Set| set.iter().map(|&b| id(b)).collect::<BTreeSet<_>>();

    for n in 1..graph.len() {
        let place = dag.placement(&id(n)).unwrap();
        let selected = reference.selected_parent[n];
        assert_eq!(place.selected_parent, id(selected));
        assert_eq!(place.blue_work, U256::from(reference.blue_work[n]));
        assert_eq!(place.blue_score, reference.blue[n].len() as u64);
        let new_blue: Set = &reference.blue[n] - &reference.blue[selected];
        assert_eq!(place.blues.iter().copied().collect::<BTreeSet<_>>(), ids(&new_blue));
        let mut merged: Set = &reference.past[n] - &reference.past[selected];
        merged.insert(selected);
        assert_eq!(place.order.iter().copied().collect::<BTreeSet<_>>(), ids(&merged));
        assert_eq!(place.order.len(), place.blues.len() + place.reds.len());
        for m in 0..graph.len() {
            assert_eq!(dag.is_ancestor(&id(m), &id(n)), Some(reference.past[n].contains(&m)));
        }
        check_order(&dag, &place);
    }

    let current: Set =
        std::iter::successors((0..graph.len()).find(|&n| id(n) == dag.selected_tip()), |&n| {
            (n > 0).then(|| reference.selected_parent[n])
        })
        .collect();
    for n in 0..graph.len() {
        let mut fork = n;
        while !current.contains(&fork) {
            fork = reference.selected_parent[fork];
        }
        assert_eq!(dag.fork_of(&id(n)), Some(id(fork)));
    }
}

/// Within a merge set, nothing may come before a block it builds on.
fn check_order(dag: &BlockDag, place: &Placement) {
    for (i, earlier) in place.order.iter().enumerate() {
        for later in &place.order[i + 1..] {
            assert_eq!(dag.is_ancestor(later, earlier), Some(false));
        }
    }
}

/// Turns random numbers into a graph. Each block picks parents among the
/// blocks its miner could have seen, up to `delay` blocks out of date.
fn graph_from(choices: &[(usize, usize, u64)], delay: usize) -> Graph {
    let mut graph = vec![Block { parents: vec![], work: 1 }];
    let mut past: Vec<Set> = vec![Set::new()];
    for &(lag, extra, work) in choices {
        let seen = (graph.len() - 1).saturating_sub(lag % (delay + 1));
        // The miner knows one recent block, everything behind it, and a
        // number of other blocks.
        let mut known: Set = past[seen].clone();
        known.insert(seen);
        for i in 0..extra % 6 {
            let other = seen.saturating_sub(i * (1 + extra % 5));
            known.insert(other);
            known.extend(&past[other]);
        }
        let mut parents: Vec<usize> = known
            .iter()
            .copied()
            .filter(|b| !known.iter().any(|other| past[*other].contains(b)))
            .collect();
        parents.truncate(MAX_PARENTS);
        let mut behind: Set = parents.iter().copied().collect();
        for &parent in &parents {
            behind.extend(&past[parent]);
        }
        past.push(behind);
        graph.push(Block { parents, work });
    }
    graph
}

fn graphs(delay: usize) -> impl Strategy<Value = Graph> {
    prop::collection::vec((any::<usize>(), any::<usize>(), 1u64..4), 1..90)
        .prop_map(move |choices| graph_from(&choices, delay))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn matches_the_definition_on_a_fast_network(graph in graphs(5)) {
        check_against_reference(&graph);
    }

    /// With delays this long, many blocks turn red.
    #[test]
    fn matches_the_definition_on_a_slow_network(graph in graphs(60)) {
        check_against_reference(&graph);
    }

    /// Blocks that merge something too old are refused, and so is everything
    /// that builds on them.
    #[test]
    fn the_merge_depth_matches_the_definition(graph in graphs(60), depth in 3u64..20) {
        let reference = Reference::new(&graph);
        let mut dag = BlockDag::with_depths(id(0), Depths { merge: depth, ..Depths::default() });
        for (n, block) in graph.iter().enumerate().skip(1) {
            if !block.parents.iter().all(|&parent| dag.contains(&id(parent))) {
                continue;
            }
            let parents: Vec<Hash256> = block.parents.iter().map(|&p| id(p)).collect();
            match dag.insert(id(n), &parents, block.work.into()) {
                Ok(_) => prop_assert!(reference.merges_in_time(n, depth)),
                Err(DagError::MergesTooOld(_)) => {
                    prop_assert!(!reference.merges_in_time(n, depth));
                }
                Err(other) => prop_assert!(false, "{}", other),
            }
            // Miners must always be able to go on.
            prop_assert!(dag.place(&dag.parents_for_new_block()).is_ok());
        }
    }

    #[test]
    fn arrival_order_does_not_matter(graph in graphs(30), seed in any::<u64>()) {
        let straight: Vec<usize> = (1..graph.len()).collect();
        // Repeatedly take a pseudo-random block whose parents have arrived.
        let mut waiting = straight.clone();
        let (mut arrived, mut shuffled, mut state) = (Set::from([0]), Vec::new(), seed);
        while !waiting.is_empty() {
            let ready: Vec<usize> = (0..waiting.len())
                .filter(|&i| graph[waiting[i]].parents.iter().all(|p| arrived.contains(p)))
                .collect();
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let next = waiting.remove(ready[(state >> 33) as usize % ready.len()]);
            arrived.insert(next);
            shuffled.push(next);
        }
        let (a, b) = (build(&graph, &straight), build(&graph, &shuffled));
        prop_assert_eq!(a.selected_tip(), b.selected_tip());
        prop_assert_eq!(a.parents_for_new_block(), b.parents_for_new_block());
        for n in 1..graph.len() {
            prop_assert_eq!(a.placement(&id(n)), b.placement(&id(n)));
        }
    }
}

/// Honest miners make rounds of `width` parallel blocks. Returns the last id.
fn mine_honestly(dag: &mut BlockDag, rounds: usize, width: usize, next: &mut usize) {
    for _ in 0..rounds {
        let parents = dag.parents_for_new_block();
        for _ in 0..width {
            dag.insert(id(*next), &parents, U256::one()).unwrap();
            *next += 1;
        }
    }
}

#[test]
fn honest_parallel_blocks_are_all_blue() {
    let mut dag = BlockDag::new(id(0));
    let mut next = 1;
    mine_honestly(&mut dag, 50, 5, &mut next);
    let place = dag.place(&dag.parents_for_new_block()).unwrap();
    assert_eq!(place.blue_score, 251);
    assert!(place.reds.is_empty());
}

#[test]
fn a_hidden_chain_cannot_replace_the_honest_order() {
    let mut dag = BlockDag::new(id(0));
    let mut next = 1;
    mine_honestly(&mut dag, 10, 4, &mut next);
    let fork = dag.selected_tip();
    mine_honestly(&mut dag, 30, 4, &mut next);
    let honest_tip = dag.selected_tip();

    // An attacker with 45% of all mining power reveals a secret chain. It is
    // longer than any single honest chain, but not heavier than all of them.
    let mut tip = fork;
    let mut hidden = Vec::new();
    for _ in 0..98 {
        dag.insert(id(next), &[tip], U256::one()).unwrap();
        tip = id(next);
        hidden.push(tip);
        next += 1;
    }
    assert_eq!(dag.selected_tip(), honest_tip);

    // Merging the attacker's blocks marks nearly all of them red.
    let place = dag.place(&dag.parents_for_new_block()).unwrap();
    assert_eq!(place.selected_parent, honest_tip);
    let blue = hidden.iter().filter(|block| place.blues.contains(block)).count();
    assert!(blue <= K, "{blue} hidden blocks counted");
    assert!(hidden.iter().all(|block| place.order.contains(block)));
}

#[test]
fn malformed_blocks_are_refused() {
    let mut dag = BlockDag::new(id(0));
    let one = U256::one();
    dag.insert(id(1), &[id(0)], one).unwrap();
    dag.insert(id(2), &[id(1)], one).unwrap();
    assert_eq!(dag.insert(id(2), &[id(1)], one), Err(DagError::Duplicate));
    assert_eq!(dag.insert(id(3), &[], one), Err(DagError::NoParents));
    assert_eq!(dag.insert(id(3), &[id(9)], one), Err(DagError::UnknownParent(id(9))));
    assert_eq!(dag.insert(id(3), &[id(2)], U256::zero()), Err(DagError::NoWork));
    assert_eq!(dag.insert(id(3), &[id(1), id(2)], one), Err(DagError::RedundantParent(id(1))));
    assert_eq!(dag.insert(id(3), &[id(2), id(2)], one), Err(DagError::RedundantParent(id(2))));
    assert_eq!(dag.len(), 3);
}

#[test]
fn the_merge_limit_holds_and_miners_stay_within_it() {
    let mut dag = BlockDag::new(id(0));
    let mut chain = |start: usize, length: usize| {
        let mut parent = id(0);
        for n in start..start + length {
            dag.insert(id(n), &[parent], U256::one()).unwrap();
            parent = id(n);
        }
        parent
    };
    let main = chain(1_000, 400);
    let too_long = chain(2_000, MAX_MERGE_SET + 1);
    let allowed = chain(3_000, MAX_MERGE_SET);
    assert_eq!(dag.place(&[main, too_long]), Err(DagError::MergeSetTooLarge));
    assert!(dag.place(&[main, allowed]).is_ok());

    let parents = dag.parents_for_new_block();
    assert_eq!(parents.iter().collect::<BTreeSet<_>>(), BTreeSet::from([&main, &allowed]));
}

/// A long chain with regular forks, to catch anything that slows with length.
#[test]
fn a_day_of_blocks_is_quick_to_order() {
    let mut dag = BlockDag::new(id(0));
    let mut next = 1;
    mine_honestly(&mut dag, 86_400 / 6, 6, &mut next);
    assert_eq!(dag.len(), 86_401);
    assert_eq!(dag.is_ancestor(&id(1), &dag.selected_tip()), Some(true));
    let counts: HashMap<bool, usize> = (1..next).fold(HashMap::new(), |mut counts, n| {
        *counts.entry(dag.placement(&id(n)).unwrap().reds.is_empty()).or_default() += 1;
        counts
    });
    assert_eq!(counts.get(&false), None);
}
