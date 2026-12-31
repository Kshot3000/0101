//! The parts of a dress rehearsal that `scripts/rehearsal.py` runs many times
//! over, each in a network of its own:
//!
//! - `node` is the real node. Only its limits differ: history is final after 20
//!   minutes and signatures go right after that. Otherwise ten nodes would fill
//!   40 GB of disk every hour.
//! - `fill` pays itself and strangers without end, so that blocks are full.
//! - `watch` connects to all nodes and writes down when each has a new block.

use std::{
    collections::HashMap,
    env,
    io::Write,
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use zero1_consensus::{dag::Depths, genesis::Genesis};
use zero1_core::{
    amount::Amount,
    encoding::{Decode, Encode},
    hash::Hash256,
    keys::Seed,
    network::Network,
    transaction::{KeyChoice, OutPoint, Transaction, TxOutput},
    validation::COINBASE_MATURITY,
};
use zero1_net::connect;
use zero1_node::{Config, Message, MiningKeys, Node, control::Client};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Enough for ordinary payments with two outputs.
const FEE: u64 = 200_000;
/// How many payments may wait in the pool. That is about four full blocks.
const MAX_WAITING: u64 = 550;
/// A payment that has not taken effect after this time is made anew.
const PATIENCE: Duration = Duration::from_secs(120);

const FINALITY: u64 = 1_200;

fn genesis(start_ms: u64) -> Result<Genesis, Error> {
    Ok(Genesis::new(Network::Local, start_ms, "")?.with_depths(Depths::new(600, FINALITY)))
}

fn main() -> Result<(), Error> {
    let arguments: Vec<String> = env::args().skip(1).collect();
    match &arguments.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["node", folder, start, listen, direct, others @ ..] => {
            let config = Config {
                folder: PathBuf::from(folder),
                genesis: genesis(start.parse()?)?,
                listen: if *listen == "none" { None } else { Some(listen.parse()?) },
                ask_router: false,
                control_port: 0,
                connect: others.iter().map(|node| node.parse()).collect::<Result<_, _>>()?,
                first_nodes: Vec::new(),
                directory: Vec::new(),
                invitation: None,
                is_first: false,
                reward: None,
                is_direct: *direct == "yes",
                keep_signatures: Some(FINALITY),
                verbose: true,
            };
            Ok(Node::start(config, MiningKeys::default())?.run()?)
        }
        ["address", seed] => {
            println!("{}", keys(seed)?.address().to_text(Network::Local));
            Ok(())
        }
        ["fill", folder, seed, rate, coins] => {
            fill(&PathBuf::from(folder), seed, rate.parse()?, coins.parse()?)
        }
        ["watch", start, nodes @ ..] => watch(start.parse()?, nodes),
        _ => Err("see scripts/rehearsal.py".into()),
    }
}

fn keys(seed: &str) -> Result<zero1_core::keys::KeySet, Error> {
    Ok(Seed::from_bytes([seed.parse()?; 32]).derive(0))
}

