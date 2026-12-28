//! The rules that a proof checks.
//!
//! The proof is about a table with 128 rows. Every row computes one hash, and
//! which rule applies to a row is fixed and public (`Schedule`). The table spends
//! two notes and makes two new ones:
//!
//! | Rows | What they show |
//! | --- | --- |
//! | 0 to 40 | The first spent note, as below |
//! | 41 to 81 | The second spent note |
//! | 82 to 87 | The first new note |
//! | 88 to 93 | The second new note |
//! | 94 | Nothing was made or lost |
//! | 95 to 127 | Unused |
//!
//! For a spent note:
//!
//! | Row | Hash | Rule |
//! | --- | --- | --- |
//! | 0 | key, "owner" | The spender knows the key of the owner |
//! | 1 and 2 | owner, amount, random number | This is the note's commitment |
//! | 3 and 4 | key, commitment, position | This is the public nullifier |
//! | 5 to 8 | unused | The amount is made of four numbers of 16 bits |
//! | 9 to 40 | 32 levels of the tree | The note is in the public tree, unless its amount is 0 |
//!
//! A new note has only the rows for the commitment and for the amount.

use std::{array::from_fn, borrow::Cow};

use p3_air::{Air, AirBuilder, BaseAir, WindowAccess};
use p3_field::PrimeCharacteristicRing;
use p3_koala_bear::{
    GenericPoseidon2LinearLayersKoalaBear, KOALABEAR_POSEIDON2_HALF_FULL_ROUNDS as HALF_ROUNDS,
    KOALABEAR_POSEIDON2_PARTIAL_ROUNDS_16 as PARTIAL_ROUNDS,
    KOALABEAR_POSEIDON2_RC_16_EXTERNAL_FINAL, KOALABEAR_POSEIDON2_RC_16_EXTERNAL_INITIAL,
    KOALABEAR_POSEIDON2_RC_16_INTERNAL,
};
use p3_matrix::dense::RowMajorMatrix;
use p3_poseidon2_air::{Poseidon2Air, RoundConstants, generate_trace_rows, num_cols};
use p3_uni_stark::SubAirBuilder;

use crate::{
    hash::{Digest, F, TAG_NOTE, TAG_NULLIFIER, TAG_OWNER, compress, random_digest},
    note::{Note, SpendKey, limbs, note_input, nullifier_input, owner_input},
};

pub const DEPTH: usize = 32;
pub const ROWS: usize = 128;
const SPENT_ROWS: usize = 9 + DEPTH;
const NEW_ROWS: usize = 6;
const SPENT_AT: [usize; 2] = [0, SPENT_ROWS];
const NEW_AT: [usize; 2] = [2 * SPENT_ROWS, 2 * SPENT_ROWS + NEW_ROWS];
const BALANCE_AT: usize = 2 * (SPENT_ROWS + NEW_ROWS);

type HashAir =
    Poseidon2Air<F, GenericPoseidon2LinearLayersKoalaBear, 16, 3, 0, HALF_ROUNDS, PARTIAL_ROUNDS>;

const HASH_COLUMNS: usize = num_cols::<16, 3, 0, HALF_ROUNDS, PARTIAL_ROUNDS>();

// The columns next to the hash.
/// Whether the path in the tree comes from the right at this level.
const RIGHT: usize = HASH_COLUMNS;
/// The position in the tree as far as the path has shown it, 16 bits at a time.
const PATH: usize = RIGHT + 1;
/// The position in the tree, as two numbers of 16 bits.
const POSITION: usize = PATH + 1;
/// The amount of the current note.
const VALUE: usize = POSITION + 2;
/// Spent amounts minus new amounts of the notes above.
const SUM: usize = VALUE + 4;
/// The key at first, then the commitment of the spent note.
const KEPT: usize = SUM + 4;
pub const COLUMNS: usize = KEPT + 8;

