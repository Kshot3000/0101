//! SHA-3 hashing with domain separation.

use std::fmt;

use sha3::{Digest, Sha3_256, Sha3_512};

/// A 256-bit hash.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Hash256(pub [u8; 32]);

impl fmt::Debug for Hash256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for Hash256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

/// What a hash is for. Each purpose has its own prefix, so a hash made for one
/// purpose can never be passed off as another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    Address,
    PrimaryKey,
    BackupKey,
    TxId,
    Witness,
    SigHash,
    Coinbase,
    MerkleLeaf,
    MerkleNode,
    MerkleRoot,
    BlockId,
    Pow,
    StateKey,
    StateLeaf,
    StateNode,
    LinkKeys,
    Directory,
}

impl Domain {
    const fn tag(self) -> &'static [u8] {
        match self {
            Self::Address => b"0101/address",
            Self::PrimaryKey => b"0101/primary-key",
            Self::BackupKey => b"0101/backup-key",
            Self::TxId => b"0101/txid",
            Self::Witness => b"0101/witness",
            Self::SigHash => b"0101/sighash",
            Self::Coinbase => b"0101/coinbase",
            Self::MerkleLeaf => b"0101/merkle-leaf",
            Self::MerkleNode => b"0101/merkle-node",
            Self::MerkleRoot => b"0101/merkle-root",
            Self::BlockId => b"0101/block-id",
            Self::Pow => b"0101/pow",
            Self::StateKey => b"0101/state-key",
            Self::StateLeaf => b"0101/state-leaf",
            Self::StateNode => b"0101/state-node",
            Self::LinkKeys => b"0101/link-keys",
            Self::Directory => b"0101/directory",
        }
    }
}

fn absorb<D: Digest>(domain: Domain, parts: &[&[u8]]) -> D {
    let tag = domain.tag();
    let mut hasher = D::new();
    hasher.update([tag.len() as u8]);
    hasher.update(tag);
    for part in parts {
        hasher.update(part);
    }
    hasher
}

/// Hashes the concatenation of `parts`. Callers must make sure that the
/// boundaries between parts are unambiguous.
pub fn hash256(domain: Domain, parts: &[&[u8]]) -> Hash256 {
    Hash256(absorb::<Sha3_256>(domain, parts).finalize().into())
}

/// As [`hash256`], with a 512-bit result. Used where collisions matter most.
pub fn hash512(domain: Domain, parts: &[&[u8]]) -> [u8; 64] {
    absorb::<Sha3_512>(domain, parts).finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains_separate_equal_input() {
        assert_ne!(hash256(Domain::TxId, &[b"x"]), hash256(Domain::Witness, &[b"x"]));
    }
}
