//! The `zero1-node` program.

use std::{env, process::ExitCode};

fn main() -> ExitCode {
    zero1_node::command::main("zero1-node", env::args().skip(1))
}