/// What everyone sees of a payment, apart from the sealed notes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Public {
    /// The tree of all notes at some earlier time.
    pub root: Digest,
    pub nullifiers: [Digest; 2],
    pub commitments: [Digest; 2],
    /// Public coins that become private.
    pub value_in: u64,
    /// Private coins that become public, including the fee.
    pub value_out: u64,
    /// A hash of everything else in the payment. No rule uses it, but the
    /// proof is valid only for this one.
    pub binding: [u8; 32],
}

const PUBLIC_ROOT: usize = 0;
const PUBLIC_NULLIFIERS: [usize; 2] = [8, 16];
const PUBLIC_COMMITMENTS: [usize; 2] = [24, 32];
const PUBLIC_IN: usize = 40;
const PUBLIC_OUT: usize = 44;
const PUBLIC_BINDING: usize = 48;
const PUBLIC_VALUES: usize = PUBLIC_BINDING + 16;

impl Public {
    pub fn values(&self) -> Vec<F> {
        let mut values = self.root.to_vec();
        values.extend(self.nullifiers.iter().flatten());
        values.extend(self.commitments.iter().flatten());
        values.extend(limbs(self.value_in));
        values.extend(limbs(self.value_out));
        let pairs = self.binding.as_chunks::<2>().0;
        values.extend(pairs.iter().map(|pair| F::from_u16(u16::from_le_bytes(*pair))));
        values
    }
}

/// A note that is spent, with the way from it to the root of the tree.
#[derive(Clone)]
pub struct Spend {
    pub key: SpendKey,
    pub note: Note,
    pub position: u32,
    pub siblings: [Digest; DEPTH],
}

impl Spend {
    /// Stands in when a payment needs fewer than two notes. It has no coins, so
    /// it does not have to be in the tree.
    pub fn empty() -> Self {
        let key = SpendKey::random();
        let note = Note::new(key.owner(), 0);
        Self { key, note, position: 0, siblings: from_fn(|_| random_digest()) }
    }

    pub fn nullifier(&self) -> Digest {
        self.key.nullifier(&self.note.commitment(), self.position)
    }
}

/// Which rules apply in which row. Each field is a column with the value of
/// every row, and most are 0 or 1.
struct Schedule<T> {
    /// The left half of the next row is this row's hash.
    left_is_hash: T,
    /// The same for the right half.
    right_is_hash: T,
    /// One half of the next row is this row's hash: the next level of the tree.
    climb: T,
    /// The first level of the tree starts with the kept commitment.
    climb_first: T,
    /// The left half is the kept key.
    left_is_kept: T,
    /// Keep the same values in the next row.
    keep: T,
    /// Keep the right half of this row from the next row on.
    keep_right: T,
    /// Kinds of right halves.
    is_owner: T,
    is_note: T,
    is_nullifier: T,
    /// The amount and the position stay the same in the next row.
    same_note: T,
    /// The first 16 inputs are the bits of this part of the amount.
    range: [T; 4],
    /// 1 for a spent amount, minus 1 for a new one.
    sign: T,
    /// The path starts a new number of 16 bits here.
    path_first: T,
    /// The path goes on in the next row, where a step to the right counts this much.
    path_next: T,
    path_weight: T,
    /// The path has shown this half of the position.
    path_done: [T; 2],
    is_root: T,
    /// The hash of this row is public.
    is_public_nullifier: [T; 2],
    is_public_commitment: [T; 2],
    is_balance: T,
}

impl<T> Schedule<T> {
    fn build(mut column: impl FnMut() -> T) -> Self {
        Self {
            left_is_hash: column(),
            right_is_hash: column(),
            climb: column(),
            climb_first: column(),
            left_is_kept: column(),
            keep: column(),
            keep_right: column(),
            is_owner: column(),
            is_note: column(),
            is_nullifier: column(),
            same_note: column(),
            range: from_fn(|_| column()),
            sign: column(),
            path_first: column(),
            path_next: column(),
            path_weight: column(),
            path_done: from_fn(|_| column()),
            is_root: column(),
            is_public_nullifier: from_fn(|_| column()),
            is_public_commitment: from_fn(|_| column()),
            is_balance: column(),
        }
    }

