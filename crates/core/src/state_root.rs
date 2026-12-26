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
    encoding::{Decode, DecodeError, Encode, Reader, encode_list},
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

    /// The branch above all of these. Their number must be a power of two.
    pub fn join_all(branches: &[Self]) -> Self {
        let mut level = branches.to_vec();
        while level.len() > 1 {
            level = level.chunks(2).map(|pair| Self::join(pair[0], pair[1])).collect();
        }
        level[0]
    }

    pub fn hash(self) -> Hash256 {
        match self {
            Self::Empty => Hash256::default(),
            Self::One(hash) | Self::Many(hash) => hash,
        }
    }
}

/// Into how many parts a set is split when someone downloads it. Those in one
/// part have keys that start with the same three hexadecimal digits.
pub const PARTS: usize = 1 << 12;

/// The part that a key belongs to.
pub fn part_of(key: &Hash256) -> usize {
    usize::from(key.0[0]) << 4 | usize::from(key.0[1] >> 4)
}

/// The lowest key of a part.
pub fn part_start(part: usize) -> Hash256 {
    let mut key = Hash256::default();
    key.0[0] = (part >> 4) as u8;
    key.0[1] = (part << 4) as u8;
    key
}

/// The hashes of all parts of a set. Whoever downloads the set gets these first
/// and compares [`StateParts::root`] with what blocks state. Then each part can
/// be checked as soon as it is complete, whoever it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateParts(Vec<StateBranch>);

impl StateParts {
    /// `None` if there are not [`PARTS`] of them.
    pub fn new(branches: Vec<StateBranch>) -> Option<Self> {
        (branches.len() == PARTS).then_some(Self(branches))
    }

    pub fn branches(&self) -> &[StateBranch] {
        &self.0
    }

    /// The hash of the whole set.
    pub fn root(&self) -> Hash256 {
        StateBranch::join_all(&self.0).hash()
    }
}

impl Encode for StateBranch {
    fn encode(&self, out: &mut Vec<u8>) {
        let kind: u8 = match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Many(_) => 2,
        };
        kind.encode(out);
        if *self != Self::Empty {
            self.hash().encode(out);
        }
    }
}

impl Decode for StateBranch {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(match u8::decode(input)? {
            0 => Self::Empty,
            1 => Self::One(Hash256::decode(input)?),
            2 => Self::Many(Hash256::decode(input)?),
            _ => return Err(DecodeError::Invalid("kind of branch")),
        })
    }
}

impl Encode for StateParts {
    fn encode(&self, out: &mut Vec<u8>) {
        encode_list(&self.0, out);
    }
}

impl Decode for StateParts {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Self::new(input.list(PARTS)?).ok_or(DecodeError::Invalid("number of parts"))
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
    fn the_parts_make_up_the_whole() {
        let entries: Vec<_> = (0..200).map(entry).collect();
        let mut leaves = vec![Vec::new(); PARTS];
        for (outpoint, entry) in &entries {
            let key = state_key(outpoint);
            let part = part_of(&key);
            assert!(part_start(part) <= key);
            assert!(part + 1 == PARTS || key < part_start(part + 1));
            leaves[part].push((key, StateBranch::output(outpoint, entry)));
        }
        let branches = leaves.iter_mut().map(|leaves| {
            leaves.sort_unstable_by_key(|(key, _)| *key);
            branch(leaves, 12)
        });
        let parts = StateParts::new(branches.collect()).unwrap();
        assert_eq!(parts.root(), root(&entries));
        assert_eq!(StateParts::from_bytes(&parts.to_bytes()), Ok(parts.clone()));
        assert_eq!(StateParts::new(parts.0[1..].to_vec()), None);
        let mut too_few = Vec::new();
        encode_list(&parts.0[1..], &mut too_few);
        assert!(StateParts::from_bytes(&too_few).is_err());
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
