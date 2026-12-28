//! Threads that search for blocks, with the real mining hash.

use std::{
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use zero1_consensus::genesis::Genesis;
use zero1_core::{block::Block, hash::Hash256, network::Network, pow::CompactTarget};
use zero1_miner::{Crew, Memory, Mode};
use zero1_randomx::Verifier;

const KEY: Hash256 = Hash256([1; 32]);

fn block(timestamp_ms: u64, target: u32) -> Block {
    let mut block = Genesis::new(Network::Local, 0, "").unwrap().block().clone();
    // Without a parent, no nonce would be good enough.
    block.header.parents = vec![KEY];
    block.header.timestamp_ms = timestamp_ms;
    block.header.target = CompactTarget(target);
    block
}

/// Waits until the threads rest. On a busy computer, the hashes that had begun
/// can take a while.
fn wait_for_rest(crew: &Crew) {
    let start = Instant::now();
    let mut hashes = crew.hashes();
    loop {
        thread::sleep(Duration::from_millis(500));
        if crew.hashes() == hashes {
            return;
        }
        hashes = crew.hashes();
        assert!(start.elapsed() < Duration::from_secs(60), "the threads go on");
    }
}

#[test]
fn a_crew_does_as_it_is_told() {
    const EASY: u32 = 0x203f_ffff;
    const IMPOSSIBLE: u32 = 0x0101_0000;
    let long = Duration::from_secs(60);
    let (sender, found) = mpsc::channel();
    let memory = Memory::new(&KEY, Mode::Light, 1).unwrap();
    let crew = Crew::new(&memory, 3, sender).unwrap();
    let verifier = Verifier::new(&KEY).unwrap();
    assert_eq!(crew.hashes(), 0);

    // It stops at the first block, though another thread may be as fast.
    for time in 1..=5 {
        let given = block(time, EASY);
        crew.mine(given.clone());
        // One for an earlier block may still come in late.
        let mut blocks: Vec<Block> = Vec::new();
        while blocks.is_empty() {
            blocks.push(found.recv_timeout(long).unwrap());
            blocks.retain(|block| block.header.timestamp_ms == time);
        }
        wait_for_rest(&crew);
        blocks.extend(found.try_iter().filter(|block| block.header.timestamp_ms == time));
        assert!(blocks.len() <= 3);
        for block in blocks {
            block.header.check(given.header.target, &verifier).unwrap();
            assert_eq!(block.header.mining_input().len(), given.header.mining_input().len());
            assert_eq!((block.coinbase, block.payments), (given.coinbase.clone(), vec![]));
        }
    }

    // It drops an old block for a new one, and pauses.
    let before = crew.hashes();
    crew.mine(block(6, IMPOSSIBLE));
    while crew.hashes() < before + 10 {
        thread::sleep(Duration::from_millis(10));
    }
    crew.mine(block(7, EASY));
    while found.recv_timeout(long).unwrap().header.timestamp_ms != 7 {}
    crew.mine(block(8, IMPOSSIBLE));
    crew.pause();
    wait_for_rest(&crew);

    // It gives up when the time is over.
    let before = crew.hashes();
    crew.mine_briefly(block(10, IMPOSSIBLE), Duration::from_millis(300));
    wait_for_rest(&crew);
    assert!(crew.hashes() > before);

    // It stops even in the middle of the search.
    crew.mine(block(9, IMPOSSIBLE));
    drop(crew);
    found.try_iter().for_each(drop);
    assert_eq!(found.recv_timeout(Duration::ZERO), Err(RecvTimeoutError::Disconnected));
}
