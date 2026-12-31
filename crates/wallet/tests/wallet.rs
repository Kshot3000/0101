//! Wallets that use a node in the same program, without a network or a disk for
//! the chain.

use std::{fs, io, path::PathBuf};

use redb::backends::InMemoryBackend;
use tempfile::TempDir;
use zero1_consensus::{genesis::Genesis, headers::KeyedPow};
use zero1_core::{
    address::Address,
    amount::{Amount, COIN},
    block::{Block, Coinbase},
    encoding::Encode,
    hash::Hash256,
    network::Network,
    transaction::Transaction,
    validation::COINBASE_MATURITY,
};
use zero1_node::{
    Hub,
    control::{ClientError, Coin, Coins, PeerStatus, Status},
};
use zero1_pool::{Limits, Pool};
use zero1_storage::Chain;
use zero1_wallet::{
    Cost, Error, GAP, NodeLink, PlanError, READY, State, Target, View, Wallet, from_phrase,
};

const START: u64 = 1_800_000_000_000;
const NOW: u64 = START + 1_000_000_000;
const QUICK: Cost = Cost { memory_kib: 64, passes: 1 };

struct FreePow;

impl KeyedPow for FreePow {
    fn pow_hash(&self, _key: &Hash256, _header: &[u8]) -> Hash256 {
        Hash256::default()
    }
}

/// What happens to the next payment that is handed in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Trouble {
    LostOnTheWay,
    AnswerLost,
}

struct TestNode {
    hub: Hub<FreePow>,
    blocks: Vec<Block>,
    trouble: Option<Trouble>,
    /// Whether it is still fetching blocks from another node.
    is_fetching: bool,
    genesis: String,
}

impl TestNode {
    fn new(start: u64) -> Self {
        let genesis = Genesis::new(Network::Local, start, "").unwrap();
        let id = genesis.id().to_string();
        let chain = Chain::open_on(InMemoryBackend::new(), genesis).unwrap();
        let hub = Hub::new(chain, Pool::new(Limits::default()), FreePow);
        Self { hub, blocks: Vec::new(), trouble: None, is_fetching: false, genesis: id }
    }

    /// Another node that has the first so many blocks and no waiting payments.
    fn copy(&self, blocks: usize) -> Self {
        let mut copy = Self::new(START);
        for block in &self.blocks[..blocks] {
            copy.add(block.clone());
        }
        copy
    }

    fn add(&mut self, block: Block) {
        self.hub.submit_block(block.clone(), NOW).unwrap();
        self.hub.take_actions();
        self.blocks.push(block);
    }

    fn mine(&mut self, address: &str, count: usize) {
        let address = Address::from_text(address, Network::Local).unwrap();
        for _ in 0..count {
            // Different from what any copy mines.
            let extra = [self.blocks.len() as u64, address.to_bytes()[1].into()].to_vec();
            let extra = extra.iter().flat_map(|part| part.to_le_bytes()).collect();
            let mut block = self.hub.next_block(Coinbase { address, extra }, NOW).unwrap();
            while block.header.check_quickly(block.header.target).is_err() {
                block.header.nonce += 1;
            }
            self.add(block);
        }
    }
}

impl NodeLink for TestNode {
    fn status(&mut self) -> Result<Status, ClientError> {
        let peer =
            PeerStatus { node: ([127, 0, 0, 1], 1).into(), outgoing: true, is_direct: false };
        Ok(Status {
            version: String::new(),
            network: "local".into(),
            start_ms: START,
            genesis: self.genesis.clone(),
            tip: String::new(),
            blocks: self.blocks.len() as u64,
            caught_up: false,
            joining: None,
            hashes_per_block: String::new(),
            waiting_payments: self.hub.pool().len() as u64,
            min_fee_rate: self.hub.pool().limits().min_rate.0,
            listen: None,
            router: None,
            directory: None,
            is_reachable: None,
            was_called: false,
            invitation: None,
            invitation_at_home: None,
            peers: if self.is_fetching { vec![peer] } else { vec![] },
            known_nodes: 0,
        })
    }

