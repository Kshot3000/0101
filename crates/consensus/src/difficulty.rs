//! Keeps mining at one block per second, whatever the total mining power.
//!
//! The target is recalculated for every block with an exponential schedule
//! (ASERT, in use on Bitcoin Cash since 2020). It compares how long mining has
//! taken since genesis with how long it should have taken. For every
//! [`HALF_LIFE_MS`] the chain is behind, mining becomes twice as easy, and the
//! reverse when it is ahead. Errors never build up, because each target is
//! worked out from the start instead of from the previous target.

use primitive_types::{U256, U512};
use zero1_core::pow::CompactTarget;

/// The time between blocks that the network aims for.
pub const BLOCK_INTERVAL_MS: u64 = 1_000;

/// 20 minutes. Shorter reacts faster when miners come and go, but makes the
/// difficulty noisier and lying about the time more rewarding.
pub const HALF_LIFE_MS: u64 = 20 * 60 * 1_000;

/// The fixed starting point of the schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Schedule {
    pub genesis_time_ms: u64,
    pub genesis_target: U256,
    /// Mining never gets easier than this.
    pub easiest_target: U256,
}

impl Schedule {
    /// The target for a new block.
    ///
    /// `parent_time_ms` is the timestamp of its selected parent, and `mined`
    /// the number of blocks between genesis and the new block.
    pub fn target(&self, parent_time_ms: u64, mined: u64) -> CompactTarget {
        let elapsed = i128::from(parent_time_ms) - i128::from(self.genesis_time_ms);
        let behind = elapsed - i128::from(mined) * i128::from(BLOCK_INTERVAL_MS);

        // How often the target doubles, with 16 binary places.
        let doublings = (behind << 16).div_euclid(i128::from(HALF_LIFE_MS));
        let (whole, fraction) = (doublings >> 16, (doublings & 0xffff) as u64);

        let scaled = self.genesis_target.full_mul(U256::from(power_of_two(fraction)));
        // Drops the 16 binary places and applies the whole doublings.
        let shift = whole - 16;
        let target = if shift < 0 {
            scaled >> usize::try_from(-shift).unwrap_or(usize::MAX).min(512)
        } else if i128::from(scaled.leading_zeros()) > shift {
            scaled << shift as usize
        } else {
            U512::MAX
        };

        let target = target.clamp(U512::one(), self.easiest_target.into());
        CompactTarget::from_target(target.try_into().expect("limited to a 256-bit value"))
    }
}

/// 2^(x / 65536) × 65536 for x below 65536, by a cubic approximation that is
/// accurate to about 0.013%. Whole numbers only, so every computer agrees.
fn power_of_two(x: u64) -> u64 {
    let x = u128::from(x);
    let sum = 195_766_423_245_049 * x + 971_821_376 * x * x + 5_127 * x * x * x + (1 << 47);
    65_536 + (sum >> 48) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 1_800_000_000_000;

    fn schedule() -> Schedule {
        Schedule {
            genesis_time_ms: START,
            genesis_target: U256::one() << 200,
            easiest_target: U256::one() << 240,
        }
    }

    /// The target after `mined` blocks, `late_ms` behind schedule.
    fn target(mined: u64, late_ms: i64) -> U256 {
        let time = (START + mined * BLOCK_INTERVAL_MS).checked_add_signed(late_ms).unwrap();
        schedule().target(time, mined).expand().unwrap()
    }

    #[test]
    fn on_schedule_nothing_changes() {
        for mined in [0, 1, 1_000, 1 << 40] {
            assert_eq!(target(mined, 0), U256::one() << 200);
        }
    }

    #[test]
    fn one_half_life_doubles_or_halves() {
        let half_life = HALF_LIFE_MS as i64;
        assert_eq!(target(1 << 30, half_life), U256::one() << 201);
        assert_eq!(target(1 << 30, -half_life), U256::one() << 199);
        assert_eq!(target(1 << 30, -5 * half_life), U256::one() << 195);
    }

    #[test]
    fn extremes_stay_in_range() {
        assert_eq!(target(1 << 40, i64::from(i32::MAX) * 100), U256::one() << 240);
        assert_eq!(target(1 << 40, -i64::from(i32::MAX) * 100), U256::one());
        assert_eq!(schedule().target(0, u64::MAX).expand(), Some(U256::one()));
        assert_eq!(schedule().target(u64::MAX, 0).expand(), Some(U256::one() << 240));
        let wide = Schedule { genesis_target: U256::MAX, easiest_target: U256::MAX, ..schedule() };
        assert_eq!(wide.target(u64::MAX, 0), CompactTarget::from_target(U256::MAX));
    }

    #[test]
    fn being_later_never_makes_mining_harder() {
        let mut previous = U256::zero();
        for late in (-4_000_000..4_000_000).step_by(1_009) {
            let current = target(1 << 30, late);
            assert!(current >= previous);
            previous = current;
        }
    }

    #[test]
    fn the_approximation_is_close() {
        for x in 0..65_536u64 {
            let exact = (x as f64 / 65_536.0).exp2() * 65_536.0;
            let error = (power_of_two(x) as f64 / exact - 1.0).abs();
            assert!(error < 0.000_14, "{x}: {error}");
        }
    }
}
