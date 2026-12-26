//! Decides which coins a payment spends and where the change goes.
//!
//! # Finding everything again
//!
//! A backup phrase says nothing about how many addresses were used. After a
//! loss, the wallet works out one address after the other, asks a node which of
//! them have coins, and gives up after [`GAP`] in a row without any. An address
//! that was emptied looks the same as one that was never used. So after hundreds
//! of payments, the only coins might be hundreds of addresses away.
//!
//! To prevent that, a payment that would leave too long a gap also pays the
//! smallest possible amount to an address of the wallet in between. Such markers
//! are never spent. One is needed for about every hundred payments.

use std::collections::{BTreeMap, BTreeSet};

use thiserror::Error;
use zero1_core::{
    address::Address,
    amount::Amount,
    encoding::Encode,
    transaction::{
        MAX_TX_COINS, MAX_WITNESSES, PRIMARY_WITNESS_BYTES, Transaction, TxOutput,
        distinct_addresses,
    },
    validation::MAX_TX_BYTES,
};
use zero1_node::control::Coin;
use zero1_pool::{FeeRate, room_for};

/// An address with coins or a marker is at most this many places after the one
/// before it, and the first one is among the first so many.
pub const GAP: usize = 100;

/// What an input adds to the size of a payment.
const INPUT_BYTES: usize = 36;
const OUTPUT_BYTES: usize = 41;

/// The amount that makes a coin a marker.
pub fn marker() -> Amount {
    Amount::from_units(1).expect("far below the cap")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Pay(Address, Amount),
    /// Sends all that can be spent, minus the fee.
    PayAll(Address),
    /// Turns as many coins as possible into one, at this address of the wallet.
    Combine(Address),
}

/// What the wallet has.
pub struct Funds<'a> {
    /// What can be spent now.
    pub coins: &'a [Coin],
    /// Places of addresses that have, or will have, other coins or a marker.
    pub kept: &'a BTreeSet<usize>,
    /// The wallet's addresses in order. All that were used, and at least one
    /// more.
    pub addresses: &'a [Address],
    /// How many of them were used. The next one gets the change.
    pub used: usize,
}

/// A payment that is not signed yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub payment: Transaction,
    pub spent: Vec<TxOutput>,
    /// What arrives at the target.
    pub amount: Amount,
    pub fee: Amount,
    /// Whether the next address is used up.
    pub uses_next: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum PlanError {
    #[error("there is nothing to send")]
    Nothing,
    #[error("this takes {needed} coins with the fee, and only {available} can be spent now")]
    NotEnough { needed: Amount, available: Amount },
    #[error(
        "this would take more coins than fit in one payment. The most that can be sent at once \
         is about {possible}. The command \"combine\" joins small coins into larger ones"
    )]
    TooManyCoins { possible: Amount },
    #[error("there are no coins to combine")]
    NothingToCombine,
}

/// Where markers are needed so that nobody who looks through the addresses up to
/// `end` (not included) comes across a longer gap than allowed.
pub fn missing_markers(funded: &BTreeSet<usize>, end: usize) -> Vec<usize> {
    let mut markers = Vec::new();
    // The place after the last one that has something.
    let mut next = 0;
    for place in funded.range(..end).copied().chain(end.checked_sub(1)) {
        while place - next.min(place) >= GAP {
            markers.push(next + GAP - 1);
            next += GAP;
        }
        if funded.contains(&place) {
            next = place + 1;
        }
    }
    markers
}

pub fn plan(funds: &Funds<'_>, target: Target, rate: FeeRate) -> Result<Plan, PlanError> {
    let planner = Planner::new(funds, target, rate);
    match target {
        Target::Pay(_, amount) => planner.pay(amount),
        Target::PayAll(_) => planner.pay_all(),
        Target::Combine(_) => planner.combine(),
    }
}

struct Planner<'a> {
    funds: &'a Funds<'a>,
    places: BTreeMap<Address, usize>,
    /// How many spendable coins each address has.
    counts: BTreeMap<usize, usize>,
    target: Target,
    rate: FeeRate,
}

