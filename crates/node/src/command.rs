//! What the `zero1-node` program does. The program with a window can do the same,
//! so that it can start its node as a program of its own.

use std::{fs, io, net::SocketAddr, path::PathBuf, process::ExitCode, thread};

use crate::{
    Config, Confined, KEEP_SIGNATURES, MiningKeys, Node, confine, control::Client, default_listen,
    entrances, first_nodes, network_option, node_folder, start_time, yes_or_no,
};
use zero1_consensus::genesis::Genesis;
use zero1_core::{address::Address, network::Network};

const HELP: &str = "\
Runs a 0101 node. There is no public network yet, only local ones for testing.
A public test network, whose coins will have no value, is being prepared.

Usage: zero1-node [command] [options]

Commands:
  run             Run the node until it is stopped. This is the default.
  status          Show what the running node is doing.
  connect <node>  Connect the running node to another one.
  stop            Stop the running node.

Options:
  --network <name>    \"local\", which is the default, or \"test\" for the public
                      test network.
  --folder <path>     Where the node keeps its files. Default: .0101/local or
                      .0101/test in your home folder.
  --start <time>      Join the local network that started at this time. The
                      first node of a network prints it. Without this option, a
                      new folder gets a new network. With \"--network test\",
                      this makes a rehearsal of the test network, which needs a
                      --folder of its own.
  --public <yes|no>   On the test network, let strangers call this node, so that
                      new ones find others. It opens a port of the router at your
                      home and lists the node in the public address book of
                      BitTorrent programs. Anyone can then see your internet
                      address and that you run 0101. Default: \"no\". The node then
                      only calls others, and takes no calls.
  --reward <address>  Where a volunteer gets coins. Those who mine share 1% with the
                      volunteers that keep them up to date, unless they turn
                      that off. Everyone who calls this node learns the address,
                      so use a new one of your wallet, only for this. Without
                      this option, a volunteer earns nothing.
  --listen <address>  Where other nodes can connect. Default: 127.0.0.1:10101 for
                      a local network, which only this computer can reach. For
                      the test network, it is \"none\", or 0.0.0.0:10102 for a
                      public node.
  --direct <yes|no>   Whether a node that takes no calls connects directly to up to
                      four others like it. Another node brings them together.
                      This spreads the work of passing on blocks, and each of
                      them sees your internet address. Default: \"yes\".
  --router <yes|no>   Whether to ask the router at your home to let other nodes
                      in. It opens only the port of the node, and closes it when
                      the node stops, or an hour later. Default: \"yes\" for a
                      public node, or else \"no\".
  --connect <node>    Stay connected to this node, such as 192.168.1.5:10101.
                      Can be given more than once.
  --keep-signatures <days>
                      Discard the signatures of payments that are older than
                      this, because they take up most of the disk space. The
                      file does not shrink, but the space is used again.
                      Default: 2. With \"all\", the node keeps everything. It
                      then also checks all payments since the start, which only
                      works if it finds other nodes that keep everything.
  --confine <yes|no>  Whether the node gives up everything it doesn't need before it
                      talks to anyone: your files, other folders than its own,
                      and starting programs. If someone ever finds a hole in
                      it, this protects your computer. Default: \"yes\".
  --until-closed      Stop when the standard input ends, for programs that start
                      a node and should not leave it behind.
  --control-port <n>  The port for wallets and miners on this computer.
                      By default, the system picks a free one.

Pressing Ctrl+C is safe too. The node continues from its last saved block.";

const NOT_STARTED: &str = "the public test network has not started yet. \
    Watch https://github.com/Kshot3000/0101 for the date, and get the newest version then";

