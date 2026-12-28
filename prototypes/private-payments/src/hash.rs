//! The hash function used inside proofs: Poseidon2 over the KoalaBear field.

use p3_field::{PrimeCharacteristicRing, PrimeField32};
use p3_koala_bear::{KoalaBear, default_koalabear_poseidon2_16};
use p3_symmetric::Permutation;
use rand::RngExt;

pub type F = KoalaBear;

/// Eight field elements, about 248 bits.
pub type Digest = [F; 8];

/// What the right half of a hash input starts with (see `circuit`).
pub const TAG_OWNER: u32 = 1;
pub const TAG_NOTE: u32 = 2;
pub const TAG_NULLIFIER: u32 = 3;

/// Hashes two halves into one.
///
/// The input is added to the output. Without that, anyone could run the
/// permutation backwards and find two inputs with the same hash.
pub fn compress(left: &Digest, right: &Digest) -> Digest {
    let mut state = [F::ZERO; 16];
    state[..8].copy_from_slice(left);
    state[8..].copy_from_slice(right);
    let output = default_koalabear_poseidon2_16().permute(state);
    std::array::from_fn(|i| output[i] + state[i])
}

pub fn random_digest() -> Digest {
    let mut rng = rand::rng();
    std::array::from_fn(|_| rng.random())
}

pub fn to_bytes(digest: &Digest) -> [u8; 32] {
    let mut bytes = [0; 32];
    for (chunk, x) in bytes.chunks_exact_mut(4).zip(digest) {
        chunk.copy_from_slice(&x.as_canonical_u32().to_le_bytes());
    }
    bytes
}

/// Refuses numbers that are not below the field's modulus. Otherwise the same
/// spent note could be written in two ways and be spent twice.
pub fn from_bytes(bytes: &[u8; 32]) -> Option<Digest> {
    let mut digest = [F::ZERO; 8];
    for (chunk, x) in bytes.chunks_exact(4).zip(&mut digest) {
        let number = u32::from_le_bytes(chunk.try_into().expect("four bytes"));
        if number >= F::ORDER_U32 {
            return None;
        }
        *x = F::from_u32(number);
    }
    Some(digest)
}
