//! Runs real nodes on this computer, connected through real sockets.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tempfile::TempDir;
use zero1_consensus::{genesis::Genesis, headers::KeyedPow, state::REWARD_INDEX};
use zero1_core::{
    address::Address,
    amount::{Amount, COIN},
    block::Block,
    encoding::{Decode, Encode},
    hash::Hash256,
    keys::{KeySet, Seed},
    network::Network,
    transaction::{KeyChoice, OutPoint, Transaction, TxOutput},
    validation::COINBASE_MATURITY,
};
use zero1_net::{accept, connect};
use zero1_node::{
    Config, Message, MiningKeys, Node, Pow,
    control::{Client, ClientError, FILE_NAME, PeerStatus, Status},
};
use zero1_storage::StorageError;

/// A mining hash that costs nothing.
struct FreePow;

impl KeyedPow for FreePow {
    fn pow_hash(&self, _key: &Hash256, _header: &[u8]) -> Hash256 {
        Hash256::default()
    }
}

impl Pow for FreePow {}

/// Long enough ago that mining is as easy as it gets.
fn old_start() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
    now as u64 - 6 * 60 * 60 * 1_000
}

struct Running {
    folder: PathBuf,
    listen: SocketAddr,
    thread: JoinHandle<Result<(), StorageError>>,
    client: Client,
}

impl Running {
    fn start(folder: &Path, start_ms: u64, connect: &[SocketAddr]) -> Self {
        Self::start_with(folder, start_ms, connect, &[])
    }

    fn start_with(
        folder: &Path,
        start_ms: u64,
        connect: &[SocketAddr],
        first_nodes: &[String],
    ) -> Self {
        Self::start_as(folder, start_ms, |config| {
            config.connect = connect.to_vec();
            config.first_nodes = first_nodes.to_vec();
        })
    }

    fn start_as(folder: &Path, start_ms: u64, change: impl FnOnce(&mut Config)) -> Self {
        let mut config = Config {
            folder: folder.to_owned(),
            genesis: Genesis::new(Network::Local, start_ms, "").unwrap(),
            listen: Some(([127, 0, 0, 1], 0).into()),
            ask_router: false,
            control_port: 0,
            connect: Vec::new(),
            first_nodes: Vec::new(),
            directory: Vec::new(),
            invitation: None,
            is_first: false,
            reward: None,
            is_direct: false,
            keep_signatures: None,
            verbose: false,
        };
        change(&mut config);
        let node = Node::start(config, FreePow).unwrap();
        let listen = node.listen().unwrap_or(([0, 0, 0, 0], 0).into());
        let thread = thread::spawn(move || node.run());
        let client = Client::open(folder).unwrap();
        Self { folder: folder.to_owned(), listen, thread, client }
    }

    fn stop(mut self) {
        self.client.stop().unwrap();
        self.thread.join().unwrap().unwrap();
        assert!(matches!(Client::open(&self.folder), Err(ClientError::NotRunning)));
    }
}

