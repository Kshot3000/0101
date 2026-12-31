//! New nodes, and nodes that were away for long, start from the unspent coins of
//! a recent block.

use std::{
    collections::VecDeque,
    fs,
    net::SocketAddr,
    path::Path,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use redb::{BackendError, StorageBackend};
use zero1_consensus::{dag::Depths, genesis::Genesis, headers::KeyedPow};
use zero1_core::{
    block::{Block, BlockHeader, Coinbase},
    encoding::{Decode, Encode},
    hash::Hash256,
    keys::{KeySet, Seed},
    network::Network,
};
use zero1_node::{
    Action, ChainFiles, Config, Hub, Joining, KEEP_SIGNATURES, Message, Node, PeerId, Pow, Reason,
    control::Client,
};
use zero1_pool::{Limits, Pool};
use zero1_storage::{Chain, FirstSync, StorageError};

/// In 2023, so that real nodes also find these chains old.
const START: u64 = 1_700_000_000_000;
/// Blocks are mined this slowly, so that the chain is old enough.
const STEP: u64 = 10_000;
/// Long enough for a block whose unspent coins enough others state.
const LENGTH: u64 = 9_000;
/// Where the chains of [`Chains`] part.
const FORK: u64 = 4_000;

static KEYS: LazyLock<KeySet> = LazyLock::new(|| Seed::from_bytes([1; 32]).derive(0));

/// A mining hash that costs nothing.
struct FreePow;

impl KeyedPow for FreePow {
    fn pow_hash(&self, _key: &Hash256, _header: &[u8]) -> Hash256 {
        Hash256::default()
    }
}

impl Pow for FreePow {}

fn genesis() -> Genesis {
    Genesis::new(Network::Local, START, "").unwrap().with_depths(Depths::new(25, 30))
}

/// A file in memory, because some disks take long to save so many blocks.
#[derive(Clone, Debug, Default)]
struct File(Arc<Mutex<Vec<u8>>>);

impl File {
    fn copy(&self) -> Self {
        Self(Arc::new(Mutex::new(self.0.lock().unwrap().clone())))
    }
}

impl StorageBackend for File {
    fn len(&self) -> Result<u64, BackendError> {
        Ok(self.0.lock().unwrap().len() as u64)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        out.copy_from_slice(&self.0.lock().unwrap()[offset as usize..][..out.len()]);
        Ok(())
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.0.lock().unwrap().resize(len as usize, 0);
        Ok(())
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.0.lock().unwrap()[offset as usize..][..data.len()].copy_from_slice(data);
        Ok(())
    }
}

fn open(file: &File) -> Hub<FreePow> {
    let chain = Chain::open_on(file.clone(), genesis()).unwrap();
    Hub::new(chain, Pool::new(Limits::default()), FreePow)
}

fn tip(hub: &Hub<FreePow>) -> Hash256 {
    hub.chain().headers().dag().selected_tip()
}

fn position(hub: &Hub<FreePow>) -> u64 {
    hub.chain().headers().dag().position(&tip(hub)).unwrap()
}

/// The first block after genesis.
fn first_block(hub: &Hub<FreePow>) -> Hash256 {
    let history = hub.chain().history_after(&genesis().id(), 1).unwrap().unwrap();
    let dag = hub.chain().headers().dag();
    let recent = || dag.selected_chain(&tip(hub)).filter(|id| *id != genesis().id()).last();
    history.first().copied().or_else(recent).unwrap()
}

fn solve(header: &mut BlockHeader) {
    while header.check_quickly(header.target).is_err() {
        header.nonce += 1;
    }
}

fn mine(hub: &mut Hub<FreePow>, extra: u8, now: u64) -> Block {
    let coinbase = Coinbase { address: KEYS.address(), extra: vec![extra] };
    let mut block = hub.next_block(coinbase, now).unwrap();
    solve(&mut block.header);
    hub.submit_block(block.clone(), now).unwrap();
    block
}

/// Where to look for a nonce next, so that made up headers are all different.
static NEXT: AtomicU64 = AtomicU64::new(1);

/// `short` is the start of `main`. `rival` leaves `main` there and has less work.
/// `other` has nothing in common with them but genesis, and most of it is final.
struct Chains {
    short: File,
    main: File,
    rival: File,
    other: File,
}

static CHAINS: LazyLock<Chains> = LazyLock::new(|| {
    let grow = |file: File, extra: u8, length: u64| {
        let mut hub = open(&file);
        while position(&hub) < length {
            let now = START + (position(&hub) + 1) * STEP;
            mine(&mut hub, extra, now);
        }
        drop(hub);
        file
    };
    let short = grow(File::default(), 0, FORK);
    let main = grow(short.copy(), 0, LENGTH);
    let rival = grow(short.copy(), 1, LENGTH - 100);
    let other = grow(File::default(), 2, 200);
    // A node without connections does not do this by itself.
    let mut chain = Chain::open_on(other.clone(), genesis()).unwrap();
    assert_ne!(chain.finalize().unwrap(), genesis().id());
    drop(chain);
    Chains { short, main, rival, other }
});

fn chain(name: &str) -> File {
    match name {
        "short" => CHAINS.short.copy(),
        "main" => CHAINS.main.copy(),
        "rival" => CHAINS.rival.copy(),
        "other" => CHAINS.other.copy(),
        _ => unreachable!(),
    }
}

/// Later than all chains, but not by much.
const NOW: u64 = START + (LENGTH + 100) * STEP;

#[derive(Default)]
struct Files([File; 2]);

impl ChainFiles for Files {
    fn create(&mut self, place: usize) -> Result<FirstSync, StorageError> {
        self.0[place] = File::default();
        FirstSync::create_on(self.0[place].clone(), genesis())
    }

    fn replace(&mut self, place: usize) -> Result<Chain, StorageError> {
        Chain::open_on(self.0[place].clone(), genesis())
    }
}

/// Changes what a node answers. `None` if it does not answer.
type Lie = fn(Message) -> Option<Message>;

fn honest(message: Message) -> Option<Message> {
    Some(message)
}

/// A node that joins, and others that it is connected to.
struct World {
    now: u64,
    node: Hub<FreePow>,
    others: Vec<(Hub<FreePow>, Lie)>,
    /// Those that the node has disconnected, and why.
    ended: Vec<(usize, Reason)>,
    seen: Vec<Joining>,
    asked_for_blocks: usize,
    asked_for_pool: usize,
    /// Whether to stop as soon as the first sync is over.
    until_joined: bool,
}

impl World {
    /// The node starts with a copy of a chain, or with nothing.
    fn new(own: Option<&str>, others: &[(&str, Lie)]) -> Self {
        Self::new_at(NOW, own, others)
    }

    fn new_at(now: u64, own: Option<&str>, others: &[(&str, Lie)]) -> Self {
        let mut node = open(&own.map_or(File::default(), chain));
        node.allow_first_sync(Box::new(Files::default()));
        let others = others.iter().map(|(name, lie)| (open(&chain(name)), *lie)).collect();
        let (ended, seen) = (Vec::new(), Vec::new());
        let mut world = Self {
            now,
            node,
            others,
            ended,
            seen,
            asked_for_blocks: 0,
            asked_for_pool: 0,
            until_joined: false,
        };
        for other in 0..world.others.len() {
            world.connect(other);
        }
        world
    }

    fn connect(&mut self, other: usize) {
        self.node.connect(other as PeerId, true, self.now).unwrap();
        self.others[other].0.connect(0, false, self.now).unwrap();
        self.pass_on();
    }

    /// Lets all messages arrive at once.
    fn pass_on(&mut self) {
        loop {
            let mut queue = VecDeque::new();
            for action in self.node.take_actions() {
                match action {
                    Action::Send(to, data) => queue.push_back((to as usize, data)),
                    Action::Disconnect(other, reason) => {
                        self.ended.push((other as usize, reason));
                        self.others[other as usize].0.disconnect(0, self.now).unwrap();
                    }
                }
            }
            let mut answers = Vec::new();
            for (to, data) in queue {
                match Message::from_bytes(&data).unwrap() {
                    Message::GetBlocks(ids) => self.asked_for_blocks += ids.len(),
                    Message::GetPool => self.asked_for_pool += 1,
                    _ => (),
                }
                self.others[to].0.receive(0, &data, self.now).unwrap();
            }
            for (from, (other, lie)) in self.others.iter_mut().enumerate() {
                for action in other.take_actions() {
                    let data = match action {
                        Action::Send(_, data) => data,
                        // It may want blocks from before the node's start.
                        Action::Disconnect(_, Reason::NoHistory) => {
                            self.node.disconnect(from as PeerId, self.now).unwrap();
                            continue;
                        }
                        Action::Disconnect(_, reason) => panic!("blames the node: {reason:?}"),
                    };
                    answers.extend(lie(Message::from_bytes(&data).unwrap()).map(|m| (from, m)));
                }
            }
            if answers.is_empty() {
                return;
            }
            for (from, message) in answers {
                self.node.receive(from as PeerId, &message.to_bytes(), self.now).unwrap();
                self.seen.extend(self.node.joining());
            }
            if self.until_joined && self.node.joining().is_none() {
                return;
            }
        }
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms / 100 {
            if self.until_joined && self.node.joining().is_none() {
                return;
            }
            self.now += 100;
            self.node.tick(self.now).unwrap();
            for (other, _) in &mut self.others {
                other.tick(self.now).unwrap();
            }
            self.pass_on();
        }
    }

    /// Whether the node has started from the unspent coins.
    fn has_joined(&self) -> bool {
        let first = first_block(&self.others[0].0);
        let chain = self.node.chain();
        chain.header(&first).unwrap().is_some() && chain.block(&first).unwrap().is_none()
    }

    fn assert_same_as(&self, other: usize) {
        let other = &self.others[other].0;
        assert_eq!(tip(&self.node), tip(other));
        assert_eq!(self.node.chain().block_count().unwrap(), other.chain().block_count().unwrap());
        assert!(self.node.is_caught_up());
        assert_eq!(self.node.joining(), None);
    }
}

#[test]
fn a_new_node_joins_and_can_help_the_next() {
    let mut world = World::new(None, &[("main", honest), ("main", honest)]);
    assert!(!world.node.is_caught_up());
    // It waits a while for more nodes to compare with.
    world.run(9_000 + 40_000);
    world.assert_same_as(0);
    assert!(world.has_joined());
    assert!(world.ended.is_empty(), "{:?}", world.ended);
    // Everything after a block that is old enough was checked as usual.
    assert!((4_800..5_100).contains(&world.asked_for_blocks), "{}", world.asked_for_blocks);
    assert!(world.seen.contains(&Joining::Headers(LENGTH)));
    assert!(world.seen.contains(&Joining::Coins(0)) && world.seen.contains(&Joining::Coins(100)));

    // Now it takes part like any other. The other nodes agree with what its
    // blocks state, or its rewards would not be there.
    for _ in 0..3 {
        world.now += STEP;
        mine(&mut world.node, 7, world.now);
        world.pass_on();
        world.assert_same_as(1);
    }
    let coins = |hub: &Hub<FreePow>| {
        let coins = hub.chain().coins_of(&KEYS.address(), None, usize::MAX).unwrap();
        assert!(coins.len() as u64 > LENGTH - 10);
        coins
    };
    assert_eq!(coins(&world.node), coins(&world.others[0].0));

    // The next new node knows only this one.
    let mut next = World::new(None, &[]);
    let lonely = World::new(None, &[]);
    next.others.push((std::mem::replace(&mut world.node, lonely.node), honest));
    next.now = world.now;
    for id in [0, 1] {
        next.others[0].0.disconnect(id, next.now).unwrap();
    }
    next.others[0].0.take_actions();
    next.connect(0);
    next.run(40_000);
    next.assert_same_as(0);
    assert!(next.asked_for_blocks < 5_100, "{}", next.asked_for_blocks);
}

/// The chain with more work wins, whichever node comes first.
#[test]
fn chains_are_compared() {
    for names in [["rival", "main"], ["main", "rival"]] {
        let mut world = World::new(None, &names.map(|name| (name, honest as Lie)));
        world.run(60_000);
        let main = names.iter().position(|name| *name == "main").unwrap();
        assert_eq!(tip(&world.node), tip(&world.others[main].0));
        assert!(world.has_joined());
    }
}

#[test]
fn liars_and_silent_nodes_are_replaced() {
    fn with_header(message: Message, change: fn(&mut BlockHeader)) -> Option<Message> {
        let Message::Headers { after, mut headers, more } = message else { return Some(message) };
        if let Some(last) = headers.last_mut().filter(|_| !more) {
            change(last);
            solve(last);
        }
        Some(Message::Headers { after, headers, more })
    }
    let lies: [(Lie, Option<Reason>); 12] = [
        (|m| with_header(m, |h| h.mining_hash.0[0] = 1), Some(Reason::BadBlock)),
        (|m| with_header(m, |h| h.timestamp_ms = START), Some(Reason::BadBlock)),
        (
            |m| match m {
                Message::Headers { headers, more, .. } => {
                    Some(Message::Headers { after: Hash256([1; 32]), headers, more })
                }
                m => Some(m),
            },
            Some(Reason::Unreadable),
        ),
        (
            |m| match m {
                Message::Headers { after, .. } => {
                    Some(Message::Headers { after, headers: vec![], more: true })
                }
                m => Some(m),
            },
            Some(Reason::Unreadable),
        ),
        // A flood of headers next to the chain, which cost nearly nothing.
        (
            |m| match m {
                Message::Headers { mut headers, .. } => {
                    let mut header = headers.swap_remove(0);
                    header.parents = vec![genesis().id()];
                    header.target = genesis().block().header.target;
                    let flood = (0..1_500).map(|_| {
                        header.nonce = NEXT.fetch_add(1 << 32, Ordering::Relaxed);
                        solve(&mut header);
                        header.clone()
                    });
                    let headers = flood.collect();
                    Some(Message::Headers { after: genesis().id(), headers, more: true })
                }
                m => Some(m),
            },
            Some(Reason::BadBlock),
        ),
        (|m| (!matches!(m, Message::Headers { .. })).then_some(m), Some(Reason::NoAnswer)),
        (|m| (!matches!(m, Message::Parts { .. })).then_some(m), Some(Reason::NoAnswer)),
        (|m| (!matches!(m, Message::Coins { .. })).then_some(m), Some(Reason::NoAnswer)),
        (
            |m| match m {
                Message::Parts { block, parts } => {
                    let mut branches = parts.branches().to_vec();
                    branches.rotate_left(1);
                    let parts = zero1_core::state_root::StateParts::new(branches).unwrap();
                    Some(Message::Parts { block, parts })
                }
                m => Some(m),
            },
            Some(Reason::BadCoins),
        ),
        (
            |m| match m {
                Message::Coins { block, mut page } => {
                    page.coins.last_mut().unwrap().1.created_at += 1;
                    Some(Message::Coins { block, page })
                }
                m => Some(m),
            },
            Some(Reason::BadCoins),
        ),
        (
            |m| match m {
                Message::Block(block) => {
                    let mut block = (*block).clone();
                    block.coinbase.extra.push(1);
                    Some(Message::Block(block.into()))
                }
                m => Some(m),
            },
            Some(Reason::BadCoins),
        ),
        // Not a lie. It just cannot help.
        (
            |m| match m {
                Message::Parts { block, .. } => Some(Message::NoCoins(block)),
                m => Some(m),
            },
            None,
        ),
    ];
    for (number, (lie, reason)) in lies.into_iter().enumerate() {
        let mut world = World::new(None, &[("main", lie), ("main", honest)]);
        world.until_joined = true;
        world.run(80_000);
        assert!(world.has_joined(), "{number}");
        let expected: Vec<_> = reason.into_iter().map(|reason| (0, reason)).collect();
        assert_eq!(world.ended, expected, "{number}");
    }
}

/// Someone who is behind, or just joining too, must not make others believe that
/// there is not more.
/// A header after the end of `main` whose mining hash is made up.
static MADE_UP: LazyLock<BlockHeader> = LazyLock::new(|| {
    let coinbase = Coinbase { address: KEYS.address(), extra: vec![9] };
    let now = START + (LENGTH + 1) * STEP;
    let mut header = open(&chain("main")).next_block(coinbase, now).unwrap().header;
    header.mining_hash.0[0] = 1;
    solve(&mut header);
    header
});

/// Busy nodes end connections to make room for others.
#[test]
fn another_node_goes_on_with_the_headers() {
    /// Never sends the end.
    fn slow(message: Message) -> Option<Message> {
        (!matches!(message, Message::Headers { more: false, .. })).then_some(message)
    }
    /// Sends everything, and then something made up instead of the end.
    fn liar(message: Message) -> Option<Message> {
        Some(match message {
            Message::Headers { headers, .. } if headers.is_empty() => return None,
            Message::Headers { after, mut headers, more: false } => {
                headers.push(MADE_UP.clone());
                Message::Headers { after, headers, more: true }
            }
            message => message,
        })
    }
    /// Claims that there is more after the end of its chain.
    fn endless(message: Message) -> Option<Message> {
        Some(match message {
            Message::Headers { headers, .. } if headers.is_empty() => return None,
            Message::Headers { after, headers, .. } => {
                Message::Headers { after, headers, more: true }
            }
            message => message,
        })
    }
    let cases: [(&str, Lie, bool); 3] =
        [("main", slow, true), ("other", endless, false), ("main", liar, false)];
    for (case, (name, lie, is_kept)) in cases.into_iter().enumerate() {
        let mut world = World::new(None, &[(name, lie)]);
        let Some(Joining::Headers(count)) = world.node.joining() else { panic!("{case}") };
        assert!(count > 100, "{case}: {count}");
        // For a moment, there is nobody else.
        world.node.disconnect(0, world.now).unwrap();
        world.run(1_000);
        assert_eq!(world.node.joining(), Some(Joining::Headers(count)), "{case}");

        world.seen.clear();
        world.others.push((open(&chain("main")), honest));
        world.connect(1);
        world.run(60_000);
        world.assert_same_as(1);
        assert!(world.ended.is_empty(), "{case}: {:?}", world.ended);
        let is_less = |seen: &Joining| matches!(seen, Joining::Headers(n) if *n < count);
        assert_eq!(!world.seen.iter().any(is_less), is_kept, "{case}");
        // It has not fetched all blocks instead.
        assert!(world.asked_for_blocks < 5_100, "{case}: {}", world.asked_for_blocks);
    }
}

#[test]
fn a_node_that_is_behind_does_not_hold_up_others() {
    for behind in [chain("short"), File::default()] {
        let mut world = World::new(None, &[]);
        for file in [behind, chain("main")] {
            world.others.push((open(&file), honest));
            world.connect(world.others.len() - 1);
        }
        world.until_joined = true;
        world.run(60_000);
        world.others.remove(0);
        assert!(world.has_joined());
        assert!(world.ended.is_empty(), "{:?}", world.ended);
    }
}

/// The first node may be the only one for a while. What it says is final only
/// once all others that came later were asked too.
#[test]
fn a_late_connection_still_counts() {
    static HELD: Mutex<Option<Message>> = Mutex::new(None);
    let hold: Lie = |message| match message {
        Message::Block(_) => {
            *HELD.lock().unwrap() = Some(message);
            None
        }
        message => Some(message),
    };
    let mut world = World::new(None, &[("rival", hold)]);
    while HELD.lock().unwrap().is_none() {
        world.run(100);
    }
    world.others.push((open(&chain("main")), honest));
    world.connect(1);
    world.others[0].1 = honest;
    let block = HELD.lock().unwrap().take().unwrap();
    world.node.receive(0, &block.to_bytes(), world.now).unwrap();
    world.pass_on();
    world.run(60_000);
    assert_eq!(tip(&world.node), tip(&world.others[1].0));
    assert!(world.has_joined());
}

/// The computer may sleep during a first sync, or its disk may be slow. The answer
/// is often here already then, behind other messages.
#[test]
fn nobody_is_blamed_while_the_node_itself_is_busy() {
    static HELD: Mutex<Option<Message>> = Mutex::new(None);
    fn hold(message: Message) -> Option<Message> {
        *HELD.lock().unwrap() = Some(message);
        None
    }
    let headers: Lie = |message| match message {
        Message::Headers { .. } => hold(message),
        message => Some(message),
    };
    let coins: Lie = |message| match message {
        Message::Coins { .. } => hold(message),
        message => Some(message),
    };
    let block: Lie = |message| match message {
        Message::Block(_) => hold(message),
        message => Some(message),
    };
    for lie in [headers, coins, block] {
        let mut world = World::new(None, &[("main", lie)]);
        while HELD.lock().unwrap().is_none() {
            world.run(100);
        }
        world.others[0].1 = honest;
        let answer = HELD.lock().unwrap().take().unwrap();
        world.now += 100_000;
        for message in [Message::Ping, answer] {
            world.node.receive(0, &message.to_bytes(), world.now).unwrap();
        }
        world.pass_on();
        world.until_joined = true;
        world.run(60_000);
        assert!(world.ended.is_empty(), "{:?}", world.ended);
        assert!(world.has_joined());
    }
}

#[test]
fn a_node_that_was_away_for_long_joins_again() {
    // Its own chain is part of the real one.
    let later = NOW + 6 * 3_600_000;
    let mut world = World::new_at(later, Some("short"), &[("main", honest)]);
    world.run(40_000);
    world.assert_same_as(0);
    assert!(world.has_joined());

    // After a shorter time, it fetches what it has missed.
    let mut world = World::new(Some("short"), &[("main", honest)]);
    world.run(40_000);
    world.assert_same_as(0);
    assert!(world.seen.is_empty() && !world.has_joined());

    // It never gives up final history, even for a chain with more work. It also
    // does not go back, because the unspent coins are those of an older block.
    for own in ["rival", "other"] {
        let mut world = World::new(Some(own), &[("main", honest)]);
        let before = tip(&world.node);
        world.run(40_000);
        assert_eq!(tip(&world.node), before);
    }
}

/// A node that has joined itself has no older blocks to give.
#[test]
fn missing_blocks_start_a_first_sync() {
    let joined: Lie = |message| match message {
        Message::Block(block) if block.header.timestamp_ms < START + (FORK + 50) * STEP => {
            Some(Message::NoBlock(block.header.id()))
        }
        message => Some(message),
    };
    let mut world = World::new(Some("short"), &[("main", joined)]);
    world.run(40_000);
    world.assert_same_as(0);
    assert!(world.has_joined());
    assert!(world.ended.is_empty());

    // Whoever has no blocks at all cannot start this again and again.
    let useless: Lie = |message| match message {
        Message::Block(block) => Some(Message::NoBlock(block.header.id())),
        message => Some(message),
    };
    let mut world = World::new(Some("short"), &[("main", useless)]);
    world.run(60_000);
    assert!(!world.seen.is_empty() && world.node.joining().is_none());
    assert_eq!(world.ended, [(0, Reason::NoHistory)]);

    // A node that is only a little behind asks someone else.
    let mut world = World::new(Some("rival"), &[("main", joined)]);
    world.run(1_000);
    assert!(world.seen.is_empty());
    assert_eq!(world.ended, [(0, Reason::NoHistory)]);
    world.others.push((open(&chain("main")), honest));
    world.connect(1);
    world.run(20_000);
    world.assert_same_as(1);
}

/// The first node of a network, or one that slept, may mine something before it finds the
/// others. Its newest block then says nothing about how far behind it is.
#[test]
fn own_blocks_do_not_hide_how_far_behind_a_node_is() {
    let joined: Lie = |message| match message {
        Message::Block(block) if block.header.timestamp_ms < START + (FORK + 50) * STEP => {
            Some(Message::NoBlock(block.header.id()))
        }
        message => Some(message),
    };
    let mut world = World::new(Some("short"), &[]);
    for _ in 0..5 {
        world.now += 1_000;
        let now = world.now;
        mine(&mut world.node, 7, now);
    }
    world.others.push((open(&chain("main")), joined));
    world.connect(0);
    world.run(60_000);
    // The other one also got the blocks that this node had mined for nothing.
    assert_eq!(tip(&world.node), tip(&world.others[0].0));
    assert!(world.node.is_caught_up() && world.has_joined());
    assert!(world.ended.is_empty());
}

/// After a first sync, some nodes may not have the next blocks, or say so to do
/// harm. As long as there are others, that must not start it all over again.
#[test]
fn missing_blocks_do_not_repeat_a_first_sync() {
    let useless: Lie = |message| match message {
        Message::Block(block) => Some(Message::NoBlock(block.header.id())),
        message => Some(message),
    };
    // So late that the block to start with is more than 14 hours old.
    let later = NOW + 3 * 3_600_000;
    let others = [("main", honest as Lie), ("main", useless), ("main", useless), ("main", useless)];
    let mut world = World::new_at(later, None, &others);
    world.run(60_000);
    world.assert_same_as(0);
    assert!(world.has_joined());
    let is_coins = |joining: &&Joining| matches!(joining, Joining::Coins(_));
    let headers_again = world.seen.iter().skip_while(|j| !is_coins(j)).filter(|j| !is_coins(j));
    assert_eq!(headers_again.count(), 0);
    assert_eq!(world.ended, [1, 2, 3].map(|other| (other, Reason::NoHistory)));
}

/// A node can also notice that it is far behind while it is connected to others
/// that are too.
#[test]
fn a_better_connection_starts_a_first_sync() {
    let now = NOW + 10 * 3_600_000;
    let mut world = World::new_at(now, None, &[("short", honest)]);
    world.run(20_000);
    world.assert_same_as(0);
    world.others.push((open(&chain("main")), honest));
    world.connect(1);
    assert!(world.node.joining().is_some());
    world.run(40_000);
    world.assert_same_as(1);
    // It started anew, although the first node has nothing to start from. That
    // one now needs blocks that this node has thrown away.
    assert!(world.has_joined());
    assert!(world.asked_for_blocks < (LENGTH + 100) as usize);
    // Once is enough: afterwards the others send new payments by themselves.
    assert_eq!(world.asked_for_pool, 2);
}

/// If nobody has the unspent coins, all blocks are fetched. The same happens if
/// the chain is too short.
#[test]
fn without_unspent_coins_all_blocks_are_fetched() {
    let no_coins: Lie = |message| match message {
        Message::Parts { block, .. } => Some(Message::NoCoins(block)),
        message => Some(message),
    };
    let mut world = World::new(None, &[("main", no_coins)]);
    world.until_joined = true;
    world.run(60_000);
    assert!(!world.node.is_caught_up());
    // Now that it has decided, one more connection does not change that.
    world.others.push((open(&chain("main")), honest));
    world.connect(1);
    assert_eq!(world.node.joining(), None);
    world.until_joined = false;
    world.run(20_000);
    world.assert_same_as(0);
    assert!(!world.has_joined());

    let mut world = World::new(None, &[("short", honest), ("short", honest)]);
    world.run(60_000);
    world.assert_same_as(0);
    assert!(!world.has_joined());
    assert!(world.ended.is_empty());
}

/// The same with real programs, connections and files.
#[test]
fn a_real_node_replaces_its_file() {
    let start = |folder: &Path, connect: Vec<SocketAddr>, keep_signatures| {
        let config = Config {
            folder: folder.to_owned(),
            genesis: genesis(),
            listen: Some(([127, 0, 0, 1], 0).into()),
            ask_router: false,
            control_port: 0,
            connect,
            first_nodes: Vec::new(),
            directory: Vec::new(),
            invitation: None,
            is_first: false,
            reward: None,
            is_direct: false,
            keep_signatures,
            verbose: false,
        };
        let node = Node::start(config, FreePow).unwrap();
        let listen = node.listen().unwrap();
        let thread = thread::spawn(move || node.run().unwrap());
        (thread, listen, Client::open(folder).unwrap())
    };
    let folders = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let main = chain("main");
    fs::write(folders[0].path().join("chain.redb"), &*main.0.lock().unwrap()).unwrap();
    let (old_thread, old_listen, mut old) = start(folders[0].path(), vec![], None);

    // What an interrupted first sync has left does no harm.
    let folder = folders[1].path();
    fs::write(folder.join("new-chain-2.redb"), "left over").unwrap();
    let (thread, _, mut client) = start(folder, vec![old_listen], Some(KEEP_SIGNATURES));
    assert!(!folder.join("new-chain-2.redb").exists());
    let began = Instant::now();
    let blocks = loop {
        let blocks = client.status().unwrap().blocks;
        if blocks > 4_000 {
            break blocks;
        }
        // Blocks arrive one by one only afterwards.
        assert_eq!(blocks, 0);
        assert!(began.elapsed() < Duration::from_secs(120));
        thread::sleep(Duration::from_millis(50));
    };
    client.stop().unwrap();
    thread.join().unwrap();
    let mut files: Vec<_> =
        fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    files.sort_unstable();
    assert_eq!(files, ["chain.redb", "nodes.txt"]);

    // It goes on from there after a restart.
    let (thread, _, mut client) = start(folder, vec![old_listen], Some(KEEP_SIGNATURES));
    assert!(client.status().unwrap().blocks >= blocks);
    let began = Instant::now();
    while client.status().unwrap().blocks <= blocks {
        assert!(began.elapsed() < Duration::from_secs(120));
        thread::sleep(Duration::from_millis(50));
    }

    // A node that keeps everything also fetches everything.
    let (all_thread, _, mut all) = start(folders[2].path(), vec![old_listen], None);
    let began = Instant::now();
    let blocks = loop {
        let blocks = all.status().unwrap().blocks;
        if blocks > 0 {
            break blocks;
        }
        assert!(began.elapsed() < Duration::from_secs(120));
        thread::sleep(Duration::from_millis(5));
    };
    assert!(blocks < 4_000, "{blocks}");

    let nodes = [(&mut client, thread), (&mut all, all_thread), (&mut old, old_thread)];
    for (client, thread) in nodes {
        client.stop().unwrap();
        thread.join().unwrap();
    }
}
