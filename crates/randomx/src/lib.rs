//! The 0101 mining hash: RandomX version 2 with settings unique to this chain.
//!
//! There are two ways to compute the same hash. Light mode needs 256 MiB and
//! suits nodes that only check blocks. Fast mode needs about 2.1 GiB and is
//! many times quicker, which is what miners use.

mod ffi;

use std::{
    ffi::{c_int, c_ulong},
    ptr::{self, NonNull},
    sync::{Arc, Mutex, PoisonError},
    thread,
};

use thiserror::Error;
use zero1_core::{hash::Hash256, pow::PowHasher};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum Error {
    #[error("not enough free memory for RandomX")]
    OutOfMemory,
    #[error("RandomX could not start on this computer")]
    Unsupported,
}

/// How hashes are computed. The result is always the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    /// Compiles programs to machine code and uses the processor's AES unit,
    /// where the computer supports it.
    Native,
    /// Works everywhere, but is very slow.
    Portable,
}

impl Engine {
    fn flags(self) -> c_int {
        let detected = match self {
            // SAFETY: only inspects the processor.
            Self::Native => unsafe { ffi::randomx_get_flags() },
            Self::Portable => 0,
        };
        detected | ffi::FLAG_V2
    }
}

/// The 256 MiB of data derived from a mining key.
pub struct Cache {
    raw: NonNull<ffi::Cache>,
    flags: c_int,
}

// SAFETY: a cache is written only while it is being created. After that,
// RandomX only reads it, from any number of threads.
unsafe impl Send for Cache {}
// SAFETY: as above.
unsafe impl Sync for Cache {}

impl Cache {
    pub fn new(key: &Hash256, engine: Engine) -> Result<Self, Error> {
        let flags = engine.flags();
        // SAFETY: any flags are allowed; failure is reported as null.
        let raw = unsafe { ffi::randomx_alloc_cache(flags) };
        let cache = Self { raw: NonNull::new(raw).ok_or(Error::OutOfMemory)?, flags };
        // SAFETY: the cache was just allocated and nothing else uses it yet.
        // The key is valid for the length given, and RandomX copies it.
        unsafe { ffi::randomx_init_cache(raw, key.0.as_ptr().cast(), key.0.len()) };
        Ok(cache)
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` and released once. Every user holds an `Arc`.
        unsafe { ffi::randomx_release_cache(self.raw.as_ptr()) }
    }
}

/// The memory that a [`Cache`] takes.
pub const CACHE_BYTES: usize = 1 << 28;
/// The memory that a [`Dataset`] takes.
pub const DATASET_BYTES: usize = (1 << 31) + 33_554_368;

/// The 2.1 GiB expanded from a cache for mining.
pub struct Dataset {
    raw: NonNull<ffi::Dataset>,
    flags: c_int,
}

// SAFETY: as for `Cache`, written only while it is being created.
unsafe impl Send for Dataset {}
// SAFETY: as above.
unsafe impl Sync for Dataset {}

impl Dataset {
    /// Expands a cache with the given number of threads. The cache is no
    /// longer needed afterwards. Each thread first calls `begin`, for example
    /// to change its priority, which not every system passes on to new threads.
    pub fn new(cache: &Cache, threads: usize, begin: impl Fn() + Sync) -> Result<Self, Error> {
        // SAFETY: failure is reported as null.
        let raw = unsafe { ffi::randomx_alloc_dataset(0) };
        let dataset =
            Self { raw: NonNull::new(raw).ok_or(Error::OutOfMemory)?, flags: cache.flags };

        dataset.ask_for_large_pages();

        // SAFETY: takes no arguments and returns a constant.
        let items = unsafe { ffi::randomx_dataset_item_count() };
        let threads = c_ulong::try_from(threads).unwrap_or(c_ulong::MAX).clamp(1, 1024);
        let share = items.div_ceil(threads);
        thread::scope(|scope| {
            for start in (0..items).step_by(share as usize) {
                let (dataset, begin, count) = (&dataset, &begin, share.min(items - start));
                scope.spawn(move || {
                    begin();
                    // SAFETY: both pointers are live, the cache is only read,
                    // and each thread writes its own range within bounds.
                    unsafe {
                        ffi::randomx_init_dataset(
                            dataset.raw.as_ptr(),
                            cache.raw.as_ptr(),
                            start,
                            count,
                        );
                    }
                });
            }
        });
        Ok(dataset)
    }

    /// Mining reads all over the dataset, and the processor finds its way
    /// faster in pages of 2 MB instead of 4 KB. On the test server, this made
    /// mining 15% faster. Most Linux systems give such pages only on request.
    fn ask_for_large_pages(&self) {
        #[cfg(target_os = "linux")]
        {
            const PAGE: usize = 1 << 21;
            // SAFETY: the dataset is live.
            let memory = unsafe { ffi::randomx_get_dataset_memory(self.raw.as_ptr()) };
            let start = memory.align_offset(PAGE);
            // Slightly less than the size, which only costs a little speed.
            let length = (DATASET_BYTES - PAGE) / PAGE * PAGE;
            // SAFETY: the range lies within the dataset, because `start` is less
            // than a page. The request changes nothing about its contents. If it
            // fails, mining is only slower.
            unsafe { libc::madvise(memory.byte_add(start), length, libc::MADV_HUGEPAGE) };
        }
    }
}

impl Drop for Dataset {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` and released once. Every user holds an `Arc`.
        unsafe { ffi::randomx_release_dataset(self.raw.as_ptr()) }
    }
}