    /// In the order in which `build` asks for them.
    fn columns(self) -> Vec<T> {
        let mut columns = vec![
            self.left_is_hash,
            self.right_is_hash,
            self.climb,
            self.climb_first,
            self.left_is_kept,
            self.keep,
            self.keep_right,
            self.is_owner,
            self.is_note,
            self.is_nullifier,
            self.same_note,
        ];
        columns.extend(self.range);
        columns.extend([self.sign, self.path_first, self.path_next, self.path_weight]);
        columns.extend(self.path_done);
        columns.push(self.is_root);
        columns.extend(self.is_public_nullifier);
        columns.extend(self.is_public_commitment);
        columns.push(self.is_balance);
        columns
    }
}

fn schedule() -> Schedule<Vec<F>> {
    let mut s = Schedule::build(|| vec![F::ZERO; ROWS]);
    for (i, at) in SPENT_AT.into_iter().enumerate() {
        s.is_owner[at] = F::ONE;
        s.left_is_kept[at] = F::ONE;
        s.left_is_kept[at + 3] = F::ONE;
        for row in [at, at + 1, at + 3] {
            s.left_is_hash[row] = F::ONE;
        }
        s.right_is_hash[at + 2] = F::ONE;
        s.is_note[at + 1] = F::ONE;
        s.sign[at + 1] = F::ONE;
        s.is_nullifier[at + 4] = F::ONE;
        s.is_public_nullifier[i][at + 4] = F::ONE;
        for row in at..at + SPENT_ROWS - 1 {
            s.same_note[row] = F::ONE;
        }
        for row in (at..at + 3).chain(at + 4..at + 9) {
            s.keep[row] = F::ONE;
        }
        s.keep_right[at + 3] = F::ONE;
        for part in 0..4 {
            s.range[part][at + 5 + part] = F::ONE;
        }
        for level in 0..DEPTH {
            let row = at + 9 + level;
            if level == 0 {
                s.climb_first[row] = F::ONE;
            } else {
                s.climb[row - 1] = F::ONE;
            }
            if level % 16 == 0 {
                s.path_first[row] = F::ONE;
            } else {
                s.path_next[row - 1] = F::ONE;
                s.path_weight[row - 1] = F::from_u32(1 << (level % 16));
            }
            if level % 16 == 15 {
                s.path_done[level / 16][row] = F::ONE;
            }
        }
        s.is_root[at + SPENT_ROWS - 1] = F::ONE;
    }
    for (i, at) in NEW_AT.into_iter().enumerate() {
        s.is_note[at] = F::ONE;
        s.sign[at] = F::NEG_ONE;
        s.left_is_hash[at] = F::ONE;
        s.is_public_commitment[i][at + 1] = F::ONE;
        for row in at..at + NEW_ROWS - 1 {
            s.same_note[row] = F::ONE;
        }
        for part in 0..4 {
            s.range[part][at + 2 + part] = F::ONE;
        }
    }
    s.is_balance[BALANCE_AT] = F::ONE;
    s
}

pub struct PaymentAir {
    hash: HashAir,
    schedule: Vec<Vec<F>>,
}

fn round_constants() -> RoundConstants<F, 16, HALF_ROUNDS, PARTIAL_ROUNDS> {
    RoundConstants::new(
        KOALABEAR_POSEIDON2_RC_16_EXTERNAL_INITIAL,
        KOALABEAR_POSEIDON2_RC_16_INTERNAL,
        KOALABEAR_POSEIDON2_RC_16_EXTERNAL_FINAL,
    )
}

impl Default for PaymentAir {
    fn default() -> Self {
        Self { hash: HashAir::new(round_constants()), schedule: schedule().columns() }
    }
}

impl BaseAir<F> for PaymentAir {
    fn width(&self) -> usize {
        COLUMNS
    }

    fn num_public_values(&self) -> usize {
        PUBLIC_VALUES
    }

