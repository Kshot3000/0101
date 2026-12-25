//! The parts of `randomx.h` that are used here, and `signed_hash.cpp`.

use std::ffi::{c_int, c_ulong, c_void};

pub const FLAG_FULL_MEM: c_int = 4;
pub const FLAG_JIT: c_int = 8;
pub const FLAG_SECURE: c_int = 16;
pub const FLAG_V2: c_int = 128;

macro_rules! opaque {
    ($($name:ident),*) => {$(
        #[repr(C)]
        pub struct $name {
            _private: [u8; 0],
        }
    )*};
}
opaque!(Cache, Dataset, Vm);

unsafe extern "C" {
    pub fn randomx_get_flags() -> c_int;
    pub fn randomx_alloc_cache(flags: c_int) -> *mut Cache;
    pub fn randomx_init_cache(cache: *mut Cache, key: *const c_void, key_size: usize);
    pub fn randomx_release_cache(cache: *mut Cache);
    pub fn randomx_alloc_dataset(flags: c_int) -> *mut Dataset;
    pub fn randomx_dataset_item_count() -> c_ulong;
    pub fn randomx_init_dataset(
        dataset: *mut Dataset,
        cache: *mut Cache,
        start_item: c_ulong,
        item_count: c_ulong,
    );
    pub fn randomx_release_dataset(dataset: *mut Dataset);
    pub fn randomx_create_vm(flags: c_int, cache: *mut Cache, dataset: *mut Dataset) -> *mut Vm;
    pub fn randomx_destroy_vm(machine: *mut Vm);
    pub fn zero1_calculate_hash(
        machine: *mut Vm,
        message: *const u8,
        message_size: usize,
        signature_size: usize,
        output: *mut c_void,
    );
}
