//! Uses the window as people do: by its texts, fields and buttons.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use eframe::egui::Ui;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use tempfile::TempDir;
use zero1_app::{
    App, Front,
    backend::{Backend, NodeProgram, Options, WalletState},
    look,
};
use zero1_consensus::{genesis::Genesis, headers::KeyedPow};
use zero1_core::{
    address::Address, hash::Hash256, keys::Seed, network::Network, validation::COINBASE_MATURITY,
};
use zero1_miner::{Event, Miner, Mode, Settings};
use zero1_node::{
    Config, Joining, Membership, MiningKeys, Node, Pow,
    control::{Client, FILE_NAME, PeerStatus, Status},
    start_time,
};
use zero1_wallet::{new_secret, to_phrase};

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

fn mine(client: &mut Client, address: &str, count: u64) {
    static NUMBER: AtomicU64 = AtomicU64::new(0);
    for _ in 0..count {
        let extra = NUMBER.fetch_add(1, Ordering::Relaxed).to_le_bytes();
        let mut block = client.template(address, &extra).unwrap().block;
        while block.header.check_quickly(block.header.target).is_err() {
            block.header.nonce += 1;
        }
        client.submit_block(&block).unwrap();
    }
}

struct Window<S: 'static = App> {
    harness: Harness<'static, S>,
}

impl Window {
    fn open(folder: &Path) -> Self {
        Self::open_in(folder, Network::Local, false, &["--listen", "none"])
    }

    fn open_in(folder: &Path, network: Network, is_shared: bool, arguments: &[&str]) -> Self {
        let folder = folder.to_owned();
        let arguments = [&["node", "--network", network.name()], arguments].concat();
        let node = NodeProgram {
            path: env!("CARGO_BIN_EXE_zero1").into(),
            arguments: arguments.into_iter().map(String::from).collect(),
        };
        let options =
            Options { folder, mode: Some(Mode::Light), threads: 2, network, is_shared, node };
        let app = App::new(Backend::start(options, || {}));
        let mut harness = Harness::builder()
            .with_size([520.0, 1_400.0])
            .with_context_setup(look::set_up)
            .build_ui_state(|ui, app: &mut App| app.show(ui), app);
        harness.step();
        Self { harness }
    }

    fn address(&self) -> String {
        match self.harness.state().backend().state().wallet {
            WalletState::Open(purse) => purse.address,
            other => panic!("{other:?}"),
        }
    }
}

impl<S> Window<S> {
    fn sees(&self, text: &str) -> bool {
        self.harness.query_all_by_label_contains(text).next().is_some()
    }

    fn wait_for(&mut self, what: &str, mut is_done: impl FnMut(&Self) -> bool) {
        let start = Instant::now();
        while !is_done(self) {
            assert!(start.elapsed() < Duration::from_secs(60), "{what}: {:?}", self.texts());
            thread::sleep(Duration::from_millis(20));
            self.harness.step();
        }
    }

    fn wait_to_see(&mut self, text: &str) {
        self.wait_for(text, |window| window.sees(text));
    }

    fn texts(&self) -> Vec<String> {
        let nodes = self.harness.root().children_recursive();
        nodes.filter_map(|node| node.accesskit_node().label().or(node.value())).collect()
    }

    /// Presses a button once it is there and enabled.
    fn press(&mut self, name: &str) {
        let is_ready = |window: &Self| {
            let mut buttons = window.harness.query_all_by_label(name);
            buttons.any(|button| !button.accesskit_node().is_disabled())
        };
        self.wait_for(name, is_ready);
        // A dialog moves to the middle after it first shows.
        self.harness.run_steps(3);
        self.harness.get_by_label(name).click();
        self.harness.run_steps(3);
    }

    /// The dialog comes last, and a button behind it may have the same name.
    fn press_in_dialog(&mut self, name: &str) {
        self.harness.get_all_by_label(name).last().unwrap().click();
        self.harness.run_steps(3);
    }

    fn enter(&mut self, field: &str, text: &str) {
        self.wait_to_see(field);
        let fields = || self.harness.get_all_by_label(field);
        let field = fields().find(|node| node.accesskit_node().is_text_input());
        let field = field.expect("a field for text");
        field.focus();
        field.type_text(text);
        self.harness.run_steps(3);
    }

