//! The program around the [`Miner`]. The window program uses it too, so that mining runs
//! apart from the wallet.

use std::{
    io::{self, Write},
    path::PathBuf,
    process::{self, ExitCode},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use zero1_core::{
    address::Address,
    block::{BLOCK_VERSION, Block, BlockHeader, Coinbase},
    hash::Hash256,
    network::Network,
    pow::CompactTarget,
};
use zero1_node::{Confined, confine, network_option, node_folder, yes_or_no};

use crate::{Crew, Event, Memory, Miner, Mode, Settings, cores, duration};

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
  --share <yes|no>     Whether 1% of the mining is for volunteers. They let strangers
                       call their nodes, and without them nobody could join.
                       Your node picks from those that keep it up to date.
                       Default: \"yes\".
  --light              Use 0.3 GB of memory instead of 2.1 GB. This is more than
                       ten times slower. It is the default if memory is short.
  --fast               Use 2.1 GB even if that much does not seem to be free.
  --confine <yes|no>   Whether the miner gives up everything it doesn't need: your
                       files and starting programs. If someone ever got into
                       the node and through it into the miner, this protects
                       your computer. Default: \"yes\".
  --report             Print one line of JSON for everything that happens, for
                       programs that start a miner.
  --until-closed       Stop when the standard input ends, for the same.
  --alone              Mine even if the node has no connections or is behind.
                       Only the first node of a new network needs this.
  --network <name>     \"local\", which is the default, or \"test\" for the public
                       test network, which has not started yet.
  --node <path>        The folder of the node. Default: .0101/local or .0101/test
                       in your home folder.

Mining gives way to other programs, so the computer stays usable. Press Ctrl+C
to stop at any time. Nothing gets lost.";

/// How often to show the speed.
const SHOW: Duration = Duration::from_secs(60);
/// How long to measure the speed.
const TEST: Duration = Duration::from_secs(20);

/// How often to report the speed to another program.
const REPORT: Duration = Duration::from_secs(5);
/// How often to look whether the node has made its folder.
const LOOK: Duration = Duration::from_millis(500);

/// What `--report` prints, each as one line of JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Report {
    NoNode,
    Behind {
        has_connections: bool,
    },
    Preparing,
    NoMemory,
    Mining,
    Found,
    /// Found a block for a volunteer.
    Shared,
    Speed {
        hashes_per_second: f64,
        seconds_per_block: Option<f64>,
    },
}

impl Report {
    /// `None` for what nobody has to know.
    fn new(event: Event) -> Option<Self> {
        Some(match event {
            Event::NoNode => Self::NoNode,
            Event::Behind { has_connections } => Self::Behind { has_connections },
            Event::Preparing => Self::Preparing,
            Event::NoMemory => Self::NoMemory,
            Event::Mining => Self::Mining,
            Event::Found(_) => Self::Found,
            Event::Shared(_) => Self::Shared,
            // Happens when two threads find a block at the same moment, or when the
            // clock was changed. The search goes on.
            Event::Refused(_) => return None,
        })
    }

    fn print(&self) -> Result<(), Error> {
        let mut output = io::stdout().lock();
        writeln!(output, "{}", serde_json::to_string(self)?)?;
        Ok(output.flush()?)
    }
}

/// Runs with these `arguments`, and prints any error.
pub fn main(program: &str, arguments: impl Iterator<Item = String>) -> ExitCode {
    match run(program, arguments) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            ExitCode::FAILURE
        }
    }
}

type Error = Box<dyn std::error::Error>;