    fn coins(&mut self, _: Network, addresses: &[Address]) -> Result<Coins, ClientError> {
        let chain = self.hub.chain();
        let coins = addresses
            .iter()
            .flat_map(|address| chain.coins_of(address, None, usize::MAX).unwrap())
            .map(|(outpoint, entry)| Coin { outpoint, entry })
            .collect();
        Ok(Coins { position: chain.next_context().position, coins })
    }

    fn submit_payment(&mut self, payment: &Transaction) -> Result<Hash256, ClientError> {
        let trouble = self.trouble.take();
        let lost = || ClientError::Io(io::ErrorKind::ConnectionReset.into());
        if trouble == Some(Trouble::LostOnTheWay) {
            return Err(lost());
        }
        let result = self.hub.submit_payment(payment.clone()).unwrap();
        self.hub.take_actions();
        if trouble == Some(Trouble::AnswerLost) {
            return Err(lost());
        }
        result.map_err(|error| ClientError::Refused(error.to_string()))
    }
}

struct Files {
    folder: TempDir,
}

impl Files {
    fn new() -> Self {
        Self { folder: TempDir::new().unwrap() }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    fn create(&self, name: &str, secret: u8, password: &str) -> Wallet {
        let secret = [secret; 32];
        Wallet::create(&self.path(name), Network::Local, &secret, password, QUICK).unwrap()
    }

    fn open(&self, name: &str) -> Wallet {
        Wallet::open(&self.path(name)).unwrap()
    }
}

fn units(units: u64) -> Amount {
    Amount::from_units(units).unwrap()
}

fn read(address: &str) -> Address {
    Address::from_text(address, Network::Local).unwrap()
}

fn pay(wallet: &mut Wallet, node: &mut TestNode, to: &str, coins: u64) -> Result<String, Error> {
    let to = read(to);
    let view = wallet.update(node)?;
    let plan = wallet.plan(&view, Target::Pay(to, units(coins * COIN)), 1)?;
    wallet.pay(node, plan, to)
}

fn state(wallet: &Wallet, id: &str) -> State {
    wallet.sent().iter().find(|sent| sent.id == id).unwrap().state
}

/// What there is in total, whether or not it can be spent now.
fn total(view: &View) -> u64 {
    let parts = [view.balance(), view.unripe_balance(), view.change];
    parts.iter().map(|part| part.units()).sum()
}

/// Whoever helps the chain along without being part of a test.
const NOBODY: u8 = 99;

/// A wallet with 5 spendable rewards, a node, and the address of someone else.
fn rich(files: &Files) -> (Wallet, TestNode, String) {
    let mut node = TestNode::new(START);
    let mut wallet = files.create("rich.json", 1, "");
    let nobody = files.create("nobody.json", NOBODY, "").new_address().unwrap();
    let address = wallet.new_address().unwrap();
    node.mine(&address, 5);
    node.mine(&nobody, COINBASE_MATURITY as usize + 1);
    (wallet, node, nobody)
}

#[test]
fn coins_move_from_one_wallet_to_another() {
    let files = Files::new();
    let mut node = TestNode::new(START);
    let mut alice = files.create("alice.json", 1, "secret");
    let mut bob = files.create("bob.json", 2, "");
    let (home, shop) = (alice.new_address().unwrap(), bob.new_address().unwrap());
    let empty = alice.update(&mut node).unwrap();
    assert_eq!(total(&empty), 0);

    // Mined coins are there at once, but cannot be spent yet.
    node.mine(&home, 6);
    let view = alice.update(&mut node).unwrap();
    assert_eq!((view.balance(), view.unripe_balance()), (Amount::ZERO, units(5 * 84 * COIN)));
    let error = pay(&mut alice, &mut node, &shop, 1).unwrap_err();
    assert!(matches!(error, Error::Plan(PlanError::NotEnough { .. })), "{error}");
    node.mine(&shop, COINBASE_MATURITY as usize - 6);
    // One coin at a time gets old enough.
    for ripe in 0..6 {
        let view = alice.update(&mut node).unwrap();
        assert_eq!(view.balance(), units(ripe * 84 * COIN));
        assert_eq!(view.fresh_balance(), Amount::ZERO);
        node.mine(&shop, 1);
    }
    let view = alice.update(&mut node).unwrap();
    assert_eq!(view.balance(), units(6 * 84 * COIN));

    let before = bob.update(&mut node).unwrap();
    let id = pay(&mut alice, &mut node, &shop, 100).unwrap();
    let fee = alice.sent()[0].fee;
    assert!((100_000..300_000).contains(&fee), "{fee}");
    assert_eq!(alice.sent()[0].amount, 100 * COIN);
    let view = alice.update(&mut node).unwrap();
    assert_eq!(total(&view), (6 * 84 - 100) * COIN - fee);
    assert!(view.change > Amount::ZERO);
    assert_eq!(state(&alice, &id), State::Waiting);
    // Whoever mines the payment earns its fee.
    node.mine(&shop, 2);
    let view = alice.update(&mut node).unwrap();
    assert!(matches!(state(&alice, &id), State::Done(_)));
    assert_eq!(view.change, Amount::ZERO);
    assert!(view.fresh_balance() > Amount::ZERO);
    assert_eq!(total(&view), (6 * 84 - 100) * COIN - fee);
    let after = bob.update(&mut node).unwrap();
    let arrived = after.spendable.iter().filter(|coin| !coin.entry.is_coinbase);
    assert_eq!(
        arrived.map(|coin| coin.entry.output.amount).collect::<Vec<_>>(),
        [units(100 * COIN)]
    );
    assert!(total(&after) > total(&before));

    // Change never goes back to an address that was used.
    let change = view.spendable.iter().find(|coin| !coin.entry.is_coinbase).unwrap();
    assert_ne!(change.entry.output.address, read(&home));

    // All of it survives closing the wallet, and only paying takes a password.
    drop(alice);
    let mut alice = files.open("alice.json");
    assert!(alice.is_locked());
    assert_eq!(total(&alice.update(&mut node).unwrap()), total(&view));
    assert!(matches!(alice.unlock("wrong"), Err(Error::WrongPassword)));
    assert!(matches!(pay(&mut alice, &mut node, &shop, 1), Err(Error::Locked)));
    assert_eq!(alice.sent().len(), 1);
    alice.unlock("secret").unwrap();
    // Spends everything, so the change of the first payment is gone too.
    let view = alice.update(&mut node).unwrap();
    let plan = alice.plan(&view, Target::PayAll(read(&shop)), 1).unwrap();
    alice.pay(&mut node, plan, read(&shop)).unwrap();
    node.mine(&shop, 2);
    assert_eq!(total(&alice.update(&mut node).unwrap()), 0);
    assert_eq!(alice.sent().len(), 2);
    assert!(alice.sent().iter().all(|sent| matches!(sent.state, State::Done(_))));
}

/// The connection to the node fails while a payment is handed in. Whether it
/// arrived or not, it is made exactly once.
#[test]
fn a_lost_answer_never_pays_twice() {
    for trouble in [Trouble::LostOnTheWay, Trouble::AnswerLost] {
        let files = Files::new();
        let (mut wallet, mut node, nobody) = rich(&files);
        node.trouble = Some(trouble);
        let error = pay(&mut wallet, &mut node, &nobody, 100).unwrap_err();
        assert!(matches!(error, Error::Unconfirmed(_)), "{error}");
        // The program ends here and starts again.
        drop(wallet);
        let mut wallet = files.open("rich.json");
        let id = wallet.sent()[0].id.clone();
        assert_eq!(state(&wallet, &id), State::Waiting);
        // The coins are not free for another payment.
        let view = wallet.update(&mut node).unwrap();
        assert!(view.balance() < units(5 * 84 * COIN - 100 * COIN));
        assert_eq!(view.refused, []);
        assert_eq!(node.hub.pool().len(), 1);
        node.mine(&nobody, 2);
        let view = wallet.update(&mut node).unwrap();
        assert!(matches!(state(&wallet, &id), State::Done(_)));
        let fee = wallet.sent()[0].fee;
        assert_eq!(total(&view), (5 * 84 - 100) * COIN - fee);
        node.mine(&nobody, 2);
        assert_eq!(total(&wallet.update(&mut node).unwrap()), total(&view));
    }
}

#[test]
fn refused_payments_leave_no_trace() {
    let files = Files::new();
    let (mut wallet, mut node, nobody) = rich(&files);
    let to = read(&nobody);
    let mut view = wallet.update(&mut node).unwrap();
    // As if the node asked for less than it does.
    view.min_fee_rate.0 /= 2;
    let plan = wallet.plan(&view, Target::Pay(to, units(COIN)), 1).unwrap();
    let error = wallet.pay(&mut node, plan, to).unwrap_err();
    assert!(matches!(error, Error::Node(ClientError::Refused(_))), "{error}");
    assert_eq!(wallet.sent(), []);
    let view = wallet.update(&mut node).unwrap();
    assert_eq!(view.balance(), units(5 * 84 * COIN));
    // Whoever got into the node could ask for everything as a fee.
    let mut absurd = wallet.update(&mut node).unwrap();
    absurd.min_fee_rate.0 *= 1_001;
    for target in [Target::Pay(to, units(COIN)), Target::PayAll(to)] {
        assert!(matches!(wallet.plan(&absurd, target, 1), Err(Error::AbsurdFee)));
    }
    // Paying a multiple of the fee works.
    let plan = |times| wallet.plan(&view, Target::Pay(to, units(COIN)), times).unwrap();
    assert_eq!(plan(3).fee.units(), 3 * plan(1).fee.units());
}

/// A node forgets waiting payments when it stops, and a payment can be undone
/// when another chain wins. The wallet sends it again both times.
#[test]
fn a_payment_that_could_not_be_saved_is_never_sent() {
    let files = Files::new();
    let (mut wallet, mut node, shop) = rich(&files);
    let view = wallet.update(&mut node).unwrap();
    let plan = wallet.plan(&view, Target::Pay(read(&shop), units(COIN)), 1).unwrap();
    // Stands for a full disk.
    let obstacle = files.path("rich.json.new");
    fs::create_dir(&obstacle).unwrap();
    assert!(matches!(wallet.pay(&mut node, plan, read(&shop)), Err(Error::File(_))));
    fs::remove_dir(&obstacle).unwrap();

    // Its owner heard that it did not work, so it must not happen later.
    let after = wallet.update(&mut node).unwrap();
    assert!(wallet.sent().is_empty() && node.hub.pool().is_empty());
    assert_eq!(after.balance(), view.balance());
    let id = pay(&mut wallet, &mut node, &shop, 1).unwrap();
    assert_eq!(state(&wallet, &id), State::Waiting);
}

#[test]
fn forgotten_and_undone_payments_are_sent_again() {
    let files = Files::new();
    let (mut wallet, mut node, nobody) = rich(&files);
    let id = pay(&mut wallet, &mut node, &nobody, 100).unwrap();
    let before = node.blocks.len();
    let mut node = node.copy(before);
    assert!(node.hub.pool().is_empty());
    wallet.update(&mut node).unwrap();
    assert_eq!(node.hub.pool().len(), 1);

    let mut rival = node.copy(before);
    node.mine(&nobody, 3);
    let done = wallet.update(&mut node).unwrap();
    assert!(matches!(state(&wallet, &id), State::Done(_)));
    // The payment is only in blocks that the longer chain does not merge.
    let other = files.create("rival.json", 50, "").new_address().unwrap();
    rival.mine(&other, 30);
    wallet.update(&mut rival).unwrap();
    assert_eq!(state(&wallet, &id), State::Waiting);
    assert_eq!(rival.hub.pool().len(), 1);
    rival.mine(&other, 2);
    let again = wallet.update(&mut rival).unwrap();
    assert!(matches!(state(&wallet, &id), State::Done(_)));
    assert_eq!(total(&again), total(&done));
}

#[test]
fn two_copies_of_a_wallet_do_not_get_confused() {
    let files = Files::new();
    let (mut first, mut node, nobody) = rich(&files);
    let mut second = files.create("copy.json", 1, "");
    let mut elsewhere = node.copy(node.blocks.len());
    // Both spend everything, at nodes that do not know of each other.
    let one = pay(&mut first, &mut node, &nobody, 5 * 84 - 1).unwrap();
    let two = pay(&mut second, &mut elsewhere, &nobody, 5 * 84 - 2).unwrap();
    node.mine(&nobody, 2);
    first.update(&mut node).unwrap();
    assert!(matches!(state(&first, &one), State::Done(_)));
    let view = second.update(&mut node).unwrap();
    assert!(matches!(state(&second, &two), State::Failed(_)));
    // It finds the change of the other one, since that is its own address too.
    assert_eq!(total(&view), COIN - first.sent()[0].fee);
    assert_eq!(view.balance(), units(COIN - first.sent()[0].fee));
}

/// Otherwise the owner might pay a second time.
#[test]
fn a_payment_stays_done_when_another_copy_spends_its_change() {
    let files = Files::new();
    let (mut first, mut node, nobody) = rich(&files);
    let id = pay(&mut first, &mut node, &nobody, 100).unwrap();
    node.mine(&nobody, 2);
    first.update(&mut node).unwrap();
    assert!(matches!(state(&first, &id), State::Done(_)));

    let mut second = files.create("copy.json", 1, "");
    let view = second.update(&mut node).unwrap();
    let plan = second.plan(&view, Target::PayAll(read(&nobody)), 1).unwrap();
    second.pay(&mut node, plan, read(&nobody)).unwrap();
    node.mine(&nobody, 2);
    assert_eq!(total(&first.update(&mut node).unwrap()), 0);
    assert!(matches!(state(&first, &id), State::Done(_)));
}

/// A payment without change leaves no coin that shows whether it took effect.
#[test]
fn a_payment_that_lost_some_of_its_coins_has_failed() {
    let files = Files::new();
    let mut node = TestNode::new(START);
    let mut first = files.create("first.json", 1, "");
    let nobody = files.create("nobody.json", NOBODY, "").new_address().unwrap();
    for _ in 0..2 {
        node.mine(&first.new_address().unwrap(), 1);
    }
    node.mine(&nobody, COINBASE_MATURITY as usize + 1);
    let before = node.blocks.len();
    let mut elsewhere = node.copy(before);
    let mut second = files.create("second.json", 1, "");
    let view = second.update(&mut elsewhere).unwrap();
    let plan = second.plan(&view, Target::PayAll(read(&nobody)), 1).unwrap();
    let id = second.pay(&mut elsewhere, plan, read(&nobody)).unwrap();

    // The other copy spends only one of the two coins.
    pay(&mut first, &mut node, &nobody, 10).unwrap();
    node.mine(&nobody, 2);
    let view = second.update(&mut node).unwrap();
    assert!(matches!(state(&second, &id), State::Failed(_)));
    assert!(!second.is_settled(&second.sent()[0]));
    // The other coin is free again.
    assert!(view.balance() > units(84 * COIN));

    // If the coins come back soon, it goes on.
    let mut rival = node.copy(before);
    rival.mine(&nobody, 10);
    second.update(&mut rival).unwrap();
    assert_eq!(state(&second, &id), State::Waiting);
    assert_eq!(rival.hub.pool().len(), 1);
    // Later, the owner may have paid in another way already.
    second.update(&mut node).unwrap();
    let mut rival = node.copy(before);
    rival.mine(&nobody, 500);
    second.update(&mut rival).unwrap();
    assert!(matches!(state(&second, &id), State::Failed(_)));
    assert!(second.is_settled(&second.sent()[0]));
    assert!(rival.hub.pool().is_empty());
}

/// Someone who can change the file, but does not know the password, puts in an
/// address of their own for the change.
#[test]
fn change_never_goes_to_a_foreign_address() {
    let files = Files::new();
    let mut node = TestNode::new(START);
    let mut wallet = files.create("wallet.json", 1, "secret");
    let nobody = files.create("nobody.json", NOBODY, "").new_address().unwrap();
    node.mine(&wallet.new_address().unwrap(), 1);
    node.mine(&nobody, COINBASE_MATURITY as usize + 1);
    let change = wallet.next_address().unwrap().to_text(Network::Local);
    drop(wallet);
    let path = files.path("wallet.json");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(&change));
    let thief = files.create("thief.json", 4, "").new_address().unwrap();
    fs::write(&path, text.replace(&change, &thief)).unwrap();

