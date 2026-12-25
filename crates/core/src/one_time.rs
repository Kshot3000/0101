//! One-time signatures: small, fast, and based only on hash functions.
//!
//! This is LM-OTS with SHAKE256, 32-byte hashes and 4-bit digits
//! (LMOTS_SHAKE_N32_W4 in NIST SP 800-208), always with leaf number 0. A
//! signature reveals part of the secret key. One signature is safe, but two
//! different messages signed with the same key can let anyone forge a third.

use sha3::{
    Shake256,
    digest::{ExtendableOutput, Update, XofReader},
};
use zeroize::Zeroizing;

pub const ONE_TIME_ID_LEN: usize = 16;
pub const ONE_TIME_SIGNATURE_LEN: usize = HASH_LEN * (1 + CHAINS);

const HASH_LEN: usize = 32;
/// 64 digits of the message hash and 3 of the checksum.
const CHAINS: usize = 67;
/// The largest digit, and so the length of each hash chain.
const LAST: u8 = 15;

/// The leaf number within a tree of keys. There is no tree here.
const LEAF: [u8; 4] = [0; 4];
const PUBLIC_KEY_TAG: u16 = 0x8080;
const MESSAGE_TAG: u16 = 0x8181;

type Hash = [u8; HASH_LEN];
type KeyId = [u8; ONE_TIME_ID_LEN];

/// A secret one-time key. Only this crate can sign with it, so that every
/// signature goes through a [`crate::transaction::OneTimeLog`].
pub(crate) struct OneTimeKey {
    id: KeyId,
    seed: Zeroizing<Hash>,
}

impl OneTimeKey {
    /// `id` is public and must be different for every key.
    pub(crate) fn new(id: KeyId, seed: Zeroizing<Hash>) -> Self {
        Self { id, seed }
    }

    pub(crate) fn id(&self) -> &KeyId {
        &self.id
    }

    pub(crate) fn public(&self) -> Hash {
        public_key(&self.id, |i| advance(&self.id, i, 0, LAST, *self.secret(i)))
    }

    /// The same message always gives the same signature, so signing it again
    /// reveals nothing more.
    pub(crate) fn sign(&self, message: &[u8]) -> [u8; ONE_TIME_SIGNATURE_LEN] {
        let salt = shake(&[b"0101/one-time/salt", &*self.seed, message]);
        let mut signature = [0; ONE_TIME_SIGNATURE_LEN];
        let (first, chains) = signature.split_at_mut(HASH_LEN);
        first.copy_from_slice(&salt);
        let digits = digits(&self.id, &salt, message);
        for (i, (out, digit)) in chains.as_chunks_mut().0.iter_mut().zip(digits).enumerate() {
            *out = advance(&self.id, i, 0, digit, *self.secret(i));
        }
        signature
    }

    /// The start of one chain, derived as in SP 800-208, appendix A.
    fn secret(&self, chain: usize) -> Zeroizing<Hash> {
        let place = (chain as u16).to_be_bytes();
        Zeroizing::new(shake(&[&self.id, &LEAF, &place, &[0xff], &*self.seed]))
    }
}

/// The public key under which this signature is valid. The signature is good
/// if, and only if, that is the key of the claimed owner.
pub fn recover_public_key(
    id: &[u8; ONE_TIME_ID_LEN],
    message: &[u8],
    signature: &[u8; ONE_TIME_SIGNATURE_LEN],
) -> [u8; 32] {
    let part = |i: usize| -> Hash {
        signature[i * HASH_LEN..][..HASH_LEN].try_into().expect("the length is fixed")
    };
    let digits = digits(id, &part(0), message);
    public_key(id, |i| advance(id, i, digits[i], LAST, part(i + 1)))
}

fn public_key(id: &KeyId, chain_end: impl Fn(usize) -> Hash) -> Hash {
    let ends: Vec<Hash> = (0..CHAINS).map(chain_end).collect();
    shake(&[id, &LEAF, &PUBLIC_KEY_TAG.to_be_bytes(), ends.as_flattened()])
}

/// Moves a value along its hash chain from one step to a later one.
fn advance(id: &KeyId, chain: usize, from: u8, to: u8, start: Hash) -> Hash {
    let place = (chain as u16).to_be_bytes();
    (from..to).fold(start, |value, step| shake(&[id, &LEAF, &place, &[step], &value]))
}

/// The message hash in 4-bit digits, then a checksum. Raising any digit of the
/// message lowers the checksum, so a signature cannot be moved to another
/// message by only hashing forward.
fn digits(id: &KeyId, salt: &Hash, message: &[u8]) -> [u8; CHAINS] {
    let hash = shake(&[id, &LEAF, &MESSAGE_TAG.to_be_bytes(), salt, message]);
    let mut digits = [0; CHAINS];
    for (pair, byte) in digits.as_chunks_mut().0.iter_mut().zip(hash) {
        *pair = [byte >> 4, byte & 0xf];
    }
    let checksum: u16 = digits[..2 * HASH_LEN].iter().map(|digit| u16::from(LAST - digit)).sum();
    for (i, digit) in digits[2 * HASH_LEN..].iter_mut().enumerate() {
        *digit = (checksum >> (8 - 4 * i) & 0xf) as u8;
    }
    digits
}

fn shake(parts: &[&[u8]]) -> Hash {
    let mut xof = Shake256::default();
    parts.iter().for_each(|part| xof.update(part));
    let mut out = [0; HASH_LEN];
    xof.finalize_xof().read(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: u8, seed: u8) -> OneTimeKey {
        OneTimeKey::new([id; ONE_TIME_ID_LEN], Zeroizing::new([seed; 32]))
    }

    #[test]
    fn a_signature_fits_only_its_message_and_key() {
        let key = key(1, 2);
        let signature = key.sign(b"pay");
        assert_eq!(recover_public_key(key.id(), b"pay", &signature), key.public());
        assert_ne!(recover_public_key(key.id(), b"pay more", &signature), key.public());
        assert_ne!(recover_public_key(&[3; 16], b"pay", &signature), key.public());
        for i in (0..ONE_TIME_SIGNATURE_LEN).step_by(HASH_LEN) {
            let mut changed = signature;
            changed[i] ^= 1;
            assert_ne!(recover_public_key(key.id(), b"pay", &changed), key.public());
        }
    }

    #[test]
    fn signing_twice_reveals_nothing_new() {
        assert_eq!(key(1, 2).sign(b"pay"), key(1, 2).sign(b"pay"));
    }

    #[test]
    fn keys_differ_by_id_and_seed() {
        assert_ne!(key(1, 2).public(), key(2, 2).public());
        assert_ne!(key(1, 2).public(), key(1, 3).public());
    }

    /// Whatever the message, some digit must go down compared to another one.
    #[test]
    fn no_message_covers_another() {
        let all: Vec<_> =
            (0..300u32).map(|n| digits(&[0; 16], &[0; 32], &n.to_le_bytes())).collect();
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert!(a.iter().zip(b).any(|(a, b)| a < b));
                assert!(a.iter().zip(b).any(|(a, b)| a > b));
            }
        }
    }
}