fn run(program: &str, mut arguments: impl Iterator<Item = String>) -> Result<(), Error> {
    let (mut address, mut threads, mut mode, mut node) = (None, None, None, None);
    let (mut alone, mut test, mut network) = (false, false, Network::Local);
    let (mut is_confined, mut reports, mut until_closed) = (true, false, false);
    let mut shares = true;
    while let Some(argument) = arguments.next() {
        let mut value = || arguments.next().ok_or(format!("{argument} needs a value"));
        match argument.as_str() {
            "--help" | "-h" | "help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--version" => {
                println!("{program} {}", env!("CARGO_PKG_VERSION"));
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
            "--network" => network = network_option(&value()?)?,
            "--node" => node = Some(PathBuf::from(value()?)),
            "--confine" => is_confined = yes_or_no(&argument, &value()?)?,
            "--share" => shares = yes_or_no(&argument, &value()?)?,
            "--report" => reports = true,
            "--until-closed" => until_closed = true,
            "test" => test = true,
            other => return Err(format!("{other} is not known. Try --help").into()),
        }
    }
    if test {
        return measure(choose(mode), threads.unwrap_or_else(cores));
    }

    let address = address.ok_or("use --address to say who gets the coins. Try --help")?;
    let node =
        node.or_else(|| node_folder(network)).ok_or("use --node to name the node's folder")?;
    if is_confined {
        // This comes before it hears anything from the node, and before other threads.
        if !node.is_dir() {
            show(Event::NoNode, reports)?;
            while !node.is_dir() {
                thread::sleep(LOOK);
            }
        }
        let error = |error| format!("cannot limit itself, see --confine: {error}");
        let limits = match confine(&node, "--node").map_err(error)? {
            Confined::Fully => "it can use only the node's files and the network",
            Confined::Partly => "this system supports only some of them",
            Confined::No => "none, because this system does not support them yet",
        };
        if !reports {
            println!("Limits for this program: {limits}.");
        }
    }
    if until_closed {
        thread::spawn(|| {
            let _ = io::copy(&mut io::stdin(), &mut io::sink());
            // Nothing gets lost.
            process::exit(0);
        });
    }
    let (mode, threads) = (choose(mode), threads.unwrap_or_else(cores));
    mine(Settings { node, address, threads, mode, alone, shares }, reports)
}

fn choose(mode: Option<Mode>) -> Mode {
    mode.unwrap_or_else(|| {
        if Mode::Fast.fits() {
            return Mode::Fast;
        }
        eprintln!("Less than 2.8 GB of memory is free, so mining will be slow. Close other");
        eprintln!("programs and start again, or use --fast to try anyway.");
        Mode::Light
    })
}

fn show(event: Event, reports: bool) -> Result<(), Error> {
    if reports {
        return Report::new(event).map_or(Ok(()), |report| report.print());
    }
    match event {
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
        Event::Mining => println!("Mining."),
        Event::Found(id) => println!("Found block {id}"),
        Event::Shared(id) => println!("Found a block for a volunteer, as part of the 1%: {id}"),
        Event::Refused(reason) => println!("The node did not take a block: {reason}"),
    }
    Ok(())
}

fn mine(settings: Settings, reports: bool) -> Result<(), Error> {
    if !reports {
        println!(
            "Mining with {}. Press Ctrl+C to stop.",
            describe(settings.mode, settings.threads)
        );
    }
    let mut miner = Miner::new(settings)?;
    let mut blocks = 0_u64;
    // The first number comes sooner.
    let (mut last, mut hashes) = (Instant::now(), 0);
    let mut wait = if reports { REPORT } else { SHOW / 6 };
    // The speed means nothing while it waits.
    let mut is_mining = false;
    loop {
        let mut events = Vec::new();
        miner.step(&mut |event| events.push(event))?;
        let mut is_new = false;
        for event in events {
            match event {
                Event::Found(_) => blocks += 1,
                Event::Shared(_) | Event::Refused(_) => {}
                _ => {
                    is_mining = event == Event::Mining;
                    is_new = is_mining;
                }
            }
            show(event, reports)?;
        }
        if is_new {
            // Pauses would make the speed look lower than it is.
            (last, hashes) = (Instant::now(), miner.hashes());
        } else if is_mining && last.elapsed() >= wait {
            let speed = (miner.hashes() - hashes) as f64 / last.elapsed().as_secs_f64();
            let pace = miner.hashes_per_block().map(|hashes| hashes / speed);
            if speed > 0.0 && reports {
                let (hashes_per_second, seconds_per_block) = (speed, pace);
                Report::Speed { hashes_per_second, seconds_per_block }.print()?;
            } else if speed > 0.0 {
                let pace = pace.map_or(String::new(), |seconds| {
                    format!(", about one block every {}", duration(seconds))
                });
                println!("{speed:.0} hashes per second{pace}. Blocks found: {blocks}");
            }
            (last, hashes) = (Instant::now(), miner.hashes());
            wait = if reports { REPORT } else { SHOW };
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
