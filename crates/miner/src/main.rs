//! The `zero1-miner` program.

use std::{
    env,
    path::PathBuf,
    process::ExitCode,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use zero1_core::{
    address::Address,
    block::{BLOCK_VERSION, Block, BlockHeader, Coinbase},
    hash::Hash256,
    pow::CompactTarget,
};
use zero1_miner::{Crew, Event, Memory, Miner, Mode, Settings};

const HELP: &str = "\
Mines 0101 coins with the processor of this computer. There is no public
network yet, only local ones for testing, whose coins have no value.

Usage: zero1-miner --address <address> [options]
       zero1-miner test [options]

The first form mines for as long as it runs and needs a running node on this
computer. \"zero1-wallet receive\" shows an address of your wallet. The second
form only measures how fast this computer can mine.

Options:
  --address <address>  Who gets the coins.
  --threads <n>        How many threads to use. Default: one for each processor
                       core. More are rarely faster. Fewer keep it cooler.
  --light              Use 0.3 GB of memory instead of 2.1 GB. This is more than
                       ten times slower. It is the default if memory is short.
  --fast               Use 2.1 GB even if that much does not seem to be free.
  --alone              Mine even if the node has no connections or is behind.
                       Only the first node of a new network needs this.
  --node <path>        The folder of the node. Default: .0101/local in your home
                       folder.

Mining gives way to other programs, so the computer stays usable. Press Ctrl+C
to stop at any time. Nothing gets lost.";

/// How often to show the speed.
const SHOW: Duration = Duration::from_secs(60);
/// How long to measure the speed.
const TEST: Duration = Duration::from_secs(20);

fn main() -> ExitCode {
    match run(env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            ExitCode::FAILURE
        }
    }
}

type Error = Box<dyn std::error::Error>;

fn run(mut arguments: impl Iterator<Item = String>) -> Result<(), Error> {
    let (mut address, mut threads, mut mode, mut node) = (None, None, None, None);
    let (mut alone, mut test) = (false, false);
    while let Some(argument) = arguments.next() {
        let mut value = || arguments.next().ok_or(format!("{argument} needs a value"));
        match argument.as_str() {
            "--help" | "-h" | "help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--version" => {
                println!("zero1-miner {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--address" => address = Some(value()?),
            "--threads" => {
                let number = value()?;
                let count = number.parse().ok().filter(|count| (1..=1024).contains(count));
                threads = Some(count.ok_or(format!("{number} is not a number from 1 to 1024"))?);
            }
            "--light" => mode = Some(Mode::Light),
            "--fast" => mode = Some(Mode::Fast),
            "--alone" => alone = true,
            "--node" => node = Some(PathBuf::from(value()?)),
            "test" => test = true,
            other => return Err(format!("{other} is not known. Try --help").into()),
        }
    }
    let threads = threads.unwrap_or_else(cores);
    let mode = mode.unwrap_or_else(|| {
        if Mode::Fast.fits() {
            return Mode::Fast;
        }
        println!("Less than 2.8 GB of memory is free, so mining will be slow. Close other");
        println!("programs and start again, or use --fast to try anyway.");
        Mode::Light
    });
    if test {
        return measure(mode, threads);
    }

    let address = address.ok_or("use --address to say who gets the coins. Try --help")?;
    let node = match node {
        Some(node) => node,
        None => env::home_dir().ok_or("use --node to name the node's folder")?.join(".0101/local"),
    };
    mine(Settings { node, address, threads, mode, alone })
}

/// Mining needs so much of a core that a second thread on it helps little.
fn cores() -> usize {
    let all = thread::available_parallelism().map_or(1, usize::from);
    sysinfo::System::physical_core_count().map_or(all, |cores| cores.clamp(1, all))
}

fn mine(settings: Settings) -> Result<(), Error> {
    println!("Mining with {}. Press Ctrl+C to stop.", describe(settings.mode, settings.threads));
    let mut miner = Miner::new(settings)?;
    let mut blocks = 0_u64;
    // The first number comes sooner.
    let (mut last, mut hashes, mut wait) = (Instant::now(), 0, SHOW / 6);
    loop {
        let mut is_new = false;
        miner.step(&mut |event| match event {
            Event::NoNode => {
                println!("Waiting for the node. Start zero1-node if it is not running.")
            }
            Event::Behind { has_connections: false } => {
                println!("Waiting, because the node has no connections to other nodes.");
                println!("If it is the first of a new network, start the miner with --alone.");
            }
            Event::Behind { .. } => println!("Waiting for the node to fetch all blocks."),
            Event::Preparing => println!("Preparing the memory. This can take a minute."),
            Event::NoMemory => {
                println!("Not enough memory is free to go on. Trying again every few seconds.")
            }
            Event::Mining => {
                println!("Mining.");
                is_new = true;
            }
            Event::Found(id) => {
                blocks += 1;
                println!("Found block {id}");
            }
            Event::Refused(reason) => println!("The node did not take a block: {reason}"),
        })?;
        if is_new {
            // Pauses would make the speed look lower than it is.
            (last, hashes) = (Instant::now(), miner.hashes());
        } else if last.elapsed() >= wait {
            let speed = (miner.hashes() - hashes) as f64 / last.elapsed().as_secs_f64();
            if speed > 0.0 {
                let pace = miner.hashes_per_block().map_or(String::new(), |hashes| {
                    format!(", about one block every {}", duration(hashes / speed))
                });
                println!("{speed:.0} hashes per second{pace}. Blocks found: {blocks}");
            }
            (last, hashes, wait) = (Instant::now(), miner.hashes(), SHOW);
        }
    }
}

/// Mines something that nobody will ever find.
fn measure(mode: Mode, threads: usize) -> Result<(), Error> {
    println!("Measuring with {}. This can take a minute.", describe(mode, threads));
    let nothing = Hash256::default();
    let header = BlockHeader {
        version: BLOCK_VERSION,
        parents: vec![nothing],
        tx_root: nothing,
        witness_root: nothing,
        state_root: nothing,
        timestamp_ms: 0,
        target: CompactTarget(0x0101_0000),
        nonce: 0,
        mining_hash: nothing,
    };
    let coinbase =
        Coinbase { address: Address::from_key_hashes(&nothing, &nothing), extra: Vec::new() };
    let start = Instant::now();
    let memory = Memory::prepare(nothing, mode, threads).finish()?;
    println!("Prepared the memory in {:.1} seconds.", start.elapsed().as_secs_f64());
    let (sender, _receiver) = mpsc::channel();
    let crew = Crew::new(&memory, threads, sender)?;
    let start = Instant::now();
    crew.mine(Block { header, coinbase, payments: Vec::new() });
    thread::sleep(TEST);
    println!("{:.0} hashes per second", crew.hashes() as f64 / start.elapsed().as_secs_f64());
    Ok(())
}

fn describe(mode: Mode, threads: usize) -> String {
    let memory = match mode {
        Mode::Fast => "2.1 GB",
        Mode::Light => "0.3 GB",
    };
    let plural = if threads == 1 { "" } else { "s" };
    format!("{threads} thread{plural} and {memory} of memory")
}

/// Rounds a time to something that people can picture.
fn duration(seconds: f64) -> String {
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