/// Slow disks may take minutes for a thousand blocks, so this gives up only when
/// no block has arrived for a long time.
fn wait_for(client: &mut Client, what: &str, is_done: impl Fn(&Status) -> bool) -> Status {
    let (mut last_change, mut blocks) = (Instant::now(), 0);
    loop {
        let status = client.status().unwrap();
        if is_done(&status) {
            return status;
        }
        if status.blocks != blocks {
            (last_change, blocks) = (Instant::now(), status.blocks);
        }
        assert!(
            last_change.elapsed() < Duration::from_secs(60),
            "waited too long for {what}: {status:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn keys() -> KeySet {
    Seed::from_bytes([1; 32]).derive(0)
}

fn mine(client: &mut Client, address: &str, number: u64, pow: &impl KeyedPow) -> Block {
    let template = client.template(address, &number.to_bytes()).unwrap();
    // It takes days until the key changes for the first time.
    assert_eq!(template.next_key, template.key);
    let mut block = template.block;
    loop {
        block.header.mining_hash = pow.pow_hash(&template.key, &block.header.mining_input());
        if block.header.check_quickly(block.header.target).is_ok() {
            // The second time stands for a miner that never got the first answer.
            for _ in 0..2 {
                assert_eq!(client.submit_block(&block).unwrap(), block.header.id());
            }
            return block;
        }
        block.header.nonce += 1;
    }
}

/// Mines until the blocks have so many payments. A node leaves out those that it
/// still hides, because its blocks would show that it knew of them.
fn mine_payments(client: &mut Client, address: &str, first: u64, count: usize) -> Vec<Transaction> {
    let (start, mut payments) = (Instant::now(), Vec::new());
    for number in first.. {
        payments.extend(mine(client, address, number, &FreePow).payments);
        if payments.len() >= count {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(90), "still hidden: {count}");
        thread::sleep(Duration::from_millis(200));
    }
    payments
}

/// Spends the reward of a block and pays the lowest fee.
fn pay(keys: &KeySet, reward: &Block) -> Transaction {
    let output =
        |units| TxOutput { amount: Amount::from_units(units).unwrap(), address: keys.address() };
    let input = OutPoint { source: reward.header.id(), index: REWARD_INDEX };
    let mut tx = Transaction::payment(vec![input], vec![output(84 * COIN - 200_000)]);
    tx.sign(Network::Local, &[output(84 * COIN)], &[keys], KeyChoice::Primary).unwrap();
    tx
}

/// A computer that keeps the public address book all by itself. It returns its
/// address, and what is listed there.
fn pretend_directory() -> (String, Arc<Mutex<Vec<u8>>>) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let at = socket.local_addr().unwrap().to_string();
    let listed = Arc::new(Mutex::new(Vec::new()));
    let list = listed.clone();
    thread::spawn(move || {
        let mut buffer = [0; 1_000];
        // This ends with the test program.
        while let Ok((len, from)) = socket.recv_from(&mut buffer) {
            let question = &buffer[..len];
            let after = |name: &[u8]| {
                let at = question.windows(name.len()).position(|part| part == name);
                at.map(|at| &question[at + name.len()..])
            };
            let mut list = list.lock().unwrap();
            if let Some(port) = after(b"4:porti") {
                let port = port.split(|byte| *byte == b'e').next().unwrap();
                let port: u16 = std::str::from_utf8(port).unwrap().parse().unwrap();
                list.extend([b"6:\x7f\0\0\x01", &port.to_be_bytes()[..]].concat());
            }
            let id = &after(b"1:t4:").unwrap()[..4];
            let start = b"d1:rd2:id20:aaaaaaaaaaaaaaaaaaaa5:token1:x6:valuesl";
            let answer = [&start[..], &list, b"ee1:t4:", id, b"1:y1:re"].concat();
            socket.send_to(&answer, from).unwrap();
        }
    });
    (at, listed)
}

#[test]
fn nodes_are_found_without_any_server() {
    let folders = [(); 4].map(|()| TempDir::new().unwrap());
    let (directory, listed) = pretend_directory();
    let start_ms = old_start();
    let start = |place: usize, change: fn(&mut Config)| {
        Running::start_as(folders[place].path(), start_ms, |config| {
            config.directory = vec![directory.clone()];
            change(config);
        })
    };
    let says = |status: &Status, text: &str| {
        status.directory.as_ref().is_some_and(|visit| visit.contains(text))
    };

    // One that nobody can call is not listed.
    let mut quiet = start(0, |config| config.listen = None);
    let status = wait_for(&mut quiet.client, "a first visit", |status| status.directory.is_some());
    assert!(says(&status, "it names 0 addresses, but not this one"));
    assert_eq!(status.is_reachable, Some(false));
    // This one waits until the router lets others in, which never happens here.
    let mut closed = start(3, |config| config.ask_router = true);
    let status = wait_for(&mut closed.client, "a visit", |status| status.directory.is_some());
    assert!(says(&status, "but not this one, because others cannot call it"));
    assert!(listed.lock().unwrap().is_empty());
    closed.stop();

    let mut open = start(1, |_| {});
    wait_for(&mut open.client, "its entry", |status| says(status, "this one is listed too"));
    let mut new = start(2, |config| config.listen = None);
    let status = wait_for(&mut new.client, "a connection", |status| !status.peers.is_empty());
    assert_eq!(status.peers, [PeerStatus { node: open.listen, outgoing: true, is_direct: false }]);
    assert!(says(&status, "it names 1 addresses"));
    assert_eq!(listed.lock().unwrap()[6..], open.listen.port().to_be_bytes());
    [quiet, open, new].into_iter().for_each(Running::stop);
}

#[test]
fn nodes_find_each_other_and_agree() {
    let folders: Vec<_> = (0..3).map(|_| TempDir::new().unwrap()).collect();
    let start_ms = old_start();
    let keys = keys();
    let address = keys.address().to_text(Network::Local);

    // The first two mine apart, so they have something to settle.
    let mut a = Running::start(folders[0].path(), start_ms, &[]);
    let mut b = Running::start(folders[1].path(), start_ms, &[]);
    let rewards: Vec<_> =
        (0..COINBASE_MATURITY + 50).map(|n| mine(&mut a.client, &address, n, &FreePow)).collect();
    for number in 0..40 {
        mine(&mut b.client, &address, 10_000 + number, &FreePow);
    }
    assert_ne!(a.client.status().unwrap().tip, b.client.status().unwrap().tip);
    a.client.connect(b.listen).unwrap();
    let blocks = COINBASE_MATURITY + 90;
    let status = wait_for(&mut a.client, "the blocks of B", |s| s.blocks == blocks);
    assert!(status.caught_up);
    wait_for(&mut b.client, "the blocks of A", |s| s.blocks == blocks && s.tip == status.tip);

    // C knows only B, and hears of A from it.
    let a_listen = a.listen;
    let mut c = Running::start(folders[2].path(), start_ms, &[b.listen]);
    wait_for(&mut c.client, "all blocks", |s| s.blocks == blocks && s.tip == status.tip);
    // B was called by A, so it has to test A's address before passing it on.
    wait_for(&mut c.client, "more nodes", |s| s.known_nodes >= 1);
    c.client.connect(a_listen).unwrap();
    wait_for(&mut c.client, "both nodes", |s| s.peers.len() == 2);

    // A payment handed to C is mined by A.
    let payment = pay(&keys, &rewards[0]);
    let txid = c.client.submit_payment(&payment).unwrap();
    assert_eq!(txid, payment.txid());
    wait_for(&mut a.client, "the payment", |s| s.waiting_payments == 1);
    let mined = mine_payments(&mut a.client, &address, 20_000, 1);
    assert_eq!(mined, std::slice::from_ref(&payment));
    // It takes effect with the next block.
    let block = mine(&mut a.client, &address, 25_000, &FreePow);
    assert!(block.payments.is_empty());
    for client in [&mut a.client, &mut b.client, &mut c.client] {
        let id = block.header.id().to_string();
        wait_for(client, "the block", |s| s.tip == id && s.waiting_payments == 0);
    }
    let again = c.client.submit_payment(&payment);
    assert!(matches!(again, Err(ClientError::Refused(_))));
    long_lists_of_coins_are_complete(&mut a.client, &keys, &rewards[1..6]);

    // B misses some blocks and catches up. It remembers the others by itself.
    b.stop();
    wait_for(&mut a.client, "B to leave", |s| s.peers.len() == 1);
    for number in 0..20 {
        mine(&mut c.client, &address, 30_000 + number, &FreePow);
    }
    let tip = c.client.status().unwrap().tip;
    let mut b = Running::start(folders[1].path(), start_ms, &[]);
    wait_for(&mut b.client, "the missed blocks", |s| s.tip == tip);
    [a, b, c].into_iter().for_each(Running::stop);
}

/// Splits a few rewards into so many coins, at so many addresses, that they do
/// not fit in one answer.
fn long_lists_of_coins_are_complete(client: &mut Client, keys: &KeySet, rewards: &[Block]) {
    let other = |n: usize| {
        let hash = Hash256(std::array::from_fn(|at| n.to_le_bytes().get(at).copied().unwrap_or(9)));
        Address::from_key_hashes(&hash, &hash)
    };
    let payments: Vec<_> = rewards
        .iter()
        .map(|reward| {
            let amount = Amount::from_units(COIN / 10).unwrap();
            // One address has more coins than fit in an answer.
            let place = |n: usize| if n < 430 { 700 } else { 3 * n };
            let outputs = (0..499).map(|n| TxOutput { amount, address: other(place(n)) });
            let input = OutPoint { source: reward.header.id(), index: REWARD_INDEX };
            let mut tx = Transaction::payment(vec![input], outputs.collect());
            let spent = TxOutput {
                amount: Amount::from_units(84 * COIN).unwrap(),
                address: keys.address(),
            };
            tx.sign(Network::Local, &[spent], &[keys], KeyChoice::Primary).unwrap();
            client.submit_payment(&tx).unwrap();
            tx
        })
        .collect();
    let address = keys.address().to_text(Network::Local);
    mine_payments(client, &address, 40_000, payments.len());
    // They take effect with the next block.
    mine(client, &address, 45_000, &FreePow);
    let addresses: Vec<_> = (0..1_600).map(other).collect();
    let found = client.coins(Network::Local, &addresses).unwrap();
    let mut expected: Vec<_> = payments
        .iter()
        .flat_map(|tx| {
            let source = tx.txid();
            (0..).zip(&tx.outputs).map(move |(index, output)| (OutPoint { source, index }, *output))
        })
        .collect();
    assert_eq!(found.coins.len(), 5 * 499);
    let place = |address| addresses.iter().position(|known| *known == address);
    assert!(found.coins.iter().map(|coin| place(coin.entry.output.address)).is_sorted());
    let mut coins: Vec<_> =
        found.coins.iter().map(|coin| (coin.outpoint, coin.entry.output)).collect();
    coins.sort_by_key(|(outpoint, _)| *outpoint);
    expected.sort_by_key(|(outpoint, _)| *outpoint);
    assert_eq!(coins, expected);
    // Without addresses, there is still a position.
    let nothing = client.coins(Network::Local, &[]).unwrap();
    assert_eq!((nothing.position, nothing.coins.len()), (found.position, 0));
}

#[test]
fn a_node_never_talks_to_itself_or_twice_to_another() {
    let folders: Vec<_> = (0..2).map(|_| TempDir::new().unwrap()).collect();
    let start_ms = old_start();
    let mut a = Running::start(folders[0].path(), start_ms, &[]);
    let mut b = Running::start(folders[1].path(), start_ms, &[a.listen]);
    a.client.connect(a.listen).unwrap();
    a.client.connect(b.listen).unwrap();
    for client in [&mut a.client, &mut b.client] {
        wait_for(client, "the other node", |s| s.peers.len() == 1);
    }
    let end = Instant::now() + Duration::from_secs(4);
    while Instant::now() < end {
        assert!(a.client.status().unwrap().peers.len() <= 1);
        assert!(b.client.status().unwrap().peers.len() <= 1);
        thread::sleep(Duration::from_millis(50));
    }
    wait_for(&mut a.client, "a steady connection", |s| s.peers.len() == 1);
    a.stop();
    b.stop();
}

/// What a node says first: its name, that it takes no connections, that it has
/// room, and that it knows no other nodes.
fn hello(name: u8) -> Vec<u8> {
    let mut greeting = vec![0; 15];
    greeting[0] = name;
    greeting
}

#[test]
fn new_nodes_find_others_through_the_first() {
    let folders = [(); 4].map(|()| TempDir::new().unwrap());
    let start_ms = old_start();
    let other = Running::start(folders[0].path(), start_ms, &[]);
    let mut first = Running::start(folders[1].path(), start_ms, &[other.listen]);
    wait_for(&mut first.client, "the connection", |s| s.peers.len() == 1);

    // A name works too. If one is of no use, the next is asked.
    let names = ["nonsense".to_owned(), format!("localhost:{}", first.listen.port())];
    let mut new = Running::start_with(folders[2].path(), start_ms, &[], &names);
    wait_for(&mut new.client, "both nodes", |s| s.peers.len() == 2);
    new.stop();

    // It is not needed as long as another one can be reached.
    let unused = TcpListener::bind("127.0.0.1:0").unwrap();
    unused.set_nonblocking(true).unwrap();
    let names = [unused.local_addr().unwrap().to_string()];
    let mut content = Running::start_with(folders[2].path(), start_ms, &[], &names);
    wait_for(&mut content.client, "a node from last time", |s| !s.peers.is_empty());
    // This one knows only a node that is gone.
    let gone = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let names = [first.listen.to_string()];
    let mut lost = Running::start_with(folders[3].path(), start_ms, &[gone], &names);
    let start = Instant::now();
    wait_for(&mut lost.client, "the first node", |s| s.peers.iter().any(|peer| peer.outgoing));
    let took = start.elapsed();
    assert!(took > Duration::from_secs(10), "{took:?}");
    thread::sleep(Duration::from_secs(3));
    assert!(unused.accept().is_err());
    assert!(!content.client.status().unwrap().peers.is_empty());
    for node in [content, lost, first, other] {
        node.stop();
    }
}

/// One of the first nodes may lie, so a new node must not stop at the first one
/// that answers.
#[test]
fn a_new_node_asks_several_first_nodes() {
    let folders = [(); 4].map(|()| TempDir::new().unwrap());
    let start_ms = old_start();
    let first = [0, 1, 2].map(|i| Running::start(folders[i].path(), start_ms, &[]));
    let names = first.each_ref().map(|node| node.listen.to_string());
    let mut new = Running::start_with(folders[3].path(), start_ms, &[], &names);
    wait_for(&mut new.client, "all first nodes", |s| s.peers.len() == 3);
    new.stop();
    first.into_iter().for_each(Running::stop);
}

#[test]
fn a_full_node_names_others() {
    let folders = [(); 3].map(|()| TempDir::new().unwrap());
    let start_ms = old_start();
    let other = Running::start(folders[0].path(), start_ms, &[]);
    let mut full = Running::start(folders[1].path(), start_ms, &[other.listen]);
    wait_for(&mut full.client, "the connection", |s| s.peers.len() == 1);
    let genesis = Genesis::new(Network::Local, start_ms, "").unwrap().id();
    let _crowd: Vec<_> = (1..=96)
        .map(|name| {
            let stream = TcpStream::connect(full.listen).unwrap();
            let mut link = connect(stream.try_clone().unwrap(), stream, &genesis).unwrap();
            link.0.send(&hello(name)).unwrap();
            link
        })
        .collect();
    wait_for(&mut full.client, "the crowd", |s| s.peers.len() == 97);

    // The next caller hears of the other node before the connection ends.
    let stream = TcpStream::connect(full.listen).unwrap();
    let mut link = connect(stream.try_clone().unwrap(), stream, &genesis).unwrap();
    link.0.send(&hello(97)).unwrap();
    let greeting = link.1.receive().unwrap();
    assert_eq!(greeting[10..15], [1, 1, 0, 0, 0]);
    assert!(greeting.ends_with(&other.listen.port().to_bytes()));
    assert!(link.1.receive().is_err());

    let names = [full.listen.to_string()];
    let mut new = Running::start_with(folders[2].path(), start_ms, &[], &names);
    // The full node may call back.
    let has_other = |s: &Status| s.peers.iter().any(|peer| peer.node == other.listen);
    wait_for(&mut new.client, "the other node", has_other);
    for node in [new, full, other] {
        node.stop();
    }
}

/// Two nodes call each other at the same moment. Both must keep the same call,
/// or none would be left.
#[test]
fn the_lower_name_decides_which_call_stays() {
    let folder = TempDir::new().unwrap();
    let start_ms = old_start();
    let genesis = Genesis::new(Network::Local, start_ms, "").unwrap().id();
    let mut node = Running::start(folder.path(), start_ms, &[]);
    for (name, node_wins) in [(u64::MAX, true), (0, false)] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut greeting = name.to_bytes();
        greeting.extend(listener.local_addr().unwrap().port().to_bytes());
        greeting.extend([0; 5]);

        node.client.connect(listener.local_addr().unwrap()).unwrap();
        let stream = listener.accept().unwrap().0;
        let (mut called, receiver_of_call) =
            accept(stream.try_clone().unwrap(), stream, &genesis).unwrap();
        called.send(&greeting).unwrap();
        wait_for(&mut node.client, "its call", |s| s.peers.iter().any(|peer| peer.outgoing));

        let stream = TcpStream::connect(node.listen).unwrap();
        let (mut sender, mut receiver) =
            connect(stream.try_clone().unwrap(), stream, &genesis).unwrap();
        sender.send(&greeting).unwrap();
        receiver.receive().unwrap();
        // Whoever stays connected is asked for blocks.
        assert_eq!(receiver.receive().is_err(), node_wins);
        let peers = node.client.status().unwrap().peers;
        assert_eq!(peers.iter().map(|peer| peer.outgoing).collect::<Vec<_>>(), [node_wins]);
        drop((called, receiver_of_call, sender, receiver, listener));
        wait_for(&mut node.client, "the end", |s| s.peers.is_empty());
    }
    node.stop();
}