    /// Makes a wallet and returns its words.
    fn create_wallet(&mut self, password: &str) -> String {
        self.press("Make a new wallet");
        let mut words: Vec<(usize, String)> = self
            .texts()
            .iter()
            .filter_map(|text| {
                let (number, word) = text.split_once(". ")?;
                Some((number.parse().ok()?, word.to_owned()))
            })
            .collect();
        words.sort();
        // Each text comes with its lines.
        words.dedup();
        assert!(words.iter().map(|(number, _)| *number).eq(1..=24), "{:?}", self.texts());
        self.press("I wrote them down");
        self.enter("Word 3", &words[2].1);
        self.enter("Word 11", &words[10].1.to_uppercase());
        self.enter("Word 20", "nonsense");
        self.press("Continue");
        assert!(self.sees("That is not word 20."));
        // Going back and trying again.
        self.press("Back");
        self.press("I wrote them down");
        for number in [3, 11, 20] {
            self.enter(&format!("Word {number}"), &words[number - 1].1);
        }
        self.press("Continue");
        self.enter("Password", password);
        self.press("Make the wallet");
        if !password.is_empty() {
            assert!(self.sees("The two passwords are not the same."));
            self.enter("The same again", password);
            self.press("Make the wallet");
        }
        self.wait_to_see("You have");
        words.into_iter().map(|(_, word)| word).collect::<Vec<_>>().join(" ")
    }
}

