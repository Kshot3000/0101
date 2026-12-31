//! Runs the wallet program with a real node.

use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tempfile::TempDir;
use zero1_consensus::{genesis::Genesis, headers::KeyedPow};
use zero1_core::{hash::Hash256, network::Network, validation::COINBASE_MATURITY};
use zero1_node::{Config, Node, Pow, control::Client};

/// A mining hash that costs nothing.
struct FreePow;

impl KeyedPow for FreePow {
    fn pow_hash(&self, _key: &Hash256, _header: &[u8]) -> Hash256 {
        Hash256::default()
    }
}

impl Pow for FreePow {}

/// Runs the program with these answers to its questions. Returns whether it
/// succeeded and everything that it said.
fn run(folder: &Path, wallet: &str, words: &[&str], answers: &[&str]) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_zero1-wallet"))
        .args(words)
        .args(["--network", "local"])
        .arg("--wallet")
        .arg(folder.join(wallet))
        .arg("--node")
        .arg(folder.join("node"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let answers: String = answers.iter().map(|answer| format!("{answer}\n")).collect();
    // Some commands ask nothing and do not wait for this.
    let _ = child.stdin.take().unwrap().write_all(answers.as_bytes());
    let output = child.wait_with_output().unwrap();
    let said = [output.stdout, output.stderr].map(|bytes| String::from_utf8(bytes).unwrap());
    (output.status.success(), said.concat())
}

fn mine(client: &mut Client, address: &str, number: u64) {
    let mut block = client.template(address, &number.to_le_bytes()).unwrap().block;
    while block.header.check_quickly(block.header.target).is_err() {
        block.header.nonce += 1;
    }
    client.submit_block(&block).unwrap();
}

/// The word after a certain text.
fn word_after<'a>(text: &'a str, before: &str) -> &'a str {
    let (_, rest) = text.split_once(before).unwrap_or_else(|| panic!("no {before:?} in {text}"));
    rest.split_whitespace().next().unwrap()
}

/// Without any options about files, each network has a wallet of its own.
#[test]
fn every_network_has_its_own_wallet() {
    let home = TempDir::new().unwrap();
    let run = |words: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zero1-wallet"));
        command.env("HOME", home.path()).env("USERPROFILE", home.path());
        let mut child =
            command.args(words).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(b"\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{words:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let local = run(&["create", "--network", "local"]);
    assert!(word_after(&local, "first address: ").starts_with("lzo1"));
    let test = run(&["create"]);
    assert!(word_after(&test, "first address: ").starts_with("tzo1"));
    assert!(run(&["receive"]).starts_with("tzo1"));
    assert!(run(&["receive", "--network", "local"]).starts_with("lzo1"));
    let folder = home.path().join(".0101");
    for name in ["local-wallet.json", "test-wallet.json"] {
        assert!(folder.join(name).exists(), "{name}");
    }
}

#[test]
fn people_can_pay_each_other() {
    let folder = TempDir::new().unwrap();
    let folder = folder.path();
    let good = |wallet: &str, words: &[&str], answers: &[&str]| {
        let (is_good, said) = run(folder, wallet, words, answers);
        assert!(is_good, "{words:?}: {said}");
        said
    };
    let bad = |wallet: &str, words: &[&str], answers: &[&str]| {
        let (is_good, said) = run(folder, wallet, words, answers);
        assert!(!is_good && said.contains("Error: "), "{words:?}: {said}");
        said
    };

    // Without a node, wallets can already be made and paid.
    let said = good("alice", &["create"], &["horse"]);
    let home = word_after(&said, "first address: ").to_owned();
    // The phrase comes in numbered columns.
    let words: Vec<_> = said
        .lines()
        .filter(|line| line.trim_start().starts_with(|c: char| c.is_ascii_digit()))
        .flat_map(|line| line.split_whitespace().filter(|word| !word.ends_with('.')))
        .collect();
    let phrase = words.join(" ");
    assert_eq!(words.len(), 24);
    assert!(good("alice", &["phrase"], &["horse"]).contains(words[23]));
    assert!(bad("alice", &["phrase"], &["cow"]).contains("password"));
    assert!(bad("alice", &["create"], &["horse"]).contains("already"));
    assert!(bad("nobody", &["balance"], &[]).contains("create"));
    good("bob", &["create"], &[""]);
    let shop = good("bob", &["receive"], &[]);
    let shop = shop.trim();
    assert!(shop.starts_with("lzo1") && shop != home);
    assert!(bad("alice", &["balance"], &[]).contains("no node"));

    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
    let config = Config {
        folder: folder.join("node"),
        // Long enough ago that mining is as easy as it gets.
        genesis: Genesis::new(Network::Local, now - 6 * 60 * 60 * 1_000, "").unwrap(),
        listen: None,
        ask_router: false,
        control_port: 0,
        connect: vec![],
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
    let mut client = Client::open(&folder.join("node")).unwrap();
    for number in 0..COINBASE_MATURITY + 3 {
        mine(&mut client, if number < 2 { &home } else { shop }, number);
    }

    let said = good("alice", &["balance"], &[]);
    assert_eq!(word_after(&said, "Balance:"), "168.00000000");
    assert!(good("bob", &["balance"], &[]).contains("were mined"));

    // Mistakes cost nothing.
    assert!(bad("alice", &["send", shop, "1,5"], &[]).contains("amount"));
    assert!(bad("alice", &["send", &shop[..60], "1"], &[]).contains("address"));
    assert!(bad("alice", &["send", shop, "500"], &["horse"]).contains("only 168"));
    assert!(bad("alice", &["send", shop, "1"], &["no"]).contains("nothing was sent"));
    assert!(bad("alice", &["send", shop, "1"], &["yes", "cow"]).contains("password"));
    assert!(good("alice", &["history"], &[]).contains("No payments"));

    // Someone mines while the program waits for the payment to be in the chain.
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            for number in 10_000.. {
                if done.load(Ordering::Relaxed) {
                    break;
                }
                if client.status().unwrap().waiting_payments > 0 || number % 10 == 0 {
                    mine(&mut client, shop, number);
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        let said = good("alice", &["send", shop, "12.5"], &["yes", "horse"]);
        assert!(said.contains("in the chain now"), "{said}");
        done.store(true, Ordering::Relaxed);
    });
    let history = good("alice", &["history"], &[]);
    assert!(history.contains("done") && history.contains("12.50000000"), "{history}");
    let after = word_after(&good("alice", &["balance"], &[]), "Balance:").to_owned();
    assert!(after.starts_with("155.49"), "{after}");

    // The same coins, from nothing but the words.
    let said = good("again", &["restore"], &[&phrase.to_uppercase(), ""]);
    assert!(said.contains(&format!("Found {after}")), "{said}");
    assert!(bad("typo", &["restore"], &["no such words"]).contains("24 words"));

    client.stop().unwrap();
    node.join().unwrap().unwrap();
}
