//! Runs whole networks in one thread, with a clock of their own.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, LazyLock},
};

use redb::backends::InMemoryBackend;
use zero1_consensus::{
    dag::Depths,
    genesis::Genesis,
    headers::{KeyedPow, MAX_FUTURE_MS},
    state::REWARD_INDEX,
};
use zero1_core::{
    amount::{Amount, COIN},
    block::{Block, Coinbase, MAX_BLOCK_BYTES, MAX_BLOCK_COINS, tx_root, witness_root},
    encoding::{Decode, Encode},
    hash::Hash256,
    keys::{KeySet, Seed},
    network::Network,
    state_root::STATE_INTERVAL,
    transaction::{KeyChoice, OutPoint, Transaction, TxOutput, Witness},
    validation::COINBASE_MATURITY,
};
use zero1_net::MAX_MESSAGE_BYTES;
use zero1_node::{Action, Hub, MAX_IDS, Message, PeerId, Reason};
use zero1_pool::{Limits, Pool};
use zero1_storage::Chain;

const START: u64 = 1_800_000_000_000;
/// How long a message travels, unless a test says otherwise.
const DELAY: u64 = 150;

static KEYS: LazyLock<KeySet> = LazyLock::new(|| Seed::from_bytes([1; 32]).derive(0));

/// A mining hash that costs nothing.
struct FreePow;

impl KeyedPow for FreePow {
    fn pow_hash(&self, _key: &Hash256, _header: &[u8]) -> Hash256 {
        Hash256::default()
    }
}

fn hub() -> Hub<FreePow> {
    hub_with(Depths::default())
}

fn hub_with(depths: Depths) -> Hub<FreePow> {
    hub_that_keeps(None, depths)
}

/// Signatures more than `kept` positions behind the tip are discarded.
fn hub_that_keeps(kept: Option<u64>, depths: Depths) -> Hub<FreePow> {
    let genesis = Genesis::new(Network::Local, START, "").unwrap().with_depths(depths);
    let mut chain = Chain::open_on(InMemoryBackend::new(), genesis).unwrap();
    chain.keep_signatures(kept);
    Hub::new(chain, Pool::new(Limits::default()), FreePow)
}

fn solve(mut block: Block) -> Block {
    while block.header.check_quickly(block.header.target).is_err() {
        block.header.nonce += 1;
    }
    block
}

/// Makes every block different.
fn coinbase(number: u64) -> Coinbase {
    Coinbase { address: KEYS.address(), extra: number.to_bytes() }
}

/// Mines a block without telling anyone.
fn mine(hub: &Hub<FreePow>, number: u64, now: u64) -> Block {
    solve(hub.next_block(coinbase(number), now).unwrap())
}

fn tip(hub: &Hub<FreePow>) -> Hash256 {
    hub.chain().headers().dag().selected_tip()
}

fn len(hub: &Hub<FreePow>) -> usize {
    hub.chain().block_count().unwrap() as usize + 1
}

/// Spends the reward of a block and pays the lowest fee.
fn pay(reward: Hash256) -> Transaction {
    let output =
        |units| TxOutput { amount: Amount::from_units(units).unwrap(), address: KEYS.address() };
    let input = OutPoint { source: reward, index: REWARD_INDEX };
    let mut tx = Transaction::payment(vec![input], vec![output(84 * COIN - 200_000)]);
    tx.sign(Network::Local, &[output(84 * COIN)], &[&*KEYS], KeyChoice::Primary).unwrap();
    tx
}

#[derive(Default)]
struct Net {
    now: u64,
    nodes: Vec<Hub<FreePow>>,
    /// Both ends of every connection, by node and name.
    links: HashMap<(usize, PeerId), (usize, PeerId)>,
    delays: HashMap<PeerId, u64>,
    /// Messages on their way, by when they arrive and in which order they were
    /// sent.
    traffic: BTreeMap<(u64, u64), (usize, PeerId, Vec<u8>)>,
    sent: u64,
    next_link: PeerId,
    mined: u64,
    /// Who gave up whom for not having old blocks any more.
    useless: Vec<(usize, usize)>,
    /// How many messages of each kind arrived.
    counts: BTreeMap<String, usize>,
}

impl Net {
    fn new(nodes: usize) -> Self {
        Self { now: START, nodes: (0..nodes).map(|_| hub()).collect(), ..Self::default() }
    }

    fn link(&mut self, a: usize, b: usize) {
        self.next_link += 1;
        let ends = [(a, self.next_link), (b, self.next_link)];
        self.links.insert(ends[0], ends[1]);
        self.links.insert(ends[1], ends[0]);
        for (node, name) in ends {
            self.nodes[node].connect(name, node == a, self.now).unwrap();
            self.collect(node);
        }
    }

    fn unlink(&mut self, a: usize, b: usize) {
        let ends: Vec<_> = self
            .links
            .iter()
            .filter(|(x, y)| (x.0, y.0) == (a, b))
            .map(|(x, y)| (*x, *y))
            .collect();
        for (x, y) in ends {
            for (node, name) in [x, y] {
                self.links.remove(&(node, name));
                self.nodes[node].disconnect(name, self.now).unwrap();
                self.collect(node);
            }
        }
    }

    fn collect(&mut self, node: usize) {
        for action in self.nodes[node].take_actions() {
            match action {
                Action::Send(name, data) => {
                    assert!(data.len() <= MAX_MESSAGE_BYTES);
                    if let Some((to, name)) = self.links.get(&(node, name)) {
                        let delay = self.delays.get(name).copied().unwrap_or(DELAY);
                        self.sent += 1;
                        let arrives = (self.now + delay, self.sent);
                        self.traffic.insert(arrives, (*to, *name, data));
                    }
                }
                // Only attackers have such names.
                Action::Disconnect(1_000_000.., _) => {}
                // This one is no fault, but the connection is of no use.
                Action::Disconnect(name, Reason::NoHistory) => {
                    let (other, its_name) = self.links.remove(&(node, name)).unwrap();
                    self.links.remove(&(other, its_name));
                    self.nodes[other].disconnect(its_name, self.now).unwrap();
                    self.collect(other);
                    self.useless.push((node, other));
                }
                Action::Disconnect(_, reason) => panic!("honest nodes stay connected: {reason:?}"),
            }
        }
    }

    fn mine(&mut self, node: usize) -> Hash256 {
        self.mined += 1;
        let block = mine(&self.nodes[node], self.mined, self.now);
        let id = block.header.id();
        self.nodes[node].submit_block(block, self.now).unwrap();
        self.collect(node);
        id
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms / 50 {
            self.now += 50;
            while let Some(first) = self.traffic.first_entry().filter(|e| e.key().0 <= self.now) {
                let (node, name, data) = first.remove();
                if !self.links.contains_key(&(node, name)) {
                    continue;
                }
                let kind = format!("{:?}", Message::from_bytes(&data).unwrap());
                let kind = kind.split([' ', '(']).next().unwrap().to_owned();
                *self.counts.entry(kind).or_default() += 1;
                self.nodes[node].receive(name, &data, self.now).unwrap();
                self.collect(node);
            }
            for node in 0..self.nodes.len() {
                self.nodes[node].tick(self.now).unwrap();
                self.collect(node);
            }
        }
    }

    fn assert_agreement(&self) {
        self.assert_agreement_of(&(0..self.nodes.len()).collect::<Vec<_>>());
    }

    fn assert_agreement_of(&self, nodes: &[usize]) {
        for node in nodes {
            assert_eq!(tip(&self.nodes[*node]), tip(&self.nodes[nodes[0]]));
            assert_eq!(len(&self.nodes[*node]), len(&self.nodes[nodes[0]]));
        }
    }
}

