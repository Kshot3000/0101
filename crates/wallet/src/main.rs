//! The `zero1-wallet` program.

use std::{
    env,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use zero1_core::{address::Address, amount::Amount, network::Network};
use zero1_node::{control::Client, network_option, node_folder, wallet_file};
use zero1_wallet::{
    Cost, Error as WalletError, State, Target, View, Wallet, from_phrase, new_secret, to_phrase,
};
use zeroize::Zeroizing;

const HELP: &str = "\
A wallet for 0101 coins. There is no public network yet, only local ones for
testing, and their coins have no value.

Usage: zero1-wallet <command> [options]

Commands:
  create                   Make a new wallet and show its backup phrase.
  restore                  Make a wallet from a backup phrase.
  receive                  Show a new address to be paid at.
  balance                  Show how many coins there are.
  send <address> <amount>  Pay someone. The amount is in coins, such as 12.5,
                           or \"all\".
  history                  Show the payments made with this wallet.
  combine                  Join small coins into larger ones.
  phrase                   Show the backup phrase again.
  search                   Look for coins that the wallet does not know about.
                           Needed if \"restore\" could not reach a node, or if
                           the same wallet is used on two computers.

Options:
  --network <name>  \"local\", which is the default, or \"test\" for the public
                    test network, which has not started yet. A wallet belongs to
                    one network.
  --wallet <file>   Where the wallet is. Default: .0101/local-wallet.json or
                    .0101/test-wallet.json in your home folder.
  --node <folder>   The folder of the node to ask. Default: .0101/local or
                    .0101/test in your home folder.
  --fee <times>     Pay this many times the lowest fee, so that the payment is
                    more likely to go first when many are waiting. Default: 1.
  --yes             Pay without asking again.

Everything but \"create\", \"receive\", \"history\" and \"phrase\" needs a running
node on this computer.";

fn main() -> ExitCode {
    match run(env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            ExitCode::FAILURE
        }
    }
}

type Error = Box<dyn std::error::Error>;

struct Options {
    /// For new wallets.
    network: Network,
    wallet: PathBuf,
    node: PathBuf,
    fee: u64,
    yes: bool,
}

