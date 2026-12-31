//! What the `zero1-node` program does. The program with a window can do the same,
//! so that it can start its node as a program of its own.

use std::{
    fs,
    io::{self, ErrorKind},
    net::SocketAddr,
    path::PathBuf,
    process::ExitCode,
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    Config, Confined, DEFAULT_NETWORK, InvitationError, Joining, KEEP_SIGNATURES, Membership,
    MiningKeys, Node, NodeError, confine,
    control::{Client, Status},
    default_listen, entrances, first_nodes, network_option, node_folder, start_time, yes_or_no,
};
use zero1_consensus::genesis::Genesis;
use zero1_core::{address::Address, network::Network};

const HELP: &str = "\
Runs a 0101 node. It keeps the blocks, checks them and shares them with others.

Usage: zero1-node [command] [options]

Commands:
  start-network      Start a new network with this computer as its first node, and
                     run the node. It prints what others need to join.
  join <invitation>  Join the network of someone else, and run the node.
  run                Run the node again. This is the default, and all it takes
                     from the second time on.
  status             Show what the running node is doing. With --json, programs
                     can read it.
  connect <node>     Connect the running node to another one.
  stop               Stop the running node. Ctrl+C does the same.

Others can call your node, like that of any other coin. So it asks the router at
your home to let them in, and they see your internet address. If your router
does not do this, open TCP port 10102 in it yourself. The node also works
without that, but does less for the network.

Options that few people need:
  --folder <path>     Where the node keeps its files. Default: .0101/test in your
                      home folder.
  --connect <node>    Stay connected to this node, such as 192.168.1.5:10102.
                      Can be given more than once.
  --reward <address>  Where to get coins for running the node. Those who mine
                      share 1% with nodes that keep them up to date. Everyone who
                      calls this node learns the address, so use a new one of
                      your wallet.
  --listen <address>  Where others can call this node. Default: 0.0.0.0:10102. With
                      \"none\", nobody can.
  --router <yes|no>   Whether to ask the router to let others in. The port is
                      closed when the node stops, or an hour later. Default:
                      \"yes\".
  --keep-signatures <days>
                      Discard the signatures of payments that are older than
                      this, because they take up most of the disk space. The
                      file does not shrink, but the space is used again.
                      Default: 2. With \"all\", the node keeps everything. It
                      then also checks all payments since the start, which only
                      works if it finds other nodes that keep everything.
  --control-port <n>  The port for wallets and miners on this computer.
                      By default, the system picks a free one.

Options for developers:
  --network local     Run a private network, on this computer only. Its files are
                      in .0101/local, and others join with --start.
  --start <time>      Join the private network that started at this time. With
                      \"--network test\", this makes a rehearsal of the test
                      network, which needs a --folder of its own.
  --confine no        Don't give up what the node doesn't need: your files, other
                      folders than its own, and starting programs. If someone
                      ever finds a hole in the node, this protects your computer.
  --until-closed      Stop when the standard input ends, for programs that start
                      a node and should not leave it behind.";

const NO_NETWORK: &str = "this computer is not part of a network yet.

To join one, ask someone in it for an invitation:
  zero1-node join <invitation>

