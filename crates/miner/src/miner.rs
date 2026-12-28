//! Keeps a crew busy with what the node wants to have mined.

use std::{
    io,
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

use thiserror::Error;
use zero1_core::{
    address::{Address, AddressError},
    block::{Block, tx_root},
    hash::Hash256,
    network::Network,
};
use zero1_node::control::{Client, ClientError, Template};

use crate::{
    crew::Crew,
    memory::{Memory, Mode, Preparation},
};

/// How often to ask the node whether there are new blocks. Mining on top of old
/// ones still earns the reward, but helps less to settle payments.
const ROUND: Duration = Duration::from_millis(100);
/// How often to renew the block even if there are no new ones. It may have room
/// for new payments, and its time should be about right.
const RENEW: Duration = Duration::from_secs(5);
/// How often to look for a node that is not running.
const RETRY: Duration = Duration::from_secs(1);
/// How often to try again if other programs have taken the memory.
const RETRY_MEMORY: Duration = Duration::from_secs(10);
/// How long to go on if the node seems to be behind. This happens for a moment
/// whenever it connects to others.
const DOUBT: Duration = Duration::from_secs(30);
/// One in this many hashes is for a volunteer.
const SHARE: u64 = 100;
/// How long to mine one block for a volunteer at most. A new one comes much sooner,
/// unless someone got into the node and it says nothing more.
const LONGEST_SHARE: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub struct Settings {
    /// The folder of the node.
    pub node: PathBuf,
    /// Who gets the coins.
    pub address: String,
    pub threads: usize,
    pub mode: Mode,
    /// Whether to mine even if the node knows no other nodes or is behind them.
    pub alone: bool,
    /// Whether to mine a little for the volunteers that keep the node up to date.
    pub shares: bool,
}

/// What people may want to know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Waiting for the node to be started.
    NoNode,
    /// Waiting for the node to fetch all blocks from others.
    Behind {
        has_connections: bool,
    },
    /// Preparing the memory for a new mining key.
    Preparing,
    /// Waiting for other programs to free the memory that a new mining key needs.
    NoMemory,
    Mining,
    Found(Hash256),
    /// Found a block that pays a volunteer.
    Shared(Hash256),
    /// The node did not take a block, for this reason.
    Refused(String),
}

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Node(#[from] ClientError),
    #[error(transparent)]
    Address(#[from] AddressError),
    #[error("the system random number generator failed")]
    Randomness,
    #[error(
        "the node wants this computer to mine for someone else. Something may have got into \
         the node, so stop it and get the newest version"
    )]
    WrongReward,
    #[error("mining cannot start: {0}")]
    Mining(#[from] zero1_randomx::Error),
}

pub struct Miner {
    settings: Settings,
    address: Address,
    /// Tells this miner's blocks apart from those of others who use the same
    /// address, so that they never try the same hashes.
    extra: [u8; 16],
    client: Option<Client>,
    crew: Option<(Hash256, Crew)>,
    /// The memory for the next key.
    next: Option<Preparation>,
    sender: Sender<Block>,
    receiver: Receiver<Block>,
    /// Found, but not handed in yet.
    found: Vec<Block>,
    /// The newest block and the number of blocks at the last renewal.
    seen: Option<(String, u64)>,
    renewed: Instant,
    caught_up: Option<Instant>,
    /// What was reported last, except for blocks.
    state: Option<Event>,
    /// By earlier crews.
    hashes: u64,
    hashes_per_block: Option<f64>,
    share: Share,
    /// Whom the block pays that was asked for last, and what tells it apart.
    payee: (Address, [u8; 16]),
}

/// Keeps count of what is mined for volunteers. The node has no say in this, because
/// someone may have got into it.
#[derive(Default)]
struct Share {
    /// All hashes that were counted so far.
    counted: u64,
    /// How many of them went into the current block.
    turn: u64,
    /// Whether that one is for a volunteer.
    is_shared: bool,
    /// How many hashes went into the last one that was not.
    last: u64,
    /// How many hashes were for volunteers.
    shared: u64,
}

impl Share {
    /// Call this only once another block is being mined. Until then, all hashes count
    /// for the one before, no matter what the node has said or left out.
    fn start(&mut self, hashes: u64, is_shared: bool) {
        self.count(hashes);
        (self.turn, self.is_shared) = (0, is_shared);
    }

