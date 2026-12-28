use zero1_private_payments::{
    circuit::Spend,
    hash::{Digest, from_bytes, to_bytes},
    note::{Note, Wallet},
    payment::{BuildError, Output, PrivatePayment},
    pool::{Pool, PoolError},
    proof::Settings,
};

const NOBODY: [u8; 32] = [0; 32];

fn output(to: &Wallet, value: u64) -> Output {
    Output { to: to.address(), value }
}

/// Moves public coins into the pool.
fn deposit(pool: &Pool, to: &Wallet, value: u64) -> PrivatePayment {
    let spends = [Spend::empty(), Spend::empty()];
    let outputs = [output(to, value), output(to, 0)];
    PrivatePayment::build(pool.root(), spends, outputs, value + 1, 0, 1, NOBODY).unwrap()
}

/// The notes in the pool that a wallet finds, as it would read them from blocks.
fn found(wallet: &Wallet, payment: &PrivatePayment) -> Vec<Note> {
    let sealed = payment.sealed.iter().zip(&payment.commitments);
    sealed.filter_map(|(sealed, commitment)| wallet.view.open(sealed, commitment)).collect()
}

fn spend(pool: &Pool, wallet: &Wallet, note: Note) -> Spend {
    let commitment = note.commitment();
    let position = pool.notes().iter().position(|c| *c == commitment).unwrap() as u32;
    Spend { key: wallet.spend.clone(), note, position, siblings: pool.path(position).0 }
}

fn funded(value: u64) -> (Pool, Wallet, Note) {
    let (mut pool, wallet) = (Pool::default(), Wallet::random());
    let payment = deposit(&pool, &wallet, value);
    pool.add(&payment).unwrap();
    let note = found(&wallet, &payment)[0];
    (pool, wallet, note)
}

#[test]
fn coins_go_in_move_and_come_out() {
    let (mut pool, alice, note) = funded(100);
    let bob = Wallet::random();
    assert_eq!((note.value, pool.balance()), (100, 100));

    // Alice pays 60 to Bob and keeps 39. The fee of 1 leaves the pool.
    let spends = [spend(&pool, &alice, note), Spend::empty()];
    let outputs = [output(&bob, 60), output(&alice, 39)];
    let payment = PrivatePayment::build(pool.root(), spends, outputs, 0, 0, 1, NOBODY).unwrap();
    pool.add(&payment).unwrap();
    assert_eq!(pool.balance(), 99);
    // Each sees only their own note.
    let (for_bob, for_alice) = (found(&bob, &payment), found(&alice, &payment));
    assert_eq!((for_bob.len(), for_bob[0].value), (1, 60));
    assert_eq!((for_alice.len(), for_alice[0].value), (1, 39));

    // Bob makes 50 public again and keeps 8.
    let spends = [spend(&pool, &bob, for_bob[0]), Spend::empty()];
    let outputs = [output(&bob, 8), output(&bob, 0)];
    let payment = PrivatePayment::build(pool.root(), spends, outputs, 0, 50, 2, [9; 32]).unwrap();
    pool.add(&payment).unwrap();
    assert_eq!(pool.balance(), 47);
}

#[test]
fn a_note_is_spent_only_once() {
    let (mut pool, alice, note) = funded(100);
    let pay = |pool: &Pool| {
        let spends = [spend(pool, &alice, note), Spend::empty()];
        let outputs = [output(&alice, 100), output(&alice, 0)];
        PrivatePayment::build(pool.root(), spends, outputs, 0, 0, 0, NOBODY).unwrap()
    };
    let (first, second) = (pay(&pool), pay(&pool));
    pool.add(&first).unwrap();
    assert_eq!(pool.add(&second), Err(PoolError::Spent));

    // Nor twice in the same payment.
    let (mut pool, alice, note) = funded(100);
    let spends = [spend(&pool, &alice, note), spend(&pool, &alice, note)];
    let outputs = [output(&alice, 200), output(&alice, 0)];
    let twice = PrivatePayment::build(pool.root(), spends, outputs, 0, 0, 0, NOBODY).unwrap();
    assert_eq!(pool.add(&twice), Err(PoolError::Proof));
}

#[test]
fn amounts_have_to_add_up() {
    let (pool, alice, note) = funded(100);
    let spends = [spend(&pool, &alice, note), Spend::empty()];
    let outputs = [output(&alice, 101), output(&alice, 0)];
    let result = PrivatePayment::build(pool.root(), spends, outputs, 0, 0, 0, NOBODY);
    assert_eq!(result.unwrap_err(), BuildError::Amounts);
}