    let mut wallet = files.open("wallet.json");
    wallet.unlock("secret").unwrap();
    let result = pay(&mut wallet, &mut node, &nobody, 1);
    assert!(matches!(result, Err(Error::Damaged)), "{result:?}");
    assert!(wallet.sent().is_empty() && node.hub.pool().is_empty());
}

/// A wallet was restored while its node still lacked blocks, or is used on two
/// computers. Then there may be coins that it does not know how to find.
#[test]
fn a_wallet_notices_that_it_should_search() {
    let files = Files::new();
    let mut node = TestNode::new(START);
    let mut first = files.create("first.json", 1, "");
    let mut second = files.create("second.json", 1, "secret");
    second.search(&mut node, |_| ()).unwrap();
    for _ in 0..3 {
        let address = first.new_address().unwrap();
        node.mine(&address, 2);
    }
    assert!(!first.update(&mut node).unwrap().needs_search);
    assert!(second.update(&mut node).unwrap().needs_search);
    drop(second);
    let mut second = files.open("second.json");
    assert!(second.update(&mut node).unwrap().needs_search);
    second.unlock("secret").unwrap();
    assert!(!second.search(&mut node, |_| ()).unwrap().needs_search);
    assert!(!second.update(&mut node).unwrap().needs_search);
}