    fn num_periodic_columns(&self) -> usize {
        self.schedule.len()
    }

    fn periodic_columns(&self) -> Cow<'_, [Vec<F>]> {
        Cow::Borrowed(&self.schedule)
    }
}

impl<AB: AirBuilder<F = F>> Air<AB> for PaymentAir {
    fn eval(&self, builder: &mut AB) {
        self.hash.eval(&mut SubAirBuilder::<AB, HashAir, AB::Var>::new(builder, 0..HASH_COLUMNS));

        let main = builder.main();
        let now = |column: usize| -> AB::Expr { main.current_slice()[column].into() };
        let next = |column: usize| -> AB::Expr { main.next_slice()[column].into() };
        // The last 16 columns of the hash are the state at its end.
        let hash = |i: usize| now(HASH_COLUMNS - 16 + i) + now(i);
        let public: Vec<AB::Expr> =
            builder.public_values().iter().map(|&value| value.into()).collect();
        let periodic: Vec<AB::Expr> =
            builder.periodic_values().iter().map(|&value| value.into()).collect();
        let mut periodic = periodic.into_iter();
        let s = Schedule::build(|| periodic.next().expect("one value for every column"));
        let one = AB::Expr::ONE;

        builder.assert_bool(now(RIGHT));
        for i in 0..8 {
            // What a hash takes in.
            builder.assert_zero(s.left_is_hash.clone() * (next(i) - hash(i)));
            builder.assert_zero(s.right_is_hash.clone() * (next(8 + i) - hash(i)));
            builder.assert_zero(s.left_is_kept.clone() * (now(i) - now(KEPT + i)));
            let either = |right: AB::Expr, a: AB::Expr, b: AB::Expr| {
                (one.clone() - right.clone()) * a + right * b
            };
            builder.assert_zero(
                s.climb.clone() * either(next(RIGHT), next(i) - hash(i), next(8 + i) - hash(i)),
            );
            builder.assert_zero(
                s.climb_first.clone()
                    * either(now(RIGHT), now(i) - now(KEPT + i), now(8 + i) - now(KEPT + i)),
            );
            builder.assert_zero(s.keep.clone() * (next(KEPT + i) - now(KEPT + i)));
            builder.assert_zero(s.keep_right.clone() * (next(KEPT + i) - now(8 + i)));

            // What a hash results in.
            for note in 0..2 {
                let nullifier = public[PUBLIC_NULLIFIERS[note] + i].clone();
                builder.assert_zero(s.is_public_nullifier[note].clone() * (hash(i) - nullifier));
                let commitment = public[PUBLIC_COMMITMENTS[note] + i].clone();
                builder.assert_zero(s.is_public_commitment[note].clone() * (hash(i) - commitment));
            }
            // The four parts are below 2^16, so their sum is 0 only if all are.
            let value = (0..4).map(|part| now(VALUE + part)).sum::<AB::Expr>();
            builder.assert_zero(
                s.is_root.clone() * value * (hash(i) - public[PUBLIC_ROOT + i].clone()),
            );
        }

        // The right halves that say what a hash is for.
        let mut owner: [AB::Expr; 8] = from_fn(|_| AB::Expr::ZERO);
        let mut note = owner.clone();
        let mut nullifier = owner.clone();
        owner[0] = AB::Expr::from_u32(TAG_OWNER);
        for part in 0..4 {
            note[part] = now(VALUE + part);
        }
        note[4] = AB::Expr::from_u32(TAG_NOTE);
        nullifier[0] = now(POSITION);
        nullifier[1] = now(POSITION + 1);
        nullifier[2] = AB::Expr::from_u32(TAG_NULLIFIER);
        for (selector, right) in
            [(&s.is_owner, owner), (&s.is_note, note), (&s.is_nullifier, nullifier)]
        {
            for (i, x) in right.into_iter().enumerate() {
                builder.assert_zero(selector.clone() * (now(8 + i) - x));
            }
        }

        for column in (POSITION..POSITION + 2).chain(VALUE..VALUE + 4) {
            builder.assert_zero(s.same_note.clone() * (next(column) - now(column)));
        }

        // Every part of an amount has 16 bits.
        let any_range = s.range.iter().cloned().sum::<AB::Expr>();
        for i in 0..16 {
            builder.assert_zero(any_range.clone() * now(i) * (now(i) - one.clone()));
        }
        let bits = (0..16).map(|i| now(i) * AB::Expr::from_u32(1 << i)).sum::<AB::Expr>();
        for part in 0..4 {
            builder.assert_zero(s.range[part].clone() * (bits.clone() - now(VALUE + part)));
        }

        // The path through the tree leads to the position.
        builder.assert_zero(s.path_first.clone() * (now(PATH) - now(RIGHT)));
        builder.assert_zero(
            s.path_next.clone() * (next(PATH) - now(PATH)) - s.path_weight.clone() * next(RIGHT),
        );
        for half in 0..2 {
            builder.assert_zero(s.path_done[half].clone() * (now(PATH) - now(POSITION + half)));
        }

        // Spent and public coins that come in are as many as new and public ones
        // that go out. Each part of the sum may carry over to the next one. A carry
        // is a number from -4 to 3, written with three bits.
        let carry = |part: usize| match part {
            0 | 4 => AB::Expr::ZERO,
            _ => {
                let bit = 3 * (part - 1);
                now(bit) + now(bit + 1) * AB::Expr::TWO + now(bit + 2) * AB::Expr::from_u8(4)
                    - AB::Expr::from_u8(4)
            }
        };
        for bit in 0..9 {
            builder.assert_zero(s.is_balance.clone() * now(bit) * (now(bit) - one.clone()));
        }
        for part in 0..4 {
            let sum = now(SUM + part);
            builder.when_first_row().assert_zero(sum.clone());
            builder
                .when_transition()
                .assert_zero(next(SUM + part) - sum.clone() - s.sign.clone() * now(VALUE + part));
            builder.assert_zero(
                s.is_balance.clone()
                    * (sum + public[PUBLIC_IN + part].clone() + carry(part)
                        - public[PUBLIC_OUT + part].clone()
                        - carry(part + 1) * AB::Expr::from_u32(1 << 16)),
            );
        }
    }
}