/// Nodes that take no calls stay together without the one that they called.
#[test]
fn homes_connect_to_each_other() {
    let folders: Vec<_> = (0..4).map(|_| TempDir::new().unwrap()).collect();
    let start_ms = old_start();
    let open = Running::start(folders[0].path(), start_ms, &[]);
    let start = |place: usize, is_direct| {
        Running::start_as(folders[place].path(), start_ms, |config| {
            config.listen = None;
            config.connect = vec![open.listen];
            config.is_direct = is_direct;
        })
    };
    let mut hidden = start(1, false);
    let mut homes = [start(2, true), start(3, true)];
    let directly = |status: &Status| status.peers.iter().filter(|peer| peer.is_direct).count();
    for home in &mut homes {
        let status = wait_for(&mut home.client, "a partner", |status| directly(status) == 1);
        assert_eq!(status.peers.len(), 2);
        // Partners don't count as nodes that others could call.
        assert_eq!(status.known_nodes, 1);
    }
    assert_eq!(hidden.client.status().unwrap().peers.len(), 1);
    open.stop();
    wait_for(&mut hidden.client, "the end", |status| status.peers.is_empty());

    let address = keys().address().to_text(Network::Local);
    let [a, b] = &mut homes;
    let block = mine(&mut a.client, &address, 0, &FreePow).header.id().to_string();
    wait_for(&mut b.client, "the block", |status| status.tip == block);
    homes.into_iter().chain([hidden]).for_each(Running::stop);
}

