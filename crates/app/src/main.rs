//! The `zero1` program.

// Otherwise Windows would open a terminal next to the window.
#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::{env, path::PathBuf, process::ExitCode};

use eframe::{
    NativeOptions,
    egui::{ViewportBuilder, vec2},
};
use zero1_app::{
    App,
    backend::{Backend, Options, SharedNetwork},
    look,
};
use zero1_consensus::genesis::Genesis;
use zero1_core::network::Network;
use zero1_miner::{Mode, cores};
use zero1_node::{default_listen, entrances, first_nodes, network_option, yes_or_no};

const HELP: &str = "\
Opens a window that runs a 0101 node, keeps a wallet and mines. It joins the
public test network once that has started. Until then, there is only a private
network on this computer to try things out.

Usage: zero1 [options]

Options:
  --folder <path>  Where to keep all files. Default: .0101 in your home folder.
  --light          Mine with 0.3 GB of memory instead of 2.1 GB, which is more
                   than ten times slower.
  --network <name> \"local\" for the private network, or \"test\" for the public
                   test network.
  --public <yes|no>
                   On the test network, let strangers call this node, so that new
                   ones find others. It opens a port of the router at your home
                   and lists the node in the public address book of BitTorrent
                   programs. Anyone can then see your internet address and that
                   you run 0101. Default: \"no\". The node then only calls others,
                   and takes no calls.
  --router <yes|no>
                   Whether to ask that router. Default: \"yes\" for a public node.

To rehearse the test network with \"--network test\" and a --folder of its own:
  --start <time>   When it started, as the first node prints it.
  --listen <address>
                   Where others can connect, such as 0.0.0.0:10102. Default:
                   nowhere.
  --connect <node> Stay connected to this node, such as 192.168.1.5:10102.";

const NOT_STARTED: &str = "the public test network has not started yet. \
    Watch https://github.com/Kshot3000/0101 for the date, and get the newest version then";

type Error = Box<dyn std::error::Error>;

fn main() -> ExitCode {
    match run(env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            if error.is::<eframe::Error>() {
                show_problem(&format!("The window cannot open. {error}"));
            }
            ExitCode::FAILURE
        }
    }
}

fn run(mut arguments: impl Iterator<Item = String>) -> Result<(), Error> {
    let (mut folder, mut mode, mut network, mut start) = (None, None, None, None);
    let (mut listen, mut connect) = (None, Vec::new());
    let (mut is_public, mut router) = (false, None);
    while let Some(argument) = arguments.next() {
        let mut value = || arguments.next().ok_or(format!("{argument} needs a value"));
        match argument.as_str() {
            "--help" | "-h" | "help" => {
                println!("{HELP}");
                return Ok(());
            }
            "--version" => {
                println!("zero1 {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--folder" => {
                folder = Some(PathBuf::from(value()?));
            }
            "--light" => mode = Some(Mode::Light),
            "--network" => network = Some(network_option(&value()?)?),
            "--start" => start = Some(value()?.parse::<u64>()?),
            "--listen" => listen = Some(value()?.parse()?),
            "--public" => is_public = yes_or_no(&argument, &value()?)?,
            "--router" => router = Some(yes_or_no(&argument, &value()?)?),
            "--connect" => connect.push(value()?.parse()?),
            other => return Err(format!("{other} is not known. Try --help").into()),
        }
    }
    let shared = match (network, start) {
        (Some(Network::Test), Some(_)) if folder.is_none() => {
            return Err("a rehearsal of the test network needs a --folder of its own".into());
        }
        (Some(Network::Test), Some(start)) => {
            Some((Genesis::new(Network::Test, start, "rehearsal")?, false))
        }
        (_, Some(_)) => return Err("--start is only for \"--network test\"".into()),
        (Some(Network::Local), None) => None,
        (Some(_), None) => Some((Genesis::test_network().ok_or(NOT_STARTED)?, true)),
        (None, None) => Genesis::test_network().map(|genesis| (genesis, true)),
    };
    let shared = shared.map(|(genesis, is_real)| SharedNetwork {
        listen: listen.or(default_listen(Network::Test, is_public)),
        // A rehearsal has to stay among those who know of it.
        ask_router: router.unwrap_or(is_public && is_real),
        first_nodes: if is_real { first_nodes(genesis.network()) } else { Vec::new() },
        directory: if is_real { entrances() } else { Vec::new() },
        is_public,
        genesis,
        connect,
    });
    let folder = match folder {
        Some(folder) => folder,
        None => env::home_dir().ok_or("use --folder to say where to keep files")?.join(".0101"),
    };
    let options = Options { folder, mode, threads: cores(), shared };

    let viewport = ViewportBuilder::default()
        .with_title("0101")
        .with_icon(look::icon())
        .with_inner_size(vec2(520.0, 720.0))
        .with_min_inner_size(vec2(400.0, 600.0));
    let native = NativeOptions { viewport, ..NativeOptions::default() };
    eframe::run_native(
        "0101",
        native,
        Box::new(|context| {
            look::set_up(&context.egui_ctx);
            let ctx = context.egui_ctx.clone();
            let backend = Backend::start(options, move || ctx.request_repaint());
            Ok(Box::new(App::new(backend)))
        }),
    )?;
    Ok(())
}

/// Without a terminal, nobody would see what is printed.
#[cfg(any(windows, target_os = "macos"))]
fn show_problem(text: &str) {
    let dialog = rfd::MessageDialog::new().set_level(rfd::MessageLevel::Error);
    dialog.set_title("0101").set_description(text).show();
}

#[cfg(not(any(windows, target_os = "macos")))]
fn show_problem(_text: &str) {}