/// A small, repeatable random number generator.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963);
        (self.0 >> 33) as usize % limit
    }
}

/// Blocks travel along a line of nodes, slowly enough that many are mined at the
/// same time.
#[test]
fn nodes_agree_on_one_history() {
    let mut net = Net::new(6);
    for node in 0..5 {
        net.link(node, node + 1);
    }
    let mut random = Random(1);
    for _ in 0..200 {
        net.mine(random.below(6));
        net.run(50 * random.below(14) as u64);
    }
    net.run(3_000);
    net.assert_agreement();
    assert_eq!(len(&net.nodes[0]), 201);
    // Many blocks have several parents, so there really were parallel ones.
    let dag = net.nodes[0].chain().headers().dag();
    let last = tip(&net.nodes[0]);
    let merges = dag.selected_chain(&last).filter_map(|id| dag.placement(&id));
    assert!(merges.filter(|place| place.order.len() > 1).count() > 30);
    assert!(net.nodes.iter().all(Hub::is_caught_up));
}

/// Two halves mine on their own for a while. Then one connection comes back.
#[test]
fn a_split_network_reunites() {
    let mut net = Net::new(6);
    for (a, b) in [(0, 1), (1, 2), (3, 4), (4, 5), (2, 3)] {
        net.link(a, b);
    }
    let mut random = Random(2);
    for _ in 0..20 {
        net.mine(random.below(6));
        net.run(1_000);
    }
    net.unlink(2, 3);
    for _ in 0..60 {
        net.mine(random.below(3));
        net.mine(3 + random.below(3));
        net.mine(3 + random.below(3));
        net.run(1_000);
    }
    assert_ne!(tip(&net.nodes[0]), tip(&net.nodes[5]));
    let better = tip(&net.nodes[5]);
    net.link(0, 5);
    net.run(10_000);
    net.assert_agreement();
    assert_eq!(len(&net.nodes[0]), 1 + 20 + 180);
    let dag = net.nodes[0].chain().headers().dag();
    assert!(tip(&net.nodes[0]) == better || dag.is_ancestor(&better, &tip(&net.nodes[0])).unwrap());
}

/// A new node fetches thousands of blocks from two others while mining goes on.
/// One of them disappears halfway.
#[test]
fn a_new_node_catches_up() {
    let mut net = Net::new(3);
    net.link(0, 1);
    let blocks = 2 * STATE_INTERVAL + 100;
    for _ in 0..blocks {
        net.mine(0);
        net.run(1_000);
    }
    net.assert_len(1, blocks as usize + 1);
    // Miners state the hash of the unspent outputs, and state it correctly.
    let last = net.nodes[0].chain().block(&tip(&net.nodes[0])).unwrap().unwrap();
    assert_ne!(last.header.state_root, Hash256::default());
    let before = last.header.parents[0];
    let reward = OutPoint { source: before, index: REWARD_INDEX };
    assert!(net.nodes[0].chain().utxo(&reward).unwrap().is_some());

    net.counts.clear();
    net.link(2, 0);
    net.link(2, 1);
    net.run(6_000);
    let halfway = len(&net.nodes[2]);
    assert!((500..blocks as usize).contains(&halfway), "{halfway}");
    assert!(!net.nodes[2].is_caught_up());
    net.unlink(2, 0);
    for _ in 0..60 {
        net.mine(1);
        net.run(1_000);
    }
    net.run(5_000);
    net.assert_agreement();
    assert!(net.nodes[2].is_caught_up());
    // Hardly anything was sent twice.
    let sent = net.counts["Block"];
    assert!(sent < blocks as usize + 200, "{sent}");
}

/// Nodes keep only recent headers in memory, but still bring others up to date
/// from any point.
#[test]
fn nodes_help_others_with_old_history() {
    let short = || hub_with(Depths { merge: 60, finality: 100, history: 300 });
    let mut net = Net::new(0);
    net.nodes.extend((0..4).map(|_| short()));
    for node in 1..4 {
        net.link(0, node);
    }
    let mut random = Random(5);
    let mut mine = |net: &mut Net, blocks| {
        for _ in 0..blocks {
            net.mine(random.below(3));
            net.run(50 * random.below(30) as u64);
        }
        net.run(3_000);
    };
    mine(&mut net, 150);
    net.unlink(0, 3);
    let left_at = len(&net.nodes[3]);
    mine(&mut net, 3_500);
    let in_memory = |net: &Net, node: usize| net.nodes[node].chain().headers().dag().len();
    assert!(in_memory(&net, 0) < 1_000, "{}", in_memory(&net, 0));
    let dag = net.nodes[0].chain().headers().dag();
    assert!(!dag.contains(&tip(&net.nodes[3])));

    // One was away for long, and one is new.
    net.counts.clear();
    net.nodes.push(short());
    net.link(3, 0);
    net.link(4, 1);
    net.run(60_000);
    net.assert_agreement();
    mine(&mut net, 100);
    net.assert_agreement();
    assert!(net.nodes.iter().all(Hub::is_caught_up));
    assert!(in_memory(&net, 4) < 1_000);
    let missed = len(&net.nodes[0]) - left_at + len(&net.nodes[0]);
    assert!(net.counts["Block"] < missed, "{} {missed}", net.counts["Block"]);

    // Whoever comes back after a short while hardly has to ask for anything.
    net.counts.clear();
    net.unlink(1, 4);
    mine(&mut net, 10);
    net.link(4, 1);
    net.run(5_000);
    net.assert_agreement();
    assert!(net.counts["GetIds"] <= 4 && net.counts["Block"] <= 12, "{:?}", net.counts);

    // To someone far behind, a node also names old blocks. Otherwise it would
    // be told everything since genesis.
    let (now, node) = (net.now, &mut net.nodes[0]);
    node.connect(1_000, true, now).unwrap();
    let [Action::Send(1_000, question)] = &node.take_actions()[..] else { panic!() };
    let Ok(Message::GetIds { known }) = Message::from_bytes(question) else { panic!() };
    let dag = node.chain().headers().dag();
    let old = known.iter().filter(|id| !dag.contains(id)).count();
    assert!(old >= 3, "{old} of {}", known.len());

    // A new block on top of old history is of no interest, but no crime.
    let nothing = Message::Ids { ids: vec![], more: false };
    node.receive(1_000, &nothing.to_bytes(), now).unwrap();
    node.take_actions();
    let mut block = (*node.chain().block(&known[known.len() - 2]).unwrap().unwrap()).clone();
    block.header.nonce += 1;
    node.receive(1_000, &announcement(&block).to_bytes(), now).unwrap();
    assert_eq!(node.take_actions(), []);
}