/// The shared data a [`Vm`] reads, kept alive for as long as it runs.
enum Memory {
    Light { _cache: Arc<Cache> },
    Fast { _dataset: Arc<Dataset> },
}

/// Computes hashes, one at a time. Use one per thread.
pub struct Vm {
    raw: NonNull<ffi::Vm>,
    _memory: Memory,
}

// SAFETY: a machine has no ties to the thread that created it. It is not
// `Sync`, and hashing needs `&mut`, so two threads never use it at once.
unsafe impl Send for Vm {}

impl Vm {
    pub fn light(cache: Arc<Cache>) -> Result<Self, Error> {
        // Nodes run programs chosen by strangers, so machine code memory is
        // never writable and executable at the same time.
        let secure = if cache.flags & ffi::FLAG_JIT != 0 { ffi::FLAG_SECURE } else { 0 };
        // SAFETY: the cache is initialized and is kept alive by `_memory`.
        let raw = unsafe {
            ffi::randomx_create_vm(cache.flags | secure, cache.raw.as_ptr(), ptr::null_mut())
        };
        let raw = NonNull::new(raw).ok_or(Error::Unsupported)?;
        Ok(Self { raw, _memory: Memory::Light { _cache: cache } })
    }

    pub fn fast(dataset: Arc<Dataset>) -> Result<Self, Error> {
        let create = |extra| {
            let flags = dataset.flags | ffi::FLAG_FULL_MEM | extra;
            // SAFETY: the dataset is initialized and is kept alive by `_memory`.
            NonNull::new(unsafe {
                ffi::randomx_create_vm(flags, ptr::null_mut(), dataset.raw.as_ptr())
            })
        };
        // Miners run only programs from their own node. Some systems still insist
        // that memory is never writable and executable at the same time.
        let secure = if dataset.flags & ffi::FLAG_JIT != 0 { ffi::FLAG_SECURE } else { 0 };
        let raw = create(0).or_else(|| create(secure)).ok_or(Error::Unsupported)?;
        Ok(Self { raw, _memory: Memory::Fast { _dataset: dataset } })
    }

    pub fn hash(&mut self, input: &[u8]) -> Hash256 {
        let mut out = [0; 32];
        // SAFETY: `&mut self` gives exclusive use of the machine. The input is
        // valid for its length, and the output has the 32 bytes RandomX writes.
        unsafe {
            ffi::randomx_calculate_hash(
                self.raw.as_ptr(),
                input.as_ptr().cast(),
                input.len(),
                out.as_mut_ptr().cast(),
            );
        }
        Hash256(out)
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        // SAFETY: created in a constructor and destroyed once.
        unsafe { ffi::randomx_destroy_vm(self.raw.as_ptr()) }
    }
}

/// Checks blocks mined under one key, in light mode.
pub struct Verifier(Mutex<Vm>);

impl Verifier {
    /// Prepares a key, which takes about half a second. Falls back to the
    /// portable engine if the system does not allow generated machine code.
    pub fn new(key: &Hash256) -> Result<Self, Error> {
        let with = |engine| Vm::light(Arc::new(Cache::new(key, engine)?));
        let vm = with(Engine::Native).or_else(|_| with(Engine::Portable))?;
        Ok(Self(Mutex::new(vm)))
    }
}

impl PowHasher for Verifier {
    fn pow_hash(&self, header: &[u8]) -> Hash256 {
        // Each hash starts from scratch, so an earlier panic does no harm.
        self.0.lock().unwrap_or_else(PoisonError::into_inner).hash(header)
    }
}
