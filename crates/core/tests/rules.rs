//! End-to-end checks of payments and blocks.

use std::sync::LazyLock;

use primitive_types::U256;
use proptest::prelude::*;
use zero1_core::{
    address::Address,
    amount::{Amount, COIN},
    block::{
        BLOCK_VERSION, Block, BlockError, BlockHeader, MAX_EXTRA_BYTES, MAX_PARENTS, Seal, tx_root,
        witness_root,
    },
    encoding::{Decode, DecodeError, Encode},
    hash::Hash256,
    keys::{KeySet, PrimarySignature, Seed},
    network::Network,
    pow::{CompactTarget, PowHasher, proof_number},
    transaction::{KeyChoice, OutPoint, Transaction, TxOutput, Witness},
    utxo::{UtxoError, UtxoSet, UtxoView},
    validation::{COINBASE_MATURITY, SpendContext, TxError, check_payment, check_spend},
};

static KEYS: LazyLock<[KeySet; 2]> = LazyLock::new(|| {
    let seed = Seed::from_bytes([42; 32]);
    [seed.derive(0), seed.derive(1)]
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

/// A set holding newly mined coins, and the points to spend them.
fn funded(outputs: Vec<TxOutput>) -> (UtxoSet, Vec<OutPoint>) {
    let mut utxos = UtxoSet::default();
    let points = (0..).zip(outputs).map(|(index, output)| {
        let point = OutPoint { source: Hash256([7; 32]), index };
        utxos.credit(point, output, 0).unwrap();
        point
    });
    let points = points.collect();
    (utxos, points)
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
    points.push(OutPoint { source: Hash256([9; 32]), index: 0 });
    let before = utxos.clone();
    let tx = Transaction::payment(points, vec![pay(1, 1)]);
    assert_eq!(utxos.apply(&tx, 1), Err(UtxoError::MissingInput));
    assert_eq!(utxos, before);
}

#[test]
fn a_typical_payment_matches_the_size_in_the_design() {
    let (utxos, points) = funded(vec![pay(0, 84)]);
    let tx = signed(&utxos, points, vec![pay(1, 80), pay(0, 3)], KeyChoice::Primary);
    assert_eq!(tx.to_bytes().len(), 7_384);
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
    stolen.witnesses =
        vec![Witness::Backup { primary_hash: KEYS[1].primary_hash(), key, signature }];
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
    let input = OutPoint { source: Hash256([1; 32]), index: 0 };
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
    fn pow_hash(&self, _input: &[u8], _signature: &PrimarySignature) -> Hash256 {
        self.0
    }
}

const WORK_DONE: FixedPow = FixedPow(Hash256([0; 32]));

fn target() -> CompactTarget {
    CompactTarget::from_target(U256::MAX >> 8)
}

fn block(payments: Vec<Transaction>) -> Block {
    let header = BlockHeader {
        version: BLOCK_VERSION,
        parents: vec![Hash256([1; 32]), Hash256([2; 32])],
        miner: KEYS[0].address(),
        tx_root: tx_root(&[], &payments),
        witness_root: witness_root(&payments),
        state_root: Hash256([3; 32]),
        timestamp_ms: 1_800_000_000_000,
        target: target(),
        nonce: 0,
        mining_hash: WORK_DONE.0,
    };
    let seal = Seal::new(&KEYS[0], &header).unwrap();
    mine(Block { header, seal, extra: vec![], payments })
}

/// Finds a nonce for [`WORK_DONE`] and signs.
fn mine(mut block: Block) -> Block {
    let is_good = |header: &BlockHeader| {
        target().is_met_by(&proof_number(&header.mining_input(), &header.mining_hash))
    };
    while !is_good(&block.header) {
        block.header.nonce += 1;
    }
    block.seal = Seal::new(&KEYS[0], &block.header).unwrap();
    block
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
        mine(block).check(target(), &WORK_DONE)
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

    // Work on a false mining hash is found out by the full check only.
    let other = FixedPow(Hash256([0xff; 32]));
    assert_eq!(good.header.check_quickly(target()), Ok(()));
    assert_eq!(good.check(target(), &other), Err(BlockError::FalseMiningHash));

    // The work covers every field.
    let changes: [fn(&mut BlockHeader); 8] = [
        |h| h.miner = KEYS[1].address(),
        |h| h.parents[0].0[0] ^= 1,
        |h| h.tx_root.0[0] ^= 1,
        |h| h.witness_root.0[0] ^= 1,
        |h| h.state_root.0[0] ^= 1,
        |h| h.timestamp_ms += 1,
        |h| h.nonce += 1,
        |h| h.mining_hash.0[0] ^= 1,
    ];
    let number = |h: &BlockHeader| proof_number(&h.mining_input(), &h.mining_hash);
    for change in changes {
        let mut header = good.header.clone();
        change(&mut header);
        assert_ne!(number(&header), number(&good.header));
        assert_ne!(header.id(), good.header.id());
    }
}

/// If this test fails, existing blocks can no longer be read. The format must
/// not change without a new block version.
#[test]
fn the_header_format_is_frozen() {
    let header = BlockHeader {
        version: BLOCK_VERSION,
        parents: vec![Hash256([1; 32]), Hash256([2; 32])],
        miner: Address::from_bytes(&[[1].as_slice(), &[7; 32]].concat()).unwrap(),
        tx_root: Hash256([3; 32]),
        witness_root: Hash256([4; 32]),
        state_root: Hash256([5; 32]),
        timestamp_ms: 0x0102_0304_0506_0708,
        target: CompactTarget(0x1112_1314),
        nonce: 0x2122_2324_2526_2728,
        mining_hash: Hash256([6; 32]),
    };
    let same = |byte: &str| byte.repeat(32);
    let expected = [
        "0100",     // version
        "02000000", // number of parents
        &same("01"),
        &same("02"),
        "01",               // address version
        &same("07"),        // reward address
        &same("03"),        // payments and extra data
        &same("04"),        // signatures
        &same("05"),        // unspent outputs
        "0807060504030201", // time
        "14131211",         // target
        "2827262524232221", // nonce
        &same("06"),        // mining hash
    ]
    .concat();
    let bytes = header.to_bytes();
    assert_eq!(hex::encode(&bytes), expected);
    assert_eq!(BlockHeader::from_bytes(&bytes), Ok(header.clone()));
    assert_eq!(header.mining_input(), bytes[..bytes.len() - 32]);
    assert_eq!(
        proof_number(&header.mining_input(), &header.mining_hash).to_string(),
        "4220ccfe9cdd6cb1dc396192f5570d5a05650525ee796d260ea1444534c956a6"
    );
    assert_eq!(
        header.id().to_string(),
        "bc14a6737a92b5e8e0ff5ff04b06592d7265d7a1157f11cb4d9b7e0efb57dda4"
    );
}

#[test]
fn only_the_owner_of_the_reward_can_mine() {
    let good = block(vec![]);
    let with = |change: &dyn Fn(&mut Block)| {
        let mut block = good.clone();
        change(&mut block);
        block.check(target(), &WORK_DONE)
    };
    // A worker without the pool's key can sign only with another one.
    let own = Seal::new(&KEYS[1], &good.header).unwrap();
    assert_eq!(with(&|b| b.seal = own.clone()), Err(BlockError::WrongMinerKey));
    assert_eq!(
        with(&|b| b.seal.signature = own.signature.clone()),
        Err(BlockError::MinerSignature)
    );
    assert_eq!(with(&|b| b.seal.backup_hash.0[0] ^= 1), Err(BlockError::WrongMinerKey));
    assert_eq!(with(&|b| b.seal.signature[4_000] ^= 1), Err(BlockError::MinerSignature));

    // A signature for one attempt is no use for the next.
    let mut next = good.clone();
    next.header.nonce += 1;
    assert_ne!(next.header.signing_message(), good.header.signing_message());
    let next = mine(next);
    assert_eq!(with(&|b| b.seal = next.seal.clone()), Err(BlockError::MinerSignature));
    // The size in the design.
    assert_eq!(good.seal.to_bytes().len(), 7_251);
}

#[test]
fn bad_block_contents_are_refused() {
    let payment = sample_payment();
    let check = |block: Block| block.check(target(), &WORK_DONE);

    assert_eq!(check(block(vec![payment.clone(); 2])), Err(BlockError::DoubleSpend));
    let from_nothing = Transaction::payment(vec![], vec![pay(1, 84)]);
    assert_eq!(
        check(block(vec![payment.clone(), from_nothing])),
        Err(BlockError::Payment { index: 1, error: TxError::NoInputs })
    );

    // Nobody can redirect the reward of someone else's block.
    let mut redirected = block(vec![]);
    redirected.header.miner = KEYS[1].address();
    assert_eq!(check(redirected.clone()), Err(BlockError::InsufficientWork));
    assert_eq!(check(mine(redirected)), Err(BlockError::WrongMinerKey));

    let mut wordy = block(vec![]);
    wordy.extra = vec![0; MAX_EXTRA_BYTES + 1];
    assert_eq!(check(wordy), Err(BlockError::ExtraTooLong));

    // Changing only a signature is caught, although the payment id is the same.
    let mut resigned = block(vec![payment.clone()]);
    let Witness::Primary { signature, .. } = &mut resigned.payments[0].witnesses[0] else {
        unreachable!("signed with the primary key");
    };
    signature[0] ^= 1;
    assert_eq!(resigned.payments[0].txid(), payment.txid());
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
