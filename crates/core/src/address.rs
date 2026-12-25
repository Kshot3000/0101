//! Addresses: a versioned commitment to a one-time, a primary and a backup key.

use bech32::{Bech32m, Hrp, primitives::decode::CheckedHrpstring};
use thiserror::Error;

use crate::{
    encoding::{Decode, DecodeError, Encode, Reader},
    hash::{Domain, Hash256, hash256},
    network::Network,
};

/// Version 1: LM-OTS one-time key, ML-DSA-87 primary key, SLH-DSA-SHAKE-256s
/// backup key.
pub const ADDRESS_VERSION: u8 = 1;

/// Where coins are sent. It reveals none of the keys until coins are spent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Address {
    commitment: Hash256,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum AddressError {
    #[error("not a valid address, check for typing mistakes")]
    Malformed,
    #[error("this address belongs to a different network")]
    WrongNetwork,
    #[error("this address type is not supported")]
    UnknownVersion,
}

impl Address {
    pub fn from_key_hashes(one_time: &Hash256, primary: &Hash256, backup: &Hash256) -> Self {
        let parts: [&[u8]; 4] = [&[ADDRESS_VERSION], &one_time.0, &primary.0, &backup.0];
        Self { commitment: hash256(Domain::Address, &parts) }
    }

    pub fn to_text(&self, network: Network) -> String {
        let prefix = Hrp::parse_unchecked(network.address_prefix());
        bech32::encode::<Bech32m>(prefix, &self.to_bytes()).expect("addresses are short")
    }

    pub fn from_text(text: &str, network: Network) -> Result<Self, AddressError> {
        let parsed = CheckedHrpstring::new::<Bech32m>(text).map_err(|_| AddressError::Malformed)?;
        if parsed.hrp().to_lowercase() != network.address_prefix() {
            return Err(AddressError::WrongNetwork);
        }
        let bytes: Vec<u8> = parsed.byte_iter().collect();
        if bytes.first().is_some_and(|v| *v != ADDRESS_VERSION) {
            return Err(AddressError::UnknownVersion);
        }
        let address = Self::from_bytes(&bytes).map_err(|_| AddressError::Malformed)?;
        // Rejects spellings that decode to the same bytes, such as spare bits.
        if address.to_text(network) != text.to_lowercase() {
            return Err(AddressError::Malformed);
        }
        Ok(address)
    }
}

impl Encode for Address {
    fn encode(&self, out: &mut Vec<u8>) {
        ADDRESS_VERSION.encode(out);
        self.commitment.encode(out);
    }
}

impl Decode for Address {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        if u8::decode(input)? != ADDRESS_VERSION {
            return Err(DecodeError::Invalid("address version"));
        }
        Ok(Self { commitment: Hash256::decode(input)? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Address {
        from_bytes([1, 2, 3])
    }

    fn from_bytes(keys: [u8; 3]) -> Address {
        let [one_time, primary, backup] = keys.map(|byte| Hash256([byte; 32]));
        Address::from_key_hashes(&one_time, &primary, &backup)
    }

    #[test]
    fn text_round_trips() {
        let text = sample().to_text(Network::Main);
        assert!(text.starts_with("zo1"));
        assert_eq!(Address::from_text(&text, Network::Main), Ok(sample()));
        assert_eq!(Address::from_text(&text.to_uppercase(), Network::Main), Ok(sample()));
    }

    #[test]
    fn any_single_typo_is_caught() {
        let text = sample().to_text(Network::Main);
        for i in 0..text.len() {
            for replacement in ["q", "p", "7"] {
                let mut typo = text.clone();
                typo.replace_range(i..=i, replacement);
                if typo != text {
                    assert!(Address::from_text(&typo, Network::Main).is_err(), "{typo}");
                }
            }
        }
    }

    #[test]
    fn other_networks_are_refused() {
        let text = sample().to_text(Network::Test);
        assert_eq!(Address::from_text(&text, Network::Main), Err(AddressError::WrongNetwork));
    }

    #[test]
    fn swapping_the_keys_changes_the_address() {
        assert_ne!(sample(), from_bytes([2, 1, 3]));
        assert_ne!(sample(), from_bytes([1, 3, 2]));
    }
}
