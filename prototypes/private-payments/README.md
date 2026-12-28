# Prototype: a private payment

This shows what a private payment would cost on 0101. It hides the sender, the
receiver and the amounts, and everything in it is meant to resist quantum computers.

**It is not part of the chain.** The node and the wallet do not use it. Nobody
outside has reviewed it, so it must not protect real coins. The plan is to offer
private payments as an option after the first version. The user would choose public
or private for each payment.

## Results

Measured on a 4-core cloud server at 2.1 GHz, with two spent notes and two new ones:

| | |
| --- | --- |
| Whole payment | 106 KB, of which the proof is 103 KB |
| Bytes that nodes keep for good | 128 |
| Time to make it | 0.4 seconds, or 0.5 on a single core |
| Time to check it | 12 ms, of which about 11 are work that could be done once and reused |
| Time to find out whether a note is yours | 0.03 ms |
| Security of the proof | 128 bits by proven bounds, counting its hashes as 128 bits |

A public payment takes 7.4 KB. If all payments were private, blocks of 1 MB per
second would hold about 9 of them per second. In a quarter of each block, about 2 fit.

## How it works

- **Notes.** Private coins are notes. Everyone sees only a hash of each note, which
  covers its owner, its amount and a random number.
- **Spending.** The payment shows a number that only the owner can compute, the
  nullifier. It is always the same for the same note, so a note can be spent once.
  Nobody else can tell which note it belongs to.
- **The proof** shows that the spent notes exist, that the payer owns them and that no
  coins were made or lost. `src/circuit.rs` lists the rules.
- **Sealed notes.** The amount is encrypted for the receiver with ML-KEM-1024. A
  viewing key opens the notes that come in, but cannot spend them.
- **A public counter.** Everyone sees how many coins went into the private part and
  how many came out. More than went in can never come out, even if the proofs had a
  mistake.

## Known limits

- **Security level.** ML-DSA-87 signatures are at NIST's highest level, and this proof
  is not. Hashes inside the proof have 248 bits, so finding two inputs with the same
  hash takes about 2^124 steps.
- **Quantum computers weaken it.** The 128 bits count steps of an ordinary computer.
  For forging a proof, Grover's search could in theory roughly halve them, as it does
  for AES-128. Finding two inputs with the same hash also takes fewer than 2^124 steps
  on a quantum computer in theory, though with an enormous memory.
- **A young hash function.** The proof uses Poseidon2, which is fast to prove but much
  younger than SHA-3.
- **Long addresses.** A private address has 1,600 bytes because it contains an
  ML-KEM-1024 key. That is too long to type.
- **Traces remain.** Amounts that go into and out of the private part are public. An
  amount that goes in and soon comes out again gives its owner away.
- **Early library.** Plonky3 0.9 is a release candidate.
- **Not tied to a network or to public coins.** The proof covers no name of a network,
  so a payment could be replayed on a test network with the same notes. Nothing ties
  the public coins that come in to the public payment that pays for them.
- **Not built:** blocks, a tree of notes that can be stored, receipts for a single
  payment, and wiping keys from memory.

## Try it

```sh
cargo test
cargo run --release --example measure
cargo run --release --example measure sweep   # compares settings of the proof
```
