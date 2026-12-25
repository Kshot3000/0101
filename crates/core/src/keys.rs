//! The three post-quantum key pairs behind every address.
//!
//! * One-time: LM-OTS (SP 800-208, hash based), for the first payment.
//! * Primary: ML-DSA-87 (FIPS 204, lattice based), for any later payment.
//! * Backup: SLH-DSA-SHAKE-256s (FIPS 205, hash based), for emergencies.

use fips204::{
    ml_dsa_87,
    traits::{KeyGen as _, SerDes as _, Signer as _, Verifier as _},
};
use fips205::{
    slh_dsa_shake_256s as slh,
    traits::{KeyGen as _, SerDes as _, Signer as _, Verifier as _},
};
use sha3::{
    Shake256,
    digest::{ExtendableOutput, Update, XofReader},
};
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::{
    address::Address,
    hash::{Domain, Hash256, hash256},
    network::Network,
    one_time::{ONE_TIME_ID_LEN, ONE_TIME_SIGNATURE_LEN, OneTimeKey},
};

pub const PRIMARY_KEY_LEN: usize = ml_dsa_87::PK_LEN;
pub const PRIMARY_SIGNATURE_LEN: usize = ml_dsa_87::SIG_LEN;
pub const BACKUP_KEY_LEN: usize = slh::PK_LEN;
pub const BACKUP_SIGNATURE_LEN: usize = slh::SIG_LEN;

/// Names this use of the keys inside the NIST signature schemes.
const CONTEXT: &[u8] = b"0101/payment/v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("the system random number generator failed")]
pub struct RandomnessError;

/// The wallet secret from which every key is derived.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct Seed([u8; 32]);

impl Seed {
    pub fn generate() -> Result<Self, RandomnessError> {
        let mut seed = Self([0; 32]);
        getrandom::fill(&mut seed.0).map_err(|_| RandomnessError)?;
        Ok(seed)
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Derives the key pairs of the address with this index. Every network gets
    /// its own keys, so trying the test network with a real wallet can never
    /// use up, or use twice, a one-time key of the main network.
    pub fn derive(&self, network: Network, index: u64) -> KeySet {
        let one_time_seed = self.expand::<48>(b"0101/derive/one-time", network, index);
        let (id, secret) = one_time_seed.split_at(ONE_TIME_ID_LEN);
        let mut one_time_secret = Zeroizing::new([0; 32]);
        one_time_secret.copy_from_slice(secret);
        let one_time = OneTimeKey::new(id.try_into().expect("16 bytes"), one_time_secret);
        let primary_seed = self.expand::<32>(b"0101/derive/primary", network, index);
        let (primary_public, primary) = ml_dsa_87::KG::keygen_from_seed(&primary_seed);
        let backup_seed = self.expand::<96>(b"0101/derive/backup", network, index);
        let part = |i: usize| -> Zeroizing<[u8; 32]> {
            Zeroizing::new(backup_seed[i * 32..][..32].try_into().expect("32 bytes"))
        };
        let (backup_public, backup) =
            slh::KG::keygen_from_seed::<{ slh::N }>(&part(0), &part(1), &part(2));
        KeySet {
            one_time_hash: one_time_key_hash(&one_time.public()),
            one_time,
            primary,
            primary_public: Box::new(primary_public.into_bytes()),
            backup,
            backup_public: backup_public.into_bytes(),
        }
    }

    fn expand<const N: usize>(
        &self,
        label: &[u8],
        network: Network,
        index: u64,
    ) -> Zeroizing<[u8; N]> {
        let mut xof = Shake256::default();
        xof.update(&[label.len() as u8]);
        xof.update(label);
        xof.update(&self.0);
        xof.update(&[network.id()]);
        xof.update(&index.to_le_bytes());
        let mut out = Zeroizing::new([0; N]);
        xof.finalize_xof().read(&mut *out);
        out
    }
}

/// The key pairs of one address.
pub struct KeySet {
    one_time: OneTimeKey,
    one_time_hash: Hash256,
    primary: ml_dsa_87::PrivateKey,
    primary_public: Box<[u8; PRIMARY_KEY_LEN]>,
    backup: slh::PrivateKey,
    backup_public: [u8; BACKUP_KEY_LEN],
}

impl KeySet {
    pub fn address(&self) -> Address {
        Address::from_key_hashes(&self.one_time_hash, &self.primary_hash(), &self.backup_hash())
    }

