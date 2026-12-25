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
use zero1_core::{hash::Hash256, keys::PrimarySignature, pow::PowHasher};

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
    /// longer needed afterwards.
    pub fn new(cache: &Cache, threads: usize) -> Result<Self, Error> {
        // SAFETY: failure is reported as null.
        let raw = unsafe { ffi::randomx_alloc_dataset(0) };
        let dataset =
            Self { raw: NonNull::new(raw).ok_or(Error::OutOfMemory)?, flags: cache.flags };

        // SAFETY: takes no arguments and returns a constant.
        let items = unsafe { ffi::randomx_dataset_item_count() };
        let threads = c_ulong::try_from(threads).unwrap_or(c_ulong::MAX).clamp(1, 1024);
        let share = items.div_ceil(threads);
        thread::scope(|scope| {
            for start in (0..items).step_by(share as usize) {
                let (dataset, count) = (&dataset, share.min(items - start));
                scope.spawn(move || {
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

/// The part of the scratchpad that programs use most, `RANDOMX_SCRATCHPAD_L1`.
const SCRATCHPAD_L1: usize = 16_384;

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
        // SAFETY: the dataset is initialized and is kept alive by `_memory`.
        let raw = unsafe {
            ffi::randomx_create_vm(
                dataset.flags | ffi::FLAG_FULL_MEM,
                ptr::null_mut(),
                dataset.raw.as_ptr(),
            )
        };
        let raw = NonNull::new(raw).ok_or(Error::Unsupported)?;
        Ok(Self { raw, _memory: Memory::Fast { _dataset: dataset } })
    }

    /// Hashes the input followed by the signature. The signature is also mixed
    /// into the working memory, see `signed_hash.cpp`. With an empty one this is
    /// plain RandomX.
    pub fn hash(&mut self, input: &[u8], signature: &[u8]) -> Hash256 {
        assert!(signature.len() <= SCRATCHPAD_L1, "the signature is too long");
        let message = [input, signature].concat();
        let mut out = [0; 32];
        // SAFETY: `&mut self` gives exclusive use of the machine. The message is
        // valid for its length and ends with the signature, which fits in the
        // scratchpad. The output has the 32 bytes RandomX writes.
        unsafe {
            ffi::zero1_calculate_hash(
                self.raw.as_ptr(),
                message.as_ptr(),
                message.len(),
                signature.len(),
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
    fn pow_hash(&self, input: &[u8], signature: &PrimarySignature) -> Hash256 {
        // Each hash starts from scratch, so an earlier panic does no harm.
        self.0.lock().unwrap_or_else(PoisonError::into_inner).hash(input, signature)
    }
}