/// Makes `rate` payments per second. While there are fewer than `wanted` coins to
/// pay with, they split what is there.
fn fill(folder: &Path, seed: &str, rate: f64, wanted: usize) -> Result<(), Error> {
    let keys = keys(seed)?;
    let own = keys.address();
    let stranger = Seed::from_bytes([255; 32]).derive(0).address();
    // The coins used, and when. And the change to wait for.
    let mut used: HashMap<OutPoint, Instant> = HashMap::new();
    let mut waiting: HashMap<OutPoint, Instant> = HashMap::new();
    let mut last = Instant::now();
    let mut allowed = 0.0;
    loop {
        thread::sleep(Duration::from_millis(250));
        // The node may be restarted on purpose.
        let mut round = || -> Result<(), Error> {
            let mut client = Client::open(folder)?;
            let found = client.coins(Network::Local, &[own])?;
            for coin in &found.coins {
                if let Some(since) = waiting.remove(&coin.outpoint) {
                    println!("{} settled {}", now_ms(), since.elapsed().as_millis());
                }
            }
            used.retain(|_, since| since.elapsed() < PATIENCE);
            waiting.retain(|_, since| since.elapsed() < PATIENCE);
            allowed = (allowed + last.elapsed().as_secs_f64() * rate).min(rate * 2.0);
            last = Instant::now();
            let room = MAX_WAITING.saturating_sub(client.status()?.waiting_payments);
            let mut ready = found.coins.iter().filter(|coin| {
                let is_ripe = !coin.entry.is_coinbase
                    || found.position >= coin.entry.created_at + COINBASE_MATURITY;
                is_ripe && !used.contains_key(&coin.outpoint)
            });
            let is_splitting = found.coins.len() < wanted;
            let mut spent = Vec::new();
            for _ in 0..room {
                if allowed < 1.0 {
                    break;
                }
                let Some(coin) = ready.next() else { break };
                spent.push(coin.outpoint);
                let left = coin.entry.output.amount.units().saturating_sub(FEE);
                let (first, to) = match is_splitting {
                    true => (left / 2, own),
                    false => (1_000, stranger),
                };
                if left <= 1_000 {
                    continue;
                }
                let output = |units, address| -> Result<_, Error> {
                    Ok(TxOutput {
                        amount: Amount::from_units(units).ok_or("too many coins")?,
                        address,
                    })
                };
                let outputs = vec![output(first, to)?, output(left - first, own)?];
                let mut payment = Transaction::payment(vec![coin.outpoint], outputs);
                let output = coin.entry.output;
                payment.sign(Network::Local, &[output], &[&keys], KeyChoice::Primary)?;
                match client.submit_payment(&payment) {
                    Ok(source) => {
                        allowed -= 1.0;
                        waiting.insert(OutPoint { source, index: 1 }, Instant::now());
                    }
                    Err(error) => println!("{} refused {error}", now_ms()),
                }
            }
            used.extend(spent.into_iter().map(|coin| (coin, Instant::now())));
            Ok(())
        };
        if let Err(error) = round() {
            println!("{} problem {error}", now_ms());
        }
    }
}

/// Prints a line for each new block of each node: the time, the node, the block,
/// and how many payments and parents it has.
fn watch(start_ms: u64, nodes: &[&str]) -> Result<(), Error> {
    let genesis = genesis(start_ms)?.id();
    let threads = nodes.iter().enumerate().map(|(number, node)| {
        let node: SocketAddr = node.parse().expect("an address");
        thread::spawn(move || {
            loop {
                if let Err(error) = listen_to(number, node, &genesis) {
                    eprintln!("{} {number} {error}", now_ms());
                }
                thread::sleep(Duration::from_secs(2));
            }
        })
    });
    threads.collect::<Vec<_>>().into_iter().for_each(|thread| thread.join().expect("no panic"));
    Ok(())
}

fn listen_to(number: usize, node: SocketAddr, genesis: &Hash256) -> Result<(), Error> {
    let stream = TcpStream::connect_timeout(&node, Duration::from_secs(5))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(100)))?;
    let (mut sender, mut receiver) = connect(stream.try_clone()?, stream, genesis)?;
    // A name, no port, not full, and no other nodes.
    let mut greeting = vec![0; 15];
    greeting[0] = 200;
    sender.send(&greeting)?;
    receiver.receive()?;
    let sender = Arc::new(Mutex::new(sender));
    let pinger = Arc::downgrade(&sender);
    thread::spawn(move || {
        while let Some(sender) = pinger.upgrade() {
            let sent = sender.lock().expect("no panic").send(&Message::Ping.to_bytes());
            drop(sender);
            if sent.is_err() {
                return;
            }
            thread::sleep(Duration::from_secs(20));
        }
    });
    loop {
        let answer = match Message::from_bytes(&receiver.receive()?) {
            Ok(Message::NewBlock { header, payments, .. }) => {
                let line = (now_ms(), number, header.id(), payments.len(), header.parents.len());
                let (time, node, id, payments, parents) = line;
                writeln!(std::io::stdout(), "{time} {node} {id} {payments} {parents}")?;
                continue;
            }
            Ok(Message::GetIds { .. }) => Message::Ids { ids: Vec::new(), more: false },
            _ => continue,
        };
        sender.lock().expect("no panic").send(&answer.to_bytes())?;
    }
}

fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    since.as_millis() as u64
}