/// Nodes without old signatures work like any others, except that a new node has
/// to find one that still has them.
#[test]
fn a_new_node_needs_someone_with_old_signatures() {
    let depths = Depths { merge: 60, finality: 100, history: 300 };
    let mut net = Net::new(0);
    net.nodes.extend([Some(600), None, Some(600)].map(|kept| hub_that_keeps(kept, depths)));
    let mut rewards = Vec::new();
    for _ in 0..COINBASE_MATURITY + 20 {
        net.now += 1_000;
        rewards.push(net.mine(0));
    }
    net.link(0, 1);
    net.link(0, 2);
    net.run(20_000);
    let mut paid = Vec::new();
    for reward in &rewards[..5] {
        net.nodes[0].submit_payment(pay(*reward)).unwrap().unwrap();
        paid.push(net.mine(0));
        net.run(1_000);
    }
    let mine = |net: &mut Net, blocks| {
        for _ in 0..blocks {
            net.mine(0);
            net.run(1_000);
        }
    };
    mine(&mut net, 100);
    net.unlink(0, 2);
    let early = tip(&net.nodes[2]);
    mine(&mut net, 590);
    net.assert_agreement_of(&[0, 1]);
    let has = |net: &Net, node: usize, id| net.nodes[node].chain().block(id).unwrap().is_some();
    assert!(paid.iter().all(|id| has(&net, 1, id) && !has(&net, 0, id)));

    // One that was away for a while needs nothing that is gone.
    net.link(2, 0);
    net.run(10_000);
    net.assert_agreement_of(&[0, 1, 2]);
    assert_ne!(tip(&net.nodes[2]), early);
    assert_eq!(net.useless, []);

    // A new one does, and must not take what it got for everything.
    net.nodes.push(hub_with(depths));
    net.link(3, 0);
    net.run(10_000);
    assert_eq!(net.useless, [(3, 0)]);
    assert!(!net.nodes[3].is_caught_up());
    assert!(!net.nodes[3].chain().contains(&paid[0]).unwrap());
    net.link(3, 0);
    net.link(3, 1);
    net.run(20_000);
    assert_eq!(net.useless, [(3, 0); 2]);
    assert!(net.nodes[3].is_caught_up());
    net.assert_agreement();
    assert!(paid.iter().all(|id| has(&net, 3, id)));
}

/// Payments reach miners at the other end, and blocks do not repeat them.
#[test]
fn payments_travel_once() {
    let mut net = Net::new(4);
    let rewards: Vec<_> = (0..COINBASE_MATURITY + 45)
        .map(|_| {
            net.now += 1_000;
            net.mine(0)
        })
        .collect();
    for node in 0..3 {
        net.link(node, node + 1);
    }
    net.run(20_000);
    net.assert_agreement();
    // Some are sent before the others know of each other's pools.
    let mut sent = HashSet::new();
    net.counts.clear();
    for (n, reward) in rewards[..40].iter().enumerate() {
        let tx = pay(*reward);
        sent.insert(tx.txid());
        net.nodes[n % 4].submit_payment(tx).unwrap().unwrap();
    }
    net.run(2_000);
    for node in &net.nodes {
        assert_eq!(node.pool().len(), 40);
    }
    assert_eq!(net.counts["Payment"], 40 * 3);
    net.mine(3);
    net.run(1_000);
    net.mine(0);
    net.run(1_000);
    net.assert_agreement();
    let mined = net.nodes[1].chain().block(&tip(&net.nodes[1])).unwrap().unwrap().header.parents[0];
    let mined = net.nodes[1].chain().block(&mined).unwrap().unwrap();
    assert_eq!(mined.payments.iter().map(Transaction::txid).collect::<HashSet<_>>(), sent);
    for node in &net.nodes {
        assert!(node.pool().is_empty());
    }
    // Nobody had to ask for a payment again.
    assert_eq!(net.counts["NewBlock"], 6);
    assert_eq!(net.counts.get("Block"), None);
    assert_eq!(net.counts.get("GetBlockPayments"), None);

    // A new node learns of payments that were already waiting.
    net.nodes[0].submit_payment(pay(rewards[41])).unwrap().unwrap();
    net.nodes.push(hub());
    net.link(4, 0);
    net.run(20_000);
    assert_eq!(net.nodes[4].pool().len(), 1);
    // A miner's own payment that nobody knew is fetched with the block.
    let secret = mine_with(&net.nodes[4], vec![pay(rewards[42])], net.now);
    net.nodes[4].submit_block(secret, net.now).unwrap();
    net.collect(4);
    net.run(3_000);
    assert_eq!(net.counts["GetBlockPayments"], 4);
    net.assert_agreement();
}

/// Connections come and go at random, some of them slow. Nobody disconnects an
/// honest node, and in the end all agree and every payment is mined.
#[test]
fn chaos_ends_in_agreement() {
    for seed in 0..4 {
        let mut random = Random(seed);
        let mut net = Net::new(7);
        // Everyone starts with the same coins to spend.
        let start = chain(COINBASE_MATURITY + 60);
        net.now += 2_000_000;
        for node in &mut net.nodes {
            for block in &start {
                node.submit_block(Block::clone(block), net.now).unwrap();
            }
            node.take_actions();
        }
        let mut payments = start[..60].iter().map(|block| pay(block.header.id()));
        let mut waiting = Vec::new();
        for _ in 0..300 {
            let (a, b) = (random.below(7), random.below(7));
            match random.below(10) {
                0..=2 if a != b && !net.links.iter().any(|(x, y)| (x.0, y.0) == (a, b)) => {
                    let delay = [20, 100, 400, 1_500][random.below(4)];
                    net.delays.insert(net.next_link + 1, delay);
                    net.link(a, b);
                }
                3 => net.unlink(a, b),
                4..=6 => drop(net.mine(a)),
                7 | 8 => {
                    if let Some(payment) = payments.next() {
                        net.nodes[a].submit_payment(payment.clone()).unwrap().unwrap();
                        waiting.push(payment);
                    }
                }
                _ => {}
            }
            net.run(50 * random.below(20) as u64);
        }
        for node in 0..6 {
            if !net.links.iter().any(|(x, y)| (x.0, y.0) == (node, node + 1)) {
                net.link(node, node + 1);
            }
        }
        net.run(30_000);
        for _ in 0..5 {
            net.mine(random.below(7));
            net.run(15_000);
        }
        net.assert_agreement();
        let chain = net.nodes[0].chain();
        for payment in waiting {
            let output = OutPoint { source: payment.txid(), index: 0 };
            assert!(chain.utxo(&output).unwrap().is_some());
        }
    }
}

/// Mines a block with these payments and no others.
fn mine_with(hub: &Hub<FreePow>, payments: Vec<Transaction>, now: u64) -> Block {
    let mut block = hub.next_block(coinbase(u64::MAX), now).unwrap();
    block.header.tx_root = tx_root(&block.coinbase, &payments);
    block.header.witness_root = witness_root(&payments);
    block.payments = payments;
    solve(block)
}

impl Net {
    fn assert_len(&self, node: usize, expected: usize) {
        assert_eq!(len(&self.nodes[node]), expected);
    }
}

/// One node, with a test in place of the others.
struct Lab {
    hub: Hub<FreePow>,
    now: u64,
}

impl Lab {
    /// Has the given blocks and is connected to `peers` nodes that have nothing
    /// new.
    fn new(blocks: &[Arc<Block>], peers: PeerId) -> Self {
        let mut lab = Self { hub: hub(), now: START + 1_000_000_000 };
        for block in blocks {
            lab.hub.submit_block(Block::clone(block), lab.now).unwrap();
        }
        for id in 1..=peers {
            lab.hub.connect(id, true, lab.now).unwrap();
            lab.tell(id, Message::Ids { ids: vec![], more: false });
        }
        assert_eq!(lab.hub.is_caught_up(), peers > 0);
        lab.said();
        lab
    }

    fn tell(&mut self, id: PeerId, message: Message) {
        assert_eq!(Message::from_bytes(&message.to_bytes()).as_ref(), Ok(&message));
        self.hub.receive(id, &message.to_bytes(), self.now).unwrap();
    }

    fn wait(&mut self, ms: u64) {
        let end = self.now + ms;
        while self.now < end {
            self.is_busy(500.min(end - self.now));
        }
    }

    /// Something else keeps the node from looking at the time.
    fn is_busy(&mut self, ms: u64) {
        self.now += ms;
        self.hub.tick(self.now).unwrap();
    }