/// The node is often new too when a wallet is restored. If the first addresses
/// have no coins, nothing else would tell that some are missing.
#[test]
fn a_restored_wallet_remembers_that_it_has_to_search() {
    let files = Files::new();
    let mut node = TestNode::new(START);
    let mut old = files.create("old.json", 1, "");
    let mut address = String::new();
    for _ in 0..8 {
        old.unlock("").unwrap();
        address = old.new_address().unwrap();
    }
    node.mine(&address, 2);

    let mut new = files.create("new.json", 1, "");
    new.set_restored().unwrap();
    node.is_fetching = true;
    assert!(matches!(new.search(&mut node, |_| ()), Err(Error::Behind)));
    drop(new);
    node.is_fetching = false;
    let mut new = files.open("new.json");
    let view = new.update(&mut node).unwrap();
    assert!(view.needs_search && total(&view) == 0);
    new.unlock("").unwrap();
    let view = new.search(&mut node, |_| ()).unwrap();
    assert!(!view.needs_search && total(&view) > 0);
    assert!(!new.update(&mut node).unwrap().needs_search);
}

#[test]
fn a_node_that_knows_less_is_not_believed() {
    let files = Files::new();
    let (mut wallet, mut node, nobody) = rich(&files);
    let id = pay(&mut wallet, &mut node, &nobody, 100).unwrap();
    node.mine(&nobody, 2);
    let right = wallet.update(&mut node).unwrap();
    let file = fs::read(files.path("rich.json")).unwrap();

    // This one is still at the start of the chain.
    let mut new = node.copy(50);
    let view = wallet.update(&mut new).unwrap();
    assert!(view.is_behind);
    let to = read(&nobody);
    let plan = wallet.plan(&view, Target::PayAll(to), 1);
    assert!(matches!(plan, Err(Error::Behind)));
    assert!(matches!(wallet.search(&mut new, |_| ()), Err(Error::Behind)));
    assert!(matches!(state(&wallet, &id), State::Done(_)));
    assert!(new.hub.pool().is_empty());
    assert_eq!(fs::read(files.path("rich.json")).unwrap(), file);
    assert_eq!(total(&wallet.update(&mut node).unwrap()), total(&right));
    // This one says itself that it lacks blocks.
    node.is_fetching = true;
    assert!(wallet.update(&mut node).unwrap().is_behind);

    let mut other = TestNode::new(START + 1);
    assert!(matches!(wallet.update(&mut other), Err(Error::OtherNetwork)));
}

