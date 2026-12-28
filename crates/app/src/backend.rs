//! What works behind the window: a node, a wallet and a miner.
//!
//! Each has a thread of its own, so the window never has to wait for them. Those of the
//! node and the miner only watch programs of their own. They keep a [`State`] up to date,
//! which the window shows, and answer its [`Command`]s with [`Event`]s.

use std::{
    fs,
    io::{self, BufRead, BufReader, ErrorKind, Read},
    path::{Path, PathBuf},
    process::{self, Child, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use zero1_core::{address::Address, amount::Amount, network::Network};
use zero1_miner::{Mode, command::Report};
use zero1_node::{
    Joining,
    control::{Client, ClientError, Status, harmless},
};
use zero1_wallet::{
    Cost, Error as WalletError, Plan, PlanError, State as SentState, Target, View, Wallet,
};
use zeroize::Zeroizing;

/// How often to look for new coins. Each time writes to the disk.
const LOOK: Duration = Duration::from_secs(5);
/// How often while a payment is on its way.
const LOOK_SOON: Duration = Duration::from_secs(1);
/// How often to look whether a node that someone else started still runs, and
/// to try again if ours cannot start.
const RETRY: Duration = Duration::from_secs(2);
/// How much of the complaints of the node or the miner to keep, in bytes.
const MAX_ERRORS: u64 = 10_000;
/// How long a report of the miner can be, in bytes.
const MAX_REPORT: u64 = 1_000;
/// With this as its first argument, the program is a miner without a window.
pub const MINER: &str = "miner";
/// How long to wait for everything to end when the window closes. Nothing gets
/// lost if it takes longer.
const PATIENCE: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct Options {
    /// The folder that the other programs use too, `.0101` in the home folder.
    pub folder: PathBuf,
    /// Whether mining uses much memory or little. `None` decides by what is free.
    pub mode: Option<Mode>,
    pub threads: usize,
    pub network: Network,
    /// Whether other computers take part, unlike in the private one of this computer.
    pub is_shared: bool,
    /// How to start the node. It is a program of its own, which gives up everything
    /// it does not need. If strangers find a hole in it, they cannot get at the
    /// wallet.
    pub node: NodeProgram,
}

/// It is also the miner, if its first argument is [`MINER`].
#[derive(Clone, Debug)]
pub struct NodeProgram {
    pub path: PathBuf,
    /// Those of `zero1-node`, but without the folder.
    pub arguments: Vec<String>,
}

impl Options {
    /// Exists if the owner wants the node to help new people join. The node itself
    /// cannot write here, so it cannot decide this.
    fn volunteer_file(&self) -> PathBuf {
        self.folder.join(format!("{}-volunteer.txt", self.network.name()))
    }

    /// Exists if the owner does not want to share anything with volunteers.
    fn keep_all_file(&self) -> PathBuf {
        self.folder.join(format!("{}-keep-all.txt", self.network.name()))
    }

    /// What the owner wants the node to do for others.
    fn read_volunteer(&self) -> Option<Volunteer> {
        let text = fs::read_to_string(self.volunteer_file()).ok()?;
        let is_address = |line: &&str| Address::from_text(line, self.network).is_ok();
        Some(Volunteer { reward: text.lines().map(str::trim).find(is_address).map(Into::into) })
    }

    fn node_folder(&self) -> PathBuf {
        self.folder.join(self.network.name())
    }
}

/// A node that helps new people join.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volunteer {
    /// The address for what miners share with it, if it wants that.
    pub reward: Option<String>,
}

/// What the window shows.
#[derive(Clone, Debug, Default)]
pub struct State {
    pub node: NodeState,
    pub wallet: WalletState,
    pub mining: Mining,
    /// Blocks found since the window was opened.
    pub found: u64,
    /// Those of them that pay a volunteer are counted here instead.
    pub shared: u64,
    /// What takes a while right now.
    pub working: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum NodeState {
    #[default]
    Starting,
    Running {
        blocks: u64,
        connections: usize,
        progress: Progress,
        /// What the router at home said about letting others in.
        router: Option<String>,
        /// How the last visit to the public address book went.
        directory: Option<String>,
        /// Whether it helps new people join, for all to see.
        is_public: bool,
        /// Whether this program has started it.
        is_ours: bool,
    },
    Failed(String),
}

/// How far the node is with what the others have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// It has everything, or it is the only one of a private network.
    UpToDate,
    NoConnection,
    /// The first of two steps for a new node. The numbers are percentages.
    Headers(u8),
    /// The second one.
    Coins(u8),
    /// It was away for a while, or is close to the end.
    Blocks(u8),
}

impl Progress {
    fn new(status: &Status, now_ms: u64) -> Self {
        // The network aims for one block per second, so nobody has to say how
        // many there are.
        let expected = (now_ms.saturating_sub(status.start_ms) / 1_000).max(1);
        // It is not done as long as this is shown.
        let percent = |count: u64| (count.saturating_mul(100) / expected).min(99) as u8;
        match status.joining {
            _ if status.peers.is_empty() => Self::NoConnection,
            Some(Joining::Headers(count)) => Self::Headers(percent(count)),
            Some(Joining::Coins(done)) => Self::Coins(done.min(99)),
            None if status.caught_up => Self::UpToDate,
            None => Self::Blocks(percent(status.blocks)),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub enum WalletState {
    /// Not looked yet.
    #[default]
    Unknown,
    /// There is none, so one has to be made.
    Missing,
    /// There is one that cannot be used.
    Unusable(String),
    Open(Purse),
}

#[derive(Clone, Debug)]
pub struct Purse {
    /// Where to be paid.
    pub address: String,
    pub has_password: bool,
    /// `None` until the node was asked for the first time.
    pub funds: Option<Funds>,
    /// Why the rest may be out of date.
    pub problem: Option<String>,
    /// Whether there may be more coins that only a search can find.
    pub needs_search: bool,
    /// Newest first.
    pub payments: Vec<Payment>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Funds {
    pub spendable: Amount,
    /// The part of these that arrived within about a minute.
    pub fresh: Amount,
    /// Change of payments on their way.
    pub change: Amount,
    /// Mined less than about 17 minutes ago.
    pub unripe: Amount,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payment {
    pub to: String,
    pub amount: Amount,
    pub fee: Amount,
    pub time_ms: u64,
    pub stage: Stage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Waiting,
    Done,
    /// Its coins are gone, but may come back.
    InDoubt,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Mining {
    #[default]
    Off,
    /// Preparing the memory, which can take a minute.
    Preparing,
    On {
        /// In hashes per second, once measured.
        speed: Option<f64>,
        /// How many seconds a block takes on average.
        pace: Option<f64>,
        /// Whether it is slow because too little memory was free.
        is_light: bool,
    },
    Waiting(&'static str),
    Stopping,
    Failed(String),
}

impl Mining {
    pub fn is_off(&self) -> bool {
        matches!(self, Self::Off | Self::Failed(_))
    }
}

/// What a payment would do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quote {
    pub to: String,
    pub amount: Amount,
    pub fee: Amount,
    /// Whether it only joins the wallet's own coins.
    pub is_combination: bool,
}

pub enum Command {
    Create {
        secret: Zeroizing<[u8; 32]>,
        password: Zeroizing<String>,
        /// Whether the wallet existed before, so that it may have coins.
        is_old: bool,
    },
    NewAddress,
    /// Lets the node help new people join, for all to see. The node starts anew for this.
    Volunteer {
        /// Whether it gets what miners share. Everyone can see how much that is.
        earns: bool,
    },
    /// Prepares a payment. Without an amount, it sends everything.
    Review {
        to: Address,
        amount: Option<Amount>,
    },
    /// Prepares to join small coins into larger ones.
    Combine,
    /// Makes the payment prepared last.
    Pay,
    ShowPhrase,
    Search,
    /// Does something that needs the password.
    Unlock {
        password: Zeroizing<String>,
        then: Box<Command>,
    },
}

impl Command {
    /// What people see if it takes a while.
    fn description(&self) -> &'static str {
        match self {
            Self::Create { .. } => "Making the wallet",
            Self::NewAddress => "Making an address",
            Self::Volunteer { .. } => "Telling the node",
            Self::Review { .. } | Self::Combine => "Preparing the payment",
            Self::Pay => "Sending",
            Self::ShowPhrase => "Reading the words",
            Self::Search => "Looking for coins",
            Self::Unlock { then, .. } => then.description(),
        }
    }
}

pub enum Event {
    /// The wallet is ready.
    Created,
    Reviewed(Quote),
    /// The coins are too small to send so much at once.
    ShouldCombine {
        possible: Amount,
    },
    Paid,
    /// The payment was made, but the node did not confirm it. The wallet sends
    /// it again by itself.
    Unconfirmed,
    Phrase(Zeroizing<String>),
    /// Anything else that worked.
    Done,
    /// This needs the password. Send it again in [`Command::Unlock`].
    Locked {
        then: Box<Command>,
        was_wrong: bool,
    },
    Failed(String),
}

type Shared = Arc<Mutex<State>>;
type Wake = Arc<dyn Fn() + Send + Sync>;
type Wanted = Arc<Mutex<Option<Volunteer>>>;

fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Backend {
    options: Options,
    has_private_wallet: bool,
    state: Shared,
    commands: Option<Sender<Command>>,
    events: Receiver<Event>,
    wake: Wake,
    stop: Arc<AtomicBool>,
    /// What the owner wants the node to do for others.
    volunteer: Wanted,
    stop_mining: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Backend {
    /// Starts the node and opens the wallet. `wake` is called whenever there is
    /// something new to show.
    pub fn start(options: Options, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let state = Shared::default();
        let wake: Wake = Arc::new(wake);
        let stop = Arc::new(AtomicBool::new(false));
        let volunteer: Wanted = Arc::new(Mutex::new(options.read_volunteer()));
        let (commands, receiver) = mpsc::channel();
        let (sender, events) = mpsc::channel();
        let node = {
            let (options, state) = (options.clone(), state.clone());
            let (stop, wake) = (stop.clone(), wake.clone());
            let volunteer = volunteer.clone();
            thread::spawn(move || run_node(&options, &state, &stop, &volunteer, &wake))
        };
        let keeper = Keeper {
            network: options.network,
            path: options.folder.join(format!("{}-wallet.json", options.network.name())),
            node: options.node_folder(),
            volunteer_file: options.volunteer_file(),
            volunteer: volunteer.clone(),
            state: state.clone(),
            events: sender,
            wake: wake.clone(),
            wallet: None,
            view: None,
            planned: None,
        };
        let wallet = thread::spawn(move || keeper.run(&receiver));
        let private = options.folder.join(format!("{}-wallet.json", Network::Local.name()));
        Self {
            has_private_wallet: options.is_shared && private.exists(),
            options,
            state,
            commands: Some(commands),
            events,
            wake,
            stop,
            volunteer,
            stop_mining: Arc::default(),
            threads: vec![node, wallet],
        }
    }

    pub fn network(&self) -> Network {
        self.options.network
    }

    /// Whether there is a wallet of the private network that this one replaces.
    pub fn has_private_wallet(&self) -> bool {
        self.has_private_wallet
    }

    /// Whether other computers take part.
    pub fn is_shared(&self) -> bool {
        self.options.is_shared
    }

    /// Stops what [`Command::Volunteer`] has started.
    pub fn stop_helping(&self) -> Result<(), String> {
        remove(&self.options.volunteer_file())?;
        *lock(&self.volunteer) = None;
        Ok(())
    }

    /// What the owner wants the node to do for others.
    pub fn volunteer(&self) -> Option<Volunteer> {
        lock(&self.volunteer).clone()
    }

    /// Whether 1% of the mining is for volunteers.
    pub fn shares(&self) -> bool {
        !self.options.keep_all_file().exists()
    }

    /// Changes that. It counts from the next start of the miner.
    pub fn set_shares(&self, shares: bool) -> Result<(), String> {
        let path = self.options.keep_all_file();
        if shares {
            return remove(&path);
        }
        let text = "Mining shares nothing with volunteers. Delete this file to change that.\n";
        fs::write(path, text).map_err(|error| error.to_string())
    }

    pub fn state(&self) -> State {
        lock(&self.state).clone()
    }

    pub fn send(&self, command: Command) {
        // Shown at once, so that nobody presses a button twice.
        lock(&self.state).working = Some(command.description().into());
        if let Some(commands) = &self.commands {
            // The thread ends only together with this.
            let _ = commands.send(command);
        }
    }

    pub fn next_event(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    /// Mines for the wallet's newest address. Does nothing without a wallet or
    /// while it is mining already.
    pub fn start_mining(&mut self) {
        let mut state = lock(&self.state);
        let WalletState::Open(purse) = &state.wallet else { return };
        if !state.mining.is_off() {
            return;
        }
        let mode = self.options.mode;
        let mode = mode.unwrap_or(if Mode::Fast.fits() { Mode::Fast } else { Mode::Light });
        let mut command = process::Command::new(&self.options.node.path);
        command.arg(MINER).arg("--node").arg(self.options.node_folder());
        command.args(["--address", &purse.address]);
        command.args(["--threads", &self.options.threads.to_string()]);
        command.args(["--report", "--until-closed"]);
        command.arg(if mode == Mode::Light { "--light" } else { "--fast" });
        command.args(["--share", if self.shares() { "yes" } else { "no" }]);
        if !self.is_shared() {
            // Otherwise, blocks that build on old ones would earn nothing.
            command.arg("--alone");
        }
        state.mining = Mining::Preparing;
        drop(state);
        self.stop_mining = Arc::default();
        let (state, stop, wake) = (self.state.clone(), self.stop_mining.clone(), self.wake.clone());
        // The memory is free once the program has ended, so the thread shows that only
        // then.
        self.threads.push(thread::spawn(move || {
            let result = mine(command, mode == Mode::Light, &state, &stop, &wake);
            lock(&state).mining = result.map_or_else(Mining::Failed, |()| Mining::Off);
            wake();
        }));
    }

    pub fn stop_mining(&self) {
        let mut state = lock(&self.state);
        if !state.mining.is_off() {
            state.mining = Mining::Stopping;
            self.stop_mining.store(true, Ordering::Relaxed);
        }
    }
}

/// It is fine if the file is gone already.
fn remove(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.to_string()),
        _ => Ok(()),
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.stop_mining.store(true, Ordering::Relaxed);
        self.stop.store(true, Ordering::Relaxed);
        self.commands = None;
        let end = Instant::now() + PATIENCE;
        while Instant::now() < end && self.threads.iter().any(|thread| !thread.is_finished()) {
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Keeps a node running until `stop` is set. If someone has started one with the
/// same folder already, that one is used.
fn run_node(options: &Options, state: &Shared, stop: &AtomicBool, volunteer: &Wanted, wake: &Wake) {
    let folder = options.node_folder();
    let folder = folder.as_path();
    let is_shared = options.is_shared;
    let is_stopping = || stop.load(Ordering::Relaxed);
    while !is_stopping() {
        if Client::open(folder).is_ok() {
            watch_node(folder, is_shared, false, state, &is_stopping, wake);
            continue;
        }
        let wanted = lock(volunteer).clone();
        let has_changed = || *lock(volunteer) != wanted;
        let is_over = || is_stopping() || has_changed();
        let result = run_program(options, wanted.as_ref(), state, &is_over, wake);
        if let Err(error) = result {
            lock(state).node = NodeState::Failed(error);
            wake();
        } else if has_changed() {
            // It starts anew at once.
            continue;
        }
        pause(stop);
    }
}

/// Waits before trying again.
fn pause(stop: &AtomicBool) {
    let end = Instant::now() + RETRY;
    while Instant::now() < end && !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(50));
    }
}

/// Runs the node as a program of its own until it ends or `is_over`.
fn run_program(
    options: &Options,
    volunteer: Option<&Volunteer>,
    state: &Shared,
    is_over: &dyn Fn() -> bool,
    wake: &Wake,
) -> Result<(), String> {
    let folder = options.node_folder();
    let mut command = process::Command::new(&options.node.path);
    command.args(&options.node.arguments).arg("--folder").arg(&folder).arg("--until-closed");
    if let Some(Volunteer { reward }) = volunteer {
        command.args(["--public", "yes"]);
        if let Some(address) = reward {
            command.args(["--reward", address]);
        }
    }
    command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| format!("The node cannot start: {error}"))?;
    let errors = read_errors(&mut child);
    // The node stops when this is dropped, even if this program crashes.
    let mut input = child.stdin.take();
    let mut end = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => return Err(error.to_string()),
        }
        if is_over() {
            input = None;
            if Instant::now() > *end.get_or_insert_with(|| Instant::now() + PATIENCE / 2) {
                // Nothing that was saved gets lost.
                let _ = child.kill();
            }
        } else {
            watch_node(&folder, options.is_shared, true, state, is_over, wake);
        }
        thread::sleep(Duration::from_millis(20));
    };
    drop(input);
    if status.success() {
        return Ok(());
    }
    Err(what_it_said(errors).unwrap_or_else(|| format!("The node ended: {status}")))
}

/// Shows what the node does until it can no longer be reached or `is_over`.
fn watch_node(
    folder: &Path,
    is_shared: bool,
    is_ours: bool,
    state: &Shared,
    is_over: &dyn Fn() -> bool,
    wake: &Wake,
) {
    let Ok(mut client) = Client::open(folder) else { return };
    while !is_over() {
        let Ok(status) = client.status() else { break };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let progress = match is_shared {
            true => Progress::new(&status, now.as_millis() as u64),
            false => Progress::UpToDate,
        };
        let new = NodeState::Running {
            blocks: status.blocks,
            connections: status.peers.len(),
            progress,
            router: status.router,
            directory: status.directory,
            is_public: status.is_public,
            is_ours,
        };
        let mut state = lock(state);
        if state.node != new {
            state.node = new;
            drop(state);
            wake();
        } else {
            drop(state);
        }
        thread::sleep(Duration::from_millis(500));
    }
    if !is_over() {
        lock(state).node = NodeState::Starting;
        wake();
    }
}

/// Mines with a program of its own until `stop` is set. All that a miner hears comes from
/// the node, so neither should be where the keys of the wallet are.
fn mine(
    mut command: process::Command,
    is_light: bool,
    state: &Shared,
    stop: &AtomicBool,
    wake: &Wake,
) -> Result<(), String> {
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| format!("The miner cannot start: {error}"))?;
    let errors = read_errors(&mut child);
    let output = child.stdout.take().expect("it was asked for");
    let reports = {
        let (state, wake) = (state.clone(), wake.clone());
        thread::spawn(move || {
            // Whoever got into it could send a line that never ends.
            let mut output = BufReader::new(output);
            let mut line = String::new();
            while let Ok(1..) = output.by_ref().take(MAX_REPORT).read_line(&mut line) {
                let Ok(report) = serde_json::from_str(&line) else { return };
                show_report(report, is_light, &state);
                wake();
                line.clear();
            }
        })
    };
    // The miner stops when this is dropped, even if this program crashes.
    let mut input = child.stdin.take();
    let mut end = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => return Err(error.to_string()),
        }
        // Without reports, nobody could tell what it does.
        if stop.load(Ordering::Relaxed) || reports.is_finished() {
            input = None;
            if Instant::now() > *end.get_or_insert_with(|| Instant::now() + PATIENCE / 2) {
                let _ = child.kill();
            }
        }
        thread::sleep(Duration::from_millis(20));
    };
    drop(input);
    let _ = reports.join();
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    Err(what_it_said(errors).unwrap_or_else(|| format!("The miner ended: {status}")))
}

fn show_report(report: Report, is_light: bool, state: &Shared) {
    let mining = match report {
        Report::Found => {
            lock(state).found += 1;
            return;
        }
        Report::Shared => {
            lock(state).shared += 1;
            return;
        }
        Report::NoNode => Mining::Waiting("Waiting for the node"),
        Report::Behind { has_connections: false } => {
            Mining::Waiting("Waiting for a connection to others")
        }
        Report::Behind { .. } => Mining::Waiting("Waiting for the newest blocks"),
        Report::NoMemory => Mining::Waiting("Waiting for other programs to free some memory"),
        Report::Preparing => Mining::Preparing,
        Report::Mining => Mining::On { speed: None, pace: None, is_light },
        Report::Speed { hashes_per_second, seconds_per_block } => {
            Mining::On { speed: Some(hashes_per_second), pace: seconds_per_block, is_light }
        }
    };
    let mut state = lock(state);
    // Whoever pressed the button should see that it did something.
    if state.mining != Mining::Stopping {
        state.mining = mining;
    }
}

/// Collects what a program complains about.
fn read_errors(child: &mut Child) -> JoinHandle<String> {
    let mut errors = child.stderr.take().expect("it was asked for");
    thread::spawn(move || {
        let mut text = Vec::new();
        let _ = errors.by_ref().take(MAX_ERRORS).read_to_end(&mut text);
        // It must not wait for someone to read the rest.
        let _ = io::copy(&mut errors, &mut io::sink());
        String::from_utf8_lossy(&text).into_owned()
    })
}

/// Why a program ended, in its own words.
fn what_it_said(errors: JoinHandle<String>) -> Option<String> {
    let errors = errors.join().unwrap_or_default();
    // Other lines are only remarks.
    let text = errors.split_once("Error: ").map_or(&*errors, |(_, text)| text);
    let text = harmless(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    (!text.is_empty()).then_some(text)
}

/// Why a command did not work.
enum Trouble {
    NeedsPassword,
    WrongPassword,
    ShouldCombine(Amount),
    Unconfirmed,
    Other(String),
}

impl From<WalletError> for Trouble {
    fn from(error: WalletError) -> Self {
        match error {
            WalletError::Locked => Self::NeedsPassword,
            WalletError::WrongPassword => Self::WrongPassword,
            WalletError::Plan(PlanError::TooManyCoins { possible }) => {
                Self::ShouldCombine(possible)
            }
            WalletError::Unconfirmed(_) => Self::Unconfirmed,
            error => Self::Other(in_plain_words(&error)),
        }
    }
}

impl From<ClientError> for Trouble {
    fn from(error: ClientError) -> Self {
        WalletError::Node(error).into()
    }
}

fn in_plain_words(error: &WalletError) -> String {
    match error {
        WalletError::InUse => "Another 0101 program is using the wallet. Close it first.".into(),
        WalletError::Node(ClientError::NotRunning) => {
            "The node is not ready yet. Try again in a moment.".into()
        }
        error => {
            let text = error.to_string();
            let mut letters = text.chars();
            let first = letters.next().map(|first| first.to_uppercase().to_string());
            let end = if text.ends_with(['.', '?']) { "" } else { "." };
            format!("{}{}{end}", first.unwrap_or_default(), letters.as_str())
        }
    }
}

/// Owns the wallet.
struct Keeper {
    network: Network,
    path: PathBuf,
    node: PathBuf,
    volunteer_file: PathBuf,
    volunteer: Wanted,
    state: Shared,
    events: Sender<Event>,
    wake: Wake,
    wallet: Option<Wallet>,
    view: Option<View>,
    /// The payment to be confirmed, and the address that was the next one then.
    planned: Option<(Plan, Address, Address)>,
}

impl Keeper {
    fn run(mut self, commands: &Receiver<Command>) {
        loop {
            self.refresh();
            let wallet = self.wallet.as_ref();
            let is_waiting = wallet.is_some_and(|wallet| {
                wallet.sent().iter().any(|sent| sent.state == SentState::Waiting)
            });
            let is_ready = self.view.is_some();
            let wait = if is_waiting || !is_ready { LOOK_SOON } else { LOOK };
            match commands.recv_timeout(wait) {
                Ok(command) => {
                    let event = self.obey(command);
                    // What has changed shows together with the answer.
                    self.refresh();
                    lock(&self.state).working = None;
                    let _ = self.events.send(event);
                    (self.wake)();
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// Finds out what the wallet has and shows it.
    fn refresh(&mut self) {
        if self.wallet.is_none() {
            match Wallet::open(&self.path) {
                Ok(wallet) => self.wallet = Some(wallet),
                Err(WalletError::Missing(_)) => return self.show(WalletState::Missing),
                Err(WalletError::Damaged) => {
                    return self.show(WalletState::Unusable(format!(
                        "Its file is damaged, but your 24 words can bring the coins back. Move \
                         the file {} to another folder. Then choose \"I already have 24 words\" \
                         here.",
                        self.path.display()
                    )));
                }
                Err(error) => return self.show(WalletState::Unusable(in_plain_words(&error))),
            }
        }
        let Some(wallet) = &mut self.wallet else { return };
        let result = Client::open(&self.node)
            .map_err(WalletError::Node)
            .and_then(|mut node| wallet.update(&mut node));
        let mut problem = match result {
            Ok(view) => {
                let refused = view.refused.first();
                let problem = refused.map(|(_, why)| format!("The node refuses a payment: {why}."));
                let behind = "The node is still fetching blocks, so this may be incomplete.";
                let problem = if view.is_behind { Some(behind.into()) } else { problem };
                self.view = Some(view);
                problem
            }
            // This happens at every start, and the node has its own place to say so.
            Err(WalletError::Node(ClientError::NotRunning)) => None,
            Err(error) => Some(in_plain_words(&error)),
        };
        let address = wallet.address().unwrap_or_else(|error| {
            problem = Some(in_plain_words(&error));
            String::new()
        });
        let amount = |units| Amount::from_units(units).unwrap_or_default();
        let payments = wallet.sent().iter().rev().map(|sent| Payment {
            to: sent.to.clone(),
            amount: amount(sent.amount),
            fee: amount(sent.fee),
            time_ms: sent.time_ms,
            stage: match sent.state {
                SentState::Waiting => Stage::Waiting,
                SentState::Done(_) => Stage::Done,
                SentState::Failed(_) if wallet.is_settled(sent) => Stage::Failed,
                SentState::Failed(_) => Stage::InDoubt,
            },
        });
        let purse = Purse {
            address,
            has_password: wallet.has_password(),
            funds: self.view.as_ref().map(|view| Funds {
                spendable: view.balance(),
                fresh: view.fresh_balance(),
                change: view.change,
                unripe: view.unripe_balance(),
            }),
            problem,
            needs_search: self.view.as_ref().is_some_and(|view| view.needs_search),
            payments: payments.collect(),
        };
        self.show(WalletState::Open(purse));
    }

    fn show(&self, wallet: WalletState) {
        lock(&self.state).wallet = wallet;
        (self.wake)();
    }

    fn obey(&mut self, command: Command) -> Event {
        let (command, password) = match command {
            Command::Unlock { password, then } => (*then, password),
            command => (command, Zeroizing::default()),
        };
        let result = self.unlock_and_try(&command, &password);
        // The keys are in memory only for as long as they are needed.
        if self.wallet.as_ref().is_some_and(|wallet| wallet.has_password() && !wallet.is_locked()) {
            self.wallet = None;
        }
        match result {
            Ok(event) => event,
            Err(Trouble::NeedsPassword) => {
                Event::Locked { then: Box::new(command), was_wrong: false }
            }
            Err(Trouble::WrongPassword) => {
                Event::Locked { then: Box::new(command), was_wrong: true }
            }
            Err(Trouble::ShouldCombine(possible)) => Event::ShouldCombine { possible },
            Err(Trouble::Unconfirmed) => Event::Unconfirmed,
            Err(Trouble::Other(error)) => Event::Failed(error),
        }
    }

    fn unlock_and_try(&mut self, command: &Command, password: &str) -> Result<Event, Trouble> {
        if let Command::Create { secret, password, is_old } = command {
            return self.create(secret, password, *is_old);
        }
        let Some(wallet) = &mut self.wallet else {
            return Err(Trouble::Other("There is no wallet yet.".into()));
        };
        if !password.is_empty() && !matches!(command, Command::ShowPhrase) {
            wallet.unlock(password)?;
        }
        match command {
            Command::Create { .. } | Command::Unlock { .. } => unreachable!("dealt with before"),
            Command::NewAddress => {
                wallet.new_address()?;
                // Its change would now go to the same address.
                self.planned = None;
                Ok(Event::Done)
            }
            Command::Volunteer { earns } => {
                self.start_helping(*earns)?;
                Ok(Event::Done)
            }
            Command::Review { to, amount } => {
                let target = amount.map_or(Target::PayAll(*to), |amount| Target::Pay(*to, amount));
                self.review(target, *to, false)
            }
            Command::Combine => {
                let to = wallet.next_address()?;
                self.review(Target::Combine(to), to, true)
            }
            Command::Pay => self.pay(),
            Command::ShowPhrase if wallet.has_password() && password.is_empty() => {
                Err(Trouble::NeedsPassword)
            }
            Command::ShowPhrase => Ok(Event::Phrase(wallet.phrase(password)?)),
            Command::Search => {
                if wallet.is_locked() {
                    return Err(Trouble::NeedsPassword);
                }
                self.search()
            }
        }
    }

    fn create(
        &mut self,
        secret: &[u8; 32],
        password: &str,
        is_old: bool,
    ) -> Result<Event, Trouble> {
        let mut wallet =
            Wallet::create(&self.path, self.network, secret, password, Cost::default())?;
        if is_old {
            wallet.set_restored()?;
        } else {
            wallet.address()?;
        }
        self.wallet = Some(wallet);
        let found = if is_old { self.search().map(|_| ()) } else { Ok(()) };
        // Otherwise the rewards would go on to the wallet that was here before. This comes
        // after the search, which needs the node, and shows which addresses were used.
        let earned = lock(&self.volunteer).as_ref().is_some_and(|wanted| wanted.reward.is_some());
        if earned {
            self.start_helping(found.is_ok())?;
        }
        let Err(Trouble::Other(error)) = found else { return Ok(Event::Created) };
        let mut text = format!(
            "{error} The wallet is ready, but its coins have not been found yet. Use \
             \"Search for coins\" under \"More\" once the node has caught up."
        );
        if earned {
            text += " Until you become a volunteer again after that, your node helps others \
                     without earning coins.";
        }
        Err(Trouble::Other(text))
    }

    /// The rewards go to an address that is not used for anything else, because all who
    /// call the node learn it.
    fn start_helping(&mut self, earns: bool) -> Result<(), Trouble> {
        let mut text: String =
            "This node helps new people join. Delete this file to stop that.\n".into();
        let mut reward = None;
        if earns {
            let Some(wallet) = &mut self.wallet else { return Err(Trouble::NeedsPassword) };
            if wallet.needs_search() {
                return Err(Trouble::Other(
                    "This wallet was restored, and its coins have not been found yet. Use \
                     \"Search for coins\" first, or help without earning coins."
                        .into(),
                ));
            }
            let address = wallet.new_address()?;
            // The window shows the newest one, for people to give to others.
            wallet.new_address()?;
            self.planned = None;
            text += &format!("It gets its rewards at this address:\n{address}\n");
            reward = Some(address);
        }
        fs::write(&self.volunteer_file, text).map_err(|error| Trouble::Other(error.to_string()))?;
        *lock(&self.volunteer) = Some(Volunteer { reward });
        Ok(())
    }

    fn search(&mut self) -> Result<Event, Trouble> {
        let Some(wallet) = &mut self.wallet else { return Err(Trouble::NeedsPassword) };
        let (state, wake) = (&self.state, &self.wake);
        let mut node = Client::open(&self.node)?;
        let view = wallet.search(&mut node, |count| {
            lock(state).working = Some(format!("Looking for coins, {count} addresses checked"));
            wake();
        })?;
        self.view = Some(view);
        Ok(Event::Done)
    }

    fn review(
        &mut self,
        target: Target,
        to: Address,
        is_combination: bool,
    ) -> Result<Event, Trouble> {
        let Some(wallet) = &mut self.wallet else { return Err(Trouble::NeedsPassword) };
        let view = wallet.update(&mut Client::open(&self.node)?)?;
        let plan = wallet.plan(&view, target, 1)?;
        let (to_text, next) = (to.to_text(wallet.network()), wallet.next_address()?);
        let quote = Quote { to: to_text, amount: plan.amount, fee: plan.fee, is_combination };
        self.view = Some(view);
        self.planned = Some((plan, to, next));
        Ok(Event::Reviewed(quote))
    }

    fn pay(&mut self) -> Result<Event, Trouble> {
        let Some(wallet) = &mut self.wallet else { return Err(Trouble::NeedsPassword) };
        if wallet.is_locked() {
            return Err(Trouble::NeedsPassword);
        }
        let is_current = |(_, _, next): &(_, _, Address)| {
            wallet.next_address().is_ok_and(|address| address == *next)
        };
        // Otherwise the change might go to an address that was given to someone.
        let Some((plan, to, _)) = self.planned.take().filter(is_current) else {
            return Err(Trouble::Other("The wallet has changed. Please check again.".into()));
        };
        let before = wallet.address()?;
        wallet.pay(&mut Client::open(&self.node)?, plan, to)?;
        // The newest address now has the change. Whoever gets it to pay there
        // could find this payment, so the window shows another one. It does no
        // harm if that fails.
        if wallet.address().is_ok_and(|address| address != before) {
            let _ = wallet.new_address();
        }
        Ok(Event::Paid)
    }
}

#[cfg(test)]
mod tests {
    use zero1_node::control::PeerStatus;

    use super::*;

    #[test]
    fn progress_is_never_said_to_be_complete_too_early() {
        let status = |joining, blocks, caught_up, connections| {
            let peer =
                PeerStatus { node: ([1, 2, 3, 4], 5).into(), outgoing: true, is_direct: false };
            Status {
                version: String::new(),
                network: "test".into(),
                start_ms: 1_000_000,
                genesis: String::new(),
                tip: String::new(),
                blocks,
                caught_up,
                joining,
                hashes_per_block: String::new(),
                waiting_payments: 0,
                min_fee_rate: 0,
                listen: None,
                router: None,
                directory: None,
                is_public: false,
                peers: vec![peer; connections],
                known_nodes: 0,
            }
        };
        // 1,000 blocks after the start.
        let progress = |status| Progress::new(&status, 2_000_000);
        let headers = |count| status(Some(Joining::Headers(count)), 0, false, 1);
        assert_eq!(progress(headers(0)), Progress::Headers(0));
        assert_eq!(progress(headers(500)), Progress::Headers(50));
        assert_eq!(progress(headers(5_000)), Progress::Headers(99));
        assert_eq!(progress(headers(u64::MAX)), Progress::Headers(99));
        let coins = |percent| status(Some(Joining::Coins(percent)), 0, true, 1);
        assert_eq!(progress(coins(7)), Progress::Coins(7));
        assert_eq!(progress(coins(100)), Progress::Coins(99));
        assert_eq!(progress(status(None, 250, false, 1)), Progress::Blocks(25));
        assert_eq!(progress(status(None, 250, true, 1)), Progress::UpToDate);
        assert_eq!(progress(status(None, 250, true, 0)), Progress::NoConnection);
        assert_eq!(progress(status(Some(Joining::Coins(1)), 0, true, 0)), Progress::NoConnection);
        // The clock of this computer may be wrong.
        assert_eq!(Progress::new(&status(None, 0, false, 1), 0), Progress::Blocks(0));
    }
}
