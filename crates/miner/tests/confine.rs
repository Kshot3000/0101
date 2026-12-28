//! Checks that a miner that has given up everything it doesn't need can still generate
//! machine code. Without that it would mine too, but many times slower.
//!
//! This has no test harness, because that has threads of its own.

use std::{env, path::Path, process::Command, sync::Arc};

use zero1_core::hash::Hash256;
use zero1_node::{Confined, confine};
use zero1_randomx::{Cache, Engine, Vm};

fn is_fast() -> bool {
    let cache = Cache::new(&Hash256::default(), Engine::Native).map(Arc::new);
    cache.and_then(Vm::light).map(|mut vm| vm.hash(b"block")).is_ok()
}

fn main() {
    let arguments: Vec<String> = env::args().collect();
    if arguments.get(1).map(String::as_str) == Some("inside") {
        let confined = confine(Path::new(&arguments[3]), "--node").unwrap();
        println!("{confined:?}");
        if cfg!(any(windows, target_os = "macos")) {
            assert_eq!(confined, Confined::Fully);
        }
        assert!(is_fast());
        return;
    }
    if !is_fast() {
        println!("this system never lets programs generate machine code");
        return;
    }
    let folder = tempfile::TempDir::new_in(env::home_dir().unwrap()).unwrap();
    let mut inside = Command::new(env::current_exe().unwrap());
    inside.args(["inside", "--node"]).arg(folder.path());
    let status = inside.status().unwrap();
    assert!(status.success(), "{status}");
}