/// A wallet is lost, and only its phrase is left.
#[test]
fn the_phrase_brings_everything_back() {
    let files = Files::new();
    let (mut wallet, mut node, nobody) = rich(&files);
    for coins in [1, 2, 3] {
        pay(&mut wallet, &mut node, &nobody, coins).unwrap();
        node.mine(&nobody, 2);
    }
    let before = wallet.update(&mut node).unwrap();
    let phrase = wallet.phrase("").unwrap();
    drop(wallet);
    fs::remove_file(files.path("rich.json")).unwrap();

    let secret = from_phrase(&phrase).unwrap();
    let path = files.path("new.json");
    let mut wallet = Wallet::create(&path, Network::Local, &secret, "new", QUICK).unwrap();
    let mut reports = Vec::new();
    let view = wallet.search(&mut node, |count| reports.push(count)).unwrap();
    assert_eq!(total(&view), total(&before));
    // The change is at the last address, and a gap comes after it.
    assert_eq!(reports, [READY, 4 + GAP]);
    pay(&mut wallet, &mut node, &nobody, 10).unwrap();
    node.mine(&nobody, 2);

    // New addresses run out before the gap gets too long to find coins after it.
    wallet.update(&mut node).unwrap();
    let mut addresses = Vec::new();
    let error = loop {
        match wallet.new_address() {
            Ok(address) => addresses.push(address),
            Err(Error::Locked) => wallet.unlock("new").unwrap(),
            Err(error) => break error,
        }
    };
    assert_eq!(addresses.len(), GAP);
    assert!(matches!(error, Error::TooManyUnpaid(last) if last == addresses[GAP - 1]));
    // They are all different, and it goes on once one of them is paid.
    addresses.sort();
    addresses.dedup();
    assert_eq!(addresses.len(), GAP);
    node.mine(&addresses[0], 2);
    wallet.update(&mut node).unwrap();
    wallet.unlock("new").unwrap();
    // How many depends on which of them it was.
    let _ = wallet.new_address();
}

