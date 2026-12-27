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
    backend::{Backend, NodeProgram, Options},
    look,
};
use zero1_consensus::genesis::Genesis;
use zero1_core::network::Network;
use zero1_miner::{Mode, cores};
use zero1_node::{command, network_option};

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

/// With this as its first argument, the program is a node without a window.
const NODE: &str = "node";

type Error = Box<dyn std::error::Error>;

fn main() -> ExitCode {
    if env::args().nth(1).as_deref() == Some(NODE) {
        return command::main("zero1 node", env::args().skip(2));
    }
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
    // What only the node has to know.
    let mut arguments_of_node = Vec::new();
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
            "--start" => start = Some(value()?),
            "--public" | "--router" | "--listen" | "--connect" => {
                let value = value()?;
                arguments_of_node.extend([argument, value]);
            }
            other => return Err(format!("{other} is not known. Try --help").into()),
        }
    }
    if start.is_some() && network != Some(Network::Test) {
        return Err("--start is only for \"--network test\"".into());
    }
    let is_started = Genesis::test_network().is_some();
    let network = network.unwrap_or(if is_started { Network::Test } else { Network::Local });
    match (network, &start) {
        (Network::Local, _) => {
            if let Some(option) = arguments_of_node.first() {
                return Err(format!("{option} is only for \"--network test\"").into());
            }
            // Not even other programs on this computer need to connect.
            arguments_of_node.extend(["--listen".into(), "none".into()]);
        }
        (_, None) if !is_started => return Err(NOT_STARTED.into()),
        (_, None) => {}
        (_, Some(_)) if folder.is_none() => {
            return Err("a rehearsal of the test network needs a --folder of its own".into());
        }
        (_, Some(start)) => arguments_of_node.extend(["--start".into(), start.clone()]),
    }
    arguments_of_node.splice(0..0, [NODE, "--network", network.name()].map(String::from));
    let is_shared = network != Network::Local;
    let node = NodeProgram { path: env::current_exe()?, arguments: arguments_of_node };
    let folder = match folder {
        Some(folder) => folder,
        None => env::home_dir().ok_or("use --folder to say where to keep files")?.join(".0101"),
    };
    let options = Options { folder, mode, threads: cores(), network, is_shared, node };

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
