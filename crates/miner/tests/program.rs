//! Runs the miner program with real nodes and the real mining hash.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tempfile::TempDir;
use zero1_consensus::genesis::Genesis;
use zero1_core::{address::Address, keys::Seed, network::Network};
use zero1_miner::{Error, Event, Miner, Mode, Settings};
use zero1_node::{
    Config, MiningKeys, Node,
    control::{Client, FILE_NAME},
};
use zero1_storage::StorageError;

struct Running {
    thread: JoinHandle<Result<(), StorageError>>,
    listen: SocketAddr,
    client: Client,
}

impl Running {
    fn start(folder: &Path, start_ms: u64, connect: &[SocketAddr]) -> Self {
        Self::start_for(folder, start_ms, connect, None)
    }

    fn start_for(
        folder: &Path,
        start_ms: u64,
        connect: &[SocketAddr],
        reward: Option<Address>,
    ) -> Self {
        let config = Config {
            folder: folder.to_owned(),
            genesis: Genesis::new(Network::Local, start_ms, "").unwrap(),
            listen: Some(([127, 0, 0, 1], 0).into()),
            ask_router: false,
            control_port: 0,
            connect: connect.to_vec(),
            first_nodes: Vec::new(),
            directory: Vec::new(),
            invitation: None,
            is_first: false,
            reward,
            is_direct: false,
            keep_signatures: None,
            verbose: false,
        };
        let node = Node::start(config, MiningKeys::default()).unwrap();
        let listen = node.listen().unwrap();
        let thread = thread::spawn(move || node.run());
        Self { thread, listen, client: Client::open(folder).unwrap() }
    }

    fn blocks(&mut self) -> u64 {
        self.client.status().unwrap().blocks
    }

    fn stop(mut self) {
        self.client.stop().unwrap();
        self.thread.join().unwrap().unwrap();
    }
}

struct Program {
    child: Child,
    lines: Receiver<String>,
}

