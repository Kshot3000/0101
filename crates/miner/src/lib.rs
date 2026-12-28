//! Mines 0101 coins for a node on the same computer.
//!
//! The [`Miner`] asks the node what to mine and hands in what it finds. A
//! [`Crew`] of threads does the hashing, in [`Memory`] made for one mining key.

pub mod command;
mod crew;
mod memory;
mod miner;

use std::thread;

pub use crew::Crew;
pub use memory::{Memory, Mode, spare_memory};
pub use miner::{Error, Event, Miner, Settings};

/// Mining needs so much of a core that a second thread on it helps little.
pub fn cores() -> usize {
    let all = thread::available_parallelism().map_or(1, usize::from);
    sysinfo::System::physical_core_count().map_or(all, |cores| cores.clamp(1, all))
}

/// Rounds a time to something that people can picture.
pub fn duration(seconds: f64) -> String {
    let units = [(86_400.0, "days"), (3_600.0, "hours"), (60.0, "minutes")];
    let unit = units.iter().find(|(length, _)| seconds >= 2.0 * length);
    let (length, name) = unit.copied().unwrap_or((1.0, "seconds"));
    format!("{:.0} {name}", (seconds / length).max(2.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_easy_to_read() {
        let times = [0.2, 90.0, 121.0, 7_199.0, 7_200.0, 1e6].map(duration);
        let expected =
            ["2 seconds", "90 seconds", "2 minutes", "120 minutes", "2 hours", "12 days"];
        assert_eq!(times, expected);
    }
}
