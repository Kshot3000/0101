//! Measures one private payment: `cargo run --release --example measure`.
//! With `sweep`, compares settings of the proof instead.

use std::time::Instant;

use zero1_private_payments::{
    circuit::{Public, Spend},
    note::{Note, SEALED_NOTE, Wallet},
    payment::{Output, PrivatePayment},
    pool::Pool,
    proof::Settings,
};

const TRIES: usize = 9;

/// The middle time in milliseconds, and the last result.
fn time<T>(mut run: impl FnMut() -> T) -> (f64, T) {
    let mut results: Vec<(f64, T)> = (0..TRIES)
        .map(|_| {
            let start = Instant::now();
            let result = run();
            (start.elapsed().as_secs_f64() * 1e3, result)
        })
        .collect();
    let last = results.pop().expect("at least one");
    let mut times: Vec<f64> = results.iter().map(|(time, _)| *time).chain([last.0]).collect();
    times.sort_by(f64::total_cmp);
    (times[TRIES / 2], last.1)
}

fn sweep() {
    let spends = [Spend::empty(), Spend::empty()];
    let notes = [Note::new(spends[0].note.owner, 3), Note::new(spends[1].note.owner, 4)];
    let public = Public {
        root: Default::default(),
        nullifiers: spends.each_ref().map(Spend::nullifier),
        commitments: notes.each_ref().map(Note::commitment),
        value_in: 7,
        value_out: 0,
        binding: [0; 32],
    };
    println!("blowup queries grinding folding cap final | bits | KB | make ms | check ms");
    for log_blowup in [5, 6, 7] {
        for (grinding, log_folding, cap_height, log_final_length) in [
            (16, 3, 3, 3),
            (20, 3, 3, 3),
            (20, 2, 3, 4),
            (20, 3, 4, 5),
            (20, 4, 4, 4),
            (20, 3, 4, 6),
        ] {
            let settings = |queries| Settings {
                log_blowup,
                queries,
                grinding,
                small_grinding: 12,
                log_folding,
                cap_height,
                log_final_length,
            };
            let Some(s) = (10..200).map(settings).find(|s| s.security_bits() >= 128) else {
                continue;
            };
            let (make, proof) = time(|| s.prove(&spends, &notes, &public));
            let Some(proof) = proof else { continue };
            let (check, valid) = time(|| s.verify(&proof, &public));
            assert!(valid);
            println!(
                "{log_blowup:2} {:3} {grinding:3} {log_folding} {cap_height} {log_final_length} | {} | {:.1} | {make:.0} | {check:.1}",
                s.queries,
                s.security_bits(),
                proof.len() as f64 / 1e3,
            );
        }
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("sweep") {
        return sweep();
    }
    let mut pool = Pool::default();
    let (alice, bob) = (Wallet::random(), Wallet::random());
    let output = |to: &Wallet, value| Output { to: to.address(), value };
    let deposit = PrivatePayment::build(
        pool.root(),
        [Spend::empty(), Spend::empty()],
        [output(&alice, 70), output(&alice, 30)],
        101,
        0,
        1,
        [0; 32],
    )
    .expect("the amounts add up");
    pool.add(&deposit).expect("the payment is right");
    let open = |i: usize| alice.view.open(&deposit.sealed[i], &deposit.commitments[i]).unwrap();
    let spends: [Spend; 2] = std::array::from_fn(|i| Spend {
        key: alice.spend.clone(),
        note: open(i),
        position: i as u32,
        siblings: pool.path(i as u32).0,
    });

    let (make, payment) = time(|| {
        let outputs = [output(&bob, 90), output(&alice, 9)];
        PrivatePayment::build(pool.root(), spends.clone(), outputs, 0, 0, 1, [0; 32]).unwrap()
    });
    let (check, valid) = time(|| payment.is_valid());
    assert!(valid);
    let (look, _) = time(|| bob.view.open(&payment.sealed[1], &payment.commitments[1]));
    println!("Security:                 {} bits, proven", Settings::DEFAULT.security_bits());
    println!("Whole payment:            {:.1} KB", payment.size() as f64 / 1e3);
    println!("  of which the proof:     {:.1} KB", payment.proof.len() as f64 / 1e3);
    println!("  two sealed notes:       {:.1} KB", 2.0 * SEALED_NOTE as f64 / 1e3);
    println!("  kept for good:          {} bytes", PrivatePayment::PERMANENT);
    println!("Time to make it:          {make:.0} ms");
    println!("Time to check it:         {check:.1} ms");
    println!("Time to try to open a note: {look:.2} ms");
}
