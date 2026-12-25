//! End-to-end checks of payments and blocks.

use std::{collections::HashMap, sync::LazyLock};

use primitive_types::U256;
use proptest::prelude::*;
use zero1_core::{
    address::Address,
    amount::{Amount, COIN},
    block::{BLOCK_VERSION, Block, BlockError, BlockHeader, MAX_PARENTS, tx_root, witness_root},
    encoding::{Decode, DecodeError, Encode},
    hash::Hash256,
    keys::{KeySet, Seed},
    network::Network,
    pow::{CompactTarget, PowHasher},
    transaction::{KeyChoice, OneTimeLog, OutPoint, Transaction, TxOutput, Witness},
    utxo::{UtxoError, UtxoSet, UtxoView},
    validation::{COINBASE_MATURITY, SpendContext, TxError, check_payment, check_spend},
};

static KEYS: LazyLock<[KeySet; 2]> = LazyLock::new(|| {
    let seed = Seed::from_bytes([42; 32]);
    [seed.derive(Network::Local, 0), seed.derive(Network::Local, 1)]
});

const CONTEXT: SpendContext = SpendContext {
    network: Network::Local,
    position: COINBASE_MATURITY,
    primary_keys_enabled: true,
};

fn coins(n: u64) -> Amount {
    Amount::from_units(n * COIN).unwrap()
}

fn pay(owner: usize, n: u64) -> TxOutput {
    TxOutput { amount: coins(n), address: KEYS[owner].address() }
}

/// A set holding the outputs of one coinbase, and the points to spend them.
fn funded(outputs: Vec<TxOutput>) -> (UtxoSet, Vec<OutPoint>) {
    let coinbase = Transaction::coinbase(outputs, b"test".to_vec());
    let mut utxos = UtxoSet::default();
    utxos.apply(&coinbase, 0).unwrap();
    let txid = coinbase.txid();
    let points = (0..coinbase.outputs.len() as u32).map(|index| OutPoint { txid, index });
    (utxos, points.collect())
}

/// The simplest correct log: each address may sign one message.
#[derive(Default)]
struct MemoryLog(HashMap<Address, [u8; 64]>);

impl OneTimeLog for MemoryLog {
    fn claim(&mut self, address: &Address, message: &[u8; 64]) -> bool {
        self.0.entry(*address).or_insert(*message) == message
    }
}

fn signed_everyday(
    utxos: &UtxoSet,
    inputs: Vec<OutPoint>,
    outputs: Vec<TxOutput>,
    log: &mut MemoryLog,
) -> Transaction {
    let spent: Vec<_> = inputs.iter().map(|input| utxos.get(input).unwrap().output).collect();
    let mut tx = Transaction::payment(inputs, outputs);
    tx.sign_everyday(Network::Local, &spent, &[&KEYS[0], &KEYS[1]], log).unwrap();
    tx
}

/// An output to someone outside these tests.
fn pay_stranger(n: u64) -> TxOutput {
    let [a, b, c] = [1, 2, 3].map(|byte| Hash256([byte; 32]));
    TxOutput { amount: coins(n), address: Address::from_key_hashes(&a, &b, &c) }
}

fn is_one_time(witness: &Witness) -> bool {
    matches!(witness, Witness::OneTime { .. })
}

fn signed(
    utxos: &UtxoSet,
    inputs: Vec<OutPoint>,
    outputs: Vec<TxOutput>,
    choice: KeyChoice,
) -> Transaction {
    let spent: Vec<_> = inputs.iter().map(|input| utxos.get(input).unwrap().output).collect();
    let mut tx = Transaction::payment(inputs, outputs);
    tx.sign(Network::Local, &spent, &[&KEYS[0], &KEYS[1]], choice).unwrap();
    tx
}

#[test]
fn a_payment_moves_coins_and_can_be_undone() {
    let (mut utxos, points) = funded(vec![pay(0, 84)]);
    let tx = signed(&utxos, points, vec![pay(1, 80), pay(0, 3)], KeyChoice::Primary);
    assert_eq!(check_spend(&tx, &utxos, &CONTEXT), Ok(coins(1)));

    let before = utxos.clone();
    let undo = utxos.apply(&tx, 1).unwrap();
    assert_eq!(utxos.len(), 2);
    assert_eq!(check_spend(&tx, &utxos, &CONTEXT), Err(TxError::MissingInput));
    assert_eq!(utxos.apply(&tx, 1), Err(UtxoError::DuplicateOutput));
    utxos.revert(undo);
    assert_eq!(utxos, before);
}

#[test]
fn a_failed_apply_changes_nothing() {
    let (mut utxos, mut points) = funded(vec![pay(0, 84)]);
    points.push(OutPoint { txid: Hash256([9; 32]), index: 0 });
    let before = utxos.clone();
    let tx = Transaction::payment(points, vec![pay(1, 1)]);
    assert_eq!(utxos.apply(&tx, 1), Err(UtxoError::MissingInput));
    assert_eq!(utxos, before);
}

