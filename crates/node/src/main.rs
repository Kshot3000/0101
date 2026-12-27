//! The `zero1-node` program.

use std::{env, net::SocketAddr, path::PathBuf, process::ExitCode};

use zero1_consensus::genesis::Genesis;
use zero1_core::network::Network;
use zero1_node::{Config, KEEP_SIGNATURES, MiningKeys, Node, control::Client, start_time};

const HELP: &str = "\
Runs a 0101 node. There is no public network yet, only local ones for testing.

Usage: zero1-node [command] [options]

Commands:
  run             Run the node until it is stopped. This is the default.
  status          Show what the running node is doing.
  connect <node>  Connect the running node to another one.
  stop            Stop the running node.

Options:
  --folder <path>     Where the node keeps its files. Default: .0101/local in
                      your home folder.
  --start <time>      Join the local network that started at this time. The
                      first node of a network prints it. Without this option, a
                      new folder gets a new network.
  --listen <address>  Where other nodes can connect. Default: 127.0.0.1:10101,
                      which only this computer can reach. Use \"none\" to take no
                      connections.
  --connect <node>    Stay connected to this node, such as 192.168.1.5:10101.
                      Can be given more than once.
  --keep-signatures <days>
                      Discard the signatures of payments that are older than
                      this, because they take up most of the disk space. The
                      file does not shrink, but the space is used again.
                      Default: 2. With \"all\", the node keeps everything. It
                      then also checks all payments since the start, which only
                      works if it finds other nodes that keep everything.
  --control-port <n>  The port for wallets and miners on this computer.
                      By default, the system picks a free one.

Pressing Ctrl+C is safe too. The node continues from its last saved block.";

/// The network aims for one block per second.
const BLOCKS_PER_DAY: u64 = 24 * 60 * 60;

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
    let mut words = Vec::new();
    let (mut folder, mut start, mut connect) = (None, None, Vec::new());
    let mut listen: Option<SocketAddr> = Some(([127, 0, 0, 1], 10_101).into());
    let (mut control_port, mut keep_signatures) = (0, Some(KEEP_SIGNATURES));
    while let Some(argument) = arguments.next() {
        let mut value = || arguments.next().ok_or(format!("{argument} needs a value"));
        match argument.as_str() {
            "--help" | "-h" | "help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--version" => {
                println!("zero1-node {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--folder" => folder = Some(PathBuf::from(value()?)),
            "--start" => start = Some(parse(&value()?, "time")?),
            "--listen" => {
                let value = value()?;
                listen = if value == "none" { None } else { Some(parse(&value, "address")?) };
            }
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
    let folder = match folder {
        Some(folder) => folder,
        None => {
            env::home_dir().ok_or("use --folder to say where to keep files")?.join(".0101/local")
        }
    };

    match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] | ["run"] => {
            let start_ms = start_time(&folder, start)?;
            let genesis = Genesis::new(Network::Local, start_ms, "")?;
            let config = Config {
                folder,
                genesis,
                listen,
                control_port,
                connect,
                keep_signatures,
                verbose: true,
            };
            let folder = config.folder.clone();
            let node = Node::start(config, MiningKeys::default())?;
            println!("0101 node on the local network that started at {start_ms}");
            println!("files: {}", folder.display());
            if let Some(listen) = node.listen() {
                println!("others can join with: --start {start_ms} --connect {listen}");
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
