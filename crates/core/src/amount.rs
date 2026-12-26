//! Coin amounts, counted in the smallest unit.

use std::{fmt, str::FromStr};

use thiserror::Error;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("not a valid amount. Write it like 12.5, with at most 8 digits after the point")]
pub struct AmountError;

impl FromStr for Amount {
    type Err = AmountError;

    /// Reads an amount in coins. Refuses anything unusual, such as "1,000",
    /// which means one coin to some and a thousand to others.
    fn from_str(text: &str) -> Result<Self, AmountError> {
        let (coins, rest) = text.split_once('.').unwrap_or((text, "0"));
        let is_number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        if !is_number(coins) || !is_number(rest) || rest.len() > 8 {
            return Err(AmountError);
        }
        let coins: u64 = coins.parse().map_err(|_| AmountError)?;
        let rest: u64 = format!("{rest:0<8}").parse().map_err(|_| AmountError)?;
        let units = coins.checked_mul(COIN).and_then(|units| units.checked_add(rest));
        units.and_then(Self::from_units).ok_or(AmountError)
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
    fn reads_only_clear_amounts() {
        let read = |text: &str| text.parse::<Amount>().ok().map(Amount::units);
        assert_eq!(read("12.5"), Some(1_250_000_000));
        assert_eq!(read("7"), Some(700_000_000));
        assert_eq!(read("0.00000001"), Some(1));
        assert_eq!(read("21000000000"), Some(MAX_SUPPLY.units()));
        assert_eq!(read(&MAX_SUPPLY.to_string()), Some(MAX_SUPPLY.units()));
        for text in [
            "",
            ".",
            "1.",
            ".5",
            "1,5",
            "1,000",
            "-1",
            "+1",
            " 1",
            "1e3",
            "0x1",
            "1.2.3",
            "1.+5",
            "0.000000001",
            "21000000000.00000001",
            "99999999999999999999",
            "184467440738",
            "١",
        ] {
            assert_eq!(read(text), None, "{text}");
        }
    }

    #[test]
    fn displays_as_coins() {
        assert_eq!(Amount::from_units(150_000_001).unwrap().to_string(), "1.50000001");
    }
}