To start a new one, with this computer as its first node:
  zero1-node start-network";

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
    let (mut network, mut listen, mut router) = (DEFAULT_NETWORK, None, None);
    let (mut is_confined, mut until_closed, mut reward) = (true, false, None);
    let mut as_json = false;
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
            "--reward" => reward = Some(value()?),
            "--confine" => is_confined = yes_or_no(&argument, &value()?)?,
            "--until-closed" => until_closed = true,
            "--json" => as_json = true,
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

    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let is_new = matches!(words[..], ["start-network"] | ["join", _]);
    if is_new && (network != Network::Test || start.is_some()) {
        return Err(format!("{} does not go with --network or --start", words[0]).into());
    }
    match words[..] {
        [] | ["run"] | ["start-network"] | ["join", _] => {
            // This one started from an invitation, so strangers can be in it.
            let mut membership = None;
            let genesis = match (network, start) {
                (Network::Test, None) => {
                    let member = match words[..] {
                        ["start-network"] => Membership::start(&folder),
                        ["join", text] => Membership::join(&folder, text.parse()?),
                        _ => Ok(Membership::read(&folder)?.ok_or(NO_NETWORK)?),
                    };
                    let member = member.map_err(|error| match error {
                        InvitationError::OtherNetwork(_) => format!(
                            "{error}.\n\nTo go on with it:\n  zero1-node\n\nTo leave it for good, \
                             delete this folder. Your wallet is not in there:\n  {}",
                            folder.display()
                        ),
                        error => error.to_string(),
                    })?;
                    membership.insert(member).genesis()?
                }
                (Network::Test, Some(start)) => Genesis::new(network, start, "rehearsal")?,
                _ => Genesis::new(network, start_time(&folder, start)?, "")?,
            };
            let start_ms = genesis.block().header.timestamp_ms;
            let is_shared = membership.is_some();
            let usual = listen.is_none();
            let listen = listen.unwrap_or(Some(default_listen(network)));
            let reward = reward.map(|address| Address::from_text(&address, network));
            let reward =
                reward.transpose().map_err(|error| format!("--reward cannot be used: {error}"))?;
            if reward.is_some() && listen.is_none() {
                return Err("--reward is only for a node that others can call".into());
            }
            let invitation = membership.as_ref().map(|member| member.invitation);
            connect.extend(invitation.and_then(|invitation| invitation.node));
            // Nobody else could call one that listens only on this computer.
            let is_hidden = listen.is_some_and(|at| at.ip().is_loopback());
            // Private networks and rehearsals have to stay among those who know of them.
            let config = Config {
                folder,
                genesis,
                listen,
                ask_router: router.unwrap_or(is_shared),
                control_port,
                connect,
                first_nodes: if is_shared { first_nodes(network) } else { Vec::new() },
                directory: if is_shared && !is_hidden { entrances() } else { Vec::new() },
                invitation,
                is_first: membership.as_ref().is_some_and(|member| member.is_first),
                reward,
                is_direct: true,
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
            // On macOS and Windows, this program starts itself again to limit itself. If the
            // first one saved this, the second one would find a network in the folder.
            if let Some(member) = membership.filter(|_| is_new) {
                member.save(&folder)?;
            }
            let mut node = Node::start(config.clone(), MiningKeys::default());
            if let Err(NodeError::Listen(at, error)) = &node
                && error.kind() == ErrorKind::AddrInUse
                && usual
                && is_shared
            {
                // Another node may run here. The router can lead any port to this one.
                println!("port {} is taken, so this node uses another one", at.port());
                let listen = Some(SocketAddr::new(at.ip(), 0));
                node = Node::start(Config { listen, ..config }, MiningKeys::default());
            }
            let node = node?;
            println!("limits for this program: {limits}");
            if until_closed {
                let folder = folder.clone();
                thread::spawn(move || {
                    let _ = io::copy(&mut io::stdin(), &mut io::sink());
                    // This fails only if the node is stopping already.
                    let _ = Client::open(&folder).and_then(|mut client| client.stop());
                });
            }
            // The members of a shared network only need an invitation, which the node prints.
            if let Some(listen) = node.listen().filter(|_| !is_shared) {
                let at = if listen.ip().is_unspecified() {
                    format!("<address of this computer>:{}", listen.port())
                } else {
                    listen.to_string()
                };
                println!(
                    "others can join with: --network {name} --start {start_ms} --connect {at}"
                );
            }
            node.run()?;
        }
        ["status"] => {
            let status = Client::open(&folder)?.status()?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                println!("{}", describe(&status, now_ms()));
            }
        }
        ["connect", node] => Client::open(&folder)?.connect(parse(node, "node")?)?,
        ["stop"] => Client::open(&folder)?.stop()?,
        ["join"] => return Err("\"join\" needs an invitation from someone in the network".into()),
        _ => return Err("unknown command. Try --help".into()),
    }
    Ok(())
}

fn parse<T: std::str::FromStr>(text: &str, what: &str) -> Result<T, String> {
    text.parse().map_err(|_| format!("{text} is not a valid {what}"))
}

/// What people want to know about their node.
fn describe(status: &Status, now_ms: u64) -> String {
    let progress = match status.joining {
        _ if status.caught_up && status.joining.is_none() => "up to date".into(),
        _ if status.peers.is_empty() => "looking for other nodes".into(),
        Some(Joining::Headers(count)) => format!("first sync, step 1 of 2: {count} headers"),
        Some(Joining::Coins(percent)) => format!("first sync, step 2 of 2: {percent}%"),
        None => "fetching the newest blocks".into(),
    };
    let outgoing = status.peers.iter().filter(|peer| peer.outgoing).count();
    let direct = status.peers.iter().filter(|peer| peer.is_direct).count();
    let incoming = status.peers.len() - outgoing - direct;
    let mut connections = format!("{} ({outgoing} out, {incoming} in", status.peers.len());
    if direct > 0 {
        connections += &format!(", {direct} between homes");
    }
    let mut lines = vec![
        ("Version", status.version.clone()),
        ("Network", format!("{}, started {} ago", status.network, age(status.start_ms, now_ms))),
        ("Blocks", format!("{} ({progress})", status.blocks)),
        ("Connections", connections + ")"),
        ("Waiting payments", status.waiting_payments.to_string()),
    ];
    let reachable = match (status.is_reachable, &status.router) {
        (Some(true), Some(router)) if !status.was_called => {
            format!("probably, but nobody has yet. The router: {router}")
        }
        (Some(true), _) => "yes".into(),
        (Some(false), Some(router)) => format!("no. The router: {router}"),
        (Some(false), None) => "no".into(),
        (None, _) => "not known yet".into(),
    };
    lines.push(("Others can call", reachable));
    if let Some(invitation) = &status.invitation {
        lines.push(("Others can join", format!("zero1-node join {invitation}")));
    }
    if let Some(invitation) = &status.invitation_at_home {
        lines.push(("In the same home", format!("zero1-node join {invitation}")));
    }
    let lines: Vec<_> = lines.iter().map(|(name, text)| format!("{name:<17} {text}")).collect();
    lines.join("\n")
}

fn age(start_ms: u64, now_ms: u64) -> String {
    let minutes = now_ms.saturating_sub(start_ms) / 60_000;
    let (count, unit) = match minutes {
        0..120 => (minutes, "minute"),
        120..2_880 => (minutes / 60, "hour"),
        _ => (minutes / 1_440, "day"),
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}