#[test]
fn people_can_do_everything() {
    let folder = TempDir::new().unwrap();
    // The window uses this node, which needs no work for a block.
    let local = folder.path().join("local");
    let config = Config {
        folder: local.clone(),
        genesis: Genesis::new(Network::Local, old_start(), "").unwrap(),
        listen: None,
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
    let node = Node::start(config, FreePow).unwrap();
    let node = thread::spawn(move || node.run());
    let mut client = Client::open(&local).unwrap();

    let mut window = Window::open(folder.path());
    let phrase = window.create_wallet("horse");
    window.wait_to_see("0 coins");
    let home = window.address();
    mine(&mut client, &home, 3);
    // The last one counts only once there is another block.
    window.wait_to_see("168 more were mined");
    let friend = Seed::from_bytes([9; 32]).derive(0).address().to_text(Network::Local);
    mine(&mut client, &friend, COINBASE_MATURITY);
    window.wait_to_see("252 coins");
    // This comes from another thread than the coins.
    window.wait_to_see("1,003 blocks");

    // Mistakes are explained, and nothing is sent.
    window.press("Send");
    window.press("Continue");
    assert!(window.sees("Enter the address"));
    window.enter("To which address?", "nonsense");
    window.press("Continue");
    assert!(window.sees("This address cannot be used"));
    window.harness.state_mut().clear_payment();
    // As it may look when copied from a letter.
    window.enter("To which address?", &format!(" {}\n{} ", &friend[..20], &friend[20..]));
    window.enter("How many coins?", "1,5");
    window.press("Continue");
    assert!(window.sees("Enter an amount like 12.5"));
    window.enter("How many coins?", "00");
    window.press("Continue");
    assert!(window.sees("Enter an amount like 12.5"));
    window.harness.state_mut().clear_payment();
    window.enter("To which address?", &friend);
    window.enter("How many coins?", "1000");
    window.press("Continue");
    window.wait_to_see("only 252.00000000 can be spent now");
    window.press("Close");
    assert!(!window.sees("That did not work"));

    // Paying needs the password.
    window.harness.state_mut().clear_payment();
    window.enter("To which address?", &friend);
    window.enter("How many coins?", "100.5");
    window.press("Continue");
    window.wait_to_see("Send this?");
    assert!(window.sees("100.5 coins") && window.sees(&friend));
    window.press("Cancel");
    assert!(window.sees("None yet."));
    window.press("Continue");
    window.press("Send now");
    window.enter("This needs the password of the wallet.", "cow");
    window.press_in_dialog("Continue");
    window.wait_to_see("That was not the right password.");
    window.enter("This needs the password of the wallet.", "horse");
    window.press_in_dialog("Continue");
    window.wait_to_see("It usually takes effect within a few seconds.");
    window.press("Close");
    assert!(window.sees("Waiting to be mined"));
    assert_eq!(client.status().unwrap().waiting_payments, 1);
    mine(&mut client, &friend, 2);
    window.wait_to_see("Done, less than a minute ago");
    // The one to be paid at now is new. Whoever gets it must not be able to find
    // this payment by its change.
    let new = window.address();
    assert_ne!(new, home);
    let new = Address::from_text(&new, Network::Local).unwrap();
    assert!(client.coins(Network::Local, &[new]).unwrap().coins.is_empty());

    // Sending everything leaves nothing.
    window.enter("To which address?", &friend);
    window.press("Everything");
    window.press("Continue");
    window.press("Send now");
    window.enter("This needs the password of the wallet.", "horse");
    window.press_in_dialog("Continue");
    window.wait_to_see("It usually takes effect");
    window.press("Close");
    mine(&mut client, &friend, 2);
    window.press("Home");
    window.wait_to_see("0 coins");

    window.press("Receive");
    let old = window.address();
    assert!(window.sees(&old));
    window.press("Copy address");
    assert!(window.sees("Copied"));
    window.press("Make a new one");
    window.wait_for("a new address", |window| window.address() != old);
    // The address is there before the window shows it.
    window.wait_to_see("Copy address");

    window.press("More");
    window.press("Join them");
    window.wait_to_see("There are no coins to combine.");
    window.press("Close");
    window.press("Show the words");
    window.wait_to_see("This needs the password of the wallet.");
    assert!(!window.sees("That was not the right password."));
    window.enter("This needs the password of the wallet.", "horse");
    window.press_in_dialog("Continue");
    window.wait_to_see("Your backup words");
    for (number, word) in (1..).zip(phrase.split(' ')) {
        assert!(window.sees(&format!("{number}. {word}")));
    }
    window.press("Close");
    window.press("Search for coins");
    window.enter("This needs the password of the wallet.", "horse");
    window.press_in_dialog("Continue");
    window.wait_to_see("Looking for coins");
    window.wait_for("the end of the search", |window| !window.sees("Looking for coins"));
    assert!(!window.sees("That did not work"));

    // A second window cannot use the same wallet.
    let mut second = Window::open(folder.path());
    second.wait_to_see("Another 0101 program is using the wallet.");
    drop((second, window));
    // The node was not started by the window, so it goes on.
    assert!(client.status().is_ok());

    // The words bring the coins back, without the password.
    mine(&mut client, &home, 1);
    mine(&mut client, &friend, 1);
    fs::remove_file(folder.path().join("local-wallet.json")).unwrap();
    let mut window = Window::open(folder.path());
    window.press("I already have 24 words");
    window.enter("Type in your 24 words, with spaces between them:", "horse horse");
    window.press("Continue");
    assert!(window.sees("a backup phrase has 24 words, not 2"));
    window.press("Back");
    window.press("I already have 24 words");
    window.enter("Type in your 24 words, with spaces between them:", &phrase);
    window.press("Continue");
    window.press("Bring back the wallet");
    window.wait_to_see("84 more were mined");
    drop(window);
    client.stop().unwrap();
    node.join().unwrap().unwrap();
}

#[test]
fn a_damaged_wallet_can_be_restored() {
    let folder = TempDir::new().unwrap();
    let path = folder.path().join("local-wallet.json");
    fs::write(&path, "{\"version\":1}").unwrap();
    let mut window = Window::open(folder.path());
    window.wait_to_see("The wallet cannot be opened");
    // Without a terminal, people need to know what to do.
    assert!(window.sees("local-wallet.json") && window.sees("I already have 24 words"));
    fs::rename(&path, folder.path().join("old")).unwrap();
    window.wait_to_see("Welcome to 0101");
}

#[test]
fn the_window_mines_with_its_own_node() {
    let folder = TempDir::new().unwrap();
    let local: PathBuf = folder.path().join("local");
    start_time(&local, Some(old_start())).unwrap();
    let mut window = Window::open(folder.path());
    window.create_wallet("");
    window.press("Start mining");
    window.wait_to_see("tries per second");
    window.wait_to_see("blocks found");
    assert!(window.sees("This is slow because"));

    // Without a node, it does not look as if it was still mining.
    let start = local.join("start.txt");
    let time = fs::read(&start).unwrap();
    fs::write(&start, "nonsense").unwrap();
    Client::open(&local).unwrap().stop().unwrap();
    window.wait_to_see("The node cannot run");
    window.wait_to_see("Waiting for the node");
    let end = Instant::now() + Duration::from_secs(8);
    while Instant::now() < end {
        window.harness.step();
        assert!(!window.sees("tries per second"));
        thread::sleep(Duration::from_millis(50));
    }
    fs::write(&start, time).unwrap();
    window.wait_to_see("tries per second");
    window.press("Stop mining");
    window.wait_to_see("Start mining");
    let blocks = Client::open(&local).unwrap().status().unwrap().blocks;
    assert!(blocks >= 2);
    window.press("Start mining");
    window.wait_to_see("Stop mining");
    // Closing the window ends everything.
    drop(window);
    assert!(Client::open(&local).is_err());

    // It goes on where it was.
    let mut window = Window::open(folder.path());
    window.wait_to_see("more were mined");
    let blocks_now = Client::open(&local).unwrap().status().unwrap().blocks;
    assert!(blocks_now >= blocks);
}

#[test]
fn the_window_joins_others() {
    let folders = [(); 2].map(|()| TempDir::new().unwrap());
    // The rules of a local network make mining easy.
    let start_ms = old_start();
    let config = Config {
        folder: folders[0].path().to_owned(),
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
    let node = Node::start(config, MiningKeys::default()).unwrap();
    let other = node.listen().unwrap();
    let node = thread::spawn(move || node.run());
    let friend = Seed::from_bytes([9; 32]).derive(0).address().to_text(Network::Local);
    let settings = Settings {
        node: folders[0].path().to_owned(),
        address: friend,
        threads: 2,
        mode: Mode::Light,
        alone: true,
        shares: true,
    };
    let mut miner = Miner::new(settings).unwrap();
    let mut found = 0;
    while found < 3 {
        miner.step(&mut |event| found += u64::from(matches!(event, Event::Found(_)))).unwrap();
    }
    drop(miner);
    let mut client = Client::open(folders[0].path()).unwrap();
    let blocks = client.status().unwrap().blocks;

    let (start, other) = (start_ms.to_string(), other.to_string());
    let arguments = ["--start", &start, "--listen", "127.0.0.1:0", "--connect", &other];
    let mut window = Window::open_in(folders[1].path(), Network::Local, true, &arguments);
    window.wait_to_see("This is the test network");
    window.create_wallet("");
    window.wait_to_see(&format!("{blocks} blocks, 1 connection"));
    window.wait_for("the end", |window| !window.sees("Joining the network"));
    assert!(window.sees("This network is for testing."));
    window.press("More");
    assert!(window.sees("Connected to 1 other computer."));

    window.wait_to_see("Your node");

    // Whoever calls the node learns where it gets its share, so that is for nothing else.
    let file = folders[1].path().join("local-reward.txt");
    let old = fs::read_to_string(&file).unwrap();
    let reward = old.lines().last().unwrap().to_owned();
    assert!(Address::from_text(&reward, Network::Local).is_ok());
    assert_ne!(window.address(), reward);
    drop(window);
    let mut window = Window::open_in(folders[1].path(), Network::Local, true, &arguments);
    window.wait_to_see("1 connection");
    assert!(fs::read_to_string(&file).unwrap().contains(&reward));

    // Another wallet must not leave it to the one that is gone.
    drop(window);
    fs::remove_file(folders[1].path().join("local-wallet.json")).unwrap();
    let mut window = Window::open_in(folders[1].path(), Network::Local, true, &arguments);
    window.press("I already have 24 words");
    window.wait_to_see("1 connection");
    let words = to_phrase(&new_secret().unwrap());
    window.enter("Type in your 24 words, with spaces between them:", &words);
    window.press("Continue");
    window.press("Bring back the wallet");
    window.wait_to_see("You have");
    let has_changed = |_: &Window| {
        fs::read_to_string(&file).is_ok_and(|text| text.lines().count() == 2 && text != old)
    };
    window.wait_for("another address", has_changed);
    window.wait_to_see("1 connection");
    window.press("More");

    // Sharing can be turned off, and that lasts.
    let keep_all = folders[1].path().join("local-keep-all.txt");
    let share = "Share 1% of my mining with people who run nodes";
    window.press(share);
    assert!(keep_all.exists());
    window.press(share);
    assert!(!keep_all.exists());
    window.press("Home");

    // What is mined here arrives there.
    window.press("Start mining");
    window.wait_to_see("found");
    window.wait_for("the block", |_| client.status().unwrap().blocks > blocks);

    // Without the others, mining would be a waste.
    client.stop().unwrap();
    node.join().unwrap().unwrap();
    window.wait_to_see("Looking for other computers");
    window.wait_to_see("Waiting for a connection to others");
    assert!(window.sees("0 connections"));
}

#[test]
fn people_start_and_join_a_network() {
    let folders = [(); 2].map(|()| TempDir::new().unwrap());
    // The node starts anew once there is a wallet, and keeps its port.
    let ports = [(); 2].map(|()| TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap());
    let open = |place: usize| {
        let (folder, listen) = (folders[place].path().to_owned(), ports[place].to_string());
        let build = move |ui: &mut Ui, front: &mut Option<Front>| {
            let front = front.get_or_insert_with(|| {
                let test = folder.join("test");
                let network = Membership::read(&test).unwrap().map(|_| Network::Test);
                let (folder, listen) = (folder.clone(), listen.clone());
                Front::new(&test, network, ui.ctx(), move |network, _| {
                    let arguments = ["node", "--network", network.name(), "--listen", &listen];
                    let node = NodeProgram {
                        path: env!("CARGO_BIN_EXE_zero1").into(),
                        arguments: arguments.map(String::from).to_vec(),
                    };
                    let (folder, mode) = (folder.clone(), Some(Mode::Light));
                    let is_shared = network == Network::Test;
                    let options = Options { folder, mode, threads: 1, network, is_shared, node };
                    Backend::start(options, || {})
                })
            });
            front.show(ui);
        };
        let harness = Harness::builder().with_size([520.0, 1_400.0]);
        Window { harness: harness.with_context_setup(look::set_up).build_ui_state(build, None) }
    };

    let mut first = open(0);
    first.press("Join");
    first.wait_to_see("this is not an invitation");
    first.press("Start a network");
    first.create_wallet("");
    // It goes on alone.
    first.wait_to_see("Invite others");
    first.wait_to_see("0 connections");
    assert!(!first.sees("Joining the network"));
    let client = Client::open(&folders[0].path().join("test"));
    let status = client.unwrap().status().unwrap();
    let invitation = status.invitation.unwrap();
    assert!(first.sees(&invitation));
    first.press("Copy invitation");
    assert!(first.sees("Copied"));
    first.press("Start mining");
    first.wait_for("mining", |window| window.sees("Mining. Measuring") || window.sees("tries per"));
    first.press("Stop mining");

    let mut second = open(1);
    let text = format!(" {invitation}@{} ", ports[0]);
    second.enter("Paste the invitation that you got from someone in it:", &text);
    second.press("Join");
    second.create_wallet("");
    second.wait_to_see("1 connection");
    first.wait_to_see("1 connection");
    first.wait_for("the invitation to leave", |window| !window.sees("Invite others"));
    second.press("More");
    assert!(second.sees("Invite others") && second.sees(&invitation));

    // Nobody has to choose twice.
    drop(second);
    let mut second = open(1);
    second.wait_to_see("1 connection");
}

/// Stands for a node without any coins that says whatever a test wants.
fn pretend_node(folder: &Path, status: Arc<Mutex<Status>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    fs::create_dir_all(folder).unwrap();
    let file = format!("{{\"port\":{port},\"secret\":\"\"}}");
    fs::write(folder.join(FILE_NAME), file).unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, status) = (stream.unwrap(), status.clone());
            thread::spawn(move || {
                let reader = BufReader::new(stream.try_clone().unwrap());
                for line in reader.lines().map_while(Result::ok) {
                    let answer = if line.contains("\"coins\"") {
                        r#"{"tip":"","position":0,"coins":[],"more":false}"#.to_owned()
                    } else {
                        serde_json::to_string(&*status.lock().unwrap()).unwrap()
                    };
                    if writeln!(stream, "{{\"ok\":{answer}}}").is_err() {
                        return;
                    }
                }
            });
        }
    });
}

