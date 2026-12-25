//! One hash that stands for all unspent outputs.
//!
//! A new node can download the unspent outputs from anyone and compare them
//! with this hash, instead of replaying years of payments.
//!
//! The outputs form a binary tree. Each output has a key, which is the hash of
//! its [`OutPoint`], and the bits of the key say where it is: 0 for left, 1 for
//! right. A branch with a single output is just that output, and an empty
//! branch is all zeros. The hash depends only on what is in the set. Only the
//! branches above a change need to be hashed again, and a short list of
//! hashes proves that an output is in the set, or that it is not.

use crate::{
    encoding::Encode,
    hash::{Domain, Hash256, hash256},
    transaction::OutPoint,
    utxo::UtxoEntry,
};

/// How often blocks start to state a new hash, about every 68 minutes.
pub const STATE_INTERVAL: u64 = 1 << 12;

/// How far behind a block the stated outputs are at least. By then, miners
/// agree on them and have had time to work out the hash.
pub const STATE_DELAY: u64 = 1 << 12;

/// The position whose unspent outputs a block at `position` must state.
pub fn state_position(position: u64) -> u64 {
    let settled = position.saturating_sub(STATE_DELAY);
    settled - settled % STATE_INTERVAL
}

/// Where an output is in the tree.
pub fn state_key(outpoint: &OutPoint) -> Hash256 {
    hash256(Domain::StateKey, &[&outpoint.to_bytes()])
}

/// A branch of the tree, for updating the hash of a large set step by step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StateBranch {
    #[default]
    Empty,
    /// A single output, which has the same hash wherever it is.
    One(Hash256),
    /// The hash of two or more outputs.
    Many(Hash256),
}

impl StateBranch {
    pub fn output(outpoint: &OutPoint, entry: &UtxoEntry) -> Self {
        Self::One(hash256(Domain::StateLeaf, &[&outpoint.to_bytes(), &entry.to_bytes()]))
    }

    /// The branch directly above these two.
    pub fn join(left: Self, right: Self) -> Self {
        match (left, right) {
            (Self::Empty, Self::Empty) => Self::Empty,
            (Self::One(hash), Self::Empty) | (Self::Empty, Self::One(hash)) => Self::One(hash),
            _ => Self::Many(hash256(Domain::StateNode, &[&left.hash().0, &right.hash().0])),
        }
    }

    pub fn hash(self) -> Hash256 {
        match self {
            Self::Empty => Hash256::default(),
            Self::One(hash) | Self::Many(hash) => hash,
        }
    }
}

/// Hashes a whole set, in any order.
pub fn state_root<'a>(entries: impl Iterator<Item = (&'a OutPoint, &'a UtxoEntry)>) -> Hash256 {
    let mut leaves: Vec<_> = entries
        .map(|(outpoint, entry)| (state_key(outpoint), StateBranch::output(outpoint, entry)))
        .collect();
    leaves.sort_unstable_by_key(|(key, _)| *key);
    branch(&leaves, 0).hash()
}

/// The branch with these outputs, whose keys all start with the same `depth`
/// bits.
fn branch(leaves: &[(Hash256, StateBranch)], depth: usize) -> StateBranch {
    match leaves {
        [] => StateBranch::Empty,
        [(_, leaf)] => *leaf,
        _ => {
            let is_left =
                |(key, _): &(Hash256, StateBranch)| key.0[depth / 8] >> (7 - depth % 8) & 1 == 0;
            let (left, right) = leaves.split_at(leaves.partition_point(is_left));
            StateBranch::join(branch(left, depth + 1), branch(right, depth + 1))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{address::Address, amount::Amount, transaction::TxOutput};

    fn entry(n: u8) -> (OutPoint, UtxoEntry) {
        let address = Address::from_key_hashes(&Hash256([n; 32]), &Hash256([1; 32]));
        let output = TxOutput { amount: Amount::from_units(5).unwrap(), address };
        let outpoint = OutPoint { source: Hash256([n; 32]), index: 0 };
        (outpoint, UtxoEntry { output, created_at: 7, is_coinbase: false })
    }

    fn root(entries: &[(OutPoint, UtxoEntry)]) -> Hash256 {
        state_root(entries.iter().map(|(outpoint, entry)| (outpoint, entry)))
    }

    #[test]
    fn depends_on_the_contents_and_not_on_the_order() {
        let mut entries: Vec<_> = (0..50).map(entry).collect();
        let all = root(&entries);
        entries.reverse();
        assert_eq!(root(&entries), all);
        assert_eq!(root(&[]), Hash256::default());

        // Every detail of an entry counts.
        type Entry = (OutPoint, UtxoEntry);
        let changes: [fn(&mut Entry); 6] = [
            |(outpoint, _)| outpoint.source.0[31] ^= 1,
            |(outpoint, _)| outpoint.index += 1,
            |(_, entry)| entry.created_at += 1,
            |(_, entry)| entry.is_coinbase = true,
            |(_, entry)| entry.output.amount = Amount::from_units(6).unwrap(),
            |(_, entry)| entry.output.address = self::entry(99).1.output.address,
        ];
        for change in changes {
            let mut changed = entries.clone();
            change(&mut changed[20]);
            assert_ne!(root(&changed), all);
        }
        for i in 0..entries.len() {
            let mut fewer = entries.clone();
            fewer.remove(i);
            assert_ne!(root(&fewer), all);
        }
    }

    /// Follows the description above bit by bit.
    #[test]
    fn matches_the_definition() {
        fn slow(entries: &[(String, Hash256)], prefix: &str) -> Hash256 {
            let here: Vec<_> = entries.iter().filter(|(key, _)| key.starts_with(prefix)).collect();
            if here.len() < 2 {
                return here.first().map_or(Hash256([0; 32]), |(_, leaf)| *leaf);
            }
            let side = |bit| slow(entries, &format!("{prefix}{bit}")).0;
            hash256(Domain::StateNode, &[&side('0'), &side('1')])
        }
        for count in 0..40 {
            let entries: Vec<_> = (0..count).map(entry).collect();
            let leaves: Vec<_> = entries
                .iter()
                .map(|(outpoint, entry)| {
                    let outpoint = outpoint.to_bytes();
                    let key = hash256(Domain::StateKey, &[&outpoint]);
                    let bits = key.0.iter().map(|byte| format!("{byte:08b}")).collect();
                    (bits, hash256(Domain::StateLeaf, &[&outpoint, &entry.to_bytes()]))
                })
                .collect();
            assert_eq!(root(&entries), slow(&leaves, ""));
        }
    }

    #[test]
    fn stated_positions_are_settled() {
        assert_eq!(state_position(0), 0);
        assert_eq!(state_position(2 * STATE_INTERVAL - 1), 0);
        assert_eq!(state_position(2 * STATE_INTERVAL), STATE_INTERVAL);
        for position in (STATE_DELAY..9 * STATE_INTERVAL).step_by(97) {
            let age = position - state_position(position);
            assert!((STATE_DELAY..STATE_DELAY + STATE_INTERVAL).contains(&age));
        }
    }
}
