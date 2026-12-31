//! How wallets, miners and people control a node on the same computer.
//!
//! The node listens on a port that only this computer can reach. Every request
//! is one line of JSON and gets one line back:
//!
//! ```text
//! {"secret":"…","method":"status"}
//! {"ok":{"network":"local", …}}
//! {"secret":"…","method":"submit_block","block":"00…"}
//! {"error":"the block is ahead of this computer's clock"}
//! ```
//!
//! Blocks, payments and ids are in hexadecimal, in the same encoding that nodes
//! use among themselves.
//!
//! The port and the secret are in the file `control.json` in the node's folder.
//! Both change with every start. So web pages and other users of the computer
//! cannot give orders, even if they find the port.

use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use thiserror::Error;
use zero1_core::{
    address::Address,
    block::{Block, MAX_BLOCK_BYTES},
    encoding::{Decode, DecodeError, Encode, Reader},
    hash::Hash256,
    network::Network,
    transaction::{OutPoint, Transaction},
    utxo::UtxoEntry,
};

use crate::hub::Joining;

pub const FILE_NAME: &str = "control.json";

/// How many addresses one [`Request::Coins`] can name.
pub const MAX_ADDRESSES: usize = 1_000;
/// How many coins one answer lists.
pub(crate) const MAX_COINS: usize = 2_000;
/// How often [`Client::coins`] starts again because a new block came between.
const COINS_TRIES: usize = 20;

/// Room for the largest block in hexadecimal.
const MAX_LINE: u64 = 2 * MAX_BLOCK_BYTES as u64 + 100_000;
const MAX_CLIENTS: usize = 16;
/// How long a client may take to show that it knows the secret.
const FIRST_LINE_TIME: Duration = Duration::from_secs(5);
/// A client that says nothing for this long has to connect again.
const IDLE_TIME: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum Request {
    Status,
    /// Asks for a block to mine that pays `address`. `extra` is up to 128 bytes
    /// in hexadecimal. Miners who share an address must each use their own.
    Template {
        address: String,
        #[serde(default)]
        extra: String,
    },
    /// Asks where one of the nodes that keep this one up to date would like to be
    /// paid. The answer is nothing if there is none. It is another one each time.
    VolunteerAddress,
    SubmitBlock {
        block: String,
    },
    SubmitPayment {
        payment: String,
    },
    /// Asks for the unspent coins of up to [`MAX_ADDRESSES`] addresses, in the
    /// order given. If the answer says that there are `more`, ask again without
    /// the addresses before that of the last coin, and give that coin in `after`.
    Coins {
        addresses: Vec<String>,
        #[serde(default)]
        after: Option<String>,
    },
    /// Connects to another node, and again whenever that connection ends.
    Connect {
        node: SocketAddr,
    },
    Stop,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub version: String,
    pub network: String,
    /// When the network started, in milliseconds since 1970.
    pub start_ms: u64,
    pub genesis: String,
    /// The newest block in the agreed order.
    pub tip: String,
    /// All blocks after genesis.
    pub blocks: u64,
    /// Whether there is nothing left to fetch from other nodes. A node without
    /// connections cannot know, unless it is the first one of its network.
    pub caught_up: bool,
    /// How far the first sync is, during one. `blocks` does not grow until it ends.
    pub joining: Option<Joining>,
    /// How many hashes the next block takes on average.
    pub hashes_per_block: String,
    pub waiting_payments: u64,
    /// The lowest fee that the node accepts, in smallest units for every 1,000
    /// bytes of a payment.
    pub min_fee_rate: u64,
    /// Where other nodes can connect.
    pub listen: Option<SocketAddr>,
    /// What the router at home said when it was asked to let other nodes in.
    pub router: Option<String>,
    /// How the last visit to the public address book of BitTorrent programs went.
    pub directory: Option<String>,
    /// Whether others can call this node, as far as the router knows. `None` as long as
    /// nobody knows.
    pub is_reachable: Option<bool>,
    /// Whether anyone from outside has, which proves it.
    pub was_called: bool,
    /// What others need to join this network, if they can.
    pub invitation: Option<String>,
    /// The same for a computer in the same home.
    pub invitation_at_home: Option<String>,
    pub peers: Vec<PeerStatus>,
    /// How many other nodes it has heard of.
    pub known_nodes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerStatus {
    pub node: SocketAddr,
    /// Whether this node started the connection.
    pub outgoing: bool,
    /// Whether another node brought both together, because neither takes calls.
    pub is_direct: bool,
}

/// A block that only lacks its nonce and mining hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Template {
    pub block: Block,
    /// The key for the mining hash.
    pub key: Hash256,
    /// The key in ten minutes. Miners need time to prepare for a new one.
    pub next_key: Hash256,
    /// If this is false, the block probably comes too late to earn anything.
    pub caught_up: bool,
}