fn run(mut arguments: impl Iterator<Item = String>) -> Result<(), Error> {
    let mut words = Vec::new();
    let (mut wallet, mut node, mut fee, mut yes) = (None, None, 1, false);
    let mut network = Network::Local;
    while let Some(argument) = arguments.next() {
        let mut value = || arguments.next().ok_or(format!("{argument} needs a value"));
        match argument.as_str() {
            "--help" | "-h" | "help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--version" => {
                println!("zero1-wallet {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--network" => network = network_option(&value()?)?,
            "--wallet" => wallet = Some(PathBuf::from(value()?)),
            "--node" => node = Some(PathBuf::from(value()?)),
            "--fee" => {
                let times = value()?.parse().ok().filter(|times| (1..=1_000).contains(times));
                fee = times.ok_or("--fee needs a whole number from 1 to 1000")?;
            }
            "--yes" => yes = true,
            option if option.starts_with('-') => {
                return Err(format!("unknown option {option}. Try --help").into());
            }
            word => words.push(word.to_owned()),
        }
    }
    let options = Options {
        network,
        wallet: wallet.or_else(|| wallet_file(network)).ok_or("use --wallet")?,
        node: node.or_else(|| node_folder(network)).ok_or("use --node")?,
        fee,
        yes,
    };

    match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["create"] => create(&options),
        ["restore"] => restore(&options),
        ["receive"] => receive(&options),
        ["balance"] => balance(&options),
        ["send", address, amount] => send(&options, address, amount),
        ["history"] => history(&options),
        ["combine"] => combine(&options),
        ["phrase"] => phrase(&options),
        ["search"] => search(&options, &mut Wallet::open(&options.wallet)?),
        [] => {
            println!("{HELP}");
            Ok(())
        }
        _ => Err("unknown command. Try --help".into()),
    }
}

fn create(options: &Options) -> Result<(), Error> {
    refuse_existing(options)?;
    let secret = new_secret()?;
    let phrase = to_phrase(&secret);
    println!("This is the backup phrase of your new wallet:\n");
    print_phrase(&phrase);
    println!(
        "\nWrite the words down on paper, in this order. If this computer breaks or gets\n\
         lost, they are the only way to get your coins back. Whoever has them can take\n\
         your coins, so never photograph them, and never type them into a website.\n"
    );
    if io::stdin().is_terminal() {
        confirm_phrase(&phrase)?;
    }
    let password = new_password()?;
    println!("Making the wallet...");
    let mut wallet =
        Wallet::create(&options.wallet, options.network, &secret, &password, Cost::default())?;
    println!("The wallet is at {}", options.wallet.display());
    println!("Your first address: {}", wallet.new_address()?);
    Ok(())
}

fn restore(options: &Options) -> Result<(), Error> {
    refuse_existing(options)?;
    let secret = from_phrase(&ask_hidden("Backup phrase (24 words, hidden as you type): ")?)?;
    let password = new_password()?;
    println!("Making the wallet...");
    let mut wallet =
        Wallet::create(&options.wallet, options.network, &secret, &password, Cost::default())?;
    wallet.set_restored()?;
    println!("The wallet is at {}", options.wallet.display());
    search(options, &mut wallet).map_err(|error| {
        format!("{error}\nThe wallet is ready, but its coins have not been found yet. Use the command \"search\" once a node is running and has caught up").into()
    })
}

fn refuse_existing(options: &Options) -> Result<(), Error> {
    if options.wallet.try_exists()? {
        return Err(WalletError::Exists(options.wallet.clone()).into());
    }
    Ok(())
}

fn receive(options: &Options) -> Result<(), Error> {
    let mut wallet = Wallet::open(&options.wallet)?;
    let address = match wallet.new_address() {
        Err(WalletError::Locked) => {
            unlock(&mut wallet)?;
            wallet.new_address()?
        }
        result => result?,
    };
    println!("{address}");
    Ok(())
}

fn balance(options: &Options) -> Result<(), Error> {
    let mut wallet = Wallet::open(&options.wallet)?;
    let view = wallet.update(&mut Client::open(&options.node)?)?;
    warn(&view);
    println!("Balance:      {} coins", view.balance());
    let parts = [
        (
            view.fresh_balance(),
            "of these arrived within about a minute. Better wait with\n              large amounts, since very new payments can still be undone",
        ),
        (view.change, "more are change of payments on their way"),
        (view.unripe_balance(), "more were mined, and can be spent within 17 minutes"),
    ];
    for (amount, meaning) in parts {
        if amount != Amount::ZERO {
            println!("              {amount} {meaning}");
        }
    }
    Ok(())
}

fn warn(view: &View) {
    if view.is_behind {
        println!("The node has not caught up with the others yet, so this may be incomplete.");
    }
    if view.needs_search {
        println!(
            "This wallet is used somewhere else too, or was not fully restored. There may be\n\
             more coins. Use the command \"search\" to find them."
        );
    }
    for (id, why) in &view.refused {
        println!("The node refuses payment {id}: {why}");
    }
}

fn send(options: &Options, address: &str, amount: &str) -> Result<(), Error> {
    let mut wallet = Wallet::open(&options.wallet)?;
    let to = Address::from_text(address, wallet.network())?;
    let target = match amount {
        "all" => Target::PayAll(to),
        amount => Target::Pay(to, amount.parse()?),
    };
    pay(options, &mut wallet, target, to)
}

fn combine(options: &Options) -> Result<(), Error> {
    let mut wallet = Wallet::open(&options.wallet)?;
    if matches!(wallet.next_address(), Err(WalletError::Locked)) {
        unlock(&mut wallet)?;
    }
    // The node may tell of a newer address.
    let mut node = Client::open(&options.node)?;
    wallet.update(&mut node)?;
    let to = wallet.next_address()?;
    pay(options, &mut wallet, Target::Combine(to), to)
}

fn pay(options: &Options, wallet: &mut Wallet, target: Target, to: Address) -> Result<(), Error> {
    let mut node = Client::open(&options.node)?;
    let mut view = wallet.update(&mut node)?;
    warn(&view);
    let plan = match wallet.plan(&view, target, options.fee) {
        Err(WalletError::Locked) => {
            unlock(wallet)?;
            wallet.plan(&view, target, options.fee)?
        }
        result => result?,
    };
    println!("Amount: {} coins", plan.amount);
    println!("Fee:    {} coins", plan.fee);
    println!("To:     {}", to.to_text(wallet.network()));
    if !options.yes && !matches!(&*ask("Send this? Type yes: ")?.to_lowercase(), "yes" | "y") {
        return Err("nothing was sent".into());
    }
    if wallet.is_locked() {
        unlock(wallet)?;
    }
    let id = wallet.pay(&mut node, plan, to)?;
    println!("Sent as {id}");

    // The next block or the one after usually has it.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
        thread::sleep(Duration::from_millis(500));
        view = wallet.update(&mut node)?;
        let state = wallet.sent().iter().find(|sent| sent.id == id).map(|sent| sent.state);
        if !view.is_behind && matches!(state, Some(State::Done(_))) {
            println!("It is in the chain now.");
            return Ok(());
        }
    }
    println!("It is still waiting to be mined. Use \"history\" to see what became of it.");
    Ok(())
}