impl Program {
    fn start(node: &Path, address: &str, options: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_zero1-miner"))
            .args(["--light", "--threads", "2", "--address", address, "--node"])
            .arg(node)
            .args(options)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            output.lines().map_while(Result::ok).try_for_each(|line| sender.send(line))
        });
        Self { child, lines }
    }

    /// Waits until it says this, and returns the rest of the line.
    fn wait_for(&self, words: &str) -> String {
        loop {
            let line = self.lines.recv_timeout(Duration::from_secs(120)).unwrap();
            if let Some(rest) = line.strip_prefix(words) {
                return rest.trim().to_owned();
            }
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_program_mines_for_a_node() {
    let folders: Vec<_> = (0..2).map(|_| TempDir::new().unwrap()).collect();
    // Long enough ago that mining is as easy as it gets.
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
    let start_ms = now as u64 - 6 * 60 * 60 * 1_000;
    let keys = Seed::from_bytes([1; 32]).derive(0);
    let address = keys.address().to_text(Network::Local);

    // It can be started before the node.
    let miner = Program::start(folders[0].path(), &address, &[]);
    miner.wait_for("Waiting for the node. ");
    let mut a = Running::start(folders[0].path(), start_ms, &[]);
    // A node on its own cannot know whether it has missed something.
    miner.wait_for("Waiting, because the node has no connections");
    thread::sleep(Duration::from_secs(1));
    assert_eq!(a.blocks(), 0);

    let mut b = Running::start(folders[1].path(), start_ms, &[a.listen]);
    miner.wait_for("Mining.");
    let first = miner.wait_for("Found block");
    let second = miner.wait_for("Found block");
    assert_ne!(first, second);
    while b.blocks() < 2 {
        thread::sleep(Duration::from_millis(50));
    }

    // It goes on by itself when the node comes back.
    a.stop();
    miner.wait_for("Waiting for the node. ");
    let mut a = Running::start(folders[0].path(), start_ms, &[b.listen]);
    miner.wait_for("Mining.");
    miner.wait_for("Found block");
    drop(miner);

    // The coins go where they should.
    let position = a.client.coins(Network::Local, &[]).unwrap().position;
    let coins = a.client.coins(Network::Local, &[keys.address()]).unwrap().coins;
    assert!(!coins.is_empty() && coins.len() as u64 <= position);

    // Two miners with the same address do not find the same blocks.
    let before = a.blocks();
    let miners = [0, 1].map(|_| Program::start(folders[0].path(), &address, &["--alone"]));
    let found: Vec<_> = miners
        .iter()
        .flat_map(|miner| [miner.wait_for("Found block"), miner.wait_for("Found block")])
        .collect();
    assert_eq!(found.iter().collect::<std::collections::HashSet<_>>().len(), 4);
    assert!(a.blocks() >= before + 4);
    drop(miners);
    a.stop();
    b.stop();
}

#[test]
fn a_lost_connection_is_no_reason_to_worry() {
    let folder = TempDir::new().unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
    let node = Running::start(folder.path(), now as u64, &[]);
    let mut miner = Miner::new(Settings {
        node: folder.path().to_owned(),
        address: Seed::from_bytes([1; 32]).derive(0).address().to_text(Network::Local),
        threads: 1,
        mode: Mode::Light,
        alone: false,
        shares: true,
    })
    .unwrap();
    let mut events = Vec::new();
    let mut steps = |miner: &mut Miner, count| {
        (0..count).for_each(|_| miner.step(&mut |event| events.push(event)).unwrap());
        std::mem::take(&mut events)
    };
    let waiting = Event::Behind { has_connections: false };
    assert_eq!(steps(&mut miner, 2), [waiting]);
    // The node is back before anyone could notice.
    node.stop();
    let node = Running::start(folder.path(), now as u64, &[]);
    assert_eq!(steps(&mut miner, 3), []);
    node.stop();
    assert_eq!(steps(&mut miner, 3), [Event::NoNode]);
}

#[test]
fn volunteers_get_their_share() {
    let folders = [(); 3].map(|()| TempDir::new().unwrap());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
    // Long enough ago that mining is as easy as it gets.
    let start_ms = now as u64 - 6 * 60 * 60 * 1_000;
    let [own, theirs, other] =
        [1, 2, 3].map(|number| Seed::from_bytes([number; 32]).derive(0).address());
    let mut volunteer = Running::start_for(folders[0].path(), start_ms, &[], Some(theirs));
    let mut node = Running::start(folders[1].path(), start_ms, &[volunteer.listen]);
    let settings = |place: usize, address: Address, shares| Settings {
        node: folders[place].path().to_owned(),
        address: address.to_text(Network::Local),
        threads: 2,
        mode: Mode::Light,
        alone: true,
        shares,
    };
    // The volunteer has to bring a block first.
    let mut miner = Miner::new(settings(0, other, true)).unwrap();
    while node.client.volunteer_address().unwrap().is_none() {
        miner.step(&mut |_| {}).unwrap();
    }
    drop(miner);

    // What the blocks are to say, for each address.
    let asked = Arc::new(Mutex::new(BTreeMap::<String, BTreeSet<String>>::new()));
    let log = asked.clone();
    stand_between(folders[1].path(), folders[2].path(), move |question| {
        if question["method"] == "template" {
            let [address, extra] =
                ["address", "extra"].map(|name| question[name].as_str().unwrap().to_owned());
            log.lock().unwrap().entry(address).or_default().insert(extra);
        }
    });
    let run = |shares, enough: u64| {
        let mut miner = Miner::new(settings(2, own, shares)).unwrap();
        let (mut found, mut shared) = (0, 0);
        // Bringing blocks is what counts, so the time must not run out.
        while shared == 0 && found < enough {
            miner
                .step(&mut |event| match event {
                    Event::Found(_) => found += 1,
                    Event::Shared(_) => shared += 1,
                    _ => {}
                })
                .unwrap();
        }
        (found, shared)
    };
    let (found, shared) = run(true, 1_000);
    // Two threads may find one at the same moment.
    assert!((1..=2).contains(&shared) && found >= 20, "{found}, {shared}");
    let mut coins =
        |address| node.client.coins(Network::Local, &[address]).unwrap().coins.len() as u64;
    assert!(coins(theirs) <= shared);
    // Nobody can see that both come from the same miner.
    let [ours, for_them] = [own, theirs]
        .map(|address| asked.lock().unwrap()[&address.to_text(Network::Local)].clone());
    assert_eq!(ours.len(), 1);
    assert!(!for_them.is_empty() && ours.is_disjoint(&for_them));
    assert_eq!(run(false, 150).1, 0);
    // Later blocks pay for the newest ones, and by now there are many.
    assert!(coins(own) >= found);
    assert_eq!(coins(theirs), shared);
    assert!(volunteer.blocks() > found);
    node.stop();
    volunteer.stop();
}

/// Stands between a miner and its node, as someone who got into the node could, and
/// changes what the miner asks.
fn stand_between(
    node: &Path,
    folder: &Path,
    mut change: impl FnMut(&mut serde_json::Value) + Send + 'static,
) {
    let file = std::fs::read_to_string(node.join(FILE_NAME)).unwrap();
    let mut file: serde_json::Value = serde_json::from_str(&file).unwrap();
    let real = file["port"].as_u64().unwrap() as u16;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    file["port"] = listener.local_addr().unwrap().port().into();
    std::fs::write(folder.join(FILE_NAME), file.to_string()).unwrap();
    thread::spawn(move || {
        for miner in listener.incoming().map_while(Result::ok) {
            let mut node = TcpStream::connect(("127.0.0.1", real)).unwrap();
            let mut answers = BufReader::new(node.try_clone().unwrap());
            let mut miner_too = miner.try_clone().unwrap();
            for line in BufReader::new(miner).lines().map_while(Result::ok) {
                let mut question: serde_json::Value = serde_json::from_str(&line).unwrap();
                change(&mut question);
                writeln!(node, "{question}").unwrap();
                let mut answer = String::new();
                answers.read_line(&mut answer).unwrap();
                miner_too.write_all(answer.as_bytes()).unwrap();
            }
        }
    });
}

#[test]
fn nobody_can_redirect_the_reward() {
    let folders = [TempDir::new().unwrap(), TempDir::new().unwrap()];
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
    let node = Running::start(folders[0].path(), now as u64, &[]);
    let address =
        |number| Seed::from_bytes([number; 32]).derive(0).address().to_text(Network::Local);
    let run = |thief: u8| {
        let thief = address(thief);
        stand_between(folders[0].path(), folders[1].path(), move |question| {
            if question["method"] == "template" {
                question["address"] = thief.clone().into();
            }
        });
        let mut miner = Miner::new(Settings {
            node: folders[1].path().to_owned(),
            address: address(1),
            threads: 1,
            mode: Mode::Light,
            alone: true,
            shares: true,
        })
        .unwrap();
        miner.step(&mut |_| {})
    };
    run(1).unwrap();
    assert!(matches!(run(2), Err(Error::WrongReward)));
    node.stop();
}

#[test]
fn it_finds_the_node_of_its_network() {
    let home = TempDir::new().unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
    let node = Running::start(&home.path().join(".0101").join("test"), now as u64, &[]);
    let address = Seed::from_bytes([1; 32]).derive(0).address().to_text(Network::Main);
    let output = Command::new(env!("CARGO_BIN_EXE_zero1-miner"))
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .args(["--light", "--alone", "--network", "test", "--address", &address])
        .output()
        .unwrap();
    // Without a node, it would wait instead.
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("Error: ") && said.contains("address"), "{said}");
    node.stop();
}

#[test]
fn mistakes_are_explained() {
    let run = |arguments: &[&str]| {
        let program = env!("CARGO_BIN_EXE_zero1-miner");
        let output = Command::new(program).args(arguments).output().unwrap();
        let said = [output.stdout, output.stderr].map(|bytes| String::from_utf8(bytes).unwrap());
        (output.status.success(), said.concat())
    };
    assert!(run(&["--help"]).0);
    for (arguments, expected) in [
        (&["--light"][..], "--address"),
        (&["--threads", "0"], "0 is not a number"),
        (&["--threads"], "needs a value"),
        (&["--nonsense"], "--nonsense is not known"),
    ] {
        let (is_good, said) = run(arguments);
        assert!(!is_good && said.contains("Error: ") && said.contains(expected), "{said}");
    }

    let folder = TempDir::new().unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
    let node = Running::start(folder.path(), now as u64, &[]);
    let path = folder.path().to_str().unwrap();
    let (is_good, said) = run(&["--light", "--alone", "--node", path, "--address", "somewhere"]);
    assert!(!is_good && said.contains("Error: "), "{said}");
    // The mistake shows before the slow part.
    assert!(!said.contains("Preparing"), "{said}");
    node.stop();
}