    pub fn primary_public(&self) -> &[u8; PRIMARY_KEY_LEN] {
        &self.primary_public
    }

    pub fn backup_public(&self) -> &[u8; BACKUP_KEY_LEN] {
        &self.backup_public
    }

    pub fn one_time_id(&self) -> &[u8; ONE_TIME_ID_LEN] {
        self.one_time.id()
    }

    pub fn one_time_hash(&self) -> Hash256 {
        self.one_time_hash
    }

    pub fn primary_hash(&self) -> Hash256 {
        primary_key_hash(&self.primary_public)
    }

    pub fn backup_hash(&self) -> Hash256 {
        backup_key_hash(&self.backup_public)
    }

    /// Must never sign two different messages. Payments get here only through
    /// [`crate::transaction::Transaction::sign_everyday`].
    pub(crate) fn sign_one_time(&self, message: &[u8]) -> [u8; ONE_TIME_SIGNATURE_LEN] {
        self.one_time.sign(message)
    }

    pub fn sign_primary(
        &self,
        message: &[u8],
    ) -> Result<[u8; PRIMARY_SIGNATURE_LEN], RandomnessError> {
        self.primary.try_sign(message, CONTEXT).map_err(|_| RandomnessError)
    }

    /// Slow by design of the scheme: expect a noticeable wait.
    pub fn sign_backup(
        &self,
        message: &[u8],
    ) -> Result<[u8; BACKUP_SIGNATURE_LEN], RandomnessError> {
        self.backup.try_sign(message, CONTEXT, true).map_err(|_| RandomnessError)
    }
}

pub fn one_time_key_hash(key: &[u8; 32]) -> Hash256 {
    hash256(Domain::OneTimeKey, &[key])
}

pub fn primary_key_hash(key: &[u8; PRIMARY_KEY_LEN]) -> Hash256 {
    hash256(Domain::PrimaryKey, &[key])
}

pub fn backup_key_hash(key: &[u8; BACKUP_KEY_LEN]) -> Hash256 {
    hash256(Domain::BackupKey, &[key])
}

pub fn verify_primary(
    key: &[u8; PRIMARY_KEY_LEN],
    message: &[u8],
    signature: &[u8; PRIMARY_SIGNATURE_LEN],
) -> bool {
    ml_dsa_87::PublicKey::try_from_bytes(*key)
        .is_ok_and(|key| key.verify(message, signature, CONTEXT))
}

pub fn verify_backup(
    key: &[u8; BACKUP_KEY_LEN],
    message: &[u8],
    signature: &[u8; BACKUP_SIGNATURE_LEN],
) -> bool {
    slh::PublicKey::try_from_bytes(*key).is_ok_and(|key| key.verify(message, signature, CONTEXT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derivation_is_repeatable_and_distinct() {
        let seed = Seed::from_bytes([7; 32]);
        assert_eq!(
            seed.derive(Network::Main, 0).address(),
            seed.derive(Network::Main, 0).address()
        );
        assert_ne!(
            seed.derive(Network::Main, 0).address(),
            seed.derive(Network::Main, 1).address()
        );
        assert_ne!(
            seed.derive(Network::Main, 0).address(),
            seed.derive(Network::Test, 0).address()
        );
        assert_ne!(
            seed.derive(Network::Main, 0).address(),
            Seed::from_bytes([8; 32]).derive(Network::Main, 0).address()
        );
    }

    #[test]
    fn signatures_verify_only_for_their_message_and_key() {
        let seed = Seed::from_bytes([7; 32]);
        let (keys, other) = (seed.derive(Network::Main, 0), seed.derive(Network::Main, 1));

        let signature = keys.sign_primary(b"pay").unwrap();
        assert!(verify_primary(keys.primary_public(), b"pay", &signature));
        assert!(!verify_primary(keys.primary_public(), b"pay more", &signature));
        assert!(!verify_primary(other.primary_public(), b"pay", &signature));

        let signature = keys.sign_backup(b"pay").unwrap();
        assert!(verify_backup(keys.backup_public(), b"pay", &signature));
        assert!(!verify_backup(keys.backup_public(), b"pay more", &signature));
        assert!(!verify_backup(other.backup_public(), b"pay", &signature));
    }
}
