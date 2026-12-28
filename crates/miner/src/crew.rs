//! The threads that search for blocks.

use std::{
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc::Sender,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use zero1_core::block::Block;
use zero1_randomx::{Error, Vm};

use crate::memory::{Memory, step_back};

enum Work {
    Pause,
    /// Pauses at this time, if there is one.
    Mine(Arc<Block>, Option<Instant>),
    Stop,
}

struct Shared {
    work: Mutex<Work>,
    changed: Condvar,
    /// Goes up whenever `work` changes, so that threads can tell without a lock.
    number: AtomicU64,
    hashes: AtomicU64,
    found: Sender<Block>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Work> {
        self.work.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, work: Work) {
        let mut current = self.lock();
        *current = work;
        self.number.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_all();
    }

    /// Waits for a block to mine. `None` means to stop.
    fn next(&self) -> Option<(u64, Arc<Block>, Option<Instant>)> {
        let mut work = self.lock();
        loop {
            match &*work {
                Work::Pause => {}
                Work::Mine(block, end) => {
                    return Some((self.number.load(Ordering::Relaxed), block.clone(), *end));
                }
                Work::Stop => return None,
            }
            work = self.changed.wait(work).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Pauses, unless there is something new to do already.
    fn finish(&self, number: u64) {
        let mut work = self.lock();
        if self.number.load(Ordering::Relaxed) == number {
            *work = Work::Pause;
            self.number.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn mine(&self, mut vm: Vm, mut nonce: u64) {
        while let Some((number, block, end)) = self.next() {
            let mut header = block.header.clone();
            while self.number.load(Ordering::Relaxed) == number {
                if end.is_some_and(|end| Instant::now() >= end) {
                    self.finish(number);
                    break;
                }
                header.nonce = nonce;
                nonce = nonce.wrapping_add(1);
                header.mining_hash = vm.hash(&header.mining_input());
                self.hashes.fetch_add(1, Ordering::Relaxed);
                if header.check_quickly(header.target).is_ok() {
                    // The next block should build on this one, so the others
                    // stop too. A block that comes late still earns its reward.
                    self.finish(number);
                    let (coinbase, payments) = (block.coinbase.clone(), block.payments.clone());
                    // Nobody listens any more when the miner is stopping.
                    let _ = self.found.send(Block { header, coinbase, payments });
                    break;
                }
            }
        }
    }
}

/// Threads that all search for the same block. Dropping it stops them and
/// frees the memory, unless it is used elsewhere.
pub struct Crew {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Crew {
    /// The threads wait until there is something to [`Crew::mine`]. What they
    /// find goes to `found`.
    pub fn new(memory: &Memory, threads: usize, found: Sender<Block>) -> Result<Self, Error> {
        let vms: Vec<Vm> = (0..threads.max(1)).map(|_| memory.vm()).collect::<Result<_, _>>()?;
        let shared = Arc::new(Shared {
            work: Mutex::new(Work::Pause),
            changed: Condvar::new(),
            number: AtomicU64::new(0),
            hashes: AtomicU64::new(0),
            found,
        });
        // Far enough apart that no two threads ever try the same nonce.
        let step = u64::MAX / vms.len() as u64;
        let threads = (0..)
            .zip(vms)
            .map(|(index, vm)| {
                let shared = shared.clone();
                thread::spawn(move || {
                    step_back();
                    shared.mine(vm, index * step);
                })
            })
            .collect();
        Ok(Self { shared, threads })
    }

    /// Searches for this block instead of the last one, until it is found.
    pub fn mine(&self, block: Block) {
        self.shared.set(Work::Mine(Arc::new(block), None));
    }

    /// The same, but gives up after this time.
    pub fn mine_briefly(&self, block: Block, time: Duration) {
        self.shared.set(Work::Mine(Arc::new(block), Some(Instant::now() + time)));
    }

    pub fn pause(&self) {
        self.shared.set(Work::Pause);
    }

    /// How many hashes the threads have computed so far.
    pub fn hashes(&self) -> u64 {
        self.shared.hashes.load(Ordering::Relaxed)
    }
}

impl Drop for Crew {
    fn drop(&mut self) {
        self.shared.set(Work::Stop);
        for thread in self.threads.drain(..) {
            // If a thread has panicked, there is nothing left to stop.
            let _ = thread.join();
        }
    }
}
