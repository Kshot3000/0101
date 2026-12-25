//! Proof-of-work targets and the interface to the mining algorithm.

use primitive_types::U256;

use crate::{
    hash::{Domain, Hash256, hash256},
    keys::PrimarySignature,
};

/// The mining key changes once per this many blocks, about every three days.
pub const KEY_INTERVAL: u64 = 1 << 18;

/// How long before a key takes effect the block that sets it is fixed, about
/// 68 minutes. Miners use the time to prepare their memory, and the block is
/// buried deeply enough that all nodes agree on it.
pub const KEY_DELAY: u64 = 1 << 12;

/// The position of the block whose id is the mining key for a block at
/// `position`. The first key is the id of the genesis block.
///
/// Changing keys stops anyone from building a chip around one fixed key.
/// Positions come from the node's own block order, never from a header.
pub fn key_position(position: u64) -> u64 {
    let settled = position.saturating_sub(KEY_DELAY);
    settled - settled % KEY_INTERVAL
}

/// The mining algorithm, set up for one key. See the `zero1-randomx` crate.
pub trait PowHasher {
    /// Hashes [`crate::block::BlockHeader::mining_input`] and the miner's
    /// signature of it. Every part of the signature must be needed to compute
    /// the hash, see [`crate::block::Seal`].
    fn pow_hash(&self, input: &[u8], signature: &PrimarySignature) -> Hash256;
}

/// The number that must meet the target.
///
/// It is an ordinary hash of the mining input and the mining hash. The header
/// states the mining hash, so anyone can check this number at once, and compute
/// the slow mining hash only if it is good. Faking it takes as many ordinary
/// hashes as mining takes slow ones. That stops junk from being free, and lets
/// a new node check all old headers quickly and only a random sample in full.
pub fn proof_number(mining_input: &[u8], mining_hash: &Hash256) -> Hash256 {
    hash256(Domain::Pow, &[&mining_hash.0, mining_input])
}

/// A mining target in compact form: one byte of size, three of precision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CompactTarget(pub u32);

impl CompactTarget {
    /// Expands the target. Returns `None` for zero, for values beyond 256 bits
    /// and for any spelling other than the canonical one.
    pub fn expand(self) -> Option<U256> {
        let size = self.0 >> 24;
        let mantissa = U256::from(self.0 & 0x00ff_ffff);
        if size > 32 {
            return None;
        }
        let target =
            if size <= 3 { mantissa >> (8 * (3 - size)) } else { mantissa << (8 * (size - 3)) };
        (!target.is_zero() && Self::from_target(target) == self).then_some(target)
    }

    /// Rounds a target down to its compact form.
    pub fn from_target(target: U256) -> Self {
        let size = target.bits().div_ceil(8) as u32;
        let mantissa = if size <= 3 {
            target.low_u32() << (8 * (3 - size))
        } else {
            (target >> (8 * (size - 3))).low_u32()
        };
        Self(size << 24 | mantissa)
    }

    /// The average number of hashes needed to meet this target. Returns `None`
    /// for an invalid target.
    pub fn work(self) -> Option<U256> {
        // 2^256 / (target + 1), written so that it fits in 256 bits.
        self.expand().map(|target| match target.checked_add(U256::one()) {
            Some(above) => (!target / above) + 1,
            None => U256::one(),
        })
    }

    /// Whether a [`proof_number`], read as a little-endian number, is low enough.
    pub fn is_met_by(self, hash: &Hash256) -> bool {
        self.expand().is_some_and(|target| U256::from_little_endian(&hash.0) <= target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_form_round_trips() {
        for bits in 1..=256usize {
            let target = U256::MAX >> (256 - bits);
            let compact = CompactTarget::from_target(target);
            let expanded = compact.expand().unwrap();
            assert!(expanded <= target);
            assert_eq!(CompactTarget::from_target(expanded), compact);
        }
    }

    #[test]
    fn odd_spellings_are_refused() {
        assert_eq!(CompactTarget(0).expand(), None);
        assert_eq!(CompactTarget(0x2100_0001).expand(), None);
        assert_eq!(CompactTarget(0x0400_00ff).expand(), None);
        assert_eq!(CompactTarget(0x0112_3456).expand(), None);
        assert_eq!(CompactTarget(0x0112_0000).expand(), Some(U256::from(0x12)));
    }

    #[test]
    fn keys_change_on_schedule() {
        let first_change = KEY_INTERVAL + KEY_DELAY;
        assert_eq!(key_position(0), 0);
        assert_eq!(key_position(first_change - 1), 0);
        assert_eq!(key_position(first_change), KEY_INTERVAL);
        assert_eq!(key_position(first_change + KEY_INTERVAL - 1), KEY_INTERVAL);
        assert_eq!(key_position(first_change + KEY_INTERVAL), 2 * KEY_INTERVAL);
        // The block that sets a key is always at least the full delay old.
        for position in (KEY_DELAY..4 * KEY_INTERVAL).step_by(997) {
            assert!(position - key_position(position) >= KEY_DELAY);
        }
    }

    #[test]
    fn work_is_the_expected_number_of_hashes() {
        let work = |target| CompactTarget::from_target(target).work();
        // A target of 2^240 is met by one hash in 2^16, less a sliver.
        assert_eq!(work(U256::one() << 240), Some(U256::from((1 << 16) - 1)));
        assert_eq!(work(U256::one()), Some(U256::one() << 255));
        assert_eq!(CompactTarget(0x20ff_ffff).work(), Some(U256::one()));
        assert_eq!(CompactTarget(0).work(), None);
    }

    #[test]
    fn target_boundary_is_inclusive() {
        let target = CompactTarget(0x0301_0000);
        let hash = |n: u32| Hash256(U256::from(n).to_little_endian());
        assert!(target.is_met_by(&hash(0x01_0000)));
        assert!(!target.is_met_by(&hash(0x01_0001)));
    }
}
