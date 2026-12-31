//! The `zero1` program.

// Otherwise Windows would open a terminal next to the window.
#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::{env, path::PathBuf, process::ExitCode};

use eframe::{
    NativeOptions,
    egui::{Context, ViewportBuilder, vec2},
};
use zero1_app::{
    Front,
    backend::{Backend, MINER, NodeProgram, Options},
    look,
};
use zero1_core::network::Network;
use zero1_miner::{Mode, cores};
use zero1_node::{Membership, command, network_option};

const HELP: &str = "\
Opens a window that runs a 0101 node, keeps a wallet and mines. The first time,
it asks which network to join, or starts a new one.

Usage: zero1 [options]

Options:
  --folder <path>  Where to keep all files. Default: .0101 in your home folder.
  --light          Mine with 0.3 GB of memory instead of 2.1 GB, which is more
                   than ten times slower.
  --router <yes|no>
                   Whether to ask the router at home to let other nodes in.
                   Default: \"yes\".
  --listen <address>
                   Where others can call the node. Default: 0.0.0.0:10102. With
                   \"none\", nobody can.
  --connect <node> Stay connected to this node, such as 192.168.1.5:10102.
  --network local  Use the private network of this computer without asking.

To rehearse with \"--network test\" and a --folder of its own:
  --start <time>   When the rehearsal started, as its first node prints it.";

/// With these as its first argument, the program is a node or a miner without a window.
const NODE: &str = "node";

type Error = Box<dyn std::error::Error>;

fn main() -> ExitCode {
    if env::args().nth(1).as_deref() == Some(NODE) {
        return command::main("zero1 node", env::args().skip(2));
    }
    if env::args().nth(1).as_deref() == Some(MINER) {
        return zero1_miner::command::main("zero1 miner", env::args().skip(2));
    }
    match run(env::args().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            show_problem(&format!("The window cannot open: {error}"));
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
            "--router" | "--listen" | "--connect" => {
                let value = value()?;
                arguments_of_node.extend([argument, value]);
            }
            other => return Err(format!("{other} is not known. Try --help").into()),
        }
    }
    if start.is_some() && network != Some(Network::Test) {
        return Err("--start is only for \"--network test\"".into());
    }
    if start.is_some() && folder.is_none() {
        return Err("a rehearsal of the test network needs a --folder of its own".into());
    }
    if network == Some(Network::Local)
        && let Some(option) = arguments_of_node.first()
    {
        return Err(format!("{option} is not for the private network").into());
    }
    let folder = match folder {
        Some(folder) => folder,
        None => env::home_dir().ok_or("use --folder to say where to keep files")?.join(".0101"),
    };
    let node_folder = folder.join(Network::Test.name());
    // Nobody has to choose twice, or if there is one network for everyone.
    let network = match network {
        Some(Network::Local) => network,
        _ if start.is_some() || Membership::read(&node_folder)?.is_some() => Some(Network::Test),
        _ => None,
    };
    let path = env::current_exe()?;
    let open = move |network: Network, ctx: &Context| {
        let is_shared = network != Network::Local;
        let mut arguments = [NODE, "--network", network.name()].map(String::from).to_vec();
        if is_shared {
            arguments.extend(arguments_of_node.iter().cloned());
            arguments.extend(start.iter().flat_map(|start| ["--start".into(), start.clone()]));
        } else {
            // Not even other programs on this computer need to connect.
            arguments.extend(["--listen", "none"].map(String::from));
        }
        let node = NodeProgram { path: path.clone(), arguments };
        let folder = folder.clone();
        let options = Options { folder, mode, threads: cores(), network, is_shared, node };
        let ctx = ctx.clone();
        Backend::start(options, move || ctx.request_repaint())
    };

    let viewport = ViewportBuilder::default()
        .with_title("0101")
        .with_icon(look::icon())
        .with_inner_size(vec2(520.0, 720.0))
        .with_min_inner_size(vec2(400.0, 600.0));
    let native = NativeOptions { viewport, ..NativeOptions::default() };
    eframe::run_native(
        "0101",
        native,
        Box::new(move |context| {
            look::set_up(&context.egui_ctx);
            Ok(Box::new(Front::new(&node_folder, network, &context.egui_ctx, open)))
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