fn history(options: &Options) -> Result<(), Error> {
    let mut wallet = Wallet::open(&options.wallet)?;
    // Without a node, this shows what was known last time.
    match Client::open(&options.node) {
        Ok(mut node) => warn(&wallet.update(&mut node)?),
        Err(error) => println!("This may be out of date: {error}."),
    }
    if wallet.sent().is_empty() {
        println!("No payments yet.");
    }
    for sent in wallet.sent() {
        let state = match sent.state {
            State::Waiting => "waiting",
            State::Done(_) => "done",
            State::Failed(_) if wallet.is_settled(sent) => "failed, its coins are gone",
            State::Failed(_) => {
                "its coins are gone, but may come back. Wait a few minutes before you pay again"
            }
        };
        let [amount, fee] =
            [sent.amount, sent.fee].map(|units| Amount::from_units(units).unwrap_or_default());
        println!("{}  {state}\n  {amount} coins to {}", age(sent.time_ms), sent.to);
        println!("  fee {fee}, id {}", sent.id);
    }
    Ok(())
}

fn age(time_ms: u64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let seconds = now.saturating_sub(time_ms / 1_000);
    let (count, unit) = match seconds {
        0..60 => return "less than a minute ago".into(),
        60..3_600 => (seconds / 60, "minute"),
        3_600..86_400 => (seconds / 3_600, "hour"),
        _ => (seconds / 86_400, "day"),
    };
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

fn phrase(options: &Options) -> Result<(), Error> {
    let wallet = Wallet::open(&options.wallet)?;
    let password =
        if wallet.has_password() { ask_hidden("Password: ")? } else { Zeroizing::default() };
    print_phrase(&wallet.phrase(&password)?);
    Ok(())
}

fn search(options: &Options, wallet: &mut Wallet) -> Result<(), Error> {
    let mut node = Client::open(&options.node)?;
    if wallet.is_locked() {
        unlock(wallet)?;
    }
    println!("Looking for coins. This can take a minute...");
    let view = wallet.search(&mut node, |count| println!("  {count} addresses checked"))?;
    println!("Found {} coins that can be spent now.", view.balance());
    if view.unripe_balance() != Amount::ZERO {
        println!("{} more were mined less than 17 minutes ago.", view.unripe_balance());
    }
    Ok(())
}

fn unlock(wallet: &mut Wallet) -> Result<(), Error> {
    Ok(wallet.unlock(&ask_hidden("Password: ")?)?)
}

fn new_password() -> Result<Zeroizing<String>, Error> {
    println!(
        "Choose a password for this computer. Without one, whoever can read your files can\ntake your coins. It does not replace the backup phrase."
    );
    let password = ask_hidden("Password: ")?;
    if io::stdin().is_terminal() && *password != *ask_hidden("Again: ")? {
        return Err("the two are not the same".into());
    }
    if password.is_empty() {
        println!("The wallet has no password.");
    }
    Ok(password)
}

fn print_phrase(phrase: &str) {
    let words: Vec<_> = phrase.split(' ').collect();
    for (row, words) in words.chunks(4).enumerate() {
        for (column, word) in words.iter().enumerate() {
            print!("{:>4}. {word:<10}", row * 4 + column + 1);
        }
        println!();
    }
}

/// Asks for a few of the words, so that nobody skips writing them down.
fn confirm_phrase(phrase: &str) -> Result<(), Error> {
    let words: Vec<_> = phrase.split(' ').collect();
    for number in [3, 11, 20] {
        while !ask(&format!("Word {number}: "))?.eq_ignore_ascii_case(words[number - 1]) {
            println!("That is not word {number}. Please check what you wrote down.");
        }
    }
    println!();
    Ok(())
}

fn ask(question: &str) -> Result<String, Error> {
    print!("{question}");
    io::stdout().flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        return Err("there was no answer".into());
    }
    Ok(line.trim().to_owned())
}

/// Reads without showing what is typed. Other programs can give one line each.
fn ask_hidden(question: &str) -> Result<Zeroizing<String>, Error> {
    if io::stdin().is_terminal() {
        return Ok(Zeroizing::new(rpassword::prompt_password(question)?));
    }
    let mut line = Zeroizing::new(String::new());
    if io::stdin().read_line(&mut line)? == 0 {
        return Err("there was no answer".into());
    }
    Ok(Zeroizing::new(line.trim_end_matches(['\r', '\n']).to_owned()))
}