/// The network aims for one block per second.
const BLOCKS_PER_DAY: u64 = 24 * 60 * 60;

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
    let mut words = Vec::new();
    let (mut folder, mut start, mut connect) = (None, None, Vec::new());
    let (mut network, mut listen, mut router) = (Network::Local, None, None);
    let (mut is_public, mut is_confined, mut until_closed) = (false, true, false);
    let (mut is_direct, mut reward) = (true, None);
    let (mut control_port, mut keep_signatures) = (0, Some(KEEP_SIGNATURES));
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
            "--network" => network = network_option(&value()?)?,
            "--folder" => folder = Some(PathBuf::from(value()?)),
            "--start" => start = Some(parse::<u64>(&value()?, "time")?),
            "--listen" => {
                let value = value()?;
                listen = Some(match value.as_str() {
                    "none" => None,
                    _ => Some(parse::<SocketAddr>(&value, "address")?),
                });
            }
            "--router" => router = Some(yes_or_no(&argument, &value()?)?),
            "--public" => is_public = yes_or_no(&argument, &value()?)?,
            "--reward" => reward = Some(value()?),
            "--direct" => is_direct = yes_or_no(&argument, &value()?)?,
            "--confine" => is_confined = yes_or_no(&argument, &value()?)?,
            "--until-closed" => until_closed = true,
            "--connect" => connect.push(parse(&value()?, "node")?),
            "--keep-signatures" => {
                let value = value()?;
                keep_signatures = if value == "all" {
                    None
                } else {
                    let days: u64 = parse(&value, "number of days")?;
                    if days == 0 {
                        return Err("signatures have to be kept for at least one day".into());
                    }
                    Some(days.saturating_mul(BLOCKS_PER_DAY))
                };
            }
            "--control-port" => control_port = parse(&value()?, "port")?,
            option if option.starts_with('-') => {
                return Err(format!("unknown option {option}. Try --help").into());
            }
            word => words.push(word.to_owned()),
        }
    }
    if network == Network::Test && start.is_some() && folder.is_none() {
        return Err("a rehearsal of the test network needs a --folder of its own".into());
    }
    let folder =
        folder.or_else(|| node_folder(network)).ok_or("use --folder to say where to keep files")?;

    match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] | ["run"] => {
            let genesis = match (network, start) {
                (Network::Test, None) => Genesis::test_network().ok_or(NOT_STARTED)?,
                (Network::Test, Some(start)) => Genesis::new(network, start, "rehearsal")?,
                _ => Genesis::new(network, start_time(&folder, start)?, "")?,
            };
            let start_ms = genesis.block().header.timestamp_ms;
            let listen = listen.unwrap_or(default_listen(network, is_public));
            let reward = reward.map(|address| Address::from_text(&address, network));
            let reward =
                reward.transpose().map_err(|error| format!("--reward cannot be used: {error}"))?;
            if reward.is_some() && listen.is_none() {
                return Err("--reward is only for a node that others can call, see --public".into());
            }
            // A rehearsal has to stay among those who know of it.
            let is_real = network == Network::Test && start.is_none();
            let config = Config {
                folder,
                genesis,
                listen,
                ask_router: router.unwrap_or(is_public && is_real),
                control_port,
                connect,
                first_nodes: if is_real { first_nodes(network) } else { Vec::new() },
                directory: if is_real { entrances() } else { Vec::new() },
                is_public,
                reward,
                is_direct,
                keep_signatures,
                verbose: true,
            };
            let folder = config.folder.clone();
            let limits = if is_confined {
                let error = |error| format!("cannot use {}: {error}", folder.display());
                fs::create_dir_all(&folder).map_err(error)?;
                let error = |error| format!("cannot limit itself, see --confine: {error}");
                match confine(&folder, "--folder").map_err(error)? {
                    Confined::Fully => "it can use only its own files and the network",
                    Confined::Partly => "this system supports only some of them",
                    Confined::No => "none, because this system does not support them yet",
                }
            } else {
                "none"
            };
            // On Windows, a program that ends before it prints anything may get a second
            // start with fewer limits. So this comes before it talks to strangers.
            let name = network.name();
            println!("0101 node on the {name} network that started at {start_ms}");
            println!("files: {}", folder.display());
            let node = Node::start(config, MiningKeys::default())?;
            println!("limits for this program: {limits}");
            if until_closed {
                let folder = folder.clone();
                thread::spawn(move || {
                    let _ = io::copy(&mut io::stdin(), &mut io::sink());
                    // This fails only if the node is stopping already.
                    let _ = Client::open(&folder).and_then(|mut client| client.stop());
                });
            }
            if let Some(listen) = node.listen() {
                let options = match (network, start) {
                    (Network::Local, _) => format!("--start {start_ms} "),
                    (_, Some(_)) => format!("--network {name} --start {start_ms} "),
                    (_, None) => format!("--network {name} "),
                };
                let at = if listen.ip().is_unspecified() {
                    format!("<address of this computer>:{}", listen.port())
                } else {
                    listen.to_string()
                };
                println!("others can join with: {options}--connect {at}");
            }
            node.run()?;
        }
        ["status"] => {
            println!("{}", serde_json::to_string_pretty(&Client::open(&folder)?.status()?)?);
        }
        ["connect", node] => Client::open(&folder)?.connect(parse(node, "node")?)?,
        ["stop"] => Client::open(&folder)?.stop()?,
        _ => return Err("unknown command. Try --help".into()),
    }
    Ok(())
}

fn parse<T: std::str::FromStr>(text: &str, what: &str) -> Result<T, String> {
    text.parse().map_err(|_| format!("{text} is not a valid {what}"))
}