fn sum<'c>(coins: impl IntoIterator<Item = &'c Coin>) -> Amount {
    let amounts = coins.into_iter().map(|coin| coin.entry.output.amount);
    Amount::checked_sum(amounts).expect("there are never more coins than the cap")
}

impl<'a> Planner<'a> {
    fn new(funds: &'a Funds<'a>, target: Target, rate: FeeRate) -> Self {
        let places: BTreeMap<_, _> =
            funds.addresses.iter().enumerate().map(|(place, address)| (*address, place)).collect();
        let mut counts = BTreeMap::new();
        for coin in funds.coins {
            *counts.entry(places[&coin.entry.output.address]).or_default() += 1;
        }
        Self { funds, places, counts, target, rate }
    }

    /// Spends whole addresses, those with the most coins first. So few
    /// signatures are needed, and little is left at addresses whose key is
    /// public from then on. If that does not fit, the largest coins do,
    /// and also if that is much cheaper.
    fn pay(&self, amount: Amount) -> Result<Plan, PlanError> {
        if amount == Amount::ZERO {
            return Err(PlanError::Nothing);
        }
        let mut largest: Vec<&Coin> = self.funds.coins.iter().collect();
        largest.sort_by_key(|coin| (std::cmp::Reverse(coin.entry.output.amount), coin.outpoint));
        let by_address = self.by_address(|total| std::cmp::Reverse(total.units()));

        let available = sum(self.funds.coins);
        let (mut possible, mut needed) = (Amount::ZERO, Amount::ZERO);
        let mut left_out = false;
        let mut best: Option<Plan> = None;
        for order in [by_address, largest] {
            let mut chosen = Vec::new();
            for coin in order {
                if !self.push_if_it_fits(&mut chosen, coin) {
                    left_out = true;
                    continue;
                }
                if sum(chosen.iter().copied()) < amount {
                    continue;
                }
                match self.build(&chosen, Some(amount)) {
                    Ok(plan) => {
                        // Hundreds of small coins can take up more room than one
                        // more signature.
                        if best.as_ref().is_none_or(|best| plan.fee.units() < best.fee.units() / 2)
                        {
                            best = Some(self.with_free_coins(&chosen, amount).unwrap_or(plan));
                        }
                        break;
                    }
                    Err(error) => needed = needed.max(error),
                }
            }
            possible = possible.max(self.most(&chosen));
        }
        if let Some(plan) = best {
            return Ok(plan);
        }
        if left_out && available >= needed.max(amount) {
            return Err(PlanError::TooManyCoins { possible });
        }
        if needed == Amount::ZERO {
            // Not even without a fee. Say what a small payment would take.
            let fee = self.rate.fee(room_for(self.bytes(1, 1), 3));
            needed = amount.checked_add(fee).unwrap_or(amount);
        }
        Err(PlanError::NotEnough { needed, available })
    }

    fn pay_all(&self) -> Result<Plan, PlanError> {
        let mut chosen = Vec::new();
        let mut left_out = false;
        for coin in self.by_address(|total| std::cmp::Reverse(total.units())) {
            left_out |= !self.push_if_it_fits(&mut chosen, coin);
        }
        if left_out {
            return Err(PlanError::TooManyCoins { possible: self.most(&chosen) });
        }
        if chosen.is_empty() {
            return Err(PlanError::Nothing);
        }
        let available = sum(self.funds.coins);
        self.build(&chosen, None).map_err(|needed| PlanError::NotEnough { needed, available })
    }

    /// Starts with the addresses that have the least.
    fn combine(&self) -> Result<Plan, PlanError> {
        let mut chosen = Vec::new();
        for coin in self.by_address(|total| total.units()) {
            self.push_if_it_fits(&mut chosen, coin);
        }
        if chosen.len() < 2 {
            return Err(PlanError::NothingToCombine);
        }
        self.build(&chosen, None).map_err(|_| PlanError::NothingToCombine)
    }

