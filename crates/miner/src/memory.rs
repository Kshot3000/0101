//! The memory that mining needs for one key.

use std::{sync::Arc, thread};

use sysinfo::{MemoryRefreshKind, System};
use thread_priority::{ThreadPriority, set_current_thread_priority};
use zero1_core::hash::Hash256;
use zero1_randomx::{CACHE_BYTES, Cache, DATASET_BYTES, Dataset, Engine, Error, Vm};

/// Left free for everything else on the computer when choosing a mode.
const RESERVE: u64 = 300 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Needs about 2.1 GB, and 0.3 GB more while it is being prepared.
    Fast,
    /// Needs about 0.3 GB, but is more than ten times slower.
    Light,
}

impl Mode {
    /// Whether there is room for this mode now. Without this check, a computer
    /// that is short of memory would become unusable instead of refusing.
    pub fn fits(self) -> bool {
        let needed = match self {
            Self::Fast => DATASET_BYTES + CACHE_BYTES,
            Self::Light => CACHE_BYTES,
        };
        spare_memory().is_none_or(|spare| spare >= needed as u64 + RESERVE)
    }
}

/// How many bytes programs can still use, if the system tells.
pub fn spare_memory() -> Option<u64> {
    let mut system = System::new();
    system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
    Some(system.available_memory()).filter(|bytes| *bytes > 0)
}

/// What the threads of a [`crate::Crew`] share.
#[derive(Clone)]
pub enum Memory {
    Fast(Arc<Dataset>),
    Light(Arc<Cache>),
}

impl Memory {
    /// Takes about ten seconds with four threads in fast mode, and less than a
    /// second in light mode. Other programs go first.
    pub fn new(key: &Hash256, mode: Mode, threads: usize) -> Result<Self, Error> {
        let cache = Arc::new(Cache::new(key, Engine::Native)?);
        // Some systems do not allow programs to generate machine code.
        let cache = match Vm::light(cache.clone()) {
            Ok(_) => cache,
            Err(_) => {
                drop(cache);
                Arc::new(Cache::new(key, Engine::Portable)?)
            }
        };
        Ok(match mode {
            Mode::Fast => Self::Fast(Arc::new(Dataset::new(&cache, threads, step_back)?)),
            Mode::Light => Self::Light(cache),
        })
    }

    /// Prepares the memory in the background, without slowing down other
    /// programs.
    pub fn prepare(key: Hash256, mode: Mode, threads: usize) -> Preparation {
        let thread = thread::spawn(move || {
            step_back();
            Self::new(&key, mode, threads)
        });
        Preparation { key, thread }
    }

    pub(crate) fn vm(&self) -> Result<Vm, Error> {
        match self {
            Self::Fast(dataset) => Vm::fast(dataset.clone()),
            Self::Light(cache) => Vm::light(cache.clone()),
        }
    }
}

/// Memory that is being prepared.
pub struct Preparation {
    key: Hash256,
    thread: thread::JoinHandle<Result<Memory, Error>>,
}

impl Preparation {
    pub fn key(&self) -> Hash256 {
        self.key
    }

    /// Waits until it is ready.
    pub fn finish(self) -> Result<Memory, Error> {
        self.thread.join().expect("preparing memory does not panic")
    }
}

/// Lets all other programs go first. If the system does not allow that, mining
/// still works.
pub(crate) fn step_back() {
    let _ = set_current_thread_priority(ThreadPriority::Min);
}
