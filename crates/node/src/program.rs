//! The running node.
//!
//! One thread owns the [`Hub`] and does everything in turn. Each connection has
//! two more, which only read and write. A node that sends a lot cannot fill the
//! memory: its next message is read only once the last one is dealt with, and
//! its questions wait while much is still on the way to it.

use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    fs, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use thiserror::Error;
use zero1_consensus::genesis::Genesis;
use zero1_core::{
    address::Address,
    block::{Coinbase, MAX_EXTRA_BYTES},
    encoding::Encode,
    hash::Hash256,
    network::Network,
    transaction::OutPoint,
};
use zero1_pool::{Limits, Pool};
use zero1_storage::{AddError, Chain, FirstSync, StorageError};

use crate::{
    book::{Book, Group, canonical, group},
    control::{
        self, Coin, Coins, MAX_ADDRESSES, MAX_COINS, PeerStatus, Reply, Request, Status, Template,
        coins_reply, from_text, to_reply,
    },
    directory::{Directory, Findings},
    hub::{Action, ChainFiles, Hub, Joining, PeerId, Reason},
    incoming::{MIN_STAY, Places},
    invitation::Invitation,
    keys::Pow,
    message::Message,
    partners::{self, Introductions, LONG, MAX_PARTNERS, Search},
    peer::{Connection, Flow, Greeting, MAX_NODES, greet, lock},
    router::{Home, Opening, RouterError},
};

/// How many connections a node starts itself. It relies on these the most,
/// because nobody else chose them.
const MAX_OUTGOING: usize = 8;
/// Many homes cannot be called, and each of them wants [`MAX_OUTGOING`] places at
/// others.
const MAX_INCOMING: usize = 96;
/// When all places are taken, this many callers at a time still hear about
/// other nodes before their connection ends.
const MAX_TURNED_AWAY: usize = 16;
const CONNECT_TIME: Duration = Duration::from_secs(5);

const TICK: Duration = Duration::from_millis(100);
/// How often to look for nodes to connect to, and for the next mining key.
const LOOK: Duration = Duration::from_secs(1);
/// After this long without a node that takes our calls, one of the first nodes is
/// asked. A node that knows no others does not wait.
const ALONE: Duration = Duration::from_secs(15);
/// The first node of a network waits this long for others that it knows before it goes
/// on alone. What it mines meanwhile would come too late.
const WAIT_FOR_OTHERS: Duration = Duration::from_secs(60);
/// It goes on alone for no longer than this if it may be this home that has no internet
/// connection. The others would then go on without it, and after twelve hours, both sides
/// could stay with their own blocks for good.
const LONGEST_ALONE: Duration = Duration::from_secs(6 * 60 * 60);
/// How long until the next one is asked.
const NEXT_FIRST: Duration = Duration::from_secs(30);
/// A node that knows no others asks this many at once. If it asked only one and
/// that one lied, it would never hear of anybody honest.
const FIRST_AT_START: usize = 3;
/// How many addresses of one first node to try. Names often have two, an old and
/// a new kind.
const MAX_ADDRESSES_OF_FIRST: usize = 2;
/// How often to test an unknown address and to save the address book.
const EXPLORE: Duration = Duration::from_secs(60);
/// How often new blocks are saved. If the power fails, those since then are
/// fetched again from others.
const SAVE: Duration = Duration::from_secs(10);
/// How often to print where the node stands.
const REPORT: Duration = Duration::from_secs(60);

/// How often to visit the public address book. It forgets a node after about half
/// an hour.
const VISIT: Duration = Duration::from_secs(15 * 60);
/// How often if this node has reached no other, or could not be listed.
const VISIT_ALONE: Duration = Duration::from_secs(2 * 60);

/// How often to ask the router again to let others in. It forgets after an hour,
/// or when it is restarted.
const ASK_ROUTER: Duration = Duration::from_secs(20 * 60);
/// How long the router may take to close the port when the node stops.
const CLOSE_TIME: Duration = Duration::from_secs(3);

/// While this many bytes are on their way to a node, its questions wait.
const MAX_WAITING_BYTES: usize = 4_000_000;
/// A node that lets even more pile up is disconnected. What it did not ask for
/// is small, so this takes long.
const MAX_QUEUE_BYTES: usize = 16_000_000;
/// The same two for all nodes together. Each gets an equal share, so those that take
/// nothing can neither fill the memory nor keep the others waiting.
const MAX_WAITING_BYTES_OF_ALL: usize = 128_000_000;
const MAX_QUEUE_BYTES_OF_ALL: usize = 512_000_000;
/// Honest nodes never have more open questions than this.
const MAX_QUESTIONS: usize = 2_000;

/// Another node earns something only after it has been connected for this long. So it
/// takes more than showing up for a moment.
const LONG_ENOUGH: Duration = Duration::from_secs(60 * 60);
/// It must also have been the first to bring a new block in this time. With a block
/// every second, any that keeps up is.
const LATELY: Duration = Duration::from_secs(10 * 60);

/// How long before a mining key takes effect to get it ready, in blocks.
const KEY_LEAD: u64 = 600;

const NODES_FILE: &str = "nodes.txt";
const CHAIN_FILE: &str = "chain.redb";
/// Where a first sync builds new chains.
const NEW_CHAIN_FILES: [&str; 2] = ["new-chain-1.redb", "new-chain-2.redb"];

/// The chain files in the node's folder.
struct Files {
    folder: PathBuf,
    genesis: Genesis,
    keep_signatures: Option<u64>,
}

impl Files {
    fn open(&self) -> Result<Chain, StorageError> {
        let mut chain = Chain::open(self.folder.join(CHAIN_FILE), self.genesis.clone())?;
        chain.keep_signatures(self.keep_signatures);
        chain.save_later();
        Ok(chain)
    }

    /// Whatever is left of a first sync can take up much space, but is of no
    /// use.
    fn remove_new(&self) {
        for name in NEW_CHAIN_FILES {
            let _ = fs::remove_file(self.folder.join(name));
        }
    }
}

impl ChainFiles for Files {
    fn create(&mut self, place: usize) -> Result<FirstSync, StorageError> {
        FirstSync::create(self.folder.join(NEW_CHAIN_FILES[place]), self.genesis.clone())
    }

    fn replace(&mut self, place: usize) -> Result<Chain, StorageError> {
        // This happens at once or not at all, even if the power fails.
        let new = self.folder.join(NEW_CHAIN_FILES[place]);
        fs::rename(new, self.folder.join(CHAIN_FILE))?;
        self.remove_new();
        self.open()
    }
}

/// How many blocks keep their signatures by default: those of about two days.
/// A node that was away for less than 20 hours still needs them, and it takes a
/// while to catch up.
pub const KEEP_SIGNATURES: u64 = 2 * 24 * 60 * 60;

