//! Merkle roots over transaction ids.

use crate::hash::{Domain, Hash256, hash256};

/// The root commits to the number of leaves, and an odd node moves up
/// unchanged instead of being duplicated. Two different lists therefore never
/// share a root, which was a known flaw in Bitcoin's original construction.
pub fn merkle_root(leaves: &[Hash256]) -> Hash256 {
    let mut level: Vec<Hash256> =
        leaves.iter().map(|leaf| hash256(Domain::MerkleLeaf, &[&leaf.0])).collect();
    while level.len() > 1 {
        level = level
            .chunks(2)
            .map(|pair| match pair {
                [left, right] => hash256(Domain::MerkleNode, &[&left.0, &right.0]),
                [single] => *single,
                _ => unreachable!("chunks of two"),
            })
            .collect();
    }
    let top = level.first().copied().unwrap_or_default();
    hash256(Domain::MerkleRoot, &[&(leaves.len() as u64).to_le_bytes(), &top.0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_never_share_a_root() {
        let leaf = |n: u8| Hash256([n; 32]);
        let lists = [
            vec![],
            vec![leaf(0)],
            vec![leaf(1)],
            vec![leaf(1), leaf(2)],
            vec![leaf(2), leaf(1)],
            vec![leaf(1), leaf(2), leaf(3)],
            vec![leaf(1), leaf(2), leaf(3), leaf(3)],
        ];
        for (i, a) in lists.iter().enumerate() {
            for b in &lists[i + 1..] {
                assert_ne!(merkle_root(a), merkle_root(b));
            }
        }
    }
}