/// Those who mine learn where to pay the nodes that serve them, and only those.
#[test]
fn nodes_say_where_to_pay_them() {
    let folders: Vec<_> = (0..4).map(|_| TempDir::new().unwrap()).collect();
    let start_ms = old_start();
    let address = |number| Seed::from_bytes([number; 32]).derive(0).address();
    let start = |place: usize, reward: Option<u8>, connect: &[SocketAddr]| {
        Running::start_as(folders[place].path(), start_ms, |config| {
            config.reward = reward.map(address);
            config.connect = connect.to_vec();
        })
    };
    let mut paid = start(0, Some(10), &[]);
    let unpaid = start(1, None, &[]);
    let mut miner = start(2, None, &[paid.listen, unpaid.listen]);
    // It calls the miner, and nobody asked it to. If that counted, anyone could collect.
    let caller = start(3, Some(11), &[miner.listen]);
    wait_for(&mut miner.client, "three nodes", |status| status.peers.len() == 3);
    // So far, nobody has done anything for it.
    assert_eq!(miner.client.volunteer_address().unwrap(), None);

    let own = keys().address().to_text(Network::Local);
    let block = mine(&mut paid.client, &own, 0, &FreePow).header.id().to_string();
    wait_for(&mut miner.client, "the block", |status| status.tip == block);
    // The other one may have been faster with that block, but not with all of them.
    let mut number = 1;
    let found = loop {
        if let Some(found) = miner.client.volunteer_address().unwrap() {
            break found;
        }
        assert!(number < 100);
        let block = mine(&mut paid.client, &own, number, &FreePow).header.id().to_string();
        wait_for(&mut miner.client, "the block", |status| status.tip == block);
        number += 1;
    };
    assert_eq!(found, address(10).to_text(Network::Local));
    paid.stop();
    wait_for(&mut miner.client, "the end", |status| status.peers.len() == 2);
    assert_eq!(miner.client.volunteer_address().unwrap(), None);
    [unpaid, miner, caller].into_iter().for_each(Running::stop);
}