    fn count(&mut self, hashes: u64) {
        let new = hashes - self.counted;
        self.counted = hashes;
        self.turn += new;
        if self.is_shared {
            self.shared += new;
        } else if self.turn > 0 {
            self.last = self.turn;
        }
    }

    /// Says whether the next block can be for a volunteer, now that there were this many
    /// `hashes` in all. It probably takes about as many as the last one, and even with
    /// those, volunteers must not get more than their share.
    fn is_due(&mut self, hashes: u64) -> bool {
        self.count(hashes);
        self.last > 0 && (self.shared + self.last).saturating_mul(SHARE) <= hashes
    }
}

impl Miner {
    pub fn new(settings: Settings) -> Result<Self, Error> {
        let address = read_address(&settings.address)?;
        let mut extra = [0; 16];
        getrandom::fill(&mut extra).map_err(|_| Error::Randomness)?;
        let (sender, receiver) = mpsc::channel();
        Ok(Self {
            settings,
            address,
            extra,
            client: None,
            crew: None,
            next: None,
            sender,
            receiver,
            found: Vec::new(),
            seen: None,
            renewed: Instant::now(),
            caught_up: None,
            state: None,
            hashes: 0,
            hashes_per_block: None,
            share: Share::default(),
            payee: (address, extra),
        })
    }

    /// How many hashes it has computed so far.
    pub fn hashes(&self) -> u64 {
        self.hashes + self.crew.as_ref().map_or(0, |(_, crew)| crew.hashes())
    }

    /// How many hashes a block takes on average.
    pub fn hashes_per_block(&self) -> Option<f64> {
        self.hashes_per_block
    }