    /// All coins, those of each address together.
    fn by_address<K: Ord>(&self, key: impl Fn(Amount) -> K) -> Vec<&'a Coin> {
        let mut groups: BTreeMap<Address, Vec<&Coin>> = BTreeMap::new();
        for coin in self.funds.coins {
            groups.entry(coin.entry.output.address).or_default().push(coin);
        }
        let mut groups: Vec<_> = groups.into_values().collect();
        groups.sort_by_key(|coins| key(sum(coins.iter().copied())));
        for coins in &mut groups {
            coins.sort_by_key(|coin| std::cmp::Reverse(coin.entry.output.amount));
        }
        groups.concat()
    }

    /// The size of a signed payment, with as many outputs as could be needed.
    fn bytes(&self, inputs: usize, owners: usize) -> usize {
        let header = 2 + 3 * 4;
        header
            + inputs * INPUT_BYTES
            + self.max_outputs() * OUTPUT_BYTES
            + owners * PRIMARY_WITNESS_BYTES
    }

    /// The target, the change and markers.
    fn max_outputs(&self) -> usize {
        3 + self.funds.used / GAP
    }

    fn push_if_it_fits<'c>(&self, chosen: &mut Vec<&'c Coin>, coin: &'c Coin) -> bool {
        if chosen.len() + 1 + self.max_outputs() > MAX_TX_COINS {
            return false;
        }
        let owner = |coin: &Coin| coin.entry.output.address;
        let mut owners: BTreeSet<_> = chosen.iter().map(|coin| owner(coin)).collect();
        owners.insert(owner(coin));
        let inputs = chosen.len() + 1;
        let fits =
            owners.len() <= MAX_WITNESSES && self.bytes(inputs, owners.len()) <= MAX_TX_BYTES;
        if fits {
            chosen.push(coin);
        }
        fits
    }

    /// The most that these coins can pay to someone.
    fn most(&self, chosen: &[&Coin]) -> Amount {
        self.build(chosen, None).map_or(Amount::ZERO, |plan| plan.amount)
    }

    /// Adds more coins of the same addresses for as long as that takes up no
    /// more room in a block. That saves signing for them another time.
    fn with_free_coins(&self, chosen: &[&Coin], amount: Amount) -> Option<Plan> {
        let owners: BTreeSet<_> = chosen.iter().map(|coin| coin.entry.output.address).collect();
        let used: BTreeSet<_> = chosen.iter().map(|coin| coin.outpoint).collect();
        let worth = self.rate.fee(INPUT_BYTES as u64);
        let mut chosen = chosen.to_vec();
        for coin in self.funds.coins {
            let output = coin.entry.output;
            if !owners.contains(&output.address)
                || used.contains(&coin.outpoint)
                || output.amount <= worth
            {
                continue;
            }
            let bytes = self.bytes(chosen.len() + 1, owners.len());
            let coins = chosen.len() + 1 + self.max_outputs();
            if room_for(bytes, coins) > bytes as u64 || !self.push_if_it_fits(&mut chosen, coin) {
                break;
            }
        }
        self.build(&chosen, Some(amount)).ok()
    }

    /// Puts a payment together. Without an `amount`, everything goes to the
    /// target. The error is how much would be needed.
    fn build(&self, chosen: &[&Coin], amount: Option<Amount>) -> Result<Plan, Amount> {
        let mut funded = self.funds.kept.clone();
        let mut counts = self.counts.clone();
        for coin in chosen {
            let count = counts.get_mut(&self.places[&coin.entry.output.address]);
            *count.expect("each coin was counted") -= 1;
        }
        funded.extend(counts.iter().filter(|(_, count)| **count > 0).map(|(place, _)| *place));
        let (Target::Pay(to, _) | Target::PayAll(to) | Target::Combine(to)) = self.target;
        let to_place = self.places.get(&to).copied();
        funded.extend(to_place);
        let total = sum(chosen.iter().copied());

        if let Some(amount) = amount {
            let next = self.funds.used;
            let mut funded = funded.clone();
            funded.insert(next);
            let markers = missing_markers(&funded, next + 1);
            let (payment, fee) = self.assemble(chosen, to, amount, Some(next), &markers);
            let taken = [amount, fee, sum_of(markers.len())];
            let taken = Amount::checked_sum(taken).unwrap_or(zero1_core::amount::MAX_SUPPLY);
            if let Some(change) = total.checked_sub(taken).filter(|change| *change > marker()) {
                return Ok(self.finish(chosen, payment, amount, fee, Some((next, change))));
            }
        }
        // Without change.
        let end = self.funds.used.max(to_place.map_or(0, |place| place + 1));
        let markers = missing_markers(&funded, end);
        let wanted = amount.unwrap_or(marker());
        let (payment, fee) = self.assemble(chosen, to, wanted, None, &markers);
        let others = fee.checked_add(sum_of(markers.len())).expect("fees are small");
        let needed = wanted.checked_add(others).unwrap_or(zero1_core::amount::MAX_SUPPLY);
        let Some(rest) = total.checked_sub(others).filter(|_| needed <= total) else {
            return Err(needed);
        };
        // What is too little to be worth an output goes to the miner.
        let amount = amount.unwrap_or(rest);
        let fee = fee.checked_add(rest.checked_sub(amount).expect("checked above"));
        Ok(self.finish(chosen, payment, amount, fee.expect("below the total"), None))
    }

    /// A payment with the right outputs, but not yet the right amounts, and the
    /// fee that it takes.
    fn assemble(
        &self,
        chosen: &[&Coin],
        to: Address,
        amount: Amount,
        change: Option<usize>,
        markers: &[usize],
    ) -> (Transaction, Amount) {
        let output = |address, amount| TxOutput { address, amount };
        let mut outputs = vec![output(to, amount)];
        outputs.extend(change.map(|place| output(self.funds.addresses[place], Amount::ZERO)));
        outputs.extend(markers.iter().map(|at| output(self.funds.addresses[*at], marker())));
        let payment =
            Transaction::payment(chosen.iter().map(|coin| coin.outpoint).collect(), outputs);
        let spent: Vec<_> = chosen.iter().map(|coin| coin.entry.output).collect();
        let owners = distinct_addresses(&spent).len();
        let bytes = payment.to_bytes().len() + owners * PRIMARY_WITNESS_BYTES;
        let coins = payment.inputs.len() + payment.outputs.len();
        (payment, self.rate.fee(room_for(bytes, coins)))
    }

    fn finish(
        &self,
        chosen: &[&Coin],
        mut payment: Transaction,
        amount: Amount,
        fee: Amount,
        change: Option<(usize, Amount)>,
    ) -> Plan {
        payment.outputs[0].amount = amount;
        if let Some((_, change)) = change {
            payment.outputs[1].amount = change;
        }
        let next = self.funds.addresses.get(self.funds.used);
        let uses_next = change.is_some() || next == Some(&payment.outputs[0].address);
        // Otherwise anyone could tell the change by its place.
        payment.outputs.sort_by_key(|output| (output.address, output.amount));
        Plan {
            payment,
            spent: chosen.iter().map(|coin| coin.entry.output).collect(),
            amount,
            fee,
            uses_next,
        }
    }
}