/// Someone asks for blocks without end and never takes them.
#[test]
fn a_greedy_node_cannot_stop_the_others() {
    let folder = TempDir::new().unwrap();
    let start_ms = old_start();
    let address = keys().address().to_text(Network::Local);
    let mut node = Running::start(folder.path(), start_ms, &[]);
    let block = mine(&mut node.client, &address, 0, &FreePow);

    let genesis = Genesis::new(Network::Local, start_ms, "").unwrap().id();
    let stream = TcpStream::connect(node.listen).unwrap();
    let (mut sender, _receiver) = connect(stream.try_clone().unwrap(), stream, &genesis).unwrap();
    sender.send(&hello(7)).unwrap();
    wait_for(&mut node.client, "the greedy node", |s| s.peers.len() == 1);
    let question = Message::GetBlocks(vec![block.header.id(); 16]).to_bytes();
    let start = Instant::now();
    let greedy = thread::spawn(move || {
        while sender.send(&question).is_ok() {}
        start.elapsed()
    });
    // The others are still served. Only a few blocks, because saving them on a
    // slow disk would hold up the greedy node too.
    for number in 1..10 {
        mine(&mut node.client, &address, number, &FreePow);
    }
    wait_for(&mut node.client, "the greedy node to be dropped", |s| s.peers.is_empty());
    // Not only because it never answers, which takes 20 seconds.
    assert!(greedy.join().unwrap() < Duration::from_secs(15));
    node.stop();
}