#[test]
fn the_file_is_handled_with_care() {
    let files = Files::new();
    let path = files.path("a/b/wallet.json");
    let create = |password| Wallet::create(&path, Network::Local, &[3; 32], password, QUICK);
    assert!(matches!(Wallet::open(&path), Err(Error::Missing(_))));
    let mut wallet = create("secret").unwrap();
    let first = wallet.new_address().unwrap();
    // One program at a time.
    assert!(matches!(Wallet::open(&path), Err(Error::InUse)));
    assert!(matches!(create("other"), Err(Error::InUse)));
    drop(wallet);
    assert!(matches!(create("other"), Err(Error::Exists(_))));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let text = fs::read_to_string(&path).unwrap();
    assert!(!text.contains(&"03".repeat(32)));

    // What a crash left behind is no obstacle.
    fs::write(files.path("a/b/wallet.json.new"), "half").unwrap();
    let mut wallet = Wallet::open(&path).unwrap();
    // Works without the password for the first few.
    for _ in 1..READY {
        assert_ne!(wallet.new_address().unwrap(), first);
    }
    assert!(matches!(wallet.new_address(), Err(Error::Locked)));
    wallet.unlock("secret").unwrap();
    wallet.new_address().unwrap();
    drop(wallet);

    // Someone put in an address of their own.
    let other = files.create("other.json", 4, "").new_address().unwrap();
    fs::write(&path, text.replace(&first, &other)).unwrap();
    assert!(matches!(Wallet::open(&path).unwrap().unlock("secret"), Err(Error::Damaged)));
    for (from, to) in [
        ("\"version\": 1", "\"version\": 2"),
        ("\"used\": 1", "\"used\": 100"),
        ("\"local\"", "\"moon\""),
        ("}", ""),
    ] {
        assert!(text.contains(from));
        fs::write(&path, text.replace(from, to)).unwrap();
        assert!(matches!(Wallet::open(&path), Err(Error::Damaged | Error::OtherVersion)));
    }
}