#[test]
fn typical_payments_match_the_sizes_in_the_design() {
    let (utxos, points) = funded(vec![pay(0, 84)]);
    let outputs = vec![pay(1, 80), pay_stranger(3)];
    let first = signed_everyday(&utxos, points.clone(), outputs.clone(), &mut MemoryLog::default());
    assert_eq!(first.to_bytes().len(), 2_393);
    let later = signed(&utxos, points, outputs, KeyChoice::Primary);
    assert_eq!(later.to_bytes().len(), 7_420);
}

#[test]
fn a_one_time_key_signs_only_one_payment() {
    let (utxos, points) = funded(vec![pay(0, 84), pay(0, 84)]);
    let mut log = MemoryLog::default();
    let mut pay_with = |point, amount| {
        let tx = signed_everyday(&utxos, vec![point], vec![pay(1, amount)], &mut log);
        assert_eq!(check_spend(&tx, &utxos, &CONTEXT), Ok(coins(84 - amount)));
        assert_eq!(Transaction::from_bytes(&tx.to_bytes()), Ok(tx.clone()));
        tx
    };
    let first = pay_with(points[0], 80);
    assert!(is_one_time(&first.witnesses[0]));
    // Sending the same payment again is harmless and gives the same bytes.
    assert_eq!(pay_with(points[0], 80), first);
    // Raising the fee, or spending other coins, makes a different payment.
    assert!(!is_one_time(&pay_with(points[0], 79).witnesses[0]));
    assert!(!is_one_time(&pay_with(points[1], 80).witnesses[0]));
}

#[test]
fn a_one_time_signature_cannot_pay_its_own_address() {
    let (utxos, points) = funded(vec![pay(0, 84)]);
    let outputs = vec![pay(1, 80), pay(0, 3)];

    // The wallet falls back to the primary key, without using up the other.
    let mut log = MemoryLog::default();
    let tx = signed_everyday(&utxos, points.clone(), outputs.clone(), &mut log);
    assert!(!is_one_time(&tx.witnesses[0]) && log.0.is_empty());
    assert_eq!(check_spend(&tx, &utxos, &CONTEXT), Ok(coins(1)));

    // Nodes refuse it from a wallet that does not.
    let mut careless = signed_everyday(&utxos, points, vec![pay(1, 80)], &mut log);
    careless.outputs = outputs;
    assert_eq!(check_spend(&careless, &utxos, &CONTEXT), Err(TxError::OneTimeReuse));
}

#[test]
fn a_one_time_signature_cannot_be_changed_or_moved() {
    let (utxos, points) = funded(vec![pay(0, 84), pay(0, 84)]);
    let good =
        signed_everyday(&utxos, vec![points[0]], vec![pay(1, 80)], &mut MemoryLog::default());
    let refused = |tx: &Transaction, context: &SpendContext| {
        assert_eq!(check_spend(tx, &utxos, context), Err(TxError::WrongSigners));
    };
    let with = |change: &dyn Fn(&mut Transaction)| {
        let mut tx = good.clone();
        change(&mut tx);
        refused(&tx, &CONTEXT);
    };
    with(&|tx| tx.outputs[0] = pay_stranger(80));
    with(&|tx| tx.inputs[0] = points[1]);
    with(&|tx| {
        let Witness::OneTime { signature, .. } = &mut tx.witnesses[0] else { unreachable!() };
        signature[100] ^= 1;
    });
    with(&|tx| {
        let Witness::OneTime { id, .. } = &mut tx.witnesses[0] else { unreachable!() };
        id[0] ^= 1;
    });
    refused(&good, &SpendContext { network: Network::Main, ..CONTEXT });
}

#[test]
fn one_signature_covers_all_inputs_of_an_address() {
    let (utxos, points) = funded(vec![pay(0, 1), pay(1, 1), pay(0, 1)]);
    let tx = signed(&utxos, points, vec![pay(1, 3)], KeyChoice::Primary);
    assert_eq!(tx.witnesses.len(), 2);
    assert_eq!(check_spend(&tx, &utxos, &CONTEXT), Ok(Amount::ZERO));

    let mut reordered = tx.clone();
    reordered.witnesses.swap(0, 1);
    assert_eq!(check_spend(&reordered, &utxos, &CONTEXT), Err(TxError::WrongSigners));

    let mut missing = tx;
    missing.witnesses.pop();
    assert_eq!(check_spend(&missing, &utxos, &CONTEXT), Err(TxError::WrongSigners));
}