struct Row {
    left: Digest,
    right: Digest,
    /// The columns from `RIGHT` to `VALUE`, and then `KEPT`.
    step_right: bool,
    path: u32,
    position: u32,
    value: u64,
    kept: Digest,
    sign: F,
}

impl Row {
    fn new(left: Digest, right: Digest, value: u64) -> Self {
        let (step_right, path, position, sign) = (false, 0, 0, F::ZERO);
        Self { left, right, step_right, path, position, value, kept: random_digest(), sign }
    }
}

/// The bits of each part of the amount.
fn range_rows(value: u64) -> impl Iterator<Item = Row> {
    (0..4).map(move |part| {
        let bits: [F; 16] = from_fn(|i| F::from_bool(value >> (16 * part + i) & 1 == 1));
        let (left, right) = bits.split_at(8);
        Row::new(left.try_into().expect("8"), right.try_into().expect("8"), value)
    })
}

fn spent_rows(spend: &Spend) -> Vec<Row> {
    let Spend { key, note, position, siblings } = spend;
    let value = note.value;
    let commitment = note.commitment();
    let mut rows = vec![
        Row::new(key.0, owner_input(), value),
        Row::new(note.owner, note_input(value), value),
        Row::new(compress(&note.owner, &note_input(value)), note.random, value),
        Row::new(key.0, commitment, value),
        Row::new(compress(&key.0, &commitment), nullifier_input(*position), value),
    ];
    rows.extend(range_rows(value));
    for (i, row) in rows.iter_mut().enumerate() {
        row.kept = if i < 4 { key.0 } else { commitment };
    }
    rows[1].sign = F::ONE;

    let mut hash = commitment;
    let mut path = 0;
    for (level, sibling) in siblings.iter().enumerate() {
        let right = position >> level & 1 == 1;
        if level % 16 == 0 {
            path = 0;
        }
        path += u32::from(right) << (level % 16);
        let (a, b) = if right { (*sibling, hash) } else { (hash, *sibling) };
        let mut row = Row::new(a, b, value);
        row.step_right = right;
        row.path = path;
        if level == 0 {
            row.kept = commitment;
        }
        rows.push(row);
        hash = compress(&a, &b);
    }
    for row in &mut rows {
        row.position = *position;
    }
    rows
}

