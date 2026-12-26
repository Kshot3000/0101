//! The backup phrase: 24 words that stand for the secret of a wallet.
//!
//! This is the common format of BIP 39, with its English words. Any mistake in
//! a word is almost certainly noticed. The words stand for the secret itself,
//! so a phrase from a wallet for other coins leads to other keys here.

use sha2::{Digest, Sha256};
use thiserror::Error;
use zeroize::Zeroizing;

pub const WORDS: usize = 24;

/// <https://github.com/bitcoin/bips/blob/master/bip-0039/english.txt>, by Marek
/// Palatinus, Pavol Rusnak, Aaron Voisine and Sean Bowe, under the MIT license.
static LIST: &str = include_str!("words.txt");

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PhraseError {
    #[error("a backup phrase has {WORDS} words, not {0}")]
    WordCount(usize),
    /// Counted from 1.
    #[error("word {0} is not one of the words used in backup phrases")]
    UnknownWord(usize),
    #[error("one of the words is wrong, or they are in the wrong order")]
    Checksum,
}

pub fn to_phrase(secret: &[u8; 32]) -> Zeroizing<String> {
    let bytes = with_checksum(secret);
    let mut phrase = Zeroizing::new(String::with_capacity(WORDS * 9));
    for word in 0..WORDS {
        let index = (word * 11..(word + 1) * 11)
            .fold(0, |index, bit| index << 1 | usize::from(bytes[bit / 8] >> (7 - bit % 8) & 1));
        if word > 0 {
            phrase.push(' ');
        }
        phrase.push_str(LIST.lines().nth(index).expect("the list has 2,048 words"));
    }
    phrase
}

/// Takes any spacing, line breaks and capital letters.
pub fn from_phrase(phrase: &str) -> Result<Zeroizing<[u8; 32]>, PhraseError> {
    let count = phrase.split_whitespace().count();
    if count != WORDS {
        return Err(PhraseError::WordCount(count));
    }
    let mut bytes = Zeroizing::new([0; 33]);
    for (number, word) in phrase.split_whitespace().enumerate() {
        let index = LIST.lines().position(|known| known.eq_ignore_ascii_case(word));
        let index = index.ok_or(PhraseError::UnknownWord(number + 1))?;
        for bit in 0..11 {
            let place = number * 11 + bit;
            bytes[place / 8] |= ((index >> (10 - bit) & 1) as u8) << (7 - place % 8);
        }
    }
    let secret = Zeroizing::new(*bytes.first_chunk::<32>().expect("33 bytes"));
    if *with_checksum(&secret) != *bytes {
        return Err(PhraseError::Checksum);
    }
    Ok(secret)
}

fn with_checksum(secret: &[u8; 32]) -> Zeroizing<[u8; 33]> {
    let mut bytes = Zeroizing::new([0; 33]);
    bytes[..32].copy_from_slice(secret);
    bytes[32] = Sha256::digest(secret)[0];
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_are_the_usual_ones() {
        assert_eq!(LIST.lines().count(), 2_048);
        assert!(LIST.lines().is_sorted());
        let hash = "2f5eed53a4727b4bf8880d8f3f199efc90e58503646d9ff8eff3a2ed3b24dbda";
        // Git may give the file other line endings on Windows.
        let list: String = LIST.lines().map(|word| format!("{word}\n")).collect();
        assert_eq!(hex::encode(Sha256::digest(list)), hash);
    }

    /// From <https://github.com/trezor/python-mnemonic/blob/master/vectors.json>.
    #[test]
    fn matches_published_examples() {
        let examples = [
            (
                "0000000000000000000000000000000000000000000000000000000000000000",
                "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art",
            ),
            (
                "7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f",
                "legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth title",
            ),
            (
                "8080808080808080808080808080808080808080808080808080808080808080",
                "letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic avoid letter advice cage absurd amount doctor acoustic bless",
            ),
            (
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                "zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo vote",
            ),
            (
                "68a79eaca2324873eacc50cb9c6eca8cc68ea5d936f98787c60c7ebc74e6ce7c",
                "hamster diagram private dutch cause delay private meat slide toddler razor book happy fancy gospel tennis maple dilemma loan word shrug inflict delay length",
            ),
            (
                "9f6a2878b2520799a44ef18bc7df394e7061a224d2c33cd015b157d746869863",
                "panda eyebrow bullet gorilla call smoke muffin taste mesh discover soft ostrich alcohol speed nation flash devote level hobby quick inner drive ghost inside",
            ),
            (
                "066dca1a2bb7e8a1db2832148ce9933eea0f3ac9548d793112d9a95c9407efad",
                "all hour make first leader extend hole alien behind guard gospel lava path output census museum junior mass reopen famous sing advance salt reform",
            ),
            (
                "f585c11aec520db57dd353c69554b21a89b20fb0650966fa0a9d6f74fd989d8f",
                "void come effort suffer camp survey warrior heavy shoot primary clutch crush open amazing screen patrol group space point ten exist slush involve unfold",
            ),
        ];
        for (secret, phrase) in examples {
            let secret: [u8; 32] = hex::decode(secret).unwrap().try_into().unwrap();
            assert_eq!(*to_phrase(&secret), phrase);
            assert_eq!(*from_phrase(phrase).unwrap(), secret);
            let messy = format!("  {}\n", phrase.to_uppercase().replace(' ', " \n "));
            assert_eq!(*from_phrase(&messy).unwrap(), secret);
        }
    }

    #[test]
    fn mistakes_are_noticed() {
        let phrase = to_phrase(&[7; 32]);
        let words: Vec<_> = phrase.split(' ').collect();
        assert_eq!(from_phrase(&words[1..].join(" ")), Err(PhraseError::WordCount(23)));
        let mut typo = words.clone();
        typo[4] = "bitcoin";
        assert_eq!(from_phrase(&typo.join(" ")), Err(PhraseError::UnknownWord(5)));
        // One wrong word in 256 goes unnoticed.
        let missed = LIST.lines().filter(|word| {
            let mut wrong = words.clone();
            wrong[3] = word;
            *word != words[3] && from_phrase(&wrong.join(" ")).is_ok()
        });
        assert!(missed.count() < 20);
    }
}