#[test]
fn the_backup_key_works_when_everyday_keys_are_switched_off() {
    let (utxos, points) = funded(vec![pay(0, 84)]);
    let emergency = SpendContext { primary_keys_enabled: false, ..CONTEXT };

    let everyday = signed(&utxos, points.clone(), vec![pay(1, 84)], KeyChoice::Primary);
    assert_eq!(check_spend(&everyday, &utxos, &emergency), Err(TxError::PrimaryKeysDisabled));

    // One-time keys do not depend on ML-DSA, so they keep working.
    let first =
        signed_everyday(&utxos, points.clone(), vec![pay(1, 84)], &mut MemoryLog::default());
    assert!(is_one_time(&first.witnesses[0]));
    assert_eq!(check_spend(&first, &utxos, &emergency), Ok(Amount::ZERO));

    let backup = signed(&utxos, points, vec![pay(1, 84)], KeyChoice::Backup);
    assert_eq!(check_spend(&backup, &utxos, &emergency), Ok(Amount::ZERO));
    assert_eq!(check_spend(&backup, &utxos, &CONTEXT), Ok(Amount::ZERO));
}

#[test]
fn tampering_and_theft_are_refused() {
    let (utxos, points) = funded(vec![pay(0, 84)]);
    let good = signed(&utxos, points.clone(), vec![pay(1, 80)], KeyChoice::Primary);

    let mut redirected = good.clone();
    redirected.outputs[0].address = KEYS[0].address();
    assert_eq!(check_spend(&redirected, &utxos, &CONTEXT), Err(TxError::BadSignature));

    let other_network = SpendContext { network: Network::Main, ..CONTEXT };
    assert_eq!(check_spend(&good, &utxos, &other_network), Err(TxError::BadSignature));

    // A thief signs with their own key.
    let mut stolen = Transaction::payment(points, vec![pay(1, 84)]);
    stolen.sign(Network::Local, &[pay(1, 84)], &[&KEYS[1]], KeyChoice::Primary).unwrap();
    assert_eq!(check_spend(&stolen, &utxos, &CONTEXT), Err(TxError::WrongSigners));

    // A thief claims a made-up backup key for the victim's primary key.
    let Witness::Backup { key, signature, .. } =
        signed(&utxos, good.inputs.clone(), vec![pay(1, 84)], KeyChoice::Backup)
            .witnesses
            .remove(0)
    else {
        unreachable!("signed with the backup key");
    };
    stolen.witnesses = vec![Witness::Backup {
        one_time_hash: KEYS[1].one_time_hash(),
        primary_hash: KEYS[1].primary_hash(),
        key,
        signature,
    }];
    assert_eq!(check_spend(&stolen, &utxos, &CONTEXT), Err(TxError::WrongSigners));
}

#[test]
fn coins_cannot_be_created_or_spent_early() {
    let (utxos, points) = funded(vec![pay(0, 84)]);
    let tx = signed(&utxos, points, vec![pay(1, 85)], KeyChoice::Primary);
    assert_eq!(check_spend(&tx, &utxos, &CONTEXT), Err(TxError::Overspend));

    let early = SpendContext { position: COINBASE_MATURITY - 1, ..CONTEXT };
    assert_eq!(check_spend(&tx, &utxos, &early), Err(TxError::ImmatureCoinbase));
}

#[test]
fn malformed_payments_are_refused() {
    let input = OutPoint { txid: Hash256([1; 32]), index: 0 };
    let good = Transaction::payment(vec![input], vec![pay(0, 1)]);
    assert_eq!(check_payment(&good), Ok(()));

    let with = |change: fn(&mut Transaction)| {
        let mut tx = good.clone();
        change(&mut tx);
        check_payment(&tx)
    };
    assert_eq!(with(|tx| tx.version = 2), Err(TxError::Version));
    assert_eq!(with(|tx| tx.inputs.clear()), Err(TxError::NoInputs));
    assert_eq!(with(|tx| tx.outputs.clear()), Err(TxError::NoOutputs));
    assert_eq!(with(|tx| tx.payload.push(0)), Err(TxError::UnexpectedPayload));
    assert_eq!(with(|tx| tx.inputs.push(tx.inputs[0])), Err(TxError::DuplicateInput));
    assert_eq!(with(|tx| tx.outputs[0].amount = Amount::ZERO), Err(TxError::ZeroOutput));
    assert_eq!(
        with(|tx| tx.outputs = vec![pay(0, 20_000_000_000); 2]),
        Err(TxError::OutputOverflow)
    );
    assert_eq!(with(|tx| tx.outputs = vec![pay(0, 1); 2_001]), Err(TxError::TooLarge));
}

/// Stands in for RandomX: returns a fixed result.
struct FixedPow(Hash256);

impl PowHasher for FixedPow {
    fn pow_hash(&self, _header: &[u8]) -> Hash256 {
        self.0
    }
}

const WORK_DONE: FixedPow = FixedPow(Hash256([0; 32]));