    fn said(&mut self) -> Vec<(PeerId, Result<Message, Reason>)> {
        let actions = self.hub.take_actions().into_iter();
        let read = |action| match action {
            Action::Send(id, data) => (id, Ok(Message::from_bytes(&data).unwrap())),
            Action::Disconnect(id, reason) => (id, Err(reason)),
        };
        actions.map(read).collect()
    }

    fn is_connected(&mut self, id: PeerId) -> bool {
        self.said();
        self.tell(id, Message::GetIds { known: vec![] });
        !self.said().is_empty()
    }
}

/// A chain of blocks, one second apart.
fn chain(len: u64) -> Vec<Arc<Block>> {
    let mut hub = hub();
    (1..=len)
        .map(|n| {
            let block = mine(&hub, n, START + n * 1_000);
            hub.submit_block(block.clone(), START + n * 1_000).unwrap();
            Arc::new(block)
        })
        .collect()
}

fn ids(blocks: &[Arc<Block>]) -> Vec<Hash256> {
    blocks.iter().map(|block| block.header.id()).collect()
}

fn announcement(block: &Block) -> Message {
    Message::NewBlock {
        header: block.header.clone(),
        coinbase: block.coinbase.clone(),
        payments: block.payments.iter().map(Transaction::txid).collect(),
    }
}

#[test]
fn whoever_sends_junk_is_disconnected() {
    let blocks = chain(3);
    let after = |act: &dyn Fn(&mut Lab)| {
        let mut lab = Lab::new(&blocks[..1], 2);
        act(&mut lab);
        let actions = lab.said();
        assert!(lab.is_connected(2));
        // Not a trace of it is left, and the real blocks are still welcome.
        for block in &blocks[1..] {
            lab.tell(2, announcement(block));
        }
        assert_eq!(tip(&lab.hub), blocks[2].header.id());
        actions.into_iter().find_map(|(id, what)| what.err().map(|reason| (id, reason)))
    };
    let change = |change: fn(&mut Block)| {
        let mut block = Block::clone(&blocks[1]);
        change(&mut block);
        block
    };

    assert_eq!(after(&|_| ()), None);
    let unreadable: [&[u8]; 3] = [&[], &[99], &[0, 0]];
    for data in unreadable {
        let act = |lab: &mut Lab| lab.hub.receive(1, data, lab.now).unwrap();
        assert_eq!(after(&act), Some((1, Reason::Unreadable)));
    }
    let too_much = Message::GetBlocks(vec![Hash256::default(); 17]);
    assert_eq!(after(&|lab| lab.tell(1, too_much.clone())), Some((1, Reason::Unreadable)));
    // Nobody asked for these.
    let ids_unasked = Message::Ids { ids: ids(&blocks), more: false };
    assert_eq!(after(&|lab| lab.tell(1, ids_unasked.clone())), Some((1, Reason::Unreadable)));
    assert_eq!(after(&|lab| lab.tell(1, Message::Block(blocks[1].clone()))), None);

    // No work, the wrong difficulty, or a time before earlier blocks.
    let lazy = change(|block| {
        while block.header.check_quickly(block.header.target).is_ok() {
            block.header.nonce += 1;
        }
    });
    let mut easy = change(|_| ());
    easy.header.target = zero1_core::pow::CompactTarget(0x207f_ffff);
    let mut old = change(|_| ());
    old.header.timestamp_ms = START;
    let false_hash = {
        let mut block = change(|_| ());
        block.header.mining_hash = Hash256([1; 32]);
        block
    };
    // This is noticed before anything else is fetched.
    let mut unknown = announcement(&lazy);
    let Message::NewBlock { payments, .. } = &mut unknown else { unreachable!() };
    payments.push(Hash256([5; 32]));
    assert_eq!(after(&|lab| lab.tell(1, unknown.clone())), Some((1, Reason::BadBlock)));
    for bad in [lazy, easy, solve(old), solve(false_hash)] {
        let expected = Some((1, Reason::BadBlock));
        assert_eq!(after(&|lab| lab.tell(1, announcement(&bad))), expected);
    }
    // Its clock may be right and ours wrong.
    let mut early = change(|_| ());
    early.header.timestamp_ms = START + 1_000_000_000 + 2 * MAX_FUTURE_MS;
    let early = solve(early);
    assert_eq!(after(&|lab| lab.tell(1, announcement(&early))), None);

    // The contents of another block under a good header.
    let swapped = Message::NewBlock {
        header: blocks[1].header.clone(),
        coinbase: blocks[2].coinbase.clone(),
        payments: vec![],
    };
    let act = |lab: &mut Lab| {
        lab.tell(1, swapped.clone());
        // It gets a second chance to send the whole block.
        assert_eq!(lab.said(), [(1, Ok(Message::GetBlocks(vec![blocks[1].header.id()])))]);
        let coinbase = blocks[2].coinbase.clone();
        let block = Block { coinbase, ..Block::clone(&blocks[1]) };
        lab.tell(1, Message::Block(Arc::new(block)));
    };
    assert_eq!(after(&act), Some((1, Reason::BadBlock)));
}

#[test]
fn only_the_first_to_send_a_block_gets_credit() {
    let blocks = chain(2);
    let mut lab = Lab::new(&blocks[..1], 2);
    assert!(lab.hub.take_givers().is_empty());
    lab.tell(1, announcement(&blocks[0]));
    assert!(lab.hub.take_givers().is_empty());
    lab.tell(2, announcement(&blocks[1]));
    lab.tell(1, announcement(&blocks[1]));
    assert_eq!(lab.hub.take_givers().into_iter().collect::<Vec<_>>(), [2]);
    assert!(lab.hub.take_givers().is_empty());

    // The first one that was asked for a block answers too late.
    let mut lab = Lab::new(&[], 0);
    for id in [1, 2] {
        lab.hub.connect(id, true, lab.now).unwrap();
        lab.tell(id, Message::Ids { ids: ids(&blocks[..1]), more: false });
    }
    lab.wait(4_000);
    for id in [2, 1] {
        lab.tell(id, Message::Block(blocks[0].clone()));
        assert_eq!(lab.hub.take_givers().contains(&id), id == 2);
        assert!(lab.is_connected(id));
    }
}

#[test]
fn whoever_does_not_deliver_is_replaced() {
    let blocks = chain(40);
    // Both offer the same blocks, but the first one never sends any.
    let mut lab = Lab::new(&[], 0);
    for id in [1, 2] {
        lab.hub.connect(id, true, lab.now).unwrap();
        lab.tell(id, Message::Ids { ids: ids(&blocks), more: false });
    }
    let mut expelled = None;
    for second in 0..60 {
        for (id, what) in lab.said() {
            match what {
                Ok(Message::GetBlocks(wanted)) if id == 2 => {
                    // Out of order on purpose.
                    for id in wanted.iter().rev() {
                        let block = blocks.iter().find(|block| block.header.id() == *id).unwrap();
                        lab.tell(2, Message::Block(block.clone()));
                    }
                }
                Err(reason) => {
                    assert_eq!((id, reason), (1, Reason::NoAnswer));
                    expelled.get_or_insert(second);
                }
                _ => {}
            }
        }
        if second == 5 {
            assert_eq!(tip(&lab.hub), blocks[39].header.id());
        }
        lab.wait(1_000);
    }
    assert!((20..=23).contains(&expelled.unwrap()), "{expelled:?}");

    // The same with a new block whose payments are held back.
    let rewards = chain(COINBASE_MATURITY + 5);
    let mut miner = Lab::new(&rewards, 0);
    let time = miner.now;
    let block = mine_with(&miner.hub, vec![pay(rewards[0].header.id())], time);
    miner.hub.submit_block(block.clone(), time).unwrap();
    let mut lab = Lab::new(&rewards, 2);
    lab.tell(1, announcement(&block));
    lab.tell(2, announcement(&block));
    assert_eq!(lab.said().len(), 1);
    lab.wait(3_100);
    let id = block.header.id();
    assert!(lab.said().contains(&(2, Ok(Message::GetBlocks(vec![id])))));
    lab.tell(2, Message::Block(Arc::new(block)));
    assert_eq!(tip(&lab.hub), id);

    // Whoever does not have a block is given up at once, but only for one that it
    // was asked for.
    lab.said();
    lab.tell(2, Message::NoBlock(Hash256([7; 32])));
    assert_eq!(lab.said(), []);

    // The same with a payment.
    let payment = pay(rewards[1].header.id());
    let offer = Message::HavePayments(vec![payment.txid()]);
    let request = Message::GetPayments(vec![payment.txid()]);
    lab.said();
    lab.tell(1, offer.clone());
    lab.tell(2, offer);
    assert_eq!(lab.said(), [(1, Ok(request.clone()))]);
    lab.wait(3_100);
    assert!(lab.said().contains(&(2, Ok(request))));
    // The first one is too late, and nobody asked for it any more.
    lab.tell(2, Message::Payment(payment.clone()));
    lab.tell(1, Message::Payment(payment));
    assert_eq!(lab.hub.pool().len(), 1);
}

