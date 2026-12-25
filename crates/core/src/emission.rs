//! The supply schedule: 84 coins per block, halving every 125 million blocks.

use crate::amount::{Amount, COIN};

pub const INITIAL_REWARD: u64 = 84 * COIN;
pub const HALVING_INTERVAL: u64 = 125_000_000;

/// The new coins created by the rewarded block with this index, counting from
/// zero across the whole chain.
///
/// The index is always computed by the node from chain history. It is never
/// read from the block itself.
pub fn block_reward(index: u64) -> Amount {
    let halvings = index / HALVING_INTERVAL;
    let units = if halvings < 64 { INITIAL_REWARD >> halvings } else { 0 };
    Amount::from_units(units).expect("one reward is far below the cap")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amount::MAX_SUPPLY;

    #[test]
    fn halves_on_the_boundary() {
        assert_eq!(block_reward(0).units(), 84 * COIN);
        assert_eq!(block_reward(HALVING_INTERVAL - 1).units(), 84 * COIN);
        assert_eq!(block_reward(HALVING_INTERVAL).units(), 42 * COIN);
        assert_eq!(block_reward(u64::MAX).units(), 0);
    }

    #[test]
    fn total_supply_is_exact_and_below_the_cap() {
        let mut total = 0u64;
        for era in 0..=64 {
            total += block_reward(era * HALVING_INTERVAL).units() * HALVING_INTERVAL;
        }
        // 20,999,999,981.25 coins, the figure in the design.
        assert_eq!(total, 2_099_999_998_125_000_000);
        assert!(total < MAX_SUPPLY.units());
    }
}