#[derive(Clone, Debug)]
pub struct Config {
    /// Everything the node saves goes here.
    pub folder: PathBuf,
    pub genesis: Genesis,
    /// Where other nodes can connect, if anywhere.
    pub listen: Option<SocketAddr>,
    /// Whether to ask the router at home to let other nodes in. Without that, only
    /// those that this node calls can talk to it.
    pub ask_router: bool,
    /// The port for wallets and miners on this computer. With 0, the system
    /// picks one.
    pub control_port: u16,
    /// Nodes to stay connected to.
    pub connect: Vec<SocketAddr>,
    /// Nodes to ask for others, but only when no other node can be reached: a few
    /// at the very start, later one at a time. Each is an address or a name, with
    /// a port. If all nodes relied on these, whoever
    /// controls them could deceive everyone.
    pub first_nodes: Vec<String>,
    /// Where to enter the public address book of BitTorrent programs, see
    /// [`entrances`](crate::entrances). The node looks for others there when it
    /// cannot reach any, and is listed itself once others can call it. It stays away
    /// if there are no entrances.
    pub directory: Vec<String>,
    /// What others need to join this network, except where this node is.
    pub invitation: Option<Invitation>,
    /// Whether this is the first node of a new network. It is up to date even while
    /// there are no others, so that mining can begin.
    pub is_first: bool,
    /// Where to be paid by miners who share something with the nodes that they call.
    /// Everyone who calls this node learns it.
    pub reward: Option<Address>,
    /// Whether to connect directly to other homes if nobody can call this node.
    pub is_direct: bool,
    /// Discards signatures of blocks that are more than this many positions, so
    /// about this many seconds, behind the tip. With `None`, the node keeps all.
    /// It then also fetches and checks all blocks since the start, which takes
    /// other nodes that still have them.
    pub keep_signatures: Option<u64>,
    /// Whether to print what happens.
    pub verbose: bool,
}

#[derive(Debug, Error)]
pub enum NodeError {
    #[error("cannot use the folder {0}: {1}")]
    Folder(PathBuf, io::Error),
    #[error("cannot listen on {0}: {1}")]
    Listen(SocketAddr, io::Error),
    #[error("cannot open the control interface: {0}")]
    Control(io::Error),
    #[error("cannot choose random numbers")]
    Randomness,
    #[error("the stored chain cannot be used: {0}")]
    Storage(#[from] StorageError),
}

/// The start time of the local network that a node's folder belongs to. A new
/// folder gets the one asked for, or the current time.
pub fn start_time(folder: &Path, asked: Option<u64>) -> io::Result<u64> {
    let path = folder.join("start.txt");
    match fs::read_to_string(&path) {
        Ok(text) => {
            let start = text.trim().parse();
            let start = start.map_err(|_| io::Error::other(format!("{path:?} is damaged")))?;
            if asked.is_some_and(|asked| asked != start) {
                let error = format!("this folder belongs to the network of {start}");
                return Err(io::Error::other(error));
            }
            Ok(start)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let start = asked.unwrap_or_else(now_ms);
            // Otherwise the folder would belong to a network that cannot exist.
            Genesis::new(Network::Local, start, "").map_err(io::Error::other)?;
            fs::create_dir_all(folder)?;
            fs::write(path, start.to_string())?;
            Ok(start)
        }
        Err(error) => Err(error),
    }
}

/// How a connection came about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    /// We chose the other node.
    Called,
    /// It chose us.
    Caller,
    /// Another node brought us together, see [`partners`].
    Partner,
}

enum Event {
    Connected {
        node: SocketAddr,
        side: Side,
        greeting: Greeting,
        flow: Arc<Flow>,
        id: PeerId,
    },
    /// Trying to reach a node has ended. `None` if it did not answer.
    Tried {
        node: SocketAddr,
        name: Option<u64>,
    },
    /// Two nodes that were to call each other did not meet.
    Missed(SocketAddr),
    /// A node has no place for us.
    Full(SocketAddr, Greeting),
    /// Where one of the first nodes is.
    First(Vec<SocketAddr>),
    /// A visit to the public address book has ended.
    Visited(Directory, io::Result<Findings>),
    Message(PeerId, Vec<u8>),
    Ended(PeerId),
    Control(Request, Sender<Reply>),
}

/// What the threads of the program share.
struct Shared {
    genesis: Hash256,
    name: u64,
    /// Where others can connect, or 0. A router may use another port than we do.
    port: AtomicU16,
    /// Where that is, if the router says so.
    outside: Mutex<Option<SocketAddr>>,
    /// What the router said, if it was asked.
    router: Mutex<Option<String>>,
    /// Whether the router lets others in, or there is none.
    is_open: AtomicBool,
    /// Whether someone from outside has called, which proves that it is possible.
    was_called: AtomicBool,
    /// Whether this node may look for partners.
    is_direct: bool,
    next_id: AtomicU64,
    stopped: Arc<AtomicBool>,
    book: Mutex<Book>,
    incoming: Arc<Places>,
    turned_away: Arc<Places>,
    events: Sender<Event>,
}

struct Peer {
    /// Where it can be reached, if it takes connections, or else where it
    /// called from.
    node: SocketAddr,
    /// Where it called from, or where it was called.
    from: SocketAddr,
    side: Side,
    since: Instant,
    /// Whether a partner has stayed for [`LONG`].
    has_stayed: bool,
    name: u64,
    flow: Arc<Flow>,
    questions: VecDeque<Message>,
    /// Where it would like to be paid.
    reward: Option<Address>,
    /// When it last was the first to bring a new block.
    gave_block: Option<Instant>,
}

pub struct Node<P> {
    config: Config,
    listen: Option<SocketAddr>,
    control: SocketAddr,
    shared: Arc<Shared>,
    events: Receiver<Event>,
    hub: Hub<Arc<P>>,
    pow: Arc<P>,
    peers: BTreeMap<PeerId, Peer>,
    /// Nodes that are being called right now.
    calling: HashSet<SocketAddr>,
    /// Partners that we are trying to meet right now.
    meeting: HashSet<SocketAddr>,
    search: Search,
    introductions: Introductions,
    /// When a node that takes our calls was last connected.
    alone_since: Instant,
    /// Which of the first nodes to ask next, and not before when.
    next_first: usize,
    first_pause: Instant,
    /// How many of them to ask without waiting, because this node is new.
    first_at_start: usize,
    router: Option<RouterThread>,
    /// `None` while a visit is going on, and if this node stays away.
    directory: Option<Directory>,
    next_visit: Instant,
    /// The port that the last visit was to list.
    listed_port: Option<u16>,
    /// How the last visit went.
    visited: Option<String>,
    /// Whether someone there answered, so that this home is connected to the internet.
    is_online: bool,
    /// When the last connection ended, or when this node started.
    without_others_since: Instant,
    /// Whether this node was connected to any others.
    had_others: bool,
    /// The address of this computer in the home network.
    at_home: Option<SocketAddr>,
    /// The invitation that was printed last.
    printed: Option<String>,
    stop: bool,
}

