//! Checks the key exchange library against NIST's published test vectors
//! (https://github.com/usnistgov/ACVP-Server).

use ml_kem::{Decapsulate, KeyExport, TryKeyInit, array::Array, ml_kem_1024::*};
use serde_json::Value;

fn load(text: &str) -> Vec<Value> {
    serde_json::from_str(text).unwrap()
}

fn bytes(case: &Value, field: &str) -> Vec<u8> {
    hex::decode(case[field].as_str().unwrap()).unwrap()
}

#[test]
fn key_generation() {
    for case in load(include_str!("vectors/ml-kem-1024-keygen.json")) {
        let seed = [bytes(&case, "d"), bytes(&case, "z")].concat();
        let key = DecapsulationKey::from_seed(Array::try_from(&seed[..]).unwrap());
        assert_eq!(key.encapsulation_key().to_bytes().to_vec(), bytes(&case, "ek"));
    }
}

#[test]
fn encapsulation() {
    for case in load(include_str!("vectors/ml-kem-1024-encapsulation.json")) {
        let key = EncapsulationKey::new_from_slice(&bytes(&case, "ek")).unwrap();
        let random = Array::try_from(&bytes(&case, "m")[..]).unwrap();
        let (ciphertext, secret) = key.encapsulate_deterministic(&random);
        assert_eq!(ciphertext.to_vec(), bytes(&case, "c"));
        assert_eq!(secret.to_vec(), bytes(&case, "k"));
    }
}

/// Includes changed ciphertexts, which must give an unrelated secret.
#[test]
#[allow(deprecated)] // NIST publishes these keys in the long form only.
fn decapsulation() {
    for case in load(include_str!("vectors/ml-kem-1024-decapsulation.json")) {
        let key = Array::try_from(&bytes(&case, "dk")[..]).unwrap();
        let key = DecapsulationKey::from_expanded(&key).unwrap();
        let ciphertext = Ciphertext::try_from(&bytes(&case, "c")[..]).unwrap();
        let secret = key.decapsulate(&ciphertext).to_vec();
        assert_eq!(secret, bytes(&case, "k"), "{}", case["reason"]);
    }
}

#[test]
fn bad_keys_are_refused() {
    let mut outcomes = [0; 2];
    for case in load(include_str!("vectors/ml-kem-1024-keycheck.json")) {
        let expected = case["testPassed"].as_bool().unwrap();
        let result = EncapsulationKey::new_from_slice(&bytes(&case, "ek"));
        assert_eq!(result.is_ok(), expected, "{}", case["reason"]);
        outcomes[usize::from(expected)] += 1;
    }
    assert!(outcomes.iter().all(|count| *count > 0));
}
