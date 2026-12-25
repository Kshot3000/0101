//! Checks the signature schemes against published test vectors, from NIST
//! (https://github.com/usnistgov/ACVP-Server) unless a test says otherwise.

use fips204::{
    ml_dsa_87,
    traits::{KeyGen as _, SerDes as _, Verifier as _},
};
use fips205::{
    slh_dsa_shake_256s as slh,
    traits::{KeyGen as _, SerDes as _, Verifier as _},
};
use serde_json::Value;
use sha3::{
    Shake256,
    digest::{ExtendableOutput, Update, XofReader},
};
use zero1_core::one_time::recover_public_key;

fn load(text: &str) -> Vec<Value> {
    serde_json::from_str(text).unwrap()
}

fn bytes(case: &Value, field: &str) -> Vec<u8> {
    hex::decode(case[field].as_str().unwrap()).unwrap()
}

fn array<const N: usize>(case: &Value, field: &str) -> [u8; N] {
    bytes(case, field).try_into().unwrap()
}

/// Runs every case and makes sure both outcomes were really exercised.
fn check_signatures(cases: &[Value], verify: impl Fn(&Value) -> bool) {
    let mut outcomes = [0; 2];
    for case in cases {
        let expected = case["testPassed"].as_bool().unwrap();
        assert_eq!(verify(case), expected, "case {}: {}", case["tcId"], case["reason"]);
        outcomes[usize::from(expected)] += 1;
    }
    assert!(outcomes.iter().all(|count| *count > 0));
}

#[test]
fn ml_dsa_87_key_generation() {
    for case in load(include_str!("vectors/ml-dsa-87-keygen.json")) {
        let (public, _) = ml_dsa_87::KG::keygen_from_seed(&array(&case, "seed"));
        assert_eq!(public.into_bytes().to_vec(), bytes(&case, "pk"));
    }
}

#[test]
fn ml_dsa_87_signatures() {
    let cases = load(include_str!("vectors/ml-dsa-87-sigver.json"));
    check_signatures(&cases, |case| {
        let key = ml_dsa_87::PublicKey::try_from_bytes(array(case, "pk")).unwrap();
        bytes(case, "signature")
            .try_into()
            .is_ok_and(|sig| key.verify(&bytes(case, "message"), &sig, &bytes(case, "context")))
    });
}

#[test]
fn slh_dsa_shake_256s_signatures_and_keys() {
    let cases = load(include_str!("vectors/slh-dsa-shake-256s-sigver.json"));
    check_signatures(&cases, |case| {
        let secret = bytes(case, "sk");
        let part = |i: usize| -> [u8; 32] { secret[i * 32..][..32].try_into().unwrap() };
        let (public, _) = slh::KG::keygen_from_seed::<32>(&part(0), &part(1), &part(2));
        assert_eq!(public.into_bytes().to_vec(), bytes(case, "pk"));

        let key = slh::PublicKey::try_from_bytes(array(case, "pk")).unwrap();
        bytes(case, "signature")
            .try_into()
            .is_ok_and(|sig| key.verify(&bytes(case, "message"), &sig, &bytes(case, "context")))
    });
}

/// NIST publishes no LM-OTS examples for SHAKE256 with 32-byte hashes. These
/// were made with a separate implementation, hbs-lms 0.1.1. Each is the first
/// signature of a tree of 32 keys, so the recovered key must lead to its root.
#[test]
fn one_time_signatures_match_another_implementation() {
    let shake = |parts: &[&[u8]]| {
        let mut xof = Shake256::default();
        parts.iter().for_each(|part| xof.update(part));
        let mut out = [0; 32];
        xof.finalize_xof().read(&mut out);
        out
    };
    for case in load(include_str!("vectors/lm-ots-shake-n32-w4.json")) {
        let id = array(&case, "id");
        let key = recover_public_key(&id, &bytes(&case, "message"), &array(&case, "signature"));
        // The tree of RFC 8554, section 5.3.
        let mut node = 32u32;
        let mut hash = shake(&[&id, &node.to_be_bytes(), &[0x82, 0x82], &key]);
        for sibling in bytes(&case, "path").chunks(32) {
            node /= 2;
            hash = shake(&[&id, &node.to_be_bytes(), &[0x83, 0x83], &hash, sibling]);
        }
        assert_eq!(node, 1);
        assert_eq!(hash.to_vec(), bytes(&case, "root"));
    }
}