/// Two nodes that offer the same blocks. The first one is slow, so the second one
/// is asked too.
fn slow_and_fast(blocks: &[Arc<Block>]) -> Lab {
    let mut lab = Lab::new(&[], 0);
    for id in [1, 2] {
        lab.hub.connect(id, true, lab.now).unwrap();
        lab.tell(id, Message::Ids { ids: ids(blocks), more: false });
    }
    lab.wait(3_100);
    assert!(lab.said().iter().any(|(id, what)| *id == 2 && asks_for_blocks(what)));
    lab
}

fn asks_for_blocks(what: &Result<Message, Reason>) -> bool {
    matches!(what, Ok(Message::GetBlocks(_)))
}

#[test]
fn nobody_is_blamed_for_blocks_that_are_still_on_their_way() {
    let blocks = chain(3);
    let mut lab = slow_and_fast(&blocks);
    // It waits for the first block, which only the first node still owes.
    lab.tell(1, Message::Block(blocks[1].clone()));
    lab.hub.disconnect(2, lab.now).unwrap();
    lab.wait(100);
    assert!(lab.said().iter().all(|(_, what)| what.is_ok()));
    lab.tell(1, Message::Block(blocks[0].clone()));
    lab.tell(1, Message::Block(blocks[2].clone()));
    assert_eq!(tip(&lab.hub), blocks[2].header.id());
}

/// Otherwise slow connections would have to carry everything many times.
#[test]
fn blocks_that_arrive_twice_teach_patience() {
    let blocks = chain(60);
    let mut lab = slow_and_fast(&blocks[..40]);
    for id in [2, 1] {
        for block in &blocks[..40] {
            lab.tell(id, Message::Block(block.clone()));
        }
    }
    let mut ask_anew = |ids_of: [PeerId; 2], blocks: &[Arc<Block>]| {
        for id in ids_of {
            lab.hub.connect(id, true, lab.now).unwrap();
            lab.tell(id, Message::Ids { ids: ids(blocks), more: false });
        }
        lab.said();
        let mut seconds = 0;
        while !lab.said().iter().any(|(id, what)| *id == ids_of[1] && asks_for_blocks(what)) {
            lab.wait(1_000);
            seconds += 1;
        }
        // This time, asking again was worth it.
        for block in blocks {
            lab.tell(ids_of[1], Message::Block(block.clone()));
        }
        seconds
    };
    let first = ask_anew([3, 4], &blocks[40..50]);
    assert!((12..=16).contains(&first), "{first}");
    let second = ask_anew([5, 6], &blocks[50..]);
    assert!((8..first).contains(&second), "{second}");
}

/// After a node was held up, for example by a slow disk, the answers of others
/// may be here already, without being read.
#[test]
fn nobody_is_blamed_while_the_node_itself_is_busy() {
    let blocks = chain(3);
    let mut lab = Lab::new(&[], 0);
    lab.hub.connect(1, true, lab.now).unwrap();
    lab.wait(100);
    lab.is_busy(100_000);
    lab.tell(1, Message::Ids { ids: ids(&blocks), more: false });
    lab.wait(100);
    lab.is_busy(100_000);
    assert!(lab.said().iter().all(|(_, what)| what.is_ok()));
    for block in &blocks {
        lab.tell(1, Message::Block(block.clone()));
    }
    assert_eq!(tip(&lab.hub), blocks[2].header.id());
    // Now it is not busy, and nothing comes.
    lab.tell(1, announcement(&chain(6)[5]));
    lab.wait(21_000);
    assert!(lab.said().contains(&(1, Err(Reason::NoAnswer))));
}

#[test]
fn an_answer_may_wait_for_the_blocks_before_it() {
    let blocks = chain(42);
    let mut lab = slow_and_fast(&blocks[..40]);
    for block in &blocks[..40] {
        lab.tell(2, Message::Block(block.clone()));
    }
    // The first node has nothing new, and still sends all that it was asked for.
    lab.said();
    lab.tell(1, announcement(&blocks[41]));
    assert!(matches!(lab.said()[..], [(1, Ok(Message::GetIds { .. }))]));
    for block in &blocks[..8] {
        lab.wait(5_000);
        lab.tell(1, Message::Block(block.clone()));
        lab.tell(2, Message::Ping);
    }
    assert!(lab.said().iter().all(|(_, what)| what.is_ok()));
    lab.wait(20_100);
    assert!(lab.said().contains(&(1, Err(Reason::NoAnswer))));
}

#[test]
fn a_list_that_leaves_out_blocks_leads_nowhere() {
    let blocks = chain(6);
    let mut lab = Lab::new(&[], 0);
    lab.hub.connect(1, true, lab.now).unwrap();
    let gap = [&ids(&blocks[..2])[..], &ids(&blocks[3..])].concat();
    lab.tell(1, Message::Ids { ids: gap, more: false });
    for block in [&blocks[..2], &blocks[3..]].concat() {
        lab.tell(1, Message::Block(block));
    }
    assert_eq!(tip(&lab.hub), blocks[1].header.id());
    assert!(lab.said().contains(&(1, Err(Reason::BadBlock))));
}

/// A block is announced while an answer that does not have it yet is on its way.
#[test]
fn nothing_is_missed_while_catching_up() {
    let blocks = chain(3);
    let mut lab = Lab::new(&[], 0);
    lab.hub.connect(1, true, lab.now).unwrap();
    lab.said();
    lab.tell(1, announcement(&blocks[2]));
    assert_eq!(lab.said(), []);
    lab.tell(1, Message::Ids { ids: vec![], more: false });
    assert!(matches!(lab.said()[..], [(1, Ok(Message::GetIds { .. }))]));
}

#[test]
fn a_forged_payment_costs_the_connection() {
    let rewards = chain(COINBASE_MATURITY + 5);
    let mut lab = Lab::new(&rewards, 1);
    let mut payment = pay(rewards[0].header.id());
    let offer = Message::HavePayments(vec![payment.txid()]);
    // Not asked for.
    lab.tell(1, Message::Payment(payment.clone()));
    assert!(lab.hub.pool().is_empty());
    // Too new to spend, which is not the sender's fault.
    let early = pay(rewards[1_000].header.id());
    lab.tell(1, Message::HavePayments(vec![early.txid()]));
    lab.tell(1, Message::Payment(early));
    assert!(lab.is_connected(1));

    let Witness::Primary { signature, .. } = &mut payment.witnesses[0] else { unreachable!() };
    signature[0] ^= 1;
    lab.tell(1, offer);
    lab.tell(1, Message::Payment(payment));
    assert!(lab.said().contains(&(1, Err(Reason::BadPayment))));
    assert!(lab.hub.pool().is_empty());
}