#[derive(Serialize, Deserialize)]
struct TemplateText {
    block: String,
    key: String,
    next_key: String,
    caught_up: bool,
}

/// One unspent coin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Coin {
    pub outpoint: OutPoint,
    pub entry: UtxoEntry,
}

impl Encode for Coin {
    fn encode(&self, out: &mut Vec<u8>) {
        self.outpoint.encode(out);
        self.entry.encode(out);
    }
}

impl Decode for Coin {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self { outpoint: OutPoint::decode(input)?, entry: UtxoEntry::decode(input)? })
    }
}

/// The coins of some addresses at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coins {
    /// The position that the next block will have. A coin has existed for this
    /// minus [`UtxoEntry::created_at`] blocks.
    pub position: u64,
    pub coins: Vec<Coin>,
}

#[derive(Serialize, Deserialize)]
struct CoinsText {
    tip: String,
    position: u64,
    coins: Vec<String>,
    more: bool,
}

/// The error for every request that comes while the node stops.
pub(crate) const STOPPING: &str = "the node is stopping";

/// The answer to a request, or what went wrong.
pub type Reply = Result<Value, String>;

impl Template {
    pub(crate) fn to_reply(&self) -> Reply {
        to_reply(&TemplateText {
            block: to_text(&self.block),
            key: self.key.to_string(),
            next_key: self.next_key.to_string(),
            caught_up: self.caught_up,
        })
    }
}

/// `tip` is the block as of which these are unspent.
pub(crate) fn coins_reply(tip: &Hash256, coins: &Coins, more: bool) -> Reply {
    let (tip, position) = (tip.to_string(), coins.position);
    to_reply(&CoinsText { tip, position, coins: coins.coins.iter().map(to_text).collect(), more })
}

pub(crate) fn to_reply(value: &impl Serialize) -> Reply {
    serde_json::to_value(value).map_err(|error| error.to_string())
}

fn to_text(value: &impl Encode) -> String {
    hex::encode(value.to_bytes())
}

/// Reads a value from hexadecimal. `what` is for the error message.
pub(crate) fn from_text<T: Decode>(text: &str, what: &str) -> Result<T, String> {
    let bytes = hex::decode(text).map_err(|_| format!("the {what} is not in hexadecimal"))?;
    T::from_bytes(&bytes).map_err(|error| format!("the {what} cannot be read: {error}"))
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    secret: String,
    #[serde(flatten)]
    request: Request,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Answer {
    Ok(Value),
    Error(String),
}

#[derive(Serialize, Deserialize)]
struct ControlFile {
    port: u16,
    secret: String,
}

/// Starts to take requests in the background and writes the file that clients
/// need. `ask` passes a request on to the node. The next connection after
/// `stopped` is set ends it.
pub(crate) fn serve(
    listener: TcpListener,
    folder: &Path,
    stopped: Arc<AtomicBool>,
    ask: impl Fn(Request) -> Reply + Send + Sync + 'static,
) -> io::Result<()> {
    let mut secret = [0; 32];
    getrandom::fill(&mut secret).map_err(io::Error::other)?;
    let secret = hex::encode(secret);
    let file = ControlFile { port: listener.local_addr()?.port(), secret: secret.clone() };
    write_private(&folder.join(FILE_NAME), &serde_json::to_string(&file)?)?;

    let shared = Arc::new((secret, ask));
    let clients = Arc::new(AtomicUsize::new(0));
    thread::spawn(move || {
        for stream in listener.incoming() {
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            let Ok(stream) = stream else {
                // For example, if too many files are open.
                thread::sleep(Duration::from_millis(100));
                continue;
            };
            if clients.fetch_add(1, Ordering::Relaxed) >= MAX_CLIENTS {
                clients.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            let (shared, clients) = (shared.clone(), clients.clone());
            thread::spawn(move || {
                // A client that goes away in the middle is no problem.
                let _ = answer(&stream, &shared.0, &shared.1);
                clients.fetch_sub(1, Ordering::Relaxed);
            });
        }
    });
    Ok(())
}

/// Creates a file that other users of the computer cannot read.
fn write_private(path: &Path, text: &str) -> io::Result<()> {
    // An old file may have other permissions.
    if let Err(error) = fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(text.as_bytes())
}

/// Reads a small file in the folder of the node. A stranger who got into the node could
/// put something else in its place that never ends, or a link to it.
pub(crate) fn read_small(path: &Path) -> io::Result<String> {
    const MAX_BYTES: u64 = 1_000;
    let is_file = |about: fs::Metadata| match about.is_file() {
        true => Ok(()),
        false => Err(io::Error::other("it is not a file")),
    };
    is_file(fs::symlink_metadata(path)?)?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    // It could have been replaced just now. Then this neither follows a link nor waits.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    let file = options.open(path)?;
    is_file(file.metadata()?)?;
    let mut text = String::new();
    file.take(MAX_BYTES).read_to_string(&mut text)?;
    Ok(text)
}

/// What the node says is shown in terminals, where some characters are commands, and in
/// the window, where a long text would leave no place for anything else.
pub fn harmless(text: &str) -> String {
    const MAX_LENGTH: usize = 500;
    text.chars().filter(|letter| !letter.is_control()).take(MAX_LENGTH).collect()
}

fn answer(stream: &TcpStream, secret: &str, ask: &impl Fn(Request) -> Reply) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(FIRST_LINE_TIME))?;
    stream.set_write_timeout(Some(IDLE_TIME))?;
    let mut reader = BufReader::new(stream);
    while let Some(line) = read_line(&mut reader)? {
        // Whoever does not know the secret gets no second try. A web page would
        // start with an HTTP header, which is not JSON.
        let value: Value = serde_json::from_str(&line)?;
        if !value["secret"].as_str().is_some_and(|given| is_same(given, secret)) {
            return write_line(stream, &Answer::Error("the secret is wrong".into()));
        }
        stream.set_read_timeout(Some(IDLE_TIME))?;
        let reply = match serde_json::from_value::<Envelope>(value) {
            Ok(envelope) => ask(envelope.request),
            Err(error) => Err(format!("the request cannot be read: {error}")),
        };
        write_line(stream, &reply.map_or_else(Answer::Error, Answer::Ok))?;
    }
    Ok(())
}