    /// Looks once at what has happened. Call this again and again. It usually
    /// takes a tenth of a second, but longer when the mining key changes. The
    /// search goes on in the background.
    ///
    /// Errors are final. While the node is not running, this waits for it.
    pub fn step(&mut self, report: &mut impl FnMut(Event)) -> Result<(), Error> {
        let (client, is_new) = match self.client.take() {
            Some(client) => (Ok(client), false),
            None => (Client::open(&self.settings.node), true),
        };
        let result = client.and_then(|mut client| {
            let template = self.talk(&mut client, report)?;
            self.client = Some(client);
            Ok(template)
        });
        match result {
            Ok(Some(template)) if !self.is_ours(&template.block) => Err(Error::WrongReward),
            Ok(Some(template)) => self.follow(template, report),
            Ok(None) => Ok(()),
            // The node hangs up when it hears nothing for long, for example while
            // the computer sleeps. The next step finds out whether it still runs.
            Err(ClientError::NotRunning | ClientError::Io(_)) if !is_new => {
                thread::sleep(ROUND);
                Ok(())
            }
            Err(ClientError::NotRunning | ClientError::Io(_)) => {
                self.pause(Event::NoNode, report);
                thread::sleep(RETRY);
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Hands in what was found and gets something new to mine, if there is.
    fn talk(
        &mut self,
        client: &mut Client,
        report: &mut impl FnMut(Event),
    ) -> Result<Option<Template>, ClientError> {
        if self.found.is_empty() {
            self.found.extend(self.receiver.recv_timeout(ROUND));
        }
        self.found.extend(self.receiver.try_iter());
        // After a break in the connection, the rest is handed in again.
        while let Some(block) = self.found.first() {
            // The crew has stopped, so it needs a new block in any case.
            self.seen = None;
            match client.submit_block(block) {
                Ok(id) if block.coinbase.address == self.address => report(Event::Found(id)),
                Ok(id) => report(Event::Shared(id)),
                Err(ClientError::Refused(reason)) => report(Event::Refused(reason)),
                Err(error) => return Err(error),
            }
            self.found.remove(0);
        }

        let status = client.status()?;
        self.hashes_per_block = status.hashes_per_block.parse().ok();
        if status.caught_up {
            self.caught_up = Some(Instant::now());
        }
        let is_ready = self.caught_up.is_some_and(|time| time.elapsed() < DOUBT);
        if !is_ready && !self.settings.alone {
            self.pause(Event::Behind { has_connections: !status.peers.is_empty() }, report);
            return Ok(None);
        }
        let now = Some((status.tip, status.blocks));
        if self.seen == now && self.renewed.elapsed() < RENEW {
            return Ok(None);
        }
        let is_due = self.share.is_due(self.hashes());
        let volunteer = if is_due && self.settings.shares {
            // Whoever got into the node could send nonsense. That is no reason to stop.
            client
                .volunteer_address()?
                .and_then(|text| Some((read_address(&text).ok()?, text)))
                .filter(|(address, _)| *address != self.address)
        } else {
            None
        };
        let (payee, text) = match volunteer {
            Some((address, text)) => {
                // With the usual one, everyone could see that this block comes from the
                // same miner as those that pay us. The volunteer may know our home.
                let mut extra = [0; 16];
                getrandom::fill(&mut extra).map_err(io::Error::other)?;
                ((address, extra), text)
            }
            None => ((self.address, self.extra), self.settings.address.clone()),
        };
        self.payee = payee;
        let template = client.template(&text, &payee.1)?;
        (self.seen, self.renewed) = (now, Instant::now());
        Ok(Some(template))
    }

    /// Whether mining this block pays us, or a volunteer when it is their turn. Whoever
    /// got into the node could name someone else. Once a block is mined, nobody can
    /// change that any more.
    fn is_ours(&self, block: &Block) -> bool {
        (block.coinbase.address, &block.coinbase.extra[..]) == (self.payee.0, &self.payee.1)
            && block.header.tx_root == tx_root(&block.coinbase, &block.payments)
    }

    fn follow(&mut self, template: Template, report: &mut impl FnMut(Event)) -> Result<(), Error> {
        let Settings { mode, threads, .. } = self.settings;
        match &self.crew {
            Some((key, crew)) if *key == template.key => {
                let is_shared = template.block.coinbase.address != self.address;
                self.share.start(self.hashes + crew.hashes(), is_shared);
                match is_shared {
                    true => crew.mine_briefly(template.block, LONGEST_SHARE),
                    false => crew.mine(template.block),
                }
                self.enter(Event::Mining, report);
            }
            _ => {
                if self.state != Some(Event::NoMemory) {
                    self.enter(Event::Preparing, report);
                }
                match self.change_key(template.key) {
                    // After days of mining, there should soon be room again.
                    Err(zero1_randomx::Error::OutOfMemory) if self.hashes > 0 => {
                        self.enter(Event::NoMemory, report);
                        thread::sleep(RETRY_MEMORY);
                    }
                    result => result?,
                }
                // This took a while, so the block is old.
                self.seen = None;
                return Ok(());
            }
        }
        // Everyone gets the new key at the same time. If all miners stopped to
        // prepare for it, there would be no blocks for a while. Computers without
        // room for both keep to the old key until the last moment.
        if template.next_key != template.key && self.next.is_none() && mode.fits() {
            let threads = threads.div_ceil(4);
            self.next = Some(Memory::prepare(template.next_key, mode, threads));
        }
        Ok(())
    }

    fn change_key(&mut self, key: Hash256) -> Result<(), zero1_randomx::Error> {
        let Settings { mode, threads, .. } = self.settings;
        // Frees the memory of the old key first.
        if let Some((_, crew)) = self.crew.take() {
            self.hashes += crew.hashes();
        }
        let next = self.next.take().filter(|next| next.key() == key);
        let memory = match next.and_then(|next| next.finish().ok()) {
            Some(memory) => memory,
            // There may be room now if there was none before.
            None => Memory::prepare(key, mode, threads).finish()?,
        };
        let crew = Crew::new(&memory, threads, self.sender.clone())?;
        self.crew = Some((key, crew));
        Ok(())
    }

    fn pause(&mut self, state: Event, report: &mut impl FnMut(Event)) {
        if let Some((_, crew)) = &self.crew {
            crew.pause();
        }
        self.seen = None;
        self.enter(state, report);
    }

    fn enter(&mut self, state: Event, report: &mut impl FnMut(Event)) {
        if self.state.as_ref() != Some(&state) {
            report(state.clone());
            self.state = Some(state);
        }
    }
}

/// The node says whether the address belongs to its network.
fn read_address(text: &str) -> Result<Address, AddressError> {
    let mut result = Err(AddressError::Malformed);
    for network in [Network::Main, Network::Test, Network::Local] {
        result = Address::from_text(text, network);
        if !matches!(result, Err(AddressError::WrongNetwork)) {
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use zero1_consensus::genesis::Genesis;
    use zero1_core::{keys::Seed, pow::CompactTarget};
    use zero1_randomx::Verifier;

    use super::*;

    #[test]
    fn volunteers_never_get_more_than_their_share() {
        // The lengths of our own turns and of those for volunteers, as someone who got
        // into the node could choose them by naming new blocks.
        for (own, shared) in [(1_000, 1_000), (100, 5_000), (5_000, 100)] {
            let (mut share, mut hashes, mut given) = (Share::default(), 0, 0);
            for turn in 0..200_000 {
                let is_due = share.is_due(hashes);
                assert!(turn > 0 || !is_due);
                share.start(hashes, is_due);
                let done = if is_due { shared } else { own };
                hashes += done;
                given += if is_due { done } else { 0 };
                assert!(given * SHARE <= hashes + shared * SHARE);
            }
            let part = given as f64 / hashes as f64;
            assert!((0.009..=0.0103).contains(&part), "{part}");
        }
        // Without mining in between, it is never due.
        let mut share = Share::default();
        assert!((0..10).all(|_| !share.is_due(0)));
    }

    /// Someone who got into the node could promise a new block and never send it, so that
    /// the one for a volunteer goes on.
    #[test]
    fn a_node_that_breaks_off_does_not_stretch_the_share() {
        let mut share = Share::default();
        share.start(999_000, false);
        assert!(share.is_due(1_000_000));
        share.start(1_000_000, true);
        for hashes in [1_100_000, 1_500_000, 2_000_000] {
            assert!(!share.is_due(hashes));
        }
        share.start(2_000_000, false);
        assert_eq!(share.shared, 1_000_000);
        // The debt lasts, however short our own turns are.
        for hashes in (2_000_000..100_000_000).step_by(100_000) {
            assert!(!share.is_due(hashes), "{hashes}");
            share.start(hashes, false);
        }
    }

    #[test]
    fn the_next_key_is_ready_before_it_is_needed() {
        let settings = Settings {
            node: PathBuf::new(),
            address: Seed::from_bytes([1; 32]).derive(0).address().to_text(Network::Local),
            threads: 2,
            mode: Mode::Light,
            alone: true,
            shares: true,
        };
        let mut miner = Miner::new(settings.clone()).unwrap();
        // Others who mine for the same address must not repeat the same work.
        assert_ne!(Miner::new(settings).unwrap().extra, miner.extra);
        let mut events = Vec::new();
        let mut report = |event| events.push(event);
        let mut block = Genesis::new(Network::Local, 0, "").unwrap().block().clone();
        // Without a parent, no nonce would be good enough.
        block.header.parents = vec![Hash256::default()];
        block.header.target = CompactTarget(0x203f_ffff);
        let key = |number| Hash256([number; 32]);
        let mut follow = |miner: &mut Miner, now, next| {
            let (key, next_key) = (key(now), key(next));
            let template = Template { block: block.clone(), key, next_key, caught_up: true };
            miner.follow(template, &mut report).unwrap();
        };
        let expect_block = |miner: &Miner, now| {
            let verifier = Verifier::new(&key(now)).unwrap();
            // The other thread may have found one at the same moment and hand it
            // in at any time later, even after the key has changed.
            loop {
                let block = miner.receiver.recv_timeout(Duration::from_secs(60)).unwrap();
                if block.header.check(block.header.target, &verifier).is_ok() {
                    break;
                }
            }
        };

        // The first one only prepares, because the block would be old by then.
        follow(&mut miner, 1, 1);
        follow(&mut miner, 1, 1);
        expect_block(&miner, 1);
        assert!(miner.next.is_none());
        follow(&mut miner, 1, 2);
        expect_block(&miner, 1);
        assert_eq!(miner.next.as_ref().unwrap().key(), key(2));
        let hashes = miner.hashes();

        follow(&mut miner, 2, 2);
        assert!(miner.next.is_none());
        assert!(miner.hashes() >= hashes);
        follow(&mut miner, 2, 2);
        expect_block(&miner, 2);
        // One that nobody announced works too, even with another one prepared.
        follow(&mut miner, 2, 3);
        expect_block(&miner, 2);
        follow(&mut miner, 4, 4);
        follow(&mut miner, 4, 4);
        expect_block(&miner, 4);

        let (preparing, mining) = (Event::Preparing, Event::Mining);
        let expected = [&preparing, &mining, &preparing, &mining, &preparing, &mining];
        assert_eq!(events.iter().collect::<Vec<_>>(), expected);
    }
}