/// Keeps a port of the router open. It closes the port when `stop` is dropped,
/// and drops the other end of `closed` after that.
struct RouterThread {
    stop: Sender<()>,
    closed: Receiver<()>,
}

impl<P: Pow> Node<P> {
    /// Opens the stored chain and starts to listen. Nothing is answered before
    /// [`Node::run`].
    pub fn start(config: Config, pow: P) -> Result<Self, NodeError> {
        let folder_error = |error| NodeError::Folder(config.folder.clone(), error);
        fs::create_dir_all(&config.folder).map_err(folder_error)?;
        // This also makes sure that no other node uses the folder.
        let files = Files {
            folder: config.folder.clone(),
            genesis: config.genesis.clone(),
            keep_signatures: config.keep_signatures,
        };
        let chain = files.open()?;
        files.remove_new();

        let mut book = Book::new(config.genesis.network() == Network::Local);
        match fs::read_to_string(config.folder.join(NODES_FILE)) {
            Ok(text) => book.read_text(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(folder_error(error)),
        }
        config.connect.iter().for_each(|node| book.keep(*node));

        let bind = |at: SocketAddr| {
            let listener = TcpListener::bind(at)?;
            let at = listener.local_addr()?;
            Ok((listener, at))
        };
        let listener = match config.listen {
            Some(at) => Some(bind(at).map_err(|error| NodeError::Listen(at, error))?),
            None => None,
        };
        let listen = listener.as_ref().map(|(_, at)| *at);

        let mut name = [0; 8];
        getrandom::fill(&mut name).map_err(|_| NodeError::Randomness)?;
        let (sender, events) = mpsc::channel();
        let shared = Arc::new(Shared {
            genesis: config.genesis.id(),
            name: u64::from_le_bytes(name),
            port: AtomicU16::new(listen.map_or(0, |at| at.port())),
            outside: Mutex::default(),
            router: Mutex::default(),
            is_open: AtomicBool::new(!config.ask_router),
            was_called: AtomicBool::new(false),
            is_direct: config.is_direct,
            next_id: AtomicU64::new(0),
            stopped: Arc::default(),
            book: Mutex::new(book),
            incoming: Places::new(MAX_INCOMING, MIN_STAY),
            turned_away: Places::new(MAX_TURNED_AWAY, MIN_STAY),
            events: sender,
        });

        let control = (Ipv4Addr::LOCALHOST, config.control_port).into();
        let (control, control_at) = bind(control).map_err(NodeError::Control)?;
        let ask = shared.events.clone();
        let ask = move |request| {
            let (sender, reply) = mpsc::channel();
            // Both fail only if the node has stopped.
            let _ = ask.send(Event::Control(request, sender));
            reply.recv().unwrap_or_else(|_| Err(control::STOPPING.into()))
        };
        control::serve(control, &config.folder, shared.stopped.clone(), ask)
            .map_err(NodeError::Control)?;
        if let Some((listener, _)) = listener {
            let shared = shared.clone();
            thread::spawn(move || shared.listen(&listener));
        }

        let faces_others = |at: &SocketAddr| !at.ip().is_loopback();
        let at_home = listen.filter(|at| faces_others(at) && config.invitation.is_some());
        let at_home = at_home
            .and_then(|at| Some(SocketAddr::new(Home::find().ok()?.local().into(), at.port())));
        let router = listen.filter(|at| config.ask_router && faces_others(at)).map(|at| {
            let (stop, stopped) = mpsc::channel();
            let (closing, closed) = mpsc::channel();
            let (shared, verbose) = (shared.clone(), config.verbose);
            thread::spawn(move || {
                shared.keep_open(at.port(), &stopped, verbose);
                drop(closing);
            });
            RouterThread { stop, closed }
        });

        let pow = Arc::new(pow);
        let mut hub = Hub::new(chain, Pool::new(Limits::default()), pow.clone());
        if config.keep_signatures.is_some() {
            hub.allow_first_sync(Box::new(files));
        }
        let is_local = config.genesis.network() == Network::Local;
        let directory = Some(config.directory.clone()).filter(|entrances| !entrances.is_empty());
        let directory =
            directory.map(|entrances| Directory::new(entrances, &shared.genesis, is_local));
        let (peers, calling) = (BTreeMap::new(), HashSet::new());
        // Not everyone should ask the same one.
        let next_first = usize::from_le_bytes(name) % config.first_nodes.len().max(1);
        let is_new = lock(&shared.book).is_empty();
        let first_at_start = if is_new { FIRST_AT_START.min(config.first_nodes.len()) } else { 0 };
        Ok(Self {
            config,
            listen,
            control: control_at,
            shared,
            events,
            hub,
            pow,
            peers,
            calling,
            meeting: HashSet::new(),
            search: Search::new(Instant::now()),
            introductions: Introductions::default(),
            alone_since: Instant::now(),
            next_first,
            first_pause: Instant::now(),
            first_at_start,
            router,
            directory,
            next_visit: Instant::now(),
            listed_port: None,
            visited: None,
            is_online: false,
            without_others_since: Instant::now(),
            had_others: false,
            at_home,
            printed: None,
            stop: false,
        })
    }

    /// Where other nodes can connect.
    pub fn listen(&self) -> Option<SocketAddr> {
        self.listen
    }

    /// Runs until someone asks the node to stop, or until saving fails.
    pub fn run(mut self) -> Result<(), StorageError> {
        let result = self.work();
        self.peers.values().for_each(|peer| peer.flow.close());
        self.save_book();
        result
    }

    fn work(&mut self) -> Result<(), StorageError> {
        let mut tick = Timer::new(TICK);
        let mut look = Timer::new(LOOK);
        let mut explore = Timer::new(EXPLORE);
        let mut report = Timer::new(REPORT);
        let mut save = Timer::new(SAVE);
        while !self.stop {
            match self.events.recv_timeout(tick.left()) {
                Ok(event) => self.handle(event)?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => unreachable!("we hold a sender"),
            }
            if tick.is_due() {
                self.hub.tick(now_ms())?;
                self.carry_out();
                self.answer_questions()?;
            }
            if look.is_due() {
                self.call_nodes();
                self.seek_partners();
                self.ask_first_node();
                self.visit_directory();
                self.prepare_key();
                self.print_invitation();
            }
            if explore.is_due() {
                self.explore();
                self.save_book();
            }
            if save.is_due() {
                self.hub.save()?;
            }
            if report.is_due() {
                let progress = match self.hub.joining() {
                    Some(Joining::Headers(count)) => format!("first sync, {count} headers"),
                    Some(Joining::Coins(percent)) => {
                        format!("first sync, {percent}% of the unspent coins")
                    }
                    None => format!("{} blocks", self.hub.chain().block_count()?),
                };
                self.say(&format!("{progress}, {} connections", self.peers.len()));
            }
        }
        Ok(())
    }

    fn say(&self, text: &str) {
        if self.config.verbose {
            println!("{text}");
        }
    }

    fn handle(&mut self, event: Event) -> Result<(), StorageError> {
        match event {
            Event::Connected { node, side, greeting, flow, id } => {
                match side {
                    Side::Called => self.calling.remove(&node),
                    Side::Partner => self.meeting.remove(&node),
                    Side::Caller => false,
                };
                self.welcome(node, side, greeting, flow, id)?;
            }
            Event::Missed(node) => {
                self.meeting.remove(&node);
            }
            Event::Tried { node, name } => {
                self.calling.remove(&node);
                let mut book = lock(&self.shared.book);
                match name {
                    Some(name) if name == self.shared.name => book.forget(node),
                    Some(_) => book.worked(node, now_ms()),
                    None => book.failed(node, now_ms()),
                }
            }
            Event::Full(node, greeting) => {
                self.calling.remove(&node);
                let mut book = lock(&self.shared.book);
                if greeting.name == self.shared.name {
                    book.forget(node);
                    return Ok(());
                }
                book.suggest_all(&greeting.nodes, node.ip(), true);
                book.worked(node, now_ms());
                book.useless(node, now_ms());
            }
            Event::First(nodes) => {
                for node in nodes {
                    let node = canonical(node);
                    lock(&self.shared.book).suggest_first(node);
                    if !self.busy_nodes().contains(&node) {
                        self.call(node, false);
                    }
                }
            }
            Event::Visited(directory, result) => {
                self.directory = Some(directory);
                self.is_online = result.as_ref().is_ok_and(|findings| findings.answered);
                let is_listed = result.as_ref().is_ok_and(|findings| findings.listed > 0);
                if self.listed_port.is_some() && !is_listed {
                    // The book would forget this node before the next visit.
                    self.next_visit = self.next_visit.min(Instant::now() + VISIT_ALONE);
                }
                let text = match result {
                    Ok(Findings { answered: false, .. }) => "nobody there answered".into(),
                    Ok(Findings { nodes, listed, .. }) => {
                        lock(&self.shared.book).suggest_listed(&nodes);
                        let is_listed = match (self.listed_port, listed) {
                            (None, _) => ", but not this one, because others cannot call it",
                            (_, 0) => ", but this one could not be listed",
                            _ => ", and this one is listed too",
                        };
                        format!("it names {} addresses{is_listed}", nodes.len())
                    }
                    Err(error) => error.to_string(),
                };
                if self.visited.as_ref() != Some(&text) {
                    self.say(&format!("public address book: {text}"));
                }
                self.visited = Some(text);
            }
            Event::Message(id, data) => {
                let Some(peer) = self.peers.get_mut(&id) else { return Ok(()) };
                match Message::split_question(&data) {
                    Some(questions) => {
                        peer.questions.extend(questions);
                        if peer.questions.len() > MAX_QUESTIONS {
                            self.end(id, "it asked for too much")?;
                        } else {
                            self.answer(id)?;
                        }
                    }
                    None => {
                        self.hub.receive(id, &data, now_ms())?;
                        self.carry_out();
                        match Message::for_program(&data) {
                            Some(Message::GetPartner) => self.introduce(id),
                            Some(Message::Partner { node, name }) => self.meet(id, node, name),
                            Some(Message::RewardAt(address)) => {
                                if let Some(peer) = self.peers.get_mut(&id) {
                                    peer.reward = Some(address);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if let Some(peer) = self.peers.get(&id) {
                    peer.flow.set_handled();
                }
            }
            Event::Ended(id) => self.end(id, "the connection ended")?,
            Event::Control(request, reply) => {
                let answer = self.obey(request)?;
                self.carry_out();
                // The client may have gone away.
                let _ = reply.send(answer);
            }
        }
        Ok(())
    }

    // Connections.

    fn welcome(
        &mut self,
        node: SocketAddr,
        side: Side,
        greeting: Greeting,
        flow: Arc<Flow>,
        id: PeerId,
    ) -> Result<(), StorageError> {
        let we_called = side == Side::Called;
        let takes_calls = we_called || greeting.port != 0;
        let from = node;
        let node = if side == Side::Caller && takes_calls {
            SocketAddr::new(node.ip(), greeting.port)
        } else {
            node
        };
        {
            let mut book = lock(&self.shared.book);
            if greeting.name == self.shared.name {
                book.forget(node);
                flow.close();
                return Ok(());
            }
            if we_called {
                book.worked(node, now_ms());
            } else if side == Side::Caller && takes_calls {
                book.suggest(node);
            }
            book.suggest_all(&greeting.nodes, node.ip(), we_called);
        }

        // Two nodes may call each other at the same time. Both keep the call of
        // the one with the lower name.
        let is_same = |peer: &Peer| peer.name == greeting.name && peer.node.ip() == node.ip();
        let twin = self.peers.iter().find(|(_, peer)| is_same(peer));
        if let Some((twin, peer)) = twin.map(|(id, peer)| (*id, peer)) {
            let ours_wins = self.shared.name < greeting.name;
            if (peer.side == Side::Called) == we_called || we_called != ours_wins {
                flow.close();
                return Ok(());
            }
            self.end(twin, "it is connected twice")?;
        }

        let directly = if side == Side::Partner { " directly" } else { "" };
        self.say(&format!("connected{directly} to {node}"));
        let questions = VecDeque::new();
        let peer = Peer {
            node,
            from,
            side,
            since: Instant::now(),
            has_stayed: false,
            name: greeting.name,
            flow,
            questions,
            reward: None,
            gave_block: None,
        };
        // From now on, its messages can be read.
        peer.flow.set_handled();
        if side == Side::Caller
            && let Some(address) = self.config.reward
        {
            peer.flow.push(Message::RewardAt(address).to_bytes());
        }
        self.peers.insert(id, peer);
        self.had_others = true;
        self.hub.connect(id, we_called, now_ms())?;
        self.carry_out();
        Ok(())
    }

    /// Ends a connection, unless that has happened already.
    fn end(&mut self, id: PeerId, reason: &str) -> Result<(), StorageError> {
        if self.drop_peer(id, reason) {
            self.hub.disconnect(id, now_ms())?;
            self.carry_out();
        }
        Ok(())
    }

    fn drop_peer(&mut self, id: PeerId, reason: &str) -> bool {
        let Some(peer) = self.peers.remove(&id) else { return false };
        peer.flow.close();
        self.introductions.forget(id);
        self.without_others_since = Instant::now();
        self.say(&format!("disconnected from {}: {reason}", peer.node));
        true
    }

    /// Does what the hub has decided.
    fn carry_out(&mut self) {
        for id in self.hub.take_givers() {
            if let Some(peer) = self.peers.get_mut(&id) {
                peer.gave_block = Some(Instant::now());
                peer.flow.set_gave_block();
            }
        }
        for action in self.hub.take_actions() {
            match action {
                Action::Send(id, message) => {
                    if let Some(peer) = self.peers.get(&id) {
                        peer.flow.push(message);
                    }
                }
                Action::Disconnect(id, reason) => {
                    if reason == Reason::NoHistory
                        && let Some(peer) = self.peers.get(&id)
                    {
                        lock(&self.shared.book).useless(peer.node, now_ms());
                    }
                    self.drop_peer(id, reason.as_str());
                }
            }
        }
    }

    /// Answers the questions of all nodes that have taken enough of what was
    /// sent before.
    fn answer_questions(&mut self) -> Result<(), StorageError> {
        let most = share(MAX_QUEUE_BYTES, MAX_QUEUE_BYTES_OF_ALL, self.peers.len());
        for id in self.peers.keys().copied().collect::<Vec<_>>() {
            if self.peers[&id].flow.waiting() > most {
                self.end(id, "it does not take what it is sent")?;
            } else {
                self.answer(id)?;
            }
        }
        Ok(())
    }

    fn answer(&mut self, id: PeerId) -> Result<(), StorageError> {
        let most = share(MAX_WAITING_BYTES, MAX_WAITING_BYTES_OF_ALL, self.peers.len());
        while let Some(peer) = self.peers.get_mut(&id)
            && peer.flow.waiting() < most
            && let Some(question) = peer.questions.pop_front()
        {
            self.hub.receive(id, &question.to_bytes(), now_ms())?;
            self.carry_out();
        }
        Ok(())
    }

    fn call_nodes(&mut self) {
        let mut busy = self.busy_nodes();
        let called = self.peers.values().filter(|peer| peer.side == Side::Called);
        let mut groups: HashSet<Group> =
            called.clone().filter_map(|peer| group(peer.node.ip())).collect();
        groups.extend(self.calling.iter().filter_map(|node| group(node.ip())));
        let mut count = called.count() + self.calling.len();
        while count < MAX_OUTGOING {
            let node = lock(&self.shared.book).choose(&busy, &groups, now_ms());
            let Some(node) = node else { break };
            groups.extend(group(node.ip()));
            busy.insert(node);
            count += 1;
            self.call(node, false);
        }
    }

    /// Asks one of the nodes that we called to name a partner, if there are too few.
    fn seek_partners(&mut self) {
        let now = Instant::now();
        let mut count = self.meeting.len();
        for peer in self.peers.values_mut().filter(|peer| peer.side == Side::Partner) {
            count += 1;
            if !peer.has_stayed && now - peer.since >= LONG {
                peer.has_stayed = true;
                self.search.stayed();
            }
        }
        // During a first sync, this node has nothing to pass on.
        let can_be_called = self.shared.is_reachable(self.listen) != Some(false);
        if !self.shared.is_direct
            || can_be_called
            || count >= MAX_PARTNERS
            || self.hub.joining().is_some()
        {
            return;
        }
        let called = self.peers.iter().filter(|(_, peer)| peer.side == Side::Called);
        let called: Vec<_> = called.map(|(id, _)| *id).collect();
        if let Some(id) = self.search.whom_to_ask(&called, now) {
            self.peers[&id].flow.push(Message::GetPartner.to_bytes());
        }
    }

    /// Brings a node that wants a partner together with another one. It says that it can
    /// be called, but knows better if it asks for this.
    fn introduce(&mut self, id: PeerId) {
        let Some(peer) = self.peers.get(&id) else { return };
        if peer.side != Side::Caller {
            return;
        }
        let is_local = self.config.genesis.network() == Network::Local;
        let (node, name, now) = (peer.from, peer.name, Instant::now());
        let other = self.introductions.ask(id, node, name, is_local, now);
        let Some(other) = other.and_then(|other| self.peers.get(&other)) else { return };
        peer.flow.push(Message::Partner { node: other.from, name: other.name }.to_bytes());
        other.flow.push(Message::Partner { node, name }.to_bytes());
    }

    /// Calls the partner that a node has named, while that one calls us.
    fn meet(&mut self, id: PeerId, node: SocketAddr, name: u64) {
        // The hub may just have ended this connection.
        let Some(peer) = self.peers.get(&id) else { return };
        let from = peer.flow.local_address();
        if !self.search.was_asked(id, Instant::now()) {
            return;
        }
        let Ok(from) = from else { return };
        let (node, from) = (canonical(node), canonical(from));
        let is_local = self.config.genesis.network() == Network::Local;
        let partners = self.peers.values().filter(|peer| peer.side == Side::Partner);
        let partners = partners.map(|peer| peer.node).chain(self.meeting.iter().copied());
        let is_known = name == self.shared.name
            || self.peers.values().any(|peer| peer.name == name)
            || self.meeting.contains(&node);
        if is_known
            || partners.clone().count() >= MAX_PARTNERS
            || !partners::is_credible(node, from, partners.map(|node| node.ip()), is_local)
        {
            return;
        }
        self.meeting.insert(node);
        let shared = self.shared.clone();
        thread::spawn(move || {
            let first = shared.name < name;
            let connection = partners::meet(from, node, first)
                .map_err(Into::into)
                .and_then(|stream| greet(stream, first, &shared.genesis, &shared.greeting(false)));
            match connection {
                Ok(connection) if connection.greeting.name == name => {
                    shared.converse(node, Side::Partner, connection);
                }
                Ok(connection) => {
                    connection.flow.close();
                    shared.tell(Event::Missed(node));
                }
                Err(_) => shared.tell(Event::Missed(node)),
            }
        });
    }

    /// Calls some of the first nodes if this node is new, or the next one if no
    /// other can be reached.
    fn ask_first_node(&mut self) {
        let now = Instant::now();
        if self.peers.values().any(|peer| peer.side == Side::Called) {
            self.alone_since = now;
        }
        for _ in 0..std::mem::take(&mut self.first_at_start) {
            self.call_first_node();
            self.first_pause = now + NEXT_FIRST;
        }
        if self.config.first_nodes.is_empty() || !self.is_alone(now) || now < self.first_pause {
            return;
        }
        self.call_first_node();
        self.first_pause = now + NEXT_FIRST;
    }

    /// Whether no other node can be reached. One that knows no others does not have
    /// to try first.
    fn is_alone(&self, now: Instant) -> bool {
        now - self.alone_since >= ALONE || lock(&self.shared.book).is_empty()
    }

    fn call_first_node(&mut self) {
        let first = &self.config.first_nodes;
        let node = first[self.next_first].clone();
        self.next_first = (self.next_first + 1) % first.len();
        let shared = self.shared.clone();
        // To look up a name can take a while.
        thread::spawn(move || {
            if let Ok(found) = node.to_socket_addrs() {
                shared.tell(Event::First(found.take(MAX_ADDRESSES_OF_FIRST).collect()));
            }
        });
    }

    /// Looks for other nodes in the public address book if none can be reached, and
    /// keeps this one listed there if others can call it.
    fn visit_directory(&mut self) {
        let now = Instant::now();
        let port = self.port_to_list();
        let is_new_port = port.is_some() && port != self.listed_port;
        let is_alone = self.is_alone(now);
        if !is_new_port && (now < self.next_visit || port.is_none() && !is_alone) {
            return;
        }
        let Some(mut directory) = self.directory.take() else { return };
        self.listed_port = port;
        self.next_visit = now + if is_alone { VISIT_ALONE } else { VISIT };
        let shared = self.shared.clone();
        thread::spawn(move || {
            let result = directory.visit(port);
            shared.tell(Event::Visited(directory, result));
        });
    }

    /// Where others can call this node, if they can as far as we know. One that never
    /// asked a router is worth a try. So is the first node of a network, because nobody
    /// else is listed, and its owner may have opened the port by hand.
    fn port_to_list(&self) -> Option<u16> {
        self.listen?;
        let shared = &self.shared;
        let is_open = [&shared.is_open, &shared.was_called];
        let is_open = is_open.iter().any(|flag| flag.load(Ordering::Relaxed));
        (is_open || self.config.is_first).then(|| shared.port.load(Ordering::Relaxed))
    }

    /// What others need to join this network. It names this node if they can call it, or
    /// else the one that helped it in. There is none until the router has answered,
    /// because one without an address helps less.
    fn invitation(&self) -> Option<Invitation> {
        let invitation = self.config.invitation?;
        if self.router.is_some() && self.shared.is_reachable(self.listen).is_none() {
            return None;
        }
        // The address of a computer in the same home would lead others nowhere.
        let node = invitation.node.filter(|node| group(node.ip()).is_some());
        let node = lock(&self.shared.outside).or(node);
        Some(Invitation { node, ..invitation })
    }

    fn invitation_at_home(&self) -> Option<Invitation> {
        let node = Some(self.at_home?);
        Some(Invitation { node, ..self.config.invitation? })
    }

    /// Tells whoever runs this in a terminal how others get in, once that is known.
    fn print_invitation(&mut self) {
        let Some(text) = self.invitation().map(|invitation| invitation.to_string()) else { return };
        if self.printed.as_ref() != Some(&text) {
            self.say(&format!("others can join with: zero1-node join {text}"));
            if self.shared.is_reachable(self.listen) == Some(false) && self.config.is_first {
                self.say("but this only works once others can call this node");
            }
            if let Some(at_home) = self.invitation_at_home() {
                self.say(&format!("computers in the same home with: zero1-node join {at_home}"));
            }
            self.printed = Some(text);
        }
    }

    /// Whether there is nothing left to fetch, so that mining is no waste.
    fn is_caught_up(&self) -> bool {
        self.hub.is_caught_up() || self.goes_on_alone()
    }

    /// The first node of a network can be the only one. But if there are others, what it
    /// mines without them is lost.
    fn goes_on_alone(&self) -> bool {
        if !self.config.is_first || !self.peers.is_empty() || self.hub.joining().is_some() {
            return false;
        }
        let knows_others = self.had_others || !lock(&self.shared.book).is_empty();
        let is_new = self.hub.chain().headers().dag().selected_tip() == self.shared.genesis;
        let is_online = self.is_online || self.config.directory.is_empty();
        may_go_on(self.without_others_since.elapsed(), is_new, knows_others, is_online)
    }

    /// Tries an address that nobody here has reached yet. Only those that work
    /// are passed on, and are known to be good when a connection is needed.
    fn explore(&mut self) {
        let busy = self.busy_nodes();
        let node = lock(&self.shared.book).choose_untested(&busy, now_ms());
        if let Some(node) = node {
            self.call(node, true);
        }
    }

    fn busy_nodes(&self) -> HashSet<SocketAddr> {
        self.peers.values().map(|peer| peer.node).chain(self.calling.iter().copied()).collect()
    }

    fn call(&mut self, node: SocketAddr, just_test: bool) {
        self.calling.insert(node);
        let shared = self.shared.clone();
        thread::spawn(move || {
            let stream = if shared.is_direct {
                partners::call(node, CONNECT_TIME)
            } else {
                TcpStream::connect_timeout(&node, CONNECT_TIME)
            };
            let connection = stream
                .map_err(Into::into)
                .and_then(|stream| greet(stream, true, &shared.genesis, &shared.greeting(false)));
            match connection {
                Ok(connection) if just_test => {
                    connection.flow.close();
                    shared.tell(Event::Tried { node, name: Some(connection.greeting.name) });
                }
                Ok(connection) if connection.greeting.is_full => {
                    connection.flow.close();
                    shared.tell(Event::Full(node, connection.greeting));
                }
                Ok(connection) => shared.converse(node, Side::Called, connection),
                Err(_) => shared.tell(Event::Tried { node, name: None }),
            }
        });
    }

    fn save_book(&self) {
        let text = lock(&self.shared.book).to_text();
        // Without the file, the node only has to find others again.
        if let Err(error) = fs::write(self.config.folder.join(NODES_FILE), text) {
            self.say(&format!("cannot save the list of nodes: {error}"));
        }
    }

    /// Gets the next mining key ready before the first block needs it.
    fn prepare_key(&self) {
        if let Some(key) = self.next_key() {
            self.pow.clone().prepare(key);
        }
    }

    /// The mining key in [`KEY_LEAD`] blocks.
    fn next_key(&self) -> Option<Hash256> {
        let dag = self.hub.chain().headers().dag();
        let tip = dag.selected_tip();
        dag.key_block(&tip, dag.position(&tip)? + KEY_LEAD)
    }

    // Control.

    /// The outer error is the node's own and ends it.
    fn obey(&mut self, request: Request) -> Result<Reply, StorageError> {
        Ok(match request {
            Request::Status => to_reply(&self.status()?),
            Request::Template { address, extra } => match self.coinbase(&address, &extra) {
                Ok(coinbase) => {
                    let block = self.hub.next_block(coinbase, now_ms())?;
                    let headers = self.hub.chain().headers();
                    let required = headers.requirements(&block.header.parents);
                    let key = required.expect("these parents were just chosen").pow_key;
                    let next_key = self.next_key().unwrap_or(key);
                    Template { block, key, next_key, caught_up: self.is_caught_up() }.to_reply()
                }
                Err(error) => Err(error),
            },
            Request::VolunteerAddress => {
                let network = self.config.genesis.network();
                to_reply(&self.volunteer_address().map(|address| address.to_text(network)))
            }
            Request::SubmitBlock { block } => match from_text(&block, "block") {
                Ok(block) => self.submit_block(block)?,
                Err(error) => Err(error),
            },
            Request::SubmitPayment { payment } => match from_text(&payment, "payment") {
                Ok(payment) => match self.hub.submit_own_payment(payment, now_ms())? {
                    Ok(txid) => to_reply(&txid.to_string()),
                    Err(error) => Err(error.to_string()),
                },
                Err(error) => Err(error),
            },
            Request::Coins { addresses, after } => {
                match self.owners(&addresses, after.as_deref()) {
                    Ok((owners, after)) => self.coins(&owners, after)?,
                    Err(error) => Err(error),
                }
            }
            Request::Connect { node } => {
                lock(&self.shared.book).keep(node);
                to_reply(&())
            }
            Request::Stop => {
                self.stop = true;
                to_reply(&())
            }
        })
    }

    /// Picks one of the nodes that keep this one up to date. Only those that this
    /// node chose to call count, because anyone can call us as often as they like.
    fn volunteer_address(&self) -> Option<Address> {
        // On one computer, nobody wants to wait for an hour.
        let is_local = self.config.genesis.network() == Network::Local;
        let long_enough = if is_local { Duration::ZERO } else { LONG_ENOUGH };
        let is_useful = |peer: &&Peer| {
            peer.side == Side::Called
                && peer.since.elapsed() >= long_enough
                && peer.gave_block.is_some_and(|time| time.elapsed() < LATELY)
        };
        let addresses = self.peers.values().filter(is_useful).filter_map(|peer| peer.reward);
        let addresses: Vec<_> = addresses.collect();
        let mut random = [0; 8];
        getrandom::fill(&mut random).ok()?;
        let place = u64::from_le_bytes(random).checked_rem(addresses.len() as u64)?;
        addresses.get(place as usize).copied()
    }

    fn submit_block(&mut self, block: zero1_core::block::Block) -> Result<Reply, StorageError> {
        let id = block.header.id();
        // A miner whose connection broke cannot know whether the block arrived.
        if self.hub.chain().contains(&id)? {
            return Ok(to_reply(&id.to_string()));
        }
        match self.hub.submit_block(block, now_ms()) {
            Ok(()) => Ok(to_reply(&id.to_string())),
            Err(AddError::Storage(error)) => Err(error),
            Err(error) => Ok(Err(error.to_string())),
        }
    }

    fn coinbase(&self, address: &str, extra: &str) -> Result<Coinbase, String> {
        let network = self.config.genesis.network();
        let address = Address::from_text(address, network).map_err(|error| error.to_string())?;
        let extra = hex::decode(extra).map_err(|_| "the extra bytes are not in hexadecimal")?;
        if extra.len() > MAX_EXTRA_BYTES {
            return Err(format!("there can be at most {MAX_EXTRA_BYTES} extra bytes"));
        }
        Ok(Coinbase { address, extra })
    }

    /// Reads whose coins to list and where to go on.
    fn owners(
        &self,
        addresses: &[String],
        after: Option<&str>,
    ) -> Result<(Vec<Address>, Option<OutPoint>), String> {
        if addresses.len() > MAX_ADDRESSES {
            return Err(format!("there can be at most {MAX_ADDRESSES} addresses"));
        }
        let network = self.config.genesis.network();
        let read = |text: &String| Address::from_text(text, network).map_err(|e| e.to_string());
        let owners = addresses.iter().map(read).collect::<Result<_, _>>()?;
        Ok((owners, after.map(|coin| from_text(coin, "coin")).transpose()?))
    }

    fn coins(
        &self,
        owners: &[Address],
        mut after: Option<OutPoint>,
    ) -> Result<Reply, StorageError> {
        let chain = self.hub.chain();
        let mut all = Coins { position: chain.next_context().position, coins: Vec::new() };
        for owner in owners {
            // One more than there is room for shows that there are more.
            let limit = MAX_COINS + 1 - all.coins.len();
            let coins = chain.coins_of(owner, after.take().as_ref(), limit)?;
            all.coins.extend(coins.into_iter().map(|(outpoint, entry)| Coin { outpoint, entry }));
            if all.coins.len() > MAX_COINS {
                break;
            }
        }
        let more = all.coins.len() > MAX_COINS;
        all.coins.truncate(MAX_COINS);
        Ok(coins_reply(&chain.headers().dag().selected_tip(), &all, more))
    }

    fn status(&self) -> Result<Status, StorageError> {
        let headers = self.hub.chain().headers();
        let next = headers.requirements(&headers.dag().parents_for_new_block());
        let work = next.expect("these parents fit together").target.work();
        // Inside the statement below, the lock would last until its end.
        let router = lock(&self.shared.router).clone();
        let is_reachable = self.shared.is_reachable(self.listen);
        Ok(Status {
            version: env!("CARGO_PKG_VERSION").into(),
            network: self.config.genesis.network().name().into(),
            start_ms: self.config.genesis.block().header.timestamp_ms,
            genesis: self.shared.genesis.to_string(),
            tip: headers.dag().selected_tip().to_string(),
            blocks: self.hub.chain().block_count()?,
            caught_up: self.is_caught_up(),
            joining: self.hub.joining(),
            hashes_per_block: work.expect("the target is valid").to_string(),
            waiting_payments: self.hub.pool().len() as u64,
            min_fee_rate: self.hub.pool().limits().min_rate.0,
            listen: self.listen,
            router,
            directory: self.visited.clone(),
            is_reachable,
            was_called: self.shared.was_called.load(Ordering::Relaxed),
            invitation: self.invitation().map(|invitation| invitation.to_string()),
            invitation_at_home: self.invitation_at_home().map(|at_home| at_home.to_string()),
            peers: self
                .peers
                .values()
                .map(|peer| PeerStatus {
                    node: peer.node,
                    outgoing: peer.side == Side::Called,
                    is_direct: peer.side == Side::Partner,
                })
                .collect(),
            known_nodes: lock(&self.shared.book).len() as u64,
        })
    }
}

impl<P> Drop for Node<P> {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Relaxed);
        // The file is useless now. If it cannot be removed, that is no problem.
        let _ = fs::remove_file(self.config.folder.join(control::FILE_NAME));
        // Wakes the threads that listen, so that they give up their ports.
        for mut at in self.listen.into_iter().chain([self.control]) {
            if at.ip().is_unspecified() {
                at.set_ip(match at.ip() {
                    IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
                    IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
                });
            }
            let _ = TcpStream::connect_timeout(&at, Duration::from_secs(1));
        }
        if let Some(RouterThread { stop, closed }) = self.router.take() {
            drop(stop);
            let _ = closed.recv_timeout(CLOSE_TIME);
        }
    }
}

impl Shared {
    /// Fails only when the node has stopped. Then nobody needs to know.
    fn tell(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn greeting(&self, is_full: bool) -> Greeting {
        let nodes = lock(&self.book).sample(MAX_NODES);
        Greeting { name: self.name, port: self.port.load(Ordering::Relaxed), is_full, nodes }
    }

    /// Whether others can call this node. `None` as long as nobody knows.
    fn is_reachable(&self, listen: Option<SocketAddr>) -> Option<bool> {
        if listen.is_none() {
            Some(false)
        } else if self.was_called.load(Ordering::Relaxed) {
            Some(true)
        } else {
            // Without an answer, there is no text, and it stays that way if no router was
            // asked.
            lock(&self.router).as_ref().map(|_| self.is_open.load(Ordering::Relaxed))
        }
    }

    /// Asks the router to let others in, again and again until the other end of
    /// `stopped` is gone.
    fn keep_open(&self, port: u16, stopped: &Receiver<()>, verbose: bool) {
        let mut last: Option<Opening> = None;
        loop {
            let wanted = last.as_ref().map_or(port, |opening| opening.port);
            let result = Home::find().and_then(|home| home.open(port, wanted));
            let text = match &result {
                Ok(Opening { address: Some(ip), port, .. }) => {
                    format!("it lets others in at {ip}:{port}")
                }
                Ok(Opening { port, .. }) => format!("it lets others in at port {port}"),
                Err(RouterError::NotAtHome) => RouterError::NotAtHome.to_string(),
                Err(error @ RouterError::NotPublic(_)) => {
                    format!("{error}, so others cannot call this node")
                }
                Err(error) => format!(
                    "{error}, so others can call this node only if you open port {port} in the \
                     router yourself"
                ),
            };
            let is_open = matches!(result, Ok(_) | Err(RouterError::NotAtHome));
            self.is_open.store(is_open, Ordering::Relaxed);
            last = result.ok();
            self.port.store(last.as_ref().map_or(port, |last| last.port), Ordering::Relaxed);
            *lock(&self.outside) = last
                .as_ref()
                .and_then(|last| Some(SocketAddr::new(last.address?.into(), last.port)));
            let is_new = lock(&self.router).replace(text.clone()).as_ref() != Some(&text);
            if verbose && is_new {
                println!("router: {text}");
            }
            if stopped.recv_timeout(ASK_ROUTER) != Err(RecvTimeoutError::Timeout) {
                break;
            }
        }
        last.iter().for_each(Opening::close);
    }

    fn listen(self: &Arc<Self>, listener: &TcpListener) {
        loop {
            let accepted = listener.accept();
            if self.stopped.load(Ordering::Relaxed) {
                return;
            }
            let Ok((stream, from)) = accepted else {
                // For example, if too many files are open.
                thread::sleep(Duration::from_millis(100));
                continue;
            };
            let from = canonical(from);
            let group = group(from.ip());
            let place = self.incoming.take_or_replace(group);
            let is_full = place.is_none();
            let Some(place) = place.or_else(|| self.turned_away.take(group)) else {
                continue;
            };
            let shared = self.clone();
            thread::spawn(move || {
                let greeting = shared.greeting(is_full);
                let connection = greet(stream, false, &shared.genesis, &greeting);
                match connection {
                    Ok(connection) if is_full => {
                        let Greeting { name, port, .. } = connection.greeting;
                        if name != shared.name && port != 0 {
                            lock(&shared.book).suggest(SocketAddr::new(from.ip(), port));
                        }
                    }
                    Ok(connection) => {
                        if group.is_some() {
                            shared.was_called.store(true, Ordering::Relaxed);
                        }
                        place.set_flow(connection.flow.clone());
                        shared.converse(from, Side::Caller, connection);
                    }
                    Err(_) => {}
                }
                drop(place);
            });
        }
    }

    /// Reads what a node says until the connection ends.
    fn converse(&self, node: SocketAddr, side: Side, connection: Connection) {
        let Connection { greeting, flow, mut incoming, outgoing } = connection;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let writer = thread::spawn(move || outgoing.run());
        self.tell(Event::Connected { node, side, greeting, flow: flow.clone(), id });
        while !self.stopped.load(Ordering::Relaxed) && flow.wait_handled() {
            let Ok(message) = incoming.next() else { break };
            self.tell(Event::Message(id, message));
        }
        flow.close();
        self.tell(Event::Ended(id));
        // The place of this connection is free only when all of it is gone.
        let _ = writer.join();
    }
}

struct Timer {
    every: Duration,
    next: Instant,
}

impl Timer {
    fn new(every: Duration) -> Self {
        Self { every, next: Instant::now() }
    }

    fn left(&self) -> Duration {
        self.next.saturating_duration_since(Instant::now())
    }

    fn is_due(&mut self) -> bool {
        let is_due = self.left().is_zero();
        if is_due {
            self.next = Instant::now() + self.every;
        }
        is_due
    }
}

fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

/// Whether the first node of a network mines after so much `time` without others.
fn may_go_on(time: Duration, is_new: bool, knows_others: bool, is_online: bool) -> bool {
    // Homes that nobody can call are not in the book, so after a new start, this one does
    // not know whether there are any. Only a chain without blocks shows that there are none.
    is_new && !knows_others
        || time >= WAIT_FOR_OTHERS && (!knows_others || is_online || time < LONGEST_ALONE)
}

/// How much may wait for each of this many `nodes`: at most `one`, and `all` for all
/// of them together.
fn share(one: usize, all: usize, nodes: usize) -> usize {
    one.min(all / nodes.max(1))
}

#[cfg(test)]
mod tests {
    use zero1_net::MAX_MESSAGE_BYTES;

    use super::*;

    #[test]
    fn the_first_node_does_not_leave_the_others_behind() {
        let (soon, late) = (WAIT_FOR_OTHERS, LONGEST_ALONE);
        // Whoever starts a network can mine at once, and for as long as nobody comes.
        assert!(may_go_on(Duration::ZERO, true, false, false));
        assert!(may_go_on(late, false, false, false));
        // After a new start, there may be others that only have to call.
        assert!(!may_go_on(Duration::ZERO, false, false, true));
        assert!(!may_go_on(Duration::ZERO, true, true, true));
        assert!(may_go_on(soon, false, true, false));
        // They are gone, or it is this home that has lost its connection.
        assert!(may_go_on(late, false, true, true));
        assert!(!may_go_on(late, false, true, false));
    }

    #[test]
    fn nodes_share_the_memory() {
        let waiting = |nodes| share(MAX_WAITING_BYTES, MAX_WAITING_BYTES_OF_ALL, nodes);
        let queue = |nodes| share(MAX_QUEUE_BYTES, MAX_QUEUE_BYTES_OF_ALL, nodes);
        assert_eq!([0, 1, 32].map(waiting), [MAX_WAITING_BYTES; 3]);
        assert_eq!([0, 1, 32].map(queue), [MAX_QUEUE_BYTES; 3]);
        let full = MAX_INCOMING + MAX_OUTGOING;
        // The next answer never has to wait for more than one full block, and one that
        // was allowed must not end the connection.
        assert!(waiting(full) >= MAX_MESSAGE_BYTES);
        assert!(queue(full) > 2 * (waiting(full) + MAX_MESSAGE_BYTES));
    }
}