/// Anyone can call a node on a public network and name nodes that don't exist.
#[test]
fn a_caller_cannot_fill_the_list_of_nodes() {
    let folder = TempDir::new().unwrap();
    let start_ms = old_start();
    let mut node = Running::start(folder.path(), start_ms, &[]);
    let genesis = Genesis::new(Network::Local, start_ms, "").unwrap().id();
    for call in 0..10u8 {
        let mut greeting = hello(call);
        greeting[11] = 100;
        for number in 0..100 {
            greeting.extend(Ipv4Addr::new(127, 1, call, number).to_ipv6_mapped().octets());
            greeting.extend([1, 0]);
        }
        let stream = TcpStream::connect(node.listen).unwrap();
        let mut link = connect(stream.try_clone().unwrap(), stream, &genesis).unwrap();
        link.0.send(&greeting).unwrap();
        wait_for(&mut node.client, "the caller", |s| s.peers.len() == 1);
        drop(link);
        wait_for(&mut node.client, "the end", |s| s.peers.is_empty());
    }
    let known = node.client.status().unwrap().known_nodes;
    assert!((100..=500).contains(&known), "{known}");
    node.stop();
}

#[test]
fn an_unfinished_control_file_means_no_node() {
    let folder = TempDir::new().unwrap();
    for text in ["", "{\"port\":1"] {
        fs::write(folder.path().join(FILE_NAME), text).unwrap();
        assert!(matches!(Client::open(folder.path()), Err(ClientError::NotRunning)));
    }
}

