//! How the secret is kept in the wallet's file.

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    KeyInit as _, XChaCha20Poly1305,
    aead::{Aead as _, Payload},
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::Error;

/// Names what is encrypted, so that nothing else can take its place.
const PURPOSE: &[u8] = b"0101/wallet/secret/v1";

/// How much work each guess of a password takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cost {
    pub memory_kib: u32,
    pub passes: u32,
}

impl Default for Cost {
    /// About a second on a home computer, and memory that is expensive for
    /// anyone who wants to try many passwords at once.
    fn default() -> Self {
        Self { memory_kib: 256 * 1_024, passes: 3 }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Secret {
    /// Without a password.
    Open(Zeroizing<String>),
    Locked {
        cost: Cost,
        salt: String,
        nonce: String,
        data: String,
    },
}

impl Secret {
    /// An empty password means none.
    pub fn new(secret: &[u8; 32], password: &str, cost: Cost) -> Result<Self, Error> {
        if password.is_empty() {
            return Ok(Self::Open(Zeroizing::new(hex::encode(secret))));
        }
        let (mut salt, mut nonce) = ([0; 16], [0; 24]);
        getrandom::fill(&mut salt).map_err(|_| Error::Randomness)?;
        getrandom::fill(&mut nonce).map_err(|_| Error::Randomness)?;
        let message = Payload { msg: secret, aad: PURPOSE };
        let data = cipher(password, &salt, cost)?.encrypt(&nonce.into(), message);
        Ok(Self::Locked {
            cost,
            salt: hex::encode(salt),
            nonce: hex::encode(nonce),
            data: hex::encode(data.map_err(|_| Error::Damaged)?),
        })
    }

    pub fn is_locked(&self) -> bool {
        matches!(self, Self::Locked { .. })
    }

    pub fn open(&self, password: &str) -> Result<Zeroizing<[u8; 32]>, Error> {
        let bytes = match self {
            Self::Open(text) => Zeroizing::new(hex::decode(&**text).map_err(|_| Error::Damaged)?),
            Self::Locked { cost, salt, nonce, data } => {
                let read = |text: &str| hex::decode(text).map_err(|_| Error::Damaged);
                let nonce: [u8; 24] = read(nonce)?.try_into().map_err(|_| Error::Damaged)?;
                let message = Payload { msg: &read(data)?, aad: PURPOSE };
                let secret = cipher(password, &read(salt)?, *cost)?.decrypt(&nonce.into(), message);
                Zeroizing::new(secret.map_err(|_| Error::WrongPassword)?)
            }
        };
        let secret: &[u8; 32] = bytes[..].try_into().map_err(|_| Error::Damaged)?;
        Ok(Zeroizing::new(*secret))
    }
}

fn cipher(password: &str, salt: &[u8], cost: Cost) -> Result<XChaCha20Poly1305, Error> {
    let params =
        Params::new(cost.memory_kib, cost.passes, 1, Some(32)).map_err(|_| Error::Damaged)?;
    let mut key = Zeroizing::new([0; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut *key)
        .map_err(|_| Error::Damaged)?;
    Ok(XChaCha20Poly1305::new((&*key).into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUICK: Cost = Cost { memory_kib: 64, passes: 1 };

    #[test]
    fn only_the_password_opens_it() {
        let secret = Secret::new(&[7; 32], "correct horse", QUICK).unwrap();
        assert!(secret.is_locked());
        assert_eq!(*secret.open("correct horse").unwrap(), [7; 32]);
        for wrong in ["", "correct horse ", "Correct horse"] {
            assert!(matches!(secret.open(wrong), Err(Error::WrongPassword)));
        }
        let text = serde_json::to_string(&secret).unwrap();
        assert!(!text.contains(&hex::encode([7; 32])));
        let again: Secret = serde_json::from_str(&text).unwrap();
        assert_eq!(*again.open("correct horse").unwrap(), [7; 32]);
        // The same password never gives the same file.
        let other = Secret::new(&[7; 32], "correct horse", QUICK).unwrap();
        assert_ne!(serde_json::to_string(&other).unwrap(), text);
    }

    #[test]
    fn a_password_is_optional() {
        let secret = Secret::new(&[7; 32], "", QUICK).unwrap();
        assert!(!secret.is_locked());
        assert_eq!(*secret.open("").unwrap(), [7; 32]);
    }

    #[test]
    fn a_damaged_file_is_no_crash() {
        let Secret::Locked { cost, salt, nonce, data } = Secret::new(&[7; 32], "a", QUICK).unwrap()
        else {
            panic!()
        };
        let try_open = |cost, salt: &str, nonce: &str, data: &str| {
            let [salt, nonce, data] = [salt, nonce, data].map(str::to_owned);
            Secret::Locked { cost, salt, nonce, data }.open("a").err()
        };
        assert!(try_open(cost, &salt, &nonce, &data).is_none());
        let none = Cost { memory_kib: 0, passes: 0 };
        assert!(matches!(try_open(none, &salt, &nonce, &data), Some(Error::Damaged)));
        assert!(matches!(try_open(cost, "", &nonce, &data), Some(Error::Damaged)));
        assert!(matches!(try_open(cost, &salt, "00", &data), Some(Error::Damaged)));
        assert!(matches!(try_open(cost, &salt, &nonce, ""), Some(Error::WrongPassword)));
    }
}