#[test]
fn a_first_sync_shows_how_far_it_is() {
    let folder = TempDir::new().unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
    let genesis = Genesis::new(Network::Test, now - 10_000_000_000, "").unwrap();
    let status = Arc::new(Mutex::new(Status {
        version: String::new(),
        network: "test".into(),
        start_ms: genesis.block().header.timestamp_ms,
        genesis: genesis.id().to_string(),
        tip: genesis.id().to_string(),
        blocks: 0,
        caught_up: false,
        joining: Some(Joining::Headers(4_250_000)),
        hashes_per_block: "1".into(),
        waiting_payments: 0,
        min_fee_rate: 1,
        listen: None,
        router: Some("no router answered".into()),
        directory: Some("it names 3 addresses".into()),
        is_reachable: None,
        was_called: false,
        invitation: None,
        invitation_at_home: None,
        peers: vec![
            PeerStatus { node: ([1, 2, 3, 4], 5).into(), outgoing: true, is_direct: false };
            2
        ],
        known_nodes: 2,
    }));
    pretend_node(&folder.path().join("test"), status.clone());
    let has_funds = |window: &Window| {
        let state = window.harness.state().backend().state();
        matches!(state.wallet, WalletState::Open(purse) if purse.funds.is_some())
    };
    // Somebody has used the private network before.
    fs::write(folder.path().join("local-wallet.json"), "").unwrap();
    let peers = std::mem::take(&mut status.lock().unwrap().peers);
    let mut window = Window::open_in(folder.path(), Network::Test, true, &[]);
    window.wait_to_see("Your wallet of the private network");
    let words = window.create_wallet("");
    window.wait_to_see("Looking for other computers");
    window.wait_for("the coins", has_funds);
    window.harness.run_steps(2);
    assert!(window.sees("Counting") && !window.sees("0 coins"));

    // Nobody can tell yet what a restored wallet has.
    drop(window);
    fs::remove_file(folder.path().join("test-wallet.json")).unwrap();
    let mut window = Window::open_in(folder.path(), Network::Test, true, &[]);
    window.press("I already have 24 words");
    window.enter("Type in your 24 words, with spaces between them:", &words);
    window.press("Continue");
    window.press("Bring back the wallet");
    window.wait_to_see("once the node has caught up");
    window.press("Close");
    window.wait_to_see("There may be more coins.");
    status.lock().unwrap().peers = peers;
    window.wait_to_see("Step 1 of 2");
    window.wait_to_see("42 %");
    status.lock().unwrap().joining = Some(Joining::Coins(60));
    window.wait_to_see("Step 2 of 2");
    window.wait_to_see("60 %");
    // Not "0 coins", which would frighten people.
    window.wait_for("the coins", has_funds);
    window.harness.run_steps(2);
    assert!(window.sees("Counting") && !window.sees("0 coins"));
    window.press("More");
    assert!(window.sees("Connected to 2 other computers."));
    assert!(window.sees("Your router: no router answered."));
    assert!(window.sees("Public address book: it names 3 addresses."));
    window.press("Home");
    {
        let mut status = status.lock().unwrap();
        (status.joining, status.blocks) = (None, 9_900_000);
    }
    window.wait_to_see("Fetching the newest blocks.");
    window.wait_to_see("0 coins");
    status.lock().unwrap().caught_up = true;
    window.wait_for("the end", |window| !window.sees("Joining the network"));
    window.wait_to_see("9,900,000 blocks, 2 connections");
}