#[test]
fn strangers_cannot_give_orders() {
    let folder = TempDir::new().unwrap();
    let mut node = Running::start(folder.path(), old_start(), &[]);
    let file = fs::read_to_string(folder.path().join(FILE_NAME)).unwrap();
    let file: serde_json::Value = serde_json::from_str(&file).unwrap();
    let port = u16::try_from(file["port"].as_u64().unwrap()).unwrap();
    let say = |text: &str| {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(text.as_bytes()).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut answer = String::new();
        // The node may hang up before it has read everything.
        let _ = stream.read_to_string(&mut answer);
        answer
    };

    let stop = r#"{"secret":"SECRET","method":"stop"}"#;
    assert!(say(&format!("{stop}\n")).contains("the secret is wrong"));
    assert!(say("{\"method\":\"stop\"}\n").contains("the secret is wrong"));
    // What a web page could send, even if it knew the secret.
    let stop = stop.replace("SECRET", file["secret"].as_str().unwrap());
    assert_eq!(say(&format!("POST / HTTP/1.1\r\nHost: x\r\n\r\n{stop}\n")), "");
    // Without the end of the line, the request may be cut short.
    assert_eq!(say(&stop), "");
    let status = stop.replace("stop", "status");
    let answer = say(&format!("{status}\n{}\n", status.replace("status", "nonsense")));
    let answers: Vec<_> = answer.lines().collect();
    assert!(answers[0].starts_with(r#"{"ok":"#) && answers[1].starts_with(r#"{"error":"#));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(folder.path().join(FILE_NAME)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let refused = |result: Result<_, ClientError>| match result {
        Err(ClientError::Refused(error)) => error,
        other => panic!("{:?}", other.map(|_: zero1_node::control::Template| ())),
    };
    refused(node.client.template("nonsense", &[]));
    let main = keys().address().to_text(Network::Main);
    refused(node.client.template(&main, &[]));
    let address = keys().address().to_text(Network::Local);
    refused(node.client.template(&address, &[0; 200]));
    let mut block = node.client.template(&address, &[]).unwrap().block;
    block.header.timestamp_ms += 1_000_000;
    assert!(matches!(node.client.submit_block(&block), Err(ClientError::Refused(_))));
    assert_eq!(node.client.status().unwrap().blocks, 0);
    node.stop();
}

/// The program itself, with the real mining hash.
struct Program {
    child: Child,
    client: Client,
    listen: SocketAddr,
}

impl Program {
    fn start(folder: &Path, start_ms: u64, connect: Option<SocketAddr>) -> Self {
        Self::start_on("local", folder, start_ms, connect)
    }

    fn start_on(network: &str, folder: &Path, start_ms: u64, connect: Option<SocketAddr>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zero1-node"));
        command.args(["--network", network]);
        command.arg("--folder").arg(folder).args(["--listen", "127.0.0.1:0"]);
        command.args(["--start", &start_ms.to_string()]);
        if let Some(node) = connect {
            command.args(["--connect", &node.to_string()]);
        }
        let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
        // It prints this once it is ready.
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let ready = lines.find(|line| line.as_ref().unwrap().starts_with("others can join"));
        ready.expect("the program has started").unwrap();
        thread::spawn(move || lines.for_each(drop));
        let mut client = Client::open(folder).unwrap();
        let listen = client.status().unwrap().listen.unwrap();
        Self { child, client, listen }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_program_survives_being_killed() {
    let folders: Vec<_> = (0..2).map(|_| TempDir::new().unwrap()).collect();
    let start_ms = old_start();
    let address = keys().address().to_text(Network::Local);
    let pow = MiningKeys::default();

    let mut a = Program::start(folders[0].path(), start_ms, None);
    let mut b = Program::start(folders[1].path(), start_ms, Some(a.listen));
    for number in 0..10 {
        mine(&mut a.client, &address, number, &pow);
    }
    let tip = a.client.status().unwrap().tip;
    wait_for(&mut b.client, "the blocks", |s| s.tip == tip);

    // It saves new blocks every ten seconds.
    thread::sleep(Duration::from_secs(20));
    drop(b);
    for number in 10..15 {
        mine(&mut a.client, &address, number, &pow);
    }
    let tip = a.client.status().unwrap().tip;
    let mut b = Program::start(folders[1].path(), start_ms, None);
    assert!(b.client.status().unwrap().blocks >= 10);
    // It remembers where A is.
    wait_for(&mut b.client, "the missed blocks", |s| s.tip == tip);

    let run = |arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zero1-node"));
        command.args(["--network", "local", "--folder"]).arg(folders[1].path());
        command.args(arguments).output().unwrap()
    };
    let output = run(&["status", "--json"]);
    assert!(output.status.success());
    let status: Status = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!((status.tip, status.blocks), (tip, 15));
    let text = String::from_utf8(run(&["status"]).stdout).unwrap();
    assert!(text.contains("15 (up to date)") && text.contains("1 (1 out, 0 in)"), "{text}");
    // One folder belongs to one node and one network.
    assert!(!run(&["--listen", "none"]).status.success());
    assert!(!run(&["--start", "5"]).status.success());
    assert!(!run(&["--nonsense"]).status.success());
    assert!(run(&["stop"]).status.success());
    assert!(b.child.wait().unwrap().success());
    assert!(!run(&["status"]).status.success());
    // When it is told to stop, it saves everything.
    drop(a);
    let mut b = Program::start(folders[1].path(), start_ms, None);
    assert_eq!(b.client.status().unwrap().blocks, 15);
}

#[test]
fn a_node_needs_a_network() {
    let home = TempDir::new().unwrap();
    let run = |arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zero1-node"));
        command.env("HOME", home.path()).env("USERPROFILE", home.path());
        let output = command.args(arguments).output().unwrap();
        assert!(!output.status.success(), "{arguments:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    for arguments in [&[][..], &["--network", "test"]] {
        let error = run(arguments);
        assert!(error.contains("zero1-node join") && error.contains("zero1-node start-network"));
    }
    assert!(run(&["join", "nonsense"]).contains("not an invitation"));
    assert!(run(&["join", &format!("0101-{}", u64::MAX)]).contains("only in the future"));
    assert!(run(&["start-network", "--network", "local"]).contains("does not go with"));
    assert!(run(&["--network", "main"]).contains("no main network yet"));
    assert!(run(&["--network", "moon"]).contains("moon is not a network"));
    assert!(run(&["--network", "test", "--start", "5"]).contains("--folder of its own"));
    // Nothing was made for a network that does not exist.
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);

    // A start time that cannot be right does not spoil the folder.
    let folder = TempDir::new().unwrap();
    let path = folder.path().to_str().unwrap();
    run(&["--network", "local", "--folder", path, "--start", &u64::MAX.to_string()]);
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 0);
    assert!(run(&["--router", "maybe"]).contains("yes or no"));

    // The same rules can be tried out in a rehearsal.
    let folders = [(); 2].map(|()| TempDir::new().unwrap());
    let start_ms = old_start();
    let mut a = Program::start_on("test", folders[0].path(), start_ms, None);
    let mut b = Program::start_on("test", folders[1].path(), start_ms, Some(a.listen));
    wait_for(&mut b.client, "the connection", |s| s.peers.len() == 1);
    let status = a.client.status().unwrap();
    assert_eq!((status.network.as_str(), status.start_ms), ("test", start_ms));
    let [local, test] = [Network::Local, Network::Test].map(|on| keys().address().to_text(on));
    assert!(a.client.template(&local, &[]).is_err());
    let target = a.client.template(&test, &[]).unwrap().block.header.target;
    // The first block takes many computers, unlike on a local network.
    let hashes = target.work().unwrap().as_u64();
    assert_eq!(hashes, 1 << 17);

    // A folder belongs to one network.
    drop(a);
    let folder = folders[0].path().to_str().unwrap();
    let start = start_ms.to_string();
    let network = ["--network", "local", "--listen", "none"];
    let other = [&network[..], &["--folder", folder, "--start", &start]].concat();
    assert!(run(&other).contains("belongs to another network"));
}