/// Whoever is quick to send a forged copy must not keep the real one away.
#[test]
fn a_forged_payment_does_not_displace_the_real_one() {
    let rewards = chain(COINBASE_MATURITY + 5);
    let mut lab = Lab::new(&rewards, 2);
    let payment = pay(rewards[0].header.id());
    let mut forged = payment.clone();
    let Witness::Primary { signature, .. } = &mut forged.witnesses[0] else { unreachable!() };
    signature[0] ^= 1;
    for id in [1, 2] {
        lab.tell(id, Message::HavePayments(vec![payment.txid()]));
    }
    lab.tell(1, Message::Payment(forged));
    lab.said();
    lab.wait(200);
    assert_eq!(lab.said(), [(2, Ok(Message::GetPayments(vec![payment.txid()])))]);
    lab.tell(2, Message::Payment(payment));
    assert_eq!(lab.hub.pool().len(), 1);
}

/// New blocks that miss payments wait in memory. Their headers are cheap to make
/// up, because only the slow mining hash shows that they are false.
#[test]
fn few_unfinished_blocks_are_kept() {
    let blocks = chain(1);
    let mut lab = Lab::new(&blocks, 1);
    for number in 0..100 {
        let mut message = announcement(&mine(&lab.hub, number, lab.now));
        let Message::NewBlock { payments, .. } = &mut message else { unreachable!() };
        payments.push(Hash256([5; 32]));
        lab.tell(1, message);
    }
    let said = lab.said();
    let unfinished =
        said.iter().filter(|(_, what)| matches!(what, Ok(Message::GetBlockPayments { .. })));
    assert_eq!(unfinished.count(), 8);
    // The others are fetched whole, which has a limit of its own.
    let whole = said.iter().filter(|(_, what)| matches!(what, Ok(Message::GetBlocks(_))));
    assert_eq!(whole.count(), 92);
}

/// Others choose whether to call us. By never finishing, they could otherwise
/// stop us from mining and from forgetting old headers.
#[test]
fn callers_cannot_make_a_node_look_behind() {
    let mut lab = Lab::new(&chain(3), 0);
    for id in 1..=20 {
        lab.hub.connect(id, id == 1, lab.now).unwrap();
    }
    assert!(!lab.hub.is_caught_up());
    lab.tell(1, Message::Ids { ids: vec![], more: false });
    assert!(lab.hub.is_caught_up());
    // Without nodes that we chose, most of the others have to do.
    lab.hub.disconnect(1, lab.now).unwrap();
    assert!(!lab.hub.is_caught_up());
    for id in 2..=12 {
        lab.tell(id, Message::Ids { ids: vec![], more: false });
    }
    assert!(lab.hub.is_caught_up());
}

/// Questions can wait in memory, so they must be short.
#[test]
fn questions_are_short() {
    let long = Message::GetIds { known: vec![Hash256::default(); 101] };
    assert!(Message::from_bytes(&long.to_bytes()).is_err());
}

/// A payment can be signed in many ways. If ours differs from the one in a
/// block, the block still gets through.
#[test]
fn another_signature_is_no_obstacle() {
    let rewards = chain(COINBASE_MATURITY + 5);
    let mut lab = Lab::new(&rewards, 1);
    let (ours, theirs) = (pay(rewards[0].header.id()), pay(rewards[0].header.id()));
    assert_eq!(ours.txid(), theirs.txid());
    assert_ne!(ours, theirs);
    lab.hub.submit_payment(ours).unwrap().unwrap();
    let block = mine_with(&lab.hub, vec![theirs], lab.now);
    let id = block.header.id();
    lab.tell(1, announcement(&block));
    assert_eq!(lab.said(), [(1, Ok(Message::GetBlocks(vec![id])))]);
    lab.tell(1, Message::Block(Arc::new(block)));
    assert_eq!(tip(&lab.hub), id);
}

/// Otherwise a short question could ask for far more than a block.
#[test]
fn a_payment_cannot_be_asked_for_twice_at_once() {
    let rewards = chain(COINBASE_MATURITY + 5);
    let mut lab = Lab::new(&rewards, 1);
    let block = mine_with(&lab.hub, vec![pay(rewards[0].header.id())], lab.now);
    let id = block.header.id();
    lab.hub.submit_block(block, lab.now).unwrap();
    lab.said();
    lab.tell(1, Message::GetBlockPayments { block: id, numbers: vec![0] });
    assert!(matches!(lab.said()[..], [(1, Ok(Message::BlockPayments { .. }))]));
    lab.tell(1, Message::GetBlockPayments { block: id, numbers: vec![0, 0] });
    assert!(lab.said().contains(&(1, Err(Reason::Unreadable))));
}

#[test]
fn quiet_connections_are_tested_and_dropped() {
    let mut lab = Lab::new(&[], 1);
    lab.wait(31_000);
    assert_eq!(lab.said(), [(1, Ok(Message::Ping))]);
    lab.tell(1, Message::Ping);
    lab.wait(80_000);
    assert!(lab.is_connected(1));
    lab.wait(91_000);
    assert!(lab.said().contains(&(1, Err(Reason::NoAnswer))));
}

/// The largest messages must fit through a connection.
#[test]
fn every_message_fits() {
    let block = chain(1).remove(0);
    let list = vec![Hash256::default(); MAX_IDS];
    assert!(Message::HavePayments(list).to_bytes().len() < MAX_MESSAGE_BYTES);
    // A block can use up its bytes with payments, but not more.
    const { assert!(MAX_BLOCK_BYTES + 1_000 < MAX_MESSAGE_BYTES) };
    let payments = vec![Hash256::default(); MAX_BLOCK_COINS / 2];
    let message = Message::NewBlock {
        header: block.header.clone(),
        coinbase: block.coinbase.clone(),
        payments,
    };
    assert_eq!(Message::from_bytes(&message.to_bytes()), Ok(message));
}

// Attacks on a whole network.

/// A miner with 40% of the power shows blocks only once they are worth more than
/// what the others have. That replaces recent history again and again, but the
/// others keep agreeing with each other.
#[test]
fn withheld_blocks_do_not_divide_the_network() {
    let mut net = Net::new(5);
    for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 0)] {
        net.link(a, b);
    }
    let mut random = Random(7);
    let (mut releases, mut replaced) = (0, 0);
    for _ in 0..12 {
        net.link(4, 0);
        net.link(4, 2);
        net.run(5_000);
        net.assert_agreement();
        net.unlink(4, 0);
        net.unlink(4, 2);
        let before = tip(&net.nodes[0]);
        for _ in 0..40 {
            net.mine(if random.below(10) < 4 { 4 } else { random.below(4) });
            net.run(1_000);
        }
        net.run(2_000);
        let public = tip(&net.nodes[0]);
        assert_ne!(public, before);
        for node in &net.nodes[..4] {
            assert_eq!(tip(node), public);
        }
        // Hurries until it is ahead.
        let position = |node: &Hub<FreePow>| {
            let dag = node.chain().headers().dag();
            dag.position(&tip(node)).unwrap()
        };
        while position(&net.nodes[4]) <= position(&net.nodes[0]) {
            net.mine(4);
        }
        releases += 1;
        net.link(4, 0);
        net.run(5_000);
        net.assert_agreement();
        let dag = net.nodes[0].chain().headers().dag();
        let at = dag.position(&public).unwrap();
        replaced += usize::from(dag.chain_block_at(&tip(&net.nodes[0]), at) != Some(public));
        net.unlink(4, 0);
    }
    assert!(replaced > releases / 2, "{replaced} of {releases}");
}