#[test]
fn a_payment_cannot_be_changed_on_its_way() {
    let (mut pool, alice, note) = funded(100);
    let spends = [spend(&pool, &alice, note), Spend::empty()];
    let outputs = [output(&alice, 50), output(&alice, 0)];
    let payment = PrivatePayment::build(pool.root(), spends, outputs, 0, 45, 5, [1; 32]).unwrap();
    assert!(payment.is_valid());

    type Change = fn(&mut PrivatePayment);
    let changes: [Change; 9] = [
        |p| p.public_receiver[0] ^= 1,
        |p| (p.value_out, p.fee) = (44, 6),
        |p| p.value_out += 1,
        |p| p.value_in += 1,
        |p| p.sealed[0].0[3] ^= 1,
        |p| p.sealed.swap(0, 1),
        |p| p.commitments.swap(0, 1),
        |p| p.nullifiers.swap(0, 1),
        |p| p.fee = u64::MAX,
    ];
    for (i, change) in changes.iter().enumerate() {
        let mut changed = payment.clone();
        change(&mut changed);
        assert!(!changed.is_valid(), "change {i}");
    }
    let mut longer = payment.clone();
    longer.proof.push(0);
    assert!(!longer.is_valid(), "a byte added to the proof");
    for at in (0..payment.proof.len()).step_by(payment.proof.len() / 40) {
        let mut changed = payment.clone();
        changed.proof[at] ^= 1;
        assert!(!changed.is_valid(), "byte {at} of the proof");
    }
    pool.add(&payment).unwrap();
}

#[test]
fn unknown_trees_are_refused() {
    let (mut pool, alice, _) = funded(100);
    // Someone makes up a tree with a note of their own.
    let mut other = Pool::default();
    let payment = deposit(&other, &alice, 1_000_000);
    other.add(&payment).unwrap();
    let made_up = found(&alice, &payment)[0];
    let spends = [spend(&other, &alice, made_up), Spend::empty()];
    let outputs = [output(&alice, 1_000_000), output(&alice, 0)];
    let mut payment =
        PrivatePayment::build(other.root(), spends, outputs, 0, 0, 0, NOBODY).unwrap();
    assert!(payment.is_valid());
    assert_eq!(pool.add(&payment), Err(PoolError::UnknownRoot));
    payment.root = pool.root();
    assert_eq!(pool.add(&payment), Err(PoolError::Proof));
}

/// Even if the proofs had a mistake, no more coins could leave than came in.
#[test]
fn no_more_coins_leave_than_came_in() {
    let (mut pool, alice, _) = funded(100);
    // A second pool stands for a mistake that made notes out of nothing.
    let (mut rich, _, _) = funded(1);
    let payment = deposit(&rich, &alice, 5_000);
    rich.add(&payment).unwrap();
    pool.trust_root(rich.root());
    let spends = [spend(&rich, &alice, found(&alice, &payment)[0]), Spend::empty()];
    let outputs = [output(&alice, 0), output(&alice, 0)];
    let payment = PrivatePayment::build(rich.root(), spends, outputs, 0, 5_000, 0, NOBODY).unwrap();
    assert_eq!(pool.add(&payment), Err(PoolError::Empty));
    assert_eq!(pool.balance(), 100);
}

#[test]
fn payments_made_at_the_same_time_are_both_accepted() {
    let pool = Pool::default();
    let (alice, bob) = (Wallet::random(), Wallet::random());
    let (first, second) = (deposit(&pool, &alice, 5), deposit(&pool, &bob, 7));
    let mut pool = pool;
    pool.add(&first).unwrap();
    pool.add(&second).unwrap();
    assert_eq!(pool.balance(), 12);
}

#[test]
fn a_number_has_only_one_spelling() {
    let digest = Digest::default();
    let mut bytes = to_bytes(&digest);
    assert_eq!(from_bytes(&bytes), Some(digest));
    // The modulus is another way to write zero.
    bytes[..4].copy_from_slice(&0x7F00_0001_u32.to_le_bytes());
    assert_eq!(from_bytes(&bytes), None);
}

#[test]
fn the_default_settings_are_secure() {
    assert!(Settings::DEFAULT.security_bits() >= 128);
}
