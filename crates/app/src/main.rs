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
    backend::{Backend, Options},
    look,
};
use zero1_miner::{Mode, cores};

const HELP: &str = "\
Opens a window that runs a 0101 node, keeps a wallet and mines. There is no
public network yet, only a private one on this computer to try things out.

Usage: zero1 [options]

Options:
  --folder <path>  Where to keep all files. Default: .0101 in your home folder.
  --light          Mine with 0.3 GB of memory instead of 2.1 GB, which is more
                   than ten times slower.";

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
    let (mut folder, mut mode) = (None, None);
    while let Some(argument) = arguments.next() {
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
                folder = Some(PathBuf::from(arguments.next().ok_or("--folder needs a value")?));
            }
            "--light" => mode = Some(Mode::Light),
            other => return Err(format!("{other} is not known. Try --help").into()),
        }
    }
    let folder = match folder {
        Some(folder) => folder,
        None => env::home_dir().ok_or("use --folder to say where to keep files")?.join(".0101"),
    };
    let options = Options { folder, mode, threads: cores() };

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
