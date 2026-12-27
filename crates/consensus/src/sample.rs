//! Which old headers a new node checks in full.
//!
//! The mining hash takes a home computer about 20 milliseconds to check, so
//! doing that for years of headers would take days or weeks. A new node checks the cheap
//! parts of every header, and the mining hash of a random sample. This idea is
//! from FlyClient (Bünz, Kiffer, Luu and Zamani, 2020).
//!
//! To pass off a false chain as the heaviest, an attacker has to make up much of
//! the work since it left the real one, be that years or an hour ago. So the
//! sample is the denser the closer a header is to the tip. Take any stretch that
//! ends at the tip. If a fraction f of the work in it is made up, the chance that
//! none of that is in the sample is at most (1 - f)^[`DENSITY`], wherever the
//! attacker puts it. For a half, that is 1 in 10^30, and for a tenth 1 in 38,000.
//!
//! The tip is not known until the end. So each header gets its random number at
//! once, which says how far the tip can move on until the header is left out.

use std::{cmp::Reverse, collections::BinaryHeap};

use primitive_types::{U256, U512};

/// How many headers are in the sample for each factor of about 2.7 (e) in the
/// distance from the tip. The latest `DENSITY` blocks are all in it. For a year of blocks, that
/// makes about 1,400 headers.
pub const DENSITY: u64 = 100;

struct Entry<T> {
    /// The item stays until the chain has more work than this.
    until: U512,
    item: T,
}

impl<T> PartialEq for Entry<T> {
    fn eq(&self, other: &Self) -> bool {
        self.until == other.until
    }
}

impl<T> Eq for Entry<T> {}

impl<T> PartialOrd for Entry<T> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for Entry<T> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.until.cmp(&other.until)
    }
}

/// A random sample of a growing chain.
pub struct Sample<T> {
    entries: BinaryHeap<Reverse<Entry<T>>>,
}

impl<T> Default for Sample<T> {
    fn default() -> Self {
        Self { entries: BinaryHeap::new() }
    }
}

impl<T> Sample<T> {
    /// Offers the next item, which stands for `work`. `total` is the work of the
    /// whole chain including it. `random` must be a secret random number, or an
    /// attacker could tell what will be checked.
    pub fn offer(&mut self, item: impl FnOnce() -> T, work: U256, total: U256, random: u64) {
        // An item at distance d from the tip is in the sample if
        // random / 2^64 < DENSITY × work / d.
        let reach = (work.full_mul(DENSITY.into()) << 64) / (U512::from(random) + 1);
        let total = U512::from(total);
        let until = total.saturating_add(reach);
        self.entries.push(Reverse(Entry { until, item: item() }));
        while self.entries.peek().is_some_and(|Reverse(entry)| entry.until <= total) {
            self.entries.pop();
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().map(|Reverse(entry)| &entry.item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SplitMix64.
    fn random(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn sample(works: impl Iterator<Item = u64>, state: &mut u64) -> Vec<usize> {
        let mut sample = Sample::default();
        let mut total = U256::zero();
        for (number, work) in works.enumerate() {
            total += work.into();
            sample.offer(|| number, work.into(), total, random(state));
        }
        let mut chosen: Vec<_> = sample.iter().copied().collect();
        chosen.sort_unstable();
        chosen
    }

    #[test]
    fn is_denser_near_the_tip() {
        const COUNT: usize = 1 << 18;
        let chosen = sample(std::iter::repeat_n(1 << 30, COUNT), &mut 1);
        let within = |from: usize, to: usize| {
            chosen.iter().filter(|number| (from..to).contains(&(COUNT - 1 - **number))).count()
        };
        assert_eq!(within(0, DENSITY as usize), DENSITY as usize);
        // ln 2 × 100 = 69 on average, with a standard deviation of about 8.
        for far in 8..18 {
            let count = within(1 << (far - 1), 1 << far);
            assert!((35..105).contains(&count), "{far}: {count}");
        }
        assert!(chosen.len() < 1_100, "{}", chosen.len());
    }

    /// A few hard headers count as much as many easy ones with the same work.
    #[test]
    fn follows_the_work() {
        let mut state = 2;
        let mut hard = 0;
        for _ in 0..300 {
            // One header has a tenth of the work up to it, and as much work as
            // it has comes ten times after it.
            let works = (0..1_100).map(|number| if number == 99 { 1_000 } else { 10 });
            hard += usize::from(sample(works, &mut state).contains(&99));
        }
        assert_eq!(hard, 300);
        // Now a chance of 100 × 10 / 100,000 for each easy header at that
        // distance, and of 100 × 200 / 100,000 for the harder one.
        let (mut easy, mut hard) = (0, 0);
        for _ in 0..300 {
            let works = (0..10_020).map(|number| if number == 10 { 200 } else { 10 });
            let chosen = sample(works, &mut state);
            easy += chosen.iter().filter(|number| **number < 10).count();
            hard += usize::from(chosen.contains(&10));
        }
        assert!((10..55).contains(&easy), "{easy}");
        assert!((35..90).contains(&hard), "{hard}");
    }
}
