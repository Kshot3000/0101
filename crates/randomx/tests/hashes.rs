//! Every engine, mode and platform must compute exactly the same hashes.

use std::{fs, sync::Arc, thread};

use zero1_core::{
    block::{BLOCK_VERSION, BlockError, BlockHeader, Seal},
    hash::Hash256,
    keys::{PRIMARY_SIGNATURE_LEN, PrimarySignature, Seed},
    pow::{CompactTarget, PowHasher},
};
use zero1_randomx::{Cache, Dataset, Engine, Verifier, Vm};

const KEY: Hash256 = Hash256([1; 32]);

/// Fixed results for 0101's settings. If these change, so do the rules of the
/// chain: every block ever mined becomes invalid.
const EXPECTED: [(&[u8], &str); 3] = [
    (b"", "ebc9b59e2501b37f85be4d6c7e71dbcf0a9574d3401a29559d0803d18642350f"),
    (b"0101", "334d0cfa1c7b897265593ff3dc2c61ce0db417bfaa6092b7c283e09cc5ebcb4f"),
    (&[0xab; 200], "684db40cd7308a23bae26288a56903d2d4bc83ecff420f56541c700206332ac6"),
];

/// Stands in for a signature of `0101`.
const SIGNATURE: PrimarySignature = [0xcd; PRIMARY_SIGNATURE_LEN];
const SIGNED: &str = "f6d07994d171d7d14cf1057280cf61f4fbcba4080f098eaa7b859e7f93ef712b";

fn check(vm: &mut Vm) {
    // The second round shows that no state leaks from one hash to the next.
    for (input, expected) in EXPECTED.iter().chain(&EXPECTED) {
        assert_eq!(vm.hash(input, b"").to_string(), *expected);
        assert_eq!(vm.hash(b"0101", &SIGNATURE).to_string(), SIGNED);
    }
}

fn cache(engine: Engine) -> Arc<Cache> {
    Arc::new(Cache::new(&KEY, engine).unwrap())
}

#[test]
fn light_native() {
    check(&mut Vm::light(cache(Engine::Native)).unwrap());
}

#[test]
fn light_portable() {
    check(&mut Vm::light(cache(Engine::Portable)).unwrap());
}

#[test]
fn fast_native() {
    let threads = thread::available_parallelism().map_or(1, usize::from);
    let dataset = Arc::new(Dataset::new(&cache(Engine::Native), threads).unwrap());
    thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| check(&mut Vm::fast(dataset.clone()).unwrap()));
        }
    });
}

/// Every byte of the signature counts, and in its own way: it is not the same
/// as a longer input.
#[test]
fn the_whole_signature_is_needed() {
    let mut vm = Vm::light(cache(Engine::Native)).unwrap();
    let mut signature = SIGNATURE;
    let expected = vm.hash(b"0101", &signature);
    assert_ne!(vm.hash(&[b"0101", &signature[..]].concat(), b""), expected);
    for i in [0, 1, 2_000, PRIMARY_SIGNATURE_LEN - 1] {
        signature[i] ^= 1;
        assert_ne!(vm.hash(b"0101", &signature), expected);
        signature[i] ^= 1;
    }
    assert_eq!(vm.hash(b"0101", &signature), expected);
}

#[test]
fn verifier_depends_on_the_key() {
    let (one, two) = (Verifier::new(&KEY).unwrap(), Verifier::new(&Hash256([2; 32])).unwrap());
    assert_eq!(one.pow_hash(b"0101", &SIGNATURE).to_string(), SIGNED);
    assert_ne!(two.pow_hash(b"0101", &SIGNATURE).to_string(), SIGNED);
}

#[test]
fn a_mined_header_passes_the_full_check() {
    let target = CompactTarget(0x203f_ffff);
    let verifier = Verifier::new(&KEY).unwrap();
    let keys = Seed::from_bytes([1; 32]).derive(0);
    let mut header = BlockHeader {
        version: BLOCK_VERSION,
        parents: vec![KEY],
        miner: keys.address(),
        tx_root: KEY,
        witness_root: KEY,
        state_root: KEY,
        timestamp_ms: 0,
        target,
        nonce: 0,
        mining_hash: KEY,
    };
    let seal = loop {
        let seal = Seal::new(&keys, &header).unwrap();
        header.mining_hash = verifier.pow_hash(&header.mining_input(), &seal.signature);
        if header.check_quickly(target).is_ok() {
            break seal;
        }
        header.nonce += 1;
    };
    assert_eq!(header.check(&seal, target, &verifier), Ok(()));

    // The owner can sign again, but that is a new attempt.
    let again = Seal::new(&keys, &header).unwrap();
    assert_ne!(again, seal);
    assert_eq!(header.check(&again, target, &verifier), Err(BlockError::FalseMiningHash));
}

/// Windows builds read the settings from a second file, which must match.
#[test]
fn both_settings_files_agree() {
    let read = |file: &str| {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/vendor/RandomX/src/");
        fs::read_to_string(format!("{root}{file}")).unwrap()
    };
    let header = read("configuration.h");
    let assembly = read("asm/configuration.asm");
    let from_header: Vec<(&str, &str)> = header
        .lines()
        .filter_map(|line| line.strip_prefix("#define ")?.split_once(' '))
        .map(|(name, value)| (name, value.trim()))
        .collect();
    let from_assembly: Vec<(&str, &str)> = assembly
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(" EQU ").or(line.split_once(" TEXTEQU "))?;
            let value = value.trim();
            let text = value.strip_prefix('<').and_then(|v| v.strip_suffix('>'));
            Some((name, text.or(value.strip_suffix('t')).unwrap_or(value)))
        })
        .collect();
    assert!(from_header.len() > 40);
    assert_eq!(from_header, from_assembly);
}