fn new_rows(note: &Note) -> Vec<Row> {
    let value = note.value;
    let mut rows = vec![
        Row::new(note.owner, note_input(value), value),
        Row::new(compress(&note.owner, &note_input(value)), note.random, value),
    ];
    rows[0].sign = F::NEG_ONE;
    rows.extend(range_rows(value));
    rows
}

/// The carries of the sum, as bits. `None` if the amounts do not add up.
fn balance_row(spends: &[Spend; 2], notes: &[Note; 2], public: &Public) -> Option<Row> {
    let part = |value: u64, i: usize| i64::from((value >> (16 * i)) as u16);
    let mut inputs: [F; 16] = random_digest()
        .into_iter()
        .chain(random_digest())
        .collect::<Vec<_>>()
        .try_into()
        .expect("16 numbers");
    let mut carry = 0;
    for i in 0..4 {
        let sum = part(public.value_in, i) - part(public.value_out, i)
            + spends.iter().map(|spend| part(spend.note.value, i)).sum::<i64>()
            - notes.iter().map(|note| part(note.value, i)).sum::<i64>()
            + carry;
        if sum % (1 << 16) != 0 {
            return None;
        }
        carry = sum >> 16;
        if i < 3 {
            for bit in 0..3 {
                inputs[3 * i + bit] = F::from_bool((carry + 4) >> bit & 1 == 1);
            }
        }
    }
    let (left, right) = inputs.split_at(8);
    (carry == 0).then(|| Row::new(left.try_into().expect("8"), right.try_into().expect("8"), 0))
}