fn target() -> CompactTarget {
    CompactTarget::from_target(U256::MAX >> 16)
}

fn block(payments: Vec<Transaction>) -> Block {
    let mut transactions = vec![Transaction::coinbase(vec![pay(0, 84)], vec![])];
    transactions.extend(payments);
    let header = BlockHeader {
        version: BLOCK_VERSION,
        parents: vec![Hash256([1; 32]), Hash256([2; 32])],
        tx_root: tx_root(&transactions),
        witness_root: witness_root(&transactions),
        timestamp_ms: 1_800_000_000_000,
        target: target(),
        nonce: 0,
    };
    Block { header, transactions }
}

fn sample_payment() -> Transaction {
    let (utxos, points) = funded(vec![pay(0, 84)]);
    signed(&utxos, points, vec![pay(1, 80)], KeyChoice::Primary)
}

#[test]
fn a_good_block_passes_and_round_trips() {
    let block = block(vec![sample_payment()]);
    assert_eq!(block.check(target(), &WORK_DONE), Ok(()));
    assert_eq!(Block::from_bytes(&block.to_bytes()), Ok(block));
}

#[test]
fn bad_headers_are_refused() {
    let good = block(vec![]);
    let with = |change: fn(&mut BlockHeader)| {
        let mut block = good.clone();
        change(&mut block.header);
        block.check(target(), &WORK_DONE)
    };
    assert_eq!(with(|h| h.version = 2), Err(BlockError::Version));
    assert_eq!(with(|h| h.parents.clear()), Err(BlockError::ParentCount));
    assert_eq!(
        with(|h| h.parents = (0..=MAX_PARENTS as u8).map(|i| Hash256([i; 32])).collect()),
        Err(BlockError::ParentCount)
    );
    assert_eq!(with(|h| h.parents.reverse()), Err(BlockError::ParentOrder));
    assert_eq!(with(|h| h.parents[1] = h.parents[0]), Err(BlockError::ParentOrder));
    // A miner cannot choose an easier difficulty.
    assert_eq!(
        with(|h| h.target = CompactTarget::from_target(U256::MAX)),
        Err(BlockError::WrongTarget)
    );
    assert_eq!(with(|h| h.tx_root = Hash256::default()), Err(BlockError::TxRoot));
    assert_eq!(with(|h| h.witness_root = Hash256::default()), Err(BlockError::WitnessRoot));

    let no_work = FixedPow(Hash256([0xff; 32]));
    assert_eq!(good.check(target(), &no_work), Err(BlockError::InsufficientWork));
}

#[test]
fn bad_block_contents_are_refused() {
    let payment = sample_payment();
    let check = |block: Block| block.check(target(), &WORK_DONE);

    assert_eq!(check(block(vec![payment.clone(); 2])), Err(BlockError::DoubleSpend));
    let second_coinbase = Transaction::coinbase(vec![pay(1, 84)], vec![]);
    assert_eq!(
        check(block(vec![second_coinbase])),
        Err(BlockError::Transaction { index: 1, error: TxError::NoInputs })
    );

    let mut headless = block(vec![payment.clone()]);
    headless.transactions.remove(0);
    assert_eq!(check(headless), Err(BlockError::MissingCoinbase));

    // Changing only a signature is caught, although the payment id is the same.
    let mut resigned = block(vec![payment.clone()]);
    let Witness::Primary { signature, .. } = &mut resigned.transactions[1].witnesses[0] else {
        unreachable!("signed with the primary key");
    };
    signature[0] ^= 1;
    assert_eq!(resigned.transactions[1].txid(), payment.txid());
    assert_eq!(check(resigned), Err(BlockError::WitnessRoot));

    assert_eq!(check(block(vec![payment; 140])), Err(BlockError::TooLarge));
}

#[test]
fn decoding_is_strict() {
    let mut bytes = sample_payment().to_bytes();
    bytes.push(0);
    assert_eq!(Transaction::from_bytes(&bytes), Err(DecodeError::TrailingBytes));
    bytes.truncate(bytes.len() - 2);
    assert_eq!(Transaction::from_bytes(&bytes), Err(DecodeError::UnexpectedEnd));
    // A huge claimed length must not reserve memory.
    assert_eq!(Transaction::from_bytes(&[0xff; 6]), Err(DecodeError::TooLong));
}

proptest! {
    #[test]
    fn decoding_junk_never_panics_and_is_canonical(
        bytes in prop::collection::vec(0u8..4, 0..300)
    ) {
        if let Ok(tx) = Transaction::from_bytes(&bytes) {
            prop_assert_eq!(tx.to_bytes(), bytes.clone());
        }
        if let Ok(header) = BlockHeader::from_bytes(&bytes) {
            prop_assert_eq!(header.to_bytes(), bytes);
        }
    }
}
