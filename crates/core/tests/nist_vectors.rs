//! Checks the signature libraries against NIST's published test vectors
//! (https://github.com/usnistgov/ACVP-Server).

use fips204::{
    ml_dsa_87,
    traits::{KeyGen as _, SerDes as _, Verifier as _},
};
use fips205::{
    slh_dsa_shake_256s as slh,
    traits::{KeyGen as _, SerDes as _, Verifier as _},
};
use serde_json::Value;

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