/// The table for a payment. `None` if the amounts do not add up. Nothing else is
/// checked here, so wrong notes lead to a proof that nobody accepts.
pub fn table(
    spends: &[Spend; 2],
    notes: &[Note; 2],
    public: &Public,
    spare: usize,
) -> Option<RowMajorMatrix<F>> {
    let mut rows: Vec<Row> = spends.iter().flat_map(spent_rows).collect();
    rows.extend(notes.iter().flat_map(new_rows));
    rows.push(balance_row(spends, notes, public)?);
    rows.resize_with(ROWS, || Row::new(random_digest(), random_digest(), 0));

    let inputs = rows
        .iter()
        .map(|row| from_fn(|i| if i < 8 { row.left[i] } else { row.right[i - 8] }))
        .collect();
    let hashes = generate_trace_rows::<
        F,
        GenericPoseidon2LinearLayersKoalaBear,
        16,
        3,
        0,
        HALF_ROUNDS,
        PARTIAL_ROUNDS,
    >(inputs, &round_constants(), 0);

    let mut table = Vec::with_capacity((ROWS * COLUMNS) << spare);
    let mut sum = [F::ZERO; 4];
    for (row, hash) in rows.iter().zip(hashes.values.as_chunks::<HASH_COLUMNS>().0) {
        table.extend_from_slice(hash);
        table.push(F::from_bool(row.step_right));
        table.push(F::from_u32(row.path));
        table.push(F::from_u16(row.position as u16));
        table.push(F::from_u16((row.position >> 16) as u16));
        table.extend(limbs(row.value));
        table.extend(sum);
        table.extend(row.kept);
        for (sum, limb) in sum.iter_mut().zip(limbs(row.value)) {
            *sum += row.sign * limb;
        }
    }
    Some(RowMajorMatrix::new(table, COLUMNS))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, panic::catch_unwind};

    use p3_air::check_constraints;

    use super::*;

    fn climb(spend: &Spend) -> Digest {
        let mut hash = spend.note.commitment();
        for (level, sibling) in spend.siblings.iter().enumerate() {
            let right = spend.position >> level & 1 == 1;
            hash = if right { compress(sibling, &hash) } else { compress(&hash, sibling) };
        }
        hash
    }

    /// Spends notes at positions 0xDEADBEEF and one next to it.
    fn example(values: [u64; 2], new: [u64; 2]) -> ([Spend; 2], [Note; 2], Public) {
        let mut spends = values.map(|value| {
            let mut spend = Spend::empty();
            spend.note.value = value;
            spend
        });
        spends[0].position = 0xDEAD_BEEF;
        spends[1].position = 0xDEAD_BEEE;
        spends[1].siblings = spends[0].siblings;
        spends[0].siblings[0] = spends[1].note.commitment();
        spends[1].siblings[0] = spends[0].note.commitment();
        let root = climb(&spends[0]);
        assert_eq!(root, climb(&spends[1]));
        let notes = new.map(|value| Note::new(SpendKey::random().owner(), value));
        let public = public(root, &spends, &notes);
        (spends, notes, public)
    }

    fn public(root: Digest, spends: &[Spend; 2], notes: &[Note; 2]) -> Public {
        Public {
            root,
            nullifiers: spends.each_ref().map(Spend::nullifier),
            commitments: notes.each_ref().map(Note::commitment),
            value_in: 0,
            value_out: 0,
            binding: [7; 32],
        }
    }

    fn holds(table: &RowMajorMatrix<F>, public: &Public) -> bool {
        let values = public.values();
        catch_unwind(|| check_constraints(&PaymentAir::default(), table, &values)).is_ok()
    }

    /// Changes one input and computes the rest of the row's hash anew.
    fn change_input(table: &RowMajorMatrix<F>, row: usize, column: usize) -> RowMajorMatrix<F> {
        let mut table = table.clone();
        let start = row * COLUMNS;
        table.values[start + column] += F::ONE;
        let inputs: [F; 16] = from_fn(|i| table.values[start + i]);
        let hash = generate_trace_rows::<
            F,
            GenericPoseidon2LinearLayersKoalaBear,
            16,
            3,
            0,
            HALF_ROUNDS,
            PARTIAL_ROUNDS,
        >(vec![inputs], &round_constants(), 0);
        table.values[start..start + HASH_COLUMNS].copy_from_slice(&hash.values);
        table
    }

    #[test]
    fn honest_payments_hold() {
        for (values, new) in [
            ([5, 7], [12, 0]),
            ([u64::MAX, 0], [u64::MAX - 1, 1]),
            ([1 << 16, 1 << 48], [(1 << 48) + 1, (1 << 16) - 1]),
            ([0, 0], [0, 0]),
        ] {
            let (spends, notes, public) = example(values, new);
            assert!(holds(&table(&spends, &notes, &public, 0).unwrap(), &public));
        }
    }

    #[test]
    fn public_coins_count() {
        let (spends, notes, mut public) = example([5, 7], [100, 2]);
        (public.value_in, public.value_out) = (99, 9);
        let table = table(&spends, &notes, &public, 0).unwrap();
        assert!(holds(&table, &public));
        public.value_out = 10;
        assert!(!holds(&table, &public));
        (public.value_in, public.value_out) = (98, 9);
        assert!(!holds(&table, &public));
    }

    /// Every number in the table that a cheater could change without breaking a
    /// rule. Anything here that is not expected would be a hole.
    #[test]
    fn nothing_that_matters_can_be_changed() {
        let (spends, notes, public) = example([500, 7 << 40], [(7 << 40) + 499, 1]);
        let table = table(&spends, &notes, &public, 0).unwrap();
        assert!(holds(&table, &public));

        let mut free = BTreeSet::new();
        for row in 0..=BALANCE_AT {
            for column in (0..16).chain(RIGHT..COLUMNS) {
                let changed = if column < 16 {
                    change_input(&table, row, column)
                } else {
                    let mut changed = table.clone();
                    changed.values[row * COLUMNS + column] += F::ONE;
                    changed
                };
                if holds(&changed, &public) {
                    free.insert((row, column));
                }
            }
        }

        let mut expected = BTreeSet::new();
        for row in 0..=BALANCE_AT {
            let spent = SPENT_AT.iter().find(|&&at| (at..at + SPENT_ROWS).contains(&row));
            let in_path = spent.is_some_and(|at| row >= at + 9);
            // The steps are only used in the tree.
            if !in_path {
                expected.extend([(row, RIGHT), (row, PATH)]);
            }
            // The kept key or commitment ends with the first level of the tree.
            if spent.is_none_or(|at| row > at + 9) {
                expected.extend((KEPT..KEPT + 8).map(|column| (row, column)));
            }
            if row == BALANCE_AT {
                expected.extend((9..16).map(|column| (row, column)));
                expected.extend((POSITION..SUM).map(|column| (row, column)));
            }
        }
        let surprises: Vec<_> = free.symmetric_difference(&expected).collect();
        assert!(surprises.is_empty(), "{surprises:?}");
    }

    #[test]
    fn any_change_of_the_public_values_breaks_a_rule() {
        let (spends, notes, public) = example([5, 7], [12, 0]);
        let table = table(&spends, &notes, &public, 0).unwrap();
        for i in 0..PUBLIC_BINDING {
            let mut values = public.values();
            values[i] += F::ONE;
            let air = PaymentAir::default();
            assert!(catch_unwind(|| check_constraints(&air, &table, &values)).is_err(), "{i}");
        }
    }

    #[test]
    fn a_note_outside_the_tree_cannot_be_spent() {
        let (mut spends, notes, honest) = example([5, 7], [12, 0]);
        spends[0].siblings[31] = random_digest();
        let public = public(honest.root, &spends, &notes);
        assert!(!holds(&table(&spends, &notes, &public, 0).unwrap(), &public));
    }

    #[test]
    fn only_the_owner_can_spend() {
        let (mut spends, notes, honest) = example([5, 7], [12, 0]);
        spends[1].key = SpendKey::random();
        let public = public(honest.root, &spends, &notes);
        assert!(!holds(&table(&spends, &notes, &public, 0).unwrap(), &public));
    }

    /// The nullifier depends on the position, so a wrong one would allow spending
    /// the same note again.
    #[test]
    fn the_position_cannot_be_made_up() {
        let (spends, notes, honest) = example([5, 7], [12, 0]);
        let mut wrong = spends.clone();
        wrong[0].position ^= 1 << 20;
        let public = public(honest.root, &wrong, &notes);
        let mut mixed = table(&wrong, &notes, &public, 0).unwrap();
        assert!(!holds(&mixed, &public));
        // The same, but with the true path.
        let right = table(&spends, &notes, &public, 0).unwrap();
        for row in 9..SPENT_ROWS {
            let start = row * COLUMNS;
            mixed.values[start..start + POSITION]
                .copy_from_slice(&right.values[start..start + POSITION]);
        }
        assert!(!holds(&mixed, &public));
    }

    /// An amount below zero would allow a second one that is too large.
    #[test]
    fn amounts_below_zero_are_refused() {
        let (spends, mut notes, mut public) = example([5, 7], [12, 0]);
        notes[1].value = 1;
        public.commitments[1] = notes[1].commitment();
        let mut forged = table(&spends, &[notes[0], Note { value: 0, ..notes[1] }], &public, 0)
            .expect("the amounts of this one add up");
        assert!(!holds(&forged, &public));
        // Write minus one as the lowest part of the second amount.
        let at = NEW_AT[1];
        for row in at..at + NEW_ROWS {
            forged.values[row * COLUMNS + VALUE] = F::NEG_ONE;
        }
        assert!(!holds(&forged, &public));
    }
}
