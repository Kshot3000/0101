//! Keeps the hash of all unspent outputs up to date without reading them all.
//!
//! The tree of [`zero1_core::state_root`] splits by one bit at a time. Here,
//! one entry stands for four such levels: it holds the 16 branches below a
//! prefix of whole hexadecimal digits. There is an entry for exactly those
//! prefixes that two or more outputs share. The branches in between are hashed
//! again when needed.

use redb::{ReadableTable, Table};
use zero1_core::{
    encoding::{Decode, DecodeError, Encode, Reader},
    hash::Hash256,
    state_root::{PARTS, StateBranch, StateParts, part_of, part_start},
};

use crate::{StorageError, tables::decode_utxo};

/// By the number of digits in the prefix, and the prefix filled up with zeros.
pub type TreeTable<'t> = Table<'t, (u8, [u8; 32]), &'static [u8]>;

const DIGITS: u8 = 64;

#[derive(Default)]
struct Branches([StateBranch; 16]);

impl Encode for Branches {
    /// Two bits for the kind of each branch, then the hashes there are.
    fn encode(&self, out: &mut Vec<u8>) {
        let kinds = self.0.iter().rev().fold(0u32, |kinds, branch| {
            let kind = match branch {
                StateBranch::Empty => 0,
                StateBranch::One(_) => 1,
                StateBranch::Many(_) => 2,
            };
            kinds << 2 | kind
        });
        kinds.encode(out);
        for branch in self.0 {
            if branch != StateBranch::Empty {
                branch.hash().encode(out);
            }
        }
    }
}

impl Decode for Branches {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let kinds = u32::decode(input)?;
        let mut branches = Self::default();
        for (i, branch) in branches.0.iter_mut().enumerate() {
            *branch = match kinds >> (2 * i) & 3 {
                0 => StateBranch::Empty,
                1 => StateBranch::One(Hash256::decode(input)?),
                _ => StateBranch::Many(Hash256::decode(input)?),
            };
        }
        Ok(branches)
    }
}

/// Brings the tree in line with `utxos` and returns the hash of everything.
/// `changed` has the keys of all outputs that were added or removed, sorted.
pub fn update_tree(
    tree: &mut TreeTable,
    utxos: &impl ReadableTable<[u8; 32], &'static [u8]>,
    changed: &[Hash256],
) -> Result<Hash256, StorageError> {
    Ok(update(tree, utxos, changed, 0, Hash256::default())?.hash())
}

/// How many digits the keys in one part have in common.
const PART_DIGITS: u8 = 3;

/// The hashes of all parts. The tree must be up to date.
pub fn read_parts(
    tree: &TreeTable,
    utxos: &impl ReadableTable<[u8; 32], &'static [u8]>,
) -> Result<StateParts, StorageError> {
    let mut parts = vec![StateBranch::Empty; PARTS];
    for (first, group) in (0..).step_by(16).zip(parts.chunks_mut(16)) {
        let (prefix, depth) = (part_start(first), PART_DIGITS - 1);
        if let Some(bytes) = tree.get((depth, prefix.0))? {
            group.copy_from_slice(&Branches::from_bytes(bytes.value())?.0);
        } else if let Some(entry) = utxos.range(prefix.0..=last_key(prefix, depth).0)?.next() {
            // The only one here.
            let (key, value) = entry?;
            let (outpoint, entry) = decode_utxo(value.value())?;
            group[part_of(&Hash256(key.value())) - first] = StateBranch::output(&outpoint, &entry);
        }
    }
    Ok(StateParts::new(parts).expect("one for each part"))
}

/// Works out the tree of one part whose outputs are all new.
pub fn build_part(
    tree: &mut TreeTable,
    utxos: &impl ReadableTable<[u8; 32], &'static [u8]>,
    part: usize,
) -> Result<StateBranch, StorageError> {
    update(tree, utxos, &[], PART_DIGITS, part_start(part))
}

/// Adds the levels above the parts once all of them are built. Returns the hash
/// of everything.
pub fn join_parts(tree: &mut TreeTable, parts: &StateParts) -> Result<Hash256, StorageError> {
    let mut level = parts.branches().to_vec();
    for depth in (0..PART_DIGITS).rev() {
        let mut above = Vec::with_capacity(level.len() / 16);
        for (number, group) in level.chunks(16).enumerate() {
            let branches = Branches(group.try_into().expect("a power of 16"));
            let all = StateBranch::join_all(group);
            if matches!(all, StateBranch::Many(_)) {
                let prefix = part_start(number << (4 * (PART_DIGITS - depth)));
                tree.insert((depth, prefix.0), branches.to_bytes().as_slice())?;
            }
            above.push(all);
        }
        level = above;
    }
    Ok(level[0].hash())
}

/// Updates the branch of all keys that start with the first `depth` digits of
/// `prefix`.
fn update(
    tree: &mut TreeTable,
    utxos: &impl ReadableTable<[u8; 32], &'static [u8]>,
    changed: &[Hash256],
    depth: u8,
    prefix: Hash256,
) -> Result<StateBranch, StorageError> {
    let stored = match tree.get((depth, prefix.0))? {
        Some(bytes) => Some(Branches::from_bytes(bytes.value())?),
        None => None,
    };
    let is_new = stored.is_none();
    let mut found = Vec::new();
    let (mut branches, mut changed) = match stored {
        Some(branches) => (branches, changed),
        None => {
            // There was at most one output here, so these are few and mostly new.
            let mut only = StateBranch::Empty;
            for entry in utxos.range(prefix.0..=last_key(prefix, depth).0)? {
                let (key, value) = entry?;
                if found.is_empty() {
                    let (outpoint, entry) = decode_utxo(value.value())?;
                    only = StateBranch::output(&outpoint, &entry);
                }
                found.push(Hash256(key.value()));
            }
            if found.len() < 2 {
                return Ok(only);
            }
            (Branches::default(), found.as_slice())
        }
    };
    if depth == DIGITS {
        return Err(StorageError::Damaged("the state tree is too deep"));
    }

    while let Some(first) = changed.first() {
        let at = digit(first, depth);
        let (inside, rest) =
            changed.split_at(changed.partition_point(|key| digit(key, depth) <= at));
        let below = with_digit(prefix, depth, at);
        branches.0[usize::from(at)] = update(tree, utxos, inside, depth + 1, below)?;
        changed = rest;
    }

    let all = StateBranch::join_all(&branches.0);
    if matches!(all, StateBranch::Many(_)) {
        tree.insert((depth, prefix.0), branches.to_bytes().as_slice())?;
    } else if !is_new {
        tree.remove((depth, prefix.0))?;
    }
    Ok(all)
}

fn digit(key: &Hash256, at: u8) -> u8 {
    let byte = key.0[usize::from(at / 2)];
    if at.is_multiple_of(2) { byte >> 4 } else { byte & 15 }
}

/// Sets a digit that is still zero.
fn with_digit(mut key: Hash256, at: u8, digit: u8) -> Hash256 {
    key.0[usize::from(at / 2)] |= if at.is_multiple_of(2) { digit << 4 } else { digit };
    key
}

/// The highest key that starts with the first `depth` digits of `prefix`.
fn last_key(prefix: Hash256, depth: u8) -> Hash256 {
    (depth..DIGITS).fold(prefix, |key, at| with_digit(key, at, 15))
}
