//! Coin amounts, counted in the smallest unit.

use std::fmt;

/// Smallest units in one coin (8 decimal places).
pub const COIN: u64 = 100_000_000;

/// The hard cap: 21 billion coins.
pub const MAX_SUPPLY: Amount = Amount(21_000_000_000 * COIN);

/// An amount in smallest units. Arithmetic is always checked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Amount(u64);

impl Amount {
    pub const ZERO: Self = Self(0);

    /// Returns `None` above the supply cap.
    pub const fn from_units(units: u64) -> Option<Self> {
        if units <= MAX_SUPPLY.0 { Some(Self(units)) } else { None }
    }

    pub const fn units(self) -> u64 {
        self.0
    }

    /// Returns `None` if the sum exceeds the supply cap.
    pub fn checked_add(self, other: Self) -> Option<Self> {
        self.0.checked_add(other.0).and_then(Self::from_units)
    }

    pub fn checked_sub(self, other: Self) -> Option<Self> {
        self.0.checked_sub(other.0).map(Self)
    }

    /// Returns `None` if the total exceeds the supply cap.
    pub fn checked_sum(amounts: impl IntoIterator<Item = Self>) -> Option<Self> {
        amounts.into_iter().try_fold(Self::ZERO, Self::checked_add)
    }
}

impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:08}", self.0 / COIN, self.0 % COIN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_is_enforced() {
        assert!(Amount::from_units(MAX_SUPPLY.units()).is_some());
        assert!(Amount::from_units(MAX_SUPPLY.units() + 1).is_none());
        let one = Amount::from_units(1).unwrap();
        assert_eq!(MAX_SUPPLY.checked_add(one), None);
        assert_eq!(Amount::ZERO.checked_sub(one), None);
        assert_eq!(Amount::checked_sum([MAX_SUPPLY, one]), None);
    }

    #[test]
    fn displays_as_coins() {
        assert_eq!(Amount::from_units(150_000_001).unwrap().to_string(), "1.50000001");
    }
}
