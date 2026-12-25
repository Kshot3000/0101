//! Late blocks, rival chains and split networks.

use primitive_types::U256;
use zero1_consensus::dag::{BlockDag, DagError, Depths};
use zero1_core::hash::Hash256;

const DEPTHS: Depths = Depths { merge: 25, finality: 50 };
const GENESIS: Hash256 = Hash256([0; 32]);

/// A node, and a counter that gives every block a new id.
struct Node(BlockDag, u64);

impl Node {
    fn new() -> Self {
        Self(BlockDag::with_depths(GENESIS, DEPTHS), 0)
    }

    fn add(&mut self, parents: &[Hash256]) -> Result<Hash256, DagError> {
        self.1 += 1;
        let mut id = Hash256([0; 32]);
        id.0[..8].copy_from_slice(&self.1.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
        id.0[8..16].copy_from_slice(&self.1.to_be_bytes());
        self.0.insert(id, parents, U256::one()).map(|_| id)
    }

    fn chain(&mut self, from: Hash256, length: usize) -> Vec<Hash256> {
        let mut chain = vec![from];
        for _ in 0..length {
            chain.push(self.add(&[chain[chain.len() - 1]]).unwrap());
        }
        chain
    }

    /// Mines as an honest node would.
    fn mine(&mut self) -> Hash256 {
        let block = self.add(&self.0.parents_for_new_block()).unwrap();
        self.0.finalize();
        block
    }
}

#[test]
fn an_old_block_cannot_be_merged() {
    let mut node = Node::new();
    let chain = node.chain(GENESIS, 40);
    // The oldest acceptable fork is 25 behind the selected parent, at 40.
    let in_time = node.add(&[chain[15]]).unwrap();
    let too_old = node.add(&[chain[14]]).unwrap();
    assert!(node.0.place(&[chain[40], in_time]).is_ok());
    let refused = Err(DagError::MergesTooOld(too_old));
    assert_eq!(node.0.place(&[chain[40], too_old]), refused);

    // Honest miners leave it out by themselves.
    let mut expected = vec![chain[40], in_time];
    expected.sort_unstable();
    assert_eq!(node.0.parents_for_new_block(), expected);
}

/// Someone releases an old block at the last moment, so that only one of two
/// miners still merges it. Neither may lose their block.
#[test]
fn a_block_released_at_the_last_moment_does_no_harm() {
    let mut node = Node::new();
    let chain = node.chain(GENESIS, 40);
    let late = node.add(&[chain[15]]).unwrap();
    let merger = node.add(&[chain[40], late]).unwrap();
    let ahead = node.chain(chain[40], 3)[3];

    assert_eq!(node.0.place(&[ahead, late]), Err(DagError::MergesTooOld(late)));
    let place = node.0.place(&[ahead, merger]).unwrap();
    assert_eq!(place.selected_parent, ahead);
    assert!(place.blues.contains(&merger) && place.reds.contains(&late));
}

#[test]
fn a_heavier_chain_cannot_rewrite_final_history() {
    // The attacker forks off just before the block that becomes final.
    let setup = |finalize: bool| {
        let mut node = Node::new();
        let chain = node.chain(GENESIS, 100);
        if finalize {
            assert_eq!(node.0.finalize(), chain[50]);
        }
        (node, chain)
    };

    // A node that has not declared anything final follows the most work.
    let (mut open, chain) = setup(false);
    let rival = open.chain(chain[49], 80);
    assert_eq!(open.0.selected_tip(), rival[80]);

    let (mut node, chain) = setup(true);
    assert_eq!(node.add(&[chain[49]]), Err(DagError::AgainstFinality));
    // A fork right after it is not final yet, so the most work still wins.
    let rival = node.chain(chain[50], 80);
    assert_eq!(node.0.selected_tip(), rival[80]);
}

/// A rival chain can merge the final block instead of building on it. Nodes
/// know such blocks but must never follow or merge them.
#[test]
fn merging_the_final_block_does_not_get_around_it() {
    let mut node = Node::new();
    let chain = node.chain(GENESIS, 100);
    // Heavier than block 50 at that point, so that it is the selected parent.
    let side = node.chain(chain[48], 3)[3];
    let rival = node.add(&[side, chain[50]]).unwrap();
    assert_eq!(node.0.placement(&rival).unwrap().selected_parent, side);
    assert_eq!(node.0.finalize(), chain[50]);

    let rival = node.chain(rival, 90)[90];
    assert!(node.0.placement(&rival).unwrap().blue_score > 130);
    assert_eq!(node.0.selected_tip(), chain[100]);
    assert_eq!(node.0.parents_for_new_block(), [chain[100]]);
    let mined = node.mine();
    assert_eq!(node.0.selected_tip(), mined);
    assert_eq!(node.0.placement(&mined).unwrap().selected_parent, chain[100]);
}

/// Even if the rival merges the node's own tip, the node stays where it was.
#[test]
fn a_rival_that_merges_the_tip_changes_nothing() {
    // With limits this close together, the rival can merge everything.
    let mut node = Node(BlockDag::with_depths(GENESIS, Depths { merge: 25, finality: 5 }), 0);
    let chain = node.chain(GENESIS, 20);
    let side = node.chain(chain[13], 3)[3];
    let rival = node.add(&[side, chain[15]]).unwrap();
    assert_eq!(node.0.finalize(), chain[15]);

    let rival = node.chain(rival, 5)[5];
    let merger = node.add(&[rival, chain[20]]).unwrap();
    assert_ne!(node.0.placement(&merger).unwrap().selected_parent, chain[20]);
    assert_eq!(node.0.selected_tip(), chain[20]);
    assert_eq!(node.0.parents_for_new_block(), [chain[20]]);
    let mined = node.mine();
    assert_eq!(node.0.selected_tip(), mined);
}

#[test]
fn finality_only_moves_forward() {
    let mut node = Node::new();
    assert_eq!(node.0.finalize(), GENESIS);
    let chain = node.chain(GENESIS, 60);
    assert_eq!(node.0.finalize(), chain[10]);
    assert_eq!(node.0.finalize(), chain[10]);
    // The new chain has more blocks but its deep part is the same block.
    node.chain(chain[20], 41);
    assert_eq!(node.0.finalize(), chain[11]);
}

/// Two halves of the network lose contact. After a short split they agree
/// again. After a long one each keeps its own history.
#[test]
fn split_networks_reunite_only_before_finality() {
    for (length, reunited) in [(40, true), (70, false)] {
        let mut halves = [Node::new(), Node::new()];
        // Different ids on the two sides, and a little more work on one.
        halves[1].1 = 1_000_000;
        let mut mined: [Vec<(Hash256, Vec<Hash256>)>; 2] = Default::default();
        for (side, node) in halves.iter_mut().enumerate() {
            for _ in 0..length + side {
                let parents = node.0.parents_for_new_block();
                mined[side].push((node.mine(), parents));
            }
        }
        for (side, node) in halves.iter_mut().enumerate() {
            for (block, parents) in &mined[1 - side] {
                let result = node.0.insert(*block, parents, U256::one());
                match result {
                    Ok(_) => assert!(reunited),
                    Err(DagError::AgainstFinality | DagError::UnknownParent(_)) => {
                        assert!(!reunited);
                    }
                    Err(other) => panic!("{other}"),
                }
            }
        }
        assert_eq!(halves[0].0.selected_tip() == halves[1].0.selected_tip(), reunited);
    }
}

/// The first block must replace genesis as the tip, whatever their ids are.
#[test]
fn the_first_block_is_heavier_than_genesis() {
    let genesis = Hash256([0xff; 32]);
    let mut dag = BlockDag::new(genesis);
    let first = Hash256([1; 32]);
    dag.insert(first, &[genesis], U256::one()).unwrap();
    assert_eq!(dag.selected_tip(), first);
    assert_eq!(dag.parents_for_new_block(), [first]);
}
