//! Notes: sealed amounts of coins, and the keys that own them.

use chacha20poly1305::{ChaCha20Poly1305, KeyInit as _, Nonce, aead::Aead};
use ml_kem::{
    Decapsulate, Encapsulate, Generate,
    ml_kem_1024::{Ciphertext, DecapsulationKey, EncapsulationKey},
};
use p3_field::PrimeCharacteristicRing;
use sha3::{Digest as _, Sha3_256};

use crate::hash::{
    Digest, F, TAG_NOTE, TAG_NULLIFIER, TAG_OWNER, compress, from_bytes, random_digest, to_bytes,
};

/// The amount as four numbers of 16 bits, lowest first.
pub fn limbs(value: u64) -> [F; 4] {
    std::array::from_fn(|i| F::from_u16((value >> (16 * i)) as u16))
}

pub fn owner_input() -> Digest {
    let mut right = [F::ZERO; 8];
    right[0] = F::from_u32(TAG_OWNER);
    right
}

pub fn note_input(value: u64) -> Digest {
    let mut right = [F::ZERO; 8];
    right[..4].copy_from_slice(&limbs(value));
    right[4] = F::from_u32(TAG_NOTE);
    right
}

pub fn nullifier_input(position: u32) -> Digest {
    let mut right = [F::ZERO; 8];
    right[0] = F::from_u16(position as u16);
    right[1] = F::from_u16((position >> 16) as u16);
    right[2] = F::from_u32(TAG_NULLIFIER);
    right
}

/// Some coins, who owns them, and a random number that hides both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Note {
    pub owner: Digest,
    pub value: u64,
    pub random: Digest,
}

impl Note {
    pub fn new(owner: Digest, value: u64) -> Self {
        Self { owner, value, random: random_digest() }
    }

    /// What everyone sees of the note.
    pub fn commitment(&self) -> Digest {
        compress(&compress(&self.owner, &note_input(self.value)), &self.random)
    }
}

/// Spends notes.
#[derive(Clone)]
pub struct SpendKey(pub Digest);

impl SpendKey {
    pub fn random() -> Self {
        Self(random_digest())
    }

    pub fn owner(&self) -> Digest {
        compress(&self.0, &owner_input())
    }

    /// Published when the note is spent, so that it can be spent only once. Only
    /// the owner can compute it, so nobody else sees which note it was. The
    /// position makes it different even for two copies of the same note.
    pub fn nullifier(&self, commitment: &Digest, position: u32) -> Digest {
        compress(&compress(&self.0, commitment), &nullifier_input(position))
    }
}

/// Where to send private payments.
#[derive(Clone)]
pub struct PrivateAddress {
    pub owner: Digest,
    pub seal: EncapsulationKey,
}

/// Opens the notes sent to an address, but cannot spend them.
pub struct ViewKey {
    owner: Digest,
    open: DecapsulationKey,
}

pub struct Wallet {
    pub spend: SpendKey,
    pub view: ViewKey,
}

impl Wallet {
    pub fn random() -> Self {
        let spend = SpendKey::random();
        let view = ViewKey { owner: spend.owner(), open: DecapsulationKey::generate() };
        Self { spend, view }
    }

    pub fn address(&self) -> PrivateAddress {
        let seal = self.view.open.encapsulation_key().clone();
        PrivateAddress { owner: self.spend.owner(), seal }
    }
}

const CIPHERTEXT: usize = 1568;
/// Amount, random number and a tag of 16 bytes that shows changes.
const CONTENTS: usize = 8 + 32 + 16;
pub const SEALED_NOTE: usize = CIPHERTEXT + CONTENTS;

/// A note that only its receiver can read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealedNote(pub Vec<u8>);

fn cipher(secret: &[u8], ciphertext: &[u8], commitment: &Digest) -> ChaCha20Poly1305 {
    let mut hash = Sha3_256::new();
    hash.update(b"0101 private payment prototype: sealed note");
    hash.update(secret);
    hash.update(ciphertext);
    hash.update(to_bytes(commitment));
    ChaCha20Poly1305::new(&hash.finalize().as_slice().try_into().expect("32 bytes"))
}

impl SealedNote {
    pub fn seal(note: &Note, to: &PrivateAddress) -> Self {
        let (ciphertext, secret) = to.seal.encapsulate();
        let mut contents = note.value.to_le_bytes().to_vec();
        contents.extend(to_bytes(&note.random));
        // Every key encrypts one message, so the nonce can stay the same.
        let sealed = cipher(&secret, &ciphertext, &note.commitment())
            .encrypt(&Nonce::default(), contents.as_slice())
            .expect("a short message");
        Self([ciphertext.as_slice(), &sealed].concat())
    }
}

impl ViewKey {
    /// The note, if it is for this address and matches its commitment.
    pub fn open(&self, sealed: &SealedNote, commitment: &Digest) -> Option<Note> {
        if sealed.0.len() != SEALED_NOTE {
            return None;
        }
        let (ciphertext, contents) = sealed.0.split_at(CIPHERTEXT);
        let secret = self.open.decapsulate(&Ciphertext::try_from(ciphertext).ok()?);
        let contents =
            cipher(&secret, ciphertext, commitment).decrypt(&Nonce::default(), contents).ok()?;
        let value = u64::from_le_bytes(contents[..8].try_into().ok()?);
        let random = from_bytes(contents[8..].try_into().ok()?)?;
        let note = Note { owner: self.owner, value, random };
        (note.commitment() == *commitment).then_some(note)
    }
}