/// After hours apart, one half has a long branch of easy blocks. The others do
/// not want it, but that is no reason to disconnect anyone.
#[test]
fn a_long_split_ends_well() {
    let mut net = Net::new(4);
    for (a, b) in [(0, 1), (1, 2), (2, 3)] {
        net.link(a, b);
    }
    for _ in 0..20 {
        net.mine(0);
        net.run(1_000);
    }
    net.unlink(1, 2);
    for second in 0..9_000 {
        net.mine(0);
        // The weak half has few miners at first.
        if second > 5_000 || second % 20 == 0 {
            net.mine(3);
        }
        net.now += 1_000;
        if second % 10 == 0 {
            net.run(500);
        }
    }
    net.run(5_000);
    assert_ne!(tip(&net.nodes[0]), tip(&net.nodes[3]));
    let strong = tip(&net.nodes[0]);
    // So slow that sending it all takes minutes.
    net.delays.insert(net.next_link + 1, 1_500);
    net.link(1, 2);
    for _ in 0..500 {
        net.mine(0);
        net.run(1_000);
    }
    // Everyone has followed long ago, not just now that mining stops.
    for node in &net.nodes {
        assert!(node.chain().headers().dag().is_ancestor(&strong, &tip(node)).unwrap());
    }
    net.run(20_000);
    for node in &net.nodes {
        assert_eq!(tip(node), tip(&net.nodes[0]));
    }
}

/// Made up blocks and payments that nobody can have.
fn made_up(random: &mut Random, count: usize) -> Vec<Hash256> {
    let id = |_| Hash256(std::array::from_fn(|_| random.below(256) as u8));
    (0..count).map(id).collect()
}

/// A new node connects to one honest node and several that list blocks which do
/// not exist. It must not have to wait until they are disconnected.
#[test]
fn liars_cannot_hold_up_a_new_node() {
    let blocks = chain(3_000);
    let mut random = Random(3);
    let mut lab = Lab::new(&[], 0);
    const HONEST: PeerId = 9;
    for id in 1..=HONEST {
        lab.hub.connect(id, true, lab.now).unwrap();
        let list = match id {
            HONEST => ids(&blocks[..2_000]),
            _ => made_up(&mut random, 1_000),
        };
        lab.tell(id, Message::Ids { ids: list, more: id == HONEST });
    }
    // The first questions are answered already.
    let first = lab.said().into_iter();
    let mut said: Vec<_> =
        first.filter(|(_, what)| !matches!(what, Ok(Message::GetIds { .. }))).collect();
    let by_id: HashMap<_, _> = blocks.iter().map(|block| (block.header.id(), block)).collect();
    let mut rounds = 0;
    while tip(&lab.hub) != blocks[2_999].header.id() {
        rounds += 1;
        assert!(rounds < 150, "only {} blocks", len(&lab.hub));
        for (id, message) in std::mem::take(&mut said) {
            match message {
                Ok(Message::GetBlocks(ids)) if id == HONEST => {
                    for block in ids {
                        lab.tell(HONEST, Message::Block(by_id[&block].clone()));
                    }
                }
                Ok(Message::GetIds { .. }) if id == HONEST => {
                    lab.tell(HONEST, Message::Ids { ids: ids(&blocks[2_000..]), more: false });
                }
                Err(reason) => assert_ne!(id, HONEST, "{reason:?} in round {rounds}"),
                _ => {}
            }
        }
        // One round trip.
        lab.wait(100);
        said = lab.said();
    }
}

/// Attackers at every node send junk of all kinds, while the others mine and pay.
#[test]
fn floods_of_junk_do_not_stop_the_network() {
    let mut net = Net::new(5);
    let start = chain(COINBASE_MATURITY + 60);
    net.now += 2_000_000;
    for node in &mut net.nodes {
        for block in &start {
            node.submit_block(Block::clone(block), net.now).unwrap();
        }
        node.take_actions();
    }
    for node in 0..4 {
        net.link(node, node + 1);
    }
    net.run(2_000);
    let mut random = Random(11);
    let mut next_name = 1_000_000;
    // Attackers have names of their own, which `Net` drops all messages to.
    let mut attackers: Vec<(usize, PeerId)> = Vec::new();
    let mut expelled = 0;
    let mut payments = start[..60].iter().map(|block| pay(block.header.id()));
    let mut waiting = Vec::new();
    for round in 0..300 {
        while attackers.len() < 25 {
            next_name += 1;
            let node = attackers.len() % 5;
            net.nodes[node].connect(next_name, false, net.now).unwrap();
            let nothing = Message::Ids { ids: vec![], more: false };
            net.nodes[node].receive(next_name, &nothing.to_bytes(), net.now).unwrap();
            attackers.push((node, next_name));
        }
        attackers.retain(|(node, name)| {
            let hub = &mut net.nodes[*node];
            let recent = tip(hub);
            let mut block = Block::clone(&start[random.below(start.len())]);
            block.header.nonce = random.below(1 << 30) as u64;
            let junk = match random.below(9) {
                0 => {
                    // Builds on nothing.
                    block.header.parents = made_up(&mut random, 1);
                    announcement(&block)
                }
                1 => announcement(&block),
                2 => Message::Ids { ids: made_up(&mut random, 2_000), more: true },
                3 => Message::GetIds { known: made_up(&mut random, 60) },
                4 => Message::HavePayments(made_up(&mut random, 2_000)),
                5 => Message::GetPayments(made_up(&mut random, 2_000)),
                6 => Message::GetBlocks(vec![recent; 16]),
                7 => {
                    // Costs an attacker some work, but pays nobody.
                    let mut late = mine(hub, round, net.now);
                    late.coinbase = coinbase(u64::MAX);
                    announcement(&late)
                }
                _ => {
                    // Refuses to say which payments the block contains.
                    let mut late = mine(hub, round, net.now);
                    late.payments.push(pay(recent));
                    announcement(&late)
                }
            };
            hub.receive(*name, &junk.to_bytes(), net.now).unwrap();
            let mut stays = true;
            let mut kept = Vec::new();
            for action in hub.take_actions() {
                match action {
                    Action::Disconnect(id, _) if id == *name => stays = false,
                    Action::Send(id, _) if id == *name => {}
                    other => kept.push(other),
                }
            }
            for action in kept {
                match action {
                    Action::Send(name, data) => {
                        if let Some((to, name)) = net.links.get(&(*node, name)) {
                            net.sent += 1;
                            net.traffic.insert((net.now + DELAY, net.sent), (*to, *name, data));
                        }
                    }
                    Action::Disconnect(id, _) => assert!(id > 1_000_000, "an honest node"),
                }
            }
            expelled += usize::from(!stays);
            stays
        });
        net.mine(random.below(5));
        if let Some(payment) = payments.next() {
            net.nodes[random.below(5)].submit_payment(payment.clone()).unwrap().unwrap();
            waiting.push(payment);
        }
        net.run(1_000);
    }
    net.run(5_000);
    net.assert_agreement();
    assert!(expelled > 100, "{expelled}");
    let chain = net.nodes[0].chain();
    for payment in waiting {
        let output = OutPoint { source: payment.txid(), index: 0 };
        assert!(chain.utxo(&output).unwrap().is_some());
    }
}