fn sum_of(markers: usize) -> Amount {
    Amount::from_units(markers as u64).expect("far below the cap")
}

#[cfg(test)]
mod tests {
    use zero1_core::{
        amount::COIN, hash::Hash256, transaction::OutPoint, utxo::UtxoEntry,
        validation::check_payment,
    };

    use super::*;

    const RATE: FeeRate = FeeRate(20_000);

    /// A small, repeatable random number generator.
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 =
                self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963);
            (self.0 >> 33) as usize % limit
        }
    }

    fn address(number: usize) -> Address {
        let mut hash = [0; 32];
        hash[..8].copy_from_slice(&number.to_le_bytes());
        Address::from_key_hashes(&Hash256(hash), &Hash256(hash))
    }

    fn units(units: u64) -> Amount {
        Amount::from_units(units).unwrap()
    }

    fn coin(number: usize, place: usize, amount: u64) -> Coin {
        let mut source = [1; 32];
        source[..8].copy_from_slice(&number.to_le_bytes());
        let output = TxOutput { amount: units(amount), address: address(place) };
        let entry = UtxoEntry { output, created_at: 0, is_coinbase: false };
        Coin { outpoint: OutPoint { source: Hash256(source), index: 0 }, entry }
    }

    fn stranger() -> Address {
        address(usize::MAX)
    }

    struct Purse {
        coins: Vec<Coin>,
        kept: BTreeSet<usize>,
        addresses: Vec<Address>,
        used: usize,
    }

    impl Purse {
        fn new(coins: Vec<Coin>, used: usize) -> Self {
            Self {
                coins,
                kept: BTreeSet::new(),
                addresses: (0..=used).map(address).collect(),
                used,
            }
        }

        fn plan(&self, target: Target) -> Result<Plan, PlanError> {
            let Self { coins, kept, addresses, used } = self;
            let plan = plan(&Funds { coins, kept, addresses, used: *used }, target, RATE)?;
            self.check(&plan, target);
            Ok(plan)
        }

        fn check(&self, plan: &Plan, target: Target) {
            let payment = &plan.payment;
            check_payment(payment).unwrap();
            let owners = distinct_addresses(&plan.spent).len();
            let bytes = payment.to_bytes().len() + owners * PRIMARY_WITNESS_BYTES;
            assert!(bytes <= MAX_TX_BYTES && owners <= MAX_WITNESSES);
            let spent: Vec<_> = payment
                .inputs
                .iter()
                .map(|input| {
                    self.coins.iter().find(|coin| coin.outpoint == *input).unwrap().entry.output
                })
                .collect();
            assert_eq!(spent, plan.spent);
            let total = |outputs: &[TxOutput]| {
                Amount::checked_sum(outputs.iter().map(|output| output.amount)).unwrap()
            };
            let fee = total(&spent).checked_sub(total(&payment.outputs)).unwrap();
            assert_eq!(fee, plan.fee);
            let lowest = RATE.fee(room_for(bytes, payment.inputs.len() + payment.outputs.len()));
            // At most a little more, when that is not worth an output.
            assert!(fee >= lowest && fee.units() <= lowest.units() + 25_000, "{fee} {lowest}");
            let (Target::Pay(to, _) | Target::PayAll(to) | Target::Combine(to)) = target;
            assert!(payment.outputs.contains(&TxOutput { address: to, amount: plan.amount }));
            if let Target::Pay(_, amount) = target {
                assert_eq!(plan.amount, amount);
            }
        }
    }

    const NONE: [usize; 0] = [];

    #[test]
    fn markers_fill_long_gaps_only() {
        let missing =
            |funded: &[usize], end| missing_markers(&funded.iter().copied().collect(), end);
        assert_eq!(missing(&[], 0), NONE);
        assert_eq!(missing(&[], 100), NONE);
        assert_eq!(missing(&[], 101), [99]);
        assert_eq!(missing(&[], 201), [99, 199]);
        assert_eq!(missing(&[99], 100), NONE);
        assert_eq!(missing(&[100], 101), [99]);
        assert_eq!(missing(&[0, 100, 200], 201), NONE);
        assert_eq!(missing(&[0, 101], 102), [100]);
        assert_eq!(missing(&[50], 152), [150]);
        assert_eq!(missing(&[50, 400], 60), NONE);
    }

    #[test]
    fn few_addresses_are_spent_at_once() {
        // Three coins at one address, and larger ones elsewhere.
        let coins = vec![
            coin(1, 0, 4 * COIN),
            coin(2, 0, 4 * COIN),
            coin(3, 0, 4 * COIN),
            coin(4, 1, 9 * COIN),
            coin(5, 2, 7 * COIN),
        ];
        let purse = Purse::new(coins, 3);
        let plan = purse.plan(Target::Pay(stranger(), units(5 * COIN))).unwrap();
        // All coins of that address go, since they fit in the same room.
        assert_eq!(plan.spent.len(), 3);
        assert_eq!(distinct_addresses(&plan.spent), [address(0)]);
        assert!(plan.uses_next);
        let change = plan.payment.outputs.iter().find(|output| output.address == address(3));
        assert_eq!(change.unwrap().amount.units(), 7 * COIN - plan.fee.units());

        let plan = purse.plan(Target::Pay(stranger(), units(20 * COIN))).unwrap();
        assert_eq!(distinct_addresses(&plan.spent).len(), 2);
        let all = purse.plan(Target::PayAll(stranger())).unwrap();
        assert_eq!(all.amount.units(), 28 * COIN - all.fee.units());
        assert_eq!(all.payment.outputs.len(), 1);
        assert!(!all.uses_next);
    }

    #[test]
    fn exact_and_impossible_amounts() {
        let purse = Purse::new(vec![coin(1, 0, COIN)], 1);
        let all = purse.plan(Target::PayAll(stranger())).unwrap();
        // The most that is possible leaves no change, not even with a few units
        // less.
        for less in [0, 1, 2, 500] {
            let amount = units(all.amount.units() - less);
            let plan = purse.plan(Target::Pay(stranger(), amount)).unwrap();
            assert_eq!(plan.payment.outputs.len(), 1);
        }
        let more = units(all.amount.units() + 1);
        let error = purse.plan(Target::Pay(stranger(), more)).unwrap_err();
        let expected = PlanError::NotEnough { needed: units(COIN + 1), available: units(COIN) };
        assert_eq!(error, expected);
        let error = purse.plan(Target::Pay(stranger(), units(5 * COIN))).unwrap_err();
        assert!(matches!(error, PlanError::NotEnough { needed, .. } if needed > units(5 * COIN)));
        let zero = purse.plan(Target::Pay(stranger(), Amount::ZERO));
        assert_eq!(zero.unwrap_err(), PlanError::Nothing);
        let cap = purse.plan(Target::Pay(stranger(), zero1_core::amount::MAX_SUPPLY));
        assert!(matches!(cap, Err(PlanError::NotEnough { .. })));

        let empty = Purse::new(vec![], 0);
        assert_eq!(empty.plan(Target::PayAll(stranger())).unwrap_err(), PlanError::Nothing);
        assert!(matches!(
            empty.plan(Target::Pay(stranger(), units(1))),
            Err(PlanError::NotEnough { .. })
        ));
        // Less than what it costs to spend it.
        let dust = Purse::new(vec![coin(1, 0, 1_000), coin(2, 0, 1_000)], 1);
        assert!(matches!(dust.plan(Target::PayAll(stranger())), Err(PlanError::NotEnough { .. })));
        assert_eq!(
            dust.plan(Target::Combine(address(1))).unwrap_err(),
            PlanError::NothingToCombine
        );
    }

    #[test]
    fn many_small_coins_take_several_payments() {
        // A miner who always used the same address.
        let mut purse = Purse::new((0..2_000).map(|n| coin(n, 0, 84 * COIN)).collect(), 1);
        let error = purse.plan(Target::Pay(stranger(), units(100_000 * COIN))).unwrap_err();
        let PlanError::TooManyCoins { possible } = error else { panic!("{error}") };
        purse.plan(Target::Pay(stranger(), possible)).unwrap();
        assert!(possible > units(40_000 * COIN));
        assert!(purse.plan(Target::PayAll(stranger())).is_err());
        let plan = purse.plan(Target::Combine(address(1))).unwrap();
        assert!(plan.spent.len() > 450 && plan.uses_next);

        // A shop with a new address for every customer, and one large coin that
        // is worth less than all coins of another address together.
        let mut coins: Vec<_> = (0..90).map(|n| coin(n, n, COIN)).collect();
        coins.push(coin(1_000, 90, 500 * COIN));
        coins.extend((2_000..4_000).map(|n| coin(n, 91, COIN)));
        purse = Purse::new(coins, 92);
        let plan = purse.plan(Target::Pay(stranger(), units(495 * COIN))).unwrap();
        assert_eq!(distinct_addresses(&plan.spent)[0], address(90));
        let plan = purse.plan(Target::Combine(address(92))).unwrap();
        assert!((10..=MAX_WITNESSES).contains(&distinct_addresses(&plan.spent).len()));
    }

    /// Uses a wallet at random for a long time. At every moment, someone who only
    /// has the phrase finds every coin.
    #[test]
    fn everything_can_be_found_again() {
        let addresses: Vec<_> = (0..6_000).map(address).collect();
        let places: BTreeMap<_, _> = (0..).zip(&addresses).map(|(at, a)| (*a, at)).collect();
        let (mut most_markers, mut most_used, mut paid) = (0, 0, 0);
        for seed in 0..30 {
            let mut random = Random(seed);
            let mut coins: Vec<Coin> = Vec::new();
            let mut waiting: Vec<Plan> = Vec::new();
            let (mut used, mut number) = (1, 0);
            // Some wallets are used more for paying, some more to be paid.
            let habit = 1 + random.below(8);
            for _ in 0..1_500 {
                let is_marker = |coin: &&Coin| coin.entry.output.amount == marker();
                let place = |address: &Address| places.get(address).copied();
                let reserved: BTreeSet<_> =
                    waiting.iter().flat_map(|plan| plan.payment.inputs.iter().copied()).collect();
                let mut kept: BTreeSet<_> = waiting
                    .iter()
                    .flat_map(|plan| &plan.payment.outputs)
                    .filter_map(|output| place(&output.address))
                    .collect();
                kept.extend(
                    coins.iter().filter(is_marker).filter_map(|c| place(&c.entry.output.address)),
                );
                let spendable: Vec<_> = coins
                    .iter()
                    .filter(|coin| !is_marker(coin) && !reserved.contains(&coin.outpoint))
                    .copied()
                    .collect();
                let all = spendable.iter().filter_map(|c| place(&c.entry.output.address));
                let funded = all.chain(kept.iter().copied()).max().map_or(0, |last| last + 1);

                match random.below(10) {
                    0 if used - funded.min(used) < GAP => used += 1,
                    // Someone pays, maybe at an old address.
                    n if n <= habit => {
                        number += 1;
                        let at = used - 1 - random.below(used.min(GAP + 20));
                        coins.push(coin(number, at, 1 + random.below(50 * COIN as usize) as u64));
                    }
                    n => {
                        let have = sum(&spendable).units();
                        let target = match (n, random.below(12)) {
                            (_, 0) => Target::PayAll(stranger()),
                            (_, 1) => Target::Combine(addresses[used]),
                            _ => {
                                Target::Pay(stranger(), units(have / (1 + random.below(20) as u64)))
                            }
                        };
                        let purse = Purse {
                            coins: spendable,
                            kept,
                            addresses: addresses[..=used].to_vec(),
                            used,
                        };
                        if let Ok(plan) = purse.plan(target) {
                            used += usize::from(plan.uses_next);
                            waiting.push(plan);
                            paid += 1;
                        }
                    }
                }
                // Payments take effect some time later, in any order.
                while !waiting.is_empty() && random.below(3) > 0 {
                    let plan = waiting.swap_remove(random.below(waiting.len()));
                    coins.retain(|coin| !plan.payment.inputs.contains(&coin.outpoint));
                    let source = plan.payment.txid();
                    for (index, output) in (0..).zip(&plan.payment.outputs) {
                        if place(&output.address).is_some() {
                            let entry =
                                UtxoEntry { output: *output, created_at: 0, is_coinbase: false };
                            coins.push(Coin { outpoint: OutPoint { source, index }, entry });
                        }
                    }
                }

                let mut found = BTreeSet::new();
                for coin in &coins {
                    found.insert(place(&coin.entry.output.address).unwrap());
                }
                let mut next = 0;
                for place in &found {
                    assert!(place - next < GAP, "seed {seed}: {place} after {next} of {used}");
                    next = place + 1;
                }
                most_markers = most_markers.max(coins.iter().filter(is_marker).count());
                most_used = most_used.max(used);
            }
        }
        assert!(most_markers >= 3 && most_used > 500 && paid > 10_000);
        println!("{most_markers} markers, {most_used} addresses, {paid} payments");
    }
}