/// Takes equally long wherever the first difference is.
fn is_same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |all, (a, b)| all | (a ^ b)) == 0
}

/// `None` if the other side has closed the connection.
fn read_line(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut line = String::new();
    reader.take(MAX_LINE).read_line(&mut line)?;
    match line.pop() {
        None => Ok(None),
        Some('\n') => Ok(Some(line)),
        Some(_) => Err(io::ErrorKind::UnexpectedEof.into()),
    }
}

fn write_line(mut stream: &TcpStream, value: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    stream.write_all(&line)
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("no node is running in this folder")]
    NotRunning,
    #[error("the connection to the node failed: {0}")]
    Io(#[from] io::Error),
    #[error("the node adds blocks faster than it can list the coins. Try again later")]
    Busy,
    #[error("the node sent an answer that cannot be read")]
    Unreadable,
    /// The node's own words.
    #[error("{0}")]
    Refused(String),
}

/// A connection to a running node.
pub struct Client {
    stream: BufReader<TcpStream>,
    secret: String,
}

impl Client {
    /// Connects to the node that uses this folder.
    pub fn open(folder: &Path) -> Result<Self, ClientError> {
        let text = read_small(&folder.join(FILE_NAME)).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => ClientError::NotRunning,
            _ => error.into(),
        })?;
        // A node that is just starting may not have written all of it yet.
        let file: ControlFile = serde_json::from_str(&text).map_err(|_| ClientError::NotRunning)?;
        // A node that was stopped by force leaves the file behind.
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, file.port))
            .map_err(|_| ClientError::NotRunning)?;
        stream.set_nodelay(true)?;
        let mut client = Self { stream: BufReader::new(stream), secret: file.secret };
        // Until it has seen the secret, the node hangs up after a few seconds.
        // This also finds out whether another program now uses the port.
        client.status().map_err(|_| ClientError::NotRunning)?;
        Ok(client)
    }

    pub fn status(&mut self) -> Result<Status, ClientError> {
        self.ask(Request::Status)
    }

    /// Gets a block to mine. See [`Request::Template`].
    pub fn template(&mut self, address: &str, extra: &[u8]) -> Result<Template, ClientError> {
        let (address, extra) = (address.to_owned(), hex::encode(extra));
        let text: TemplateText = self.ask(Request::Template { address, extra })?;
        let read = || {
            Ok::<_, String>(Template {
                block: from_text(&text.block, "")?,
                key: from_text(&text.key, "")?,
                next_key: from_text(&text.next_key, "")?,
                caught_up: text.caught_up,
            })
        };
        read().map_err(|_| ClientError::Unreadable)
    }

    /// See [`Request::VolunteerAddress`].
    pub fn volunteer_address(&mut self) -> Result<Option<String>, ClientError> {
        self.ask(Request::VolunteerAddress)
    }

    /// Hands in a mined block and returns its id.
    pub fn submit_block(&mut self, block: &Block) -> Result<Hash256, ClientError> {
        self.ask_id(Request::SubmitBlock { block: to_text(block) })
    }

    /// Hands in a signed payment and returns its id.
    pub fn submit_payment(&mut self, payment: &Transaction) -> Result<Hash256, ClientError> {
        self.ask_id(Request::SubmitPayment { payment: to_text(payment) })
    }

    /// Gets the unspent coins of any number of addresses, all as of the same
    /// block.
    pub fn coins(&mut self, network: Network, addresses: &[Address]) -> Result<Coins, ClientError> {
        for _ in 0..COINS_TRIES {
            if let Some(coins) = self.try_coins(network, addresses)? {
                return Ok(coins);
            }
        }
        Err(ClientError::Busy)
    }

    /// `None` if a new block came between two parts of the answer.
    fn try_coins(
        &mut self,
        network: Network,
        addresses: &[Address],
    ) -> Result<Option<Coins>, ClientError> {
        let mut tip = None;
        let mut all = Coins { position: 0, coins: Vec::new() };
        // Even without addresses, the answer has the position.
        let parts = addresses.len().div_ceil(MAX_ADDRESSES).max(1);
        for part in 0..parts {
            let left = &addresses[part * MAX_ADDRESSES..];
            let (mut left, mut after) = (&left[..left.len().min(MAX_ADDRESSES)], None);
            loop {
                let texts = left.iter().map(|address| address.to_text(network)).collect();
                let request = Request::Coins { addresses: texts, after };
                let answer: CoinsText = self.ask(request)?;
                if tip.get_or_insert_with(|| answer.tip.clone()) != &answer.tip {
                    return Ok(None);
                }
                all.position = answer.position;
                for coin in &answer.coins {
                    let coin: Coin = from_text(coin, "").map_err(|_| ClientError::Unreadable)?;
                    all.coins.push(coin);
                }
                if !answer.more {
                    break;
                }
                let last = all.coins.last().ok_or(ClientError::Unreadable)?;
                let owner = left.iter().position(|address| *address == last.entry.output.address);
                left = &left[owner.ok_or(ClientError::Unreadable)?..];
                after = Some(to_text(&last.outpoint));
            }
        }
        Ok(Some(all))
    }

    pub fn connect(&mut self, node: SocketAddr) -> Result<(), ClientError> {
        self.ask(Request::Connect { node })
    }

    pub fn stop(&mut self) -> Result<(), ClientError> {
        self.ask(Request::Stop)
    }

    fn ask_id(&mut self, request: Request) -> Result<Hash256, ClientError> {
        let id: String = self.ask(request)?;
        from_text(&id, "").map_err(|_| ClientError::Unreadable)
    }

    fn ask<T: DeserializeOwned>(&mut self, request: Request) -> Result<T, ClientError> {
        let envelope = Envelope { secret: self.secret.clone(), request };
        write_line(self.stream.get_ref(), &envelope)?;
        let line = read_line(&mut self.stream)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        match serde_json::from_str(&line).map_err(|_| ClientError::Unreadable)? {
            Answer::Ok(value) => serde_json::from_value(value).map_err(|_| ClientError::Unreadable),
            Answer::Error(error) if error == STOPPING => Err(ClientError::NotRunning),
            Answer::Error(error) => Err(ClientError::Refused(harmless(&error))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_that_was_taken_over_cannot_send_commands_to_the_terminal() {
        assert_eq!(harmless("no\u{1b}]0;title\u{7}\r\n\u{9b}2J, Zoë"), "no]0;title2J, Zoë");
        assert_eq!(harmless(&"a".repeat(10_000)).len(), 500);
    }

    #[test]
    fn only_a_small_file_is_read() {
        let folder = tempfile::TempDir::new().unwrap();
        let path = folder.path().join(FILE_NAME);
        assert!(matches!(Client::open(folder.path()), Err(ClientError::NotRunning)));
        fs::write(&path, "x".repeat(5_000)).unwrap();
        assert_eq!(read_small(&path).unwrap().len(), 1_000);
        #[cfg(unix)]
        {
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink("/dev/zero", &path).unwrap();
            assert!(read_small(&path).is_err());
            // This one would wait for someone who writes.
            fs::remove_file(&path).unwrap();
            assert!(std::process::Command::new("mkfifo").arg(&path).status().unwrap().success());
            assert!(read_small(&path).is_err());
        }
    }
}