/// Whoever is connected to many nodes must not see who made a payment.
#[test]
fn only_one_node_hears_of_an_own_payment_at_first() {
    let rewards = chain(COINBASE_MATURITY + 5);
    let mut lab = Lab::new(&rewards, 4);
    // This one called us, perhaps to watch.
    lab.hub.connect(5, false, lab.now).unwrap();
    lab.tell(5, Message::Ids { ids: vec![], more: false });
    lab.said();
    let mut ways = HashSet::new();
    let mut watched = Vec::new();
    for reward in &rewards[..4] {
        let payment = pay(reward.header.id());
        lab.hub.submit_own_payment(payment.clone(), lab.now).unwrap().unwrap();
        let said = lab.said();
        let [(way, Ok(Message::QuietPayment(sent)))] = &said[..] else { panic!("{said:?}") };
        assert_eq!(sent, &payment);
        ways.insert(*way);
        watched.push(payment);
    }
    // More payments from here do not show more nodes that they come from here.
    assert_eq!(ways.len(), 1);
    assert!(!ways.contains(&5));

    // Asking does not help.
    let txids: Vec<_> = watched.iter().map(Transaction::txid).collect();
    lab.tell(5, Message::GetPool);
    lab.tell(5, Message::GetPayments(txids.clone()));
    lab.hub.tick(lab.now).unwrap();
    assert_eq!(lab.said(), []);
    assert_eq!(lab.hub.pool().len(), 4);
    let block = lab.hub.next_block(coinbase(9), lab.now).unwrap();
    assert!(block.payments.is_empty());

    // Once someone else offers one, there is nothing left to hide.
    let way = *ways.iter().next().unwrap();
    let other = (1..=4).find(|id| *id != way).unwrap();
    lab.tell(other, Message::HavePayments(vec![txids[0]]));
    // Not even that shows that it is here already.
    assert_eq!(lab.said(), [(other, Ok(Message::GetPayments(vec![txids[0]])))]);
    lab.tell(other, Message::Payment(watched[0].clone()));
    lab.wait(100);
    let offered = |said: Vec<(PeerId, Result<Message, Reason>)>, txid| {
        let is_offer = |what: &Result<Message, Reason>| match what {
            Ok(Message::HavePayments(ids)) => ids.contains(&txid),
            _ => false,
        };
        said.iter().filter(|(_, what)| is_offer(what)).count()
    };
    assert_eq!(offered(lab.said(), txids[0]), 4);
    let block = lab.hub.next_block(coinbase(9), lab.now).unwrap();
    assert_eq!(block.payments, [watched[0].clone()]);

    // The next one keeps the others for itself, but not for long.
    for id in 1..=5 {
        lab.tell(id, Message::Ping);
    }
    lab.wait(60_000);
    let said = lab.said();
    for txid in &txids[1..] {
        assert_eq!(offered(said.clone(), *txid), 5);
    }
}

/// Whoever is on the way of a payment could ask others about it, to find out who had
/// it first.
#[test]
fn nobody_can_ask_who_hides_a_payment() {
    let rewards = chain(COINBASE_MATURITY + 5);
    let payment = pay(rewards[0].header.id());
    let txid = payment.txid();
    let mut forged = payment.clone();
    let Witness::Primary { signature, .. } = &mut forged.witnesses[0] else { unreachable!() };
    signature[0] ^= 1;

    let ask = |is_here: bool, questions: &[Message]| {
        let mut lab = Lab::new(&rewards, 4);
        lab.hub.connect(5, false, lab.now).unwrap();
        lab.tell(5, Message::Ids { ids: vec![], more: false });
        lab.said();
        if is_here {
            lab.hub.submit_own_payment(payment.clone(), lab.now).unwrap().unwrap();
            assert_eq!(lab.said().len(), 1);
        }
        questions.iter().for_each(|question| lab.tell(5, question.clone()));
        // Later, it could be offered because it was hidden for long enough.
        lab.hub.tick(lab.now).unwrap();
        let mut said = lab.said();
        said.sort_by_key(|(id, _)| *id);
        said
    };
    let have = Message::HavePayments(vec![txid]);
    for questions in [
        vec![have.clone()],
        vec![have.clone(), Message::Payment(payment.clone())],
        vec![have, Message::Payment(forged.clone())],
        vec![Message::QuietPayment(forged)],
    ] {
        assert_eq!(ask(true, &questions), ask(false, &questions), "{questions:?}");
    }

    // One in four nodes offers what comes from others at once. The rest pass it on.
    let quiet = [Message::QuietPayment(payment.clone()), Message::QuietPayment(payment.clone())];
    let count = |is_here| {
        let is_quiet = |said: &Vec<_>| matches!(said[..], [(id, Ok(Message::QuietPayment(_)))] if (1..=4).contains(&id));
        (0..12).filter(|_| is_quiet(&ask(is_here, &quiet))).count()
    };
    assert!(count(true) >= 3 && count(false) >= 3);
}

#[test]
fn without_a_node_of_our_choice_nothing_is_hidden() {
    let rewards = chain(COINBASE_MATURITY + 5);
    let mut lab = Lab::new(&rewards, 0);
    lab.hub.connect(1, false, lab.now).unwrap();
    lab.tell(1, Message::Ids { ids: vec![], more: false });
    lab.said();
    let payment = pay(rewards[0].header.id());
    lab.hub.submit_own_payment(payment.clone(), lab.now).unwrap().unwrap();
    lab.wait(100);
    assert_eq!(lab.said(), [(1, Ok(Message::HavePayments(vec![payment.txid()])))]);
}

#[test]
fn forged_quiet_payments_cost_the_connection() {
    let rewards = chain(COINBASE_MATURITY + 5);
    let mut lab = Lab::new(&rewards, 2);
    // Too new to spend, which is not the sender's fault.
    lab.tell(1, Message::QuietPayment(pay(rewards[1_000].header.id())));
    assert!(lab.is_connected(1));
    let mut payment = pay(rewards[0].header.id());
    let Witness::Primary { signature, .. } = &mut payment.witnesses[0] else { unreachable!() };
    signature[0] ^= 1;
    lab.tell(1, Message::QuietPayment(payment));
    assert_eq!(lab.said(), [(1, Err(Reason::BadPayment))]);
    assert!(lab.hub.pool().is_empty());
}

/// In a real network, quiet payments reach everyone soon, and mostly from others.
#[test]
fn quiet_payments_reach_everyone_from_somewhere_else() {
    let mut net = Net::new(12);
    let rewards: Vec<_> = (0..COINBASE_MATURITY + 45)
        .map(|_| {
            net.now += 1_000;
            net.mine(0)
        })
        .collect();
    for node in 0..12 {
        for step in [1, 3, 4] {
            net.link(node, (node + step) % 12);
        }
    }
    net.run(20_000);
    net.assert_agreement();
    net.counts.clear();
    for (n, reward) in rewards[..36].iter().enumerate() {
        let now = net.now;
        net.nodes[n % 12].submit_own_payment(pay(*reward), now).unwrap().unwrap();
        net.collect(n % 12);
    }
    net.run(1_000);
    assert!(net.counts["QuietPayment"] > 36, "{:?}", net.counts);
    // Even if one goes in a circle or is kept, it does not take longer than this.
    net.run(60_000);
    for node in &net.nodes {
        assert_eq!(node.pool().len(), 36);
    }
    net.mine(3);
    net.run(2_000);
    net.mine(4);
    net.run(2_000);
    assert!(net.nodes.iter().all(|node| node.pool().is_empty()));
    net.assert_agreement();
}