/// What people do: one starts a network, and others join with what it prints.
#[test]
fn people_start_a_network_and_others_join() {
    let homes = [(); 2].map(|()| TempDir::new().unwrap());
    let run = |place: usize, arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zero1-node"));
        command.env("HOME", homes[place].path()).env("USERPROFILE", homes[place].path());
        // On this computer only, so it asks neither the router nor the public address book.
        command.args(["--listen", "127.0.0.1:0", "--until-closed"]).args(arguments);
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines().map(Result::unwrap);
        let invitation = lines.find_map(|line| Some(line.split_once("zero1-node join ")?.1.into()));
        thread::spawn(move || lines.for_each(drop));
        let client = Client::open(&homes[place].path().join(".0101/test")).unwrap();
        let invitation: String = invitation.expect("it says how to join");
        (child, client, invitation)
    };
    let stop = |mut child: Child| {
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    };

    let (first, mut first_client, invitation) = run(0, &["start-network"]);
    // It does not have to wait for others.
    let status = first_client.status().unwrap();
    assert!(status.caught_up && status.peers.is_empty() && status.network == "test");
    let at = status.listen.unwrap();
    let (second, mut second_client, _) = run(1, &["join", &format!("{invitation}@{at}")]);
    let status = wait_for(&mut second_client, "the first node", |s| s.peers.len() == 1);
    assert_eq!(status.genesis, first_client.status().unwrap().genesis);
    assert_eq!(status.invitation, Some(invitation.clone()));
    stop(second);
    wait_for(&mut first_client, "the end", |s| s.peers.is_empty());
    // It has just heard from others, so it waits for them a while before it goes on alone.
    assert!(!first_client.status().unwrap().caught_up);

    // From now on, both only have to be started.
    let (second, mut second_client, again) = run(1, &[]);
    assert_eq!(again, invitation);
    wait_for(&mut second_client, "the first node", |s| s.peers.len() == 1);
    stop(first);
    // The second one never goes on alone.
    let status = wait_for(&mut second_client, "the end", |s| s.peers.is_empty());
    assert!(!status.caught_up);
    stop(second);
    let (first, _, again) = run(0, &["run"]);
    assert_eq!(again, invitation);
    stop(first);

    // Whoever starts it twice hears what to do instead.
    let mut command = Command::new(env!("CARGO_BIN_EXE_zero1-node"));
    command.env("HOME", homes[0].path()).env("USERPROFILE", homes[0].path());
    let output = command.arg("start-network").output().unwrap();
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success() && error.contains("already part of the network"));
    assert!(error.contains("To go on with it") && error.contains("delete this folder"), "{error}");
}

#[test]
fn the_first_node_waits_for_others_after_a_new_start() {
    let folder = TempDir::new().unwrap();
    let start_ms = old_start();
    let start = |is_first| Running::start_as(folder.path(), start_ms, |c| c.is_first = is_first);
    let mut node = start(true);
    assert!(node.client.status().unwrap().caught_up);
    mine(&mut node.client, &keys().address().to_text(Network::Local), 0, &FreePow);
    node.stop();
    // Others may have gone on without it, and need a moment to call.
    let mut node = start(true);
    assert!(!node.client.status().unwrap().caught_up);
    node.stop();
}

#[test]
fn a_node_does_not_outlive_the_program_that_started_it() {
    let folder = TempDir::new().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_zero1-node"));
    command.args(["--network", "local", "--folder"]).arg(folder.path());
    command.args(["--listen", "none", "--until-closed"]);
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let limits = lines.find(|line| line.as_ref().unwrap().starts_with("limits")).unwrap().unwrap();
    if cfg!(any(target_os = "linux", target_os = "macos", windows)) {
        assert!(!limits.contains("none"), "{limits}");
    }
    Client::open(folder.path()).unwrap().status().unwrap();
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

/// Connections that say nothing must not take up all places for long.
#[test]
fn silent_connections_are_dropped() {
    let folder = TempDir::new().unwrap();
    let start_ms = old_start();
    let node = Running::start(folder.path(), start_ms, &[]);
    let start = Instant::now();
    let silent: Vec<_> = (0..120)
        .map(|_| {
            let mut stream = TcpStream::connect(node.listen).unwrap();
            thread::spawn(move || {
                // Ends when the node hangs up.
                let _ = stream.read_to_end(&mut Vec::new());
                Instant::now()
            })
        })
        .collect();
    let ends: Vec<_> =
        silent.into_iter().map(|thread| thread.join().unwrap().duration_since(start)).collect();
    let refused = ends.iter().filter(|end| **end < Duration::from_secs(8)).count();
    assert_eq!(refused, 8);
    assert!(ends.iter().all(|end| *end < Duration::from_secs(30)));
    // The next 16 only wait to hear about other nodes. Now there is room again.
    let folder = TempDir::new().unwrap();
    let mut other = Running::start(folder.path(), start_ms, &[node.listen]);
    wait_for(&mut other.client, "a place", |s| s.peers.len() == 1);
    other.stop();
    let listen = node.listen;
    node.stop();
    // The port is free again.
    let start = Instant::now();
    while TcpListener::bind(listen).is_err() {
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn large_answers_are_split() {
    let ids = vec![Hash256::default(); 25];
    let split = |message: Message| Message::split_question(&message.to_bytes());
    let blocks = split(Message::GetBlocks(ids.clone())).unwrap();
    assert_eq!(blocks, vec![Message::GetBlocks(vec![ids[0]]); 25]);
    let payments = split(Message::GetPayments(ids.clone())).unwrap();
    let sizes: Vec<_> = payments
        .iter()
        .map(|part| match part {
            Message::GetPayments(ids) => ids.len(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(sizes, [10, 10, 5]);
    let known = Message::GetIds { known: ids };
    assert_eq!(split(known.clone()), Some(vec![known]));
    assert_eq!(split(Message::Ping), None);
    // The hub deals with what cannot be read.
    assert_eq!(Message::split_question(&[3, 9]), None);
    assert!(Message::from_bytes(&[3, 9]).is_err());
}
