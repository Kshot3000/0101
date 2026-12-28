//! The `zero1-miner` program.

use std::{env, process::ExitCode};

fn main() -> ExitCode {
    zero1_miner::command::main("zero1-miner", env::args().skip(1))
}
