//! What is in the file. Keys that are ids or hashes are 32 bytes, and values
//! use the canonical binary format of the chain.

use redb::{ReadableTable, Table, TableDefinition};
use zero1_core::{
    address::Address,
    encoding::{Decode, DecodeError, Encode},
    transaction::OutPoint,
    utxo::UtxoEntry,
};

use crate::StorageError;

/// Goes up whenever the tables change.
pub const FORMAT: u32 = 3;

type Id = [u8; 32];
/// An encoded address.
pub type Owner = [u8; 33];

/// `format`, `genesis`, `tip`, `base`, `final` and `root`, which is the hash of
/// the unspent outputs.
pub const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
/// A [`zero1_consensus::headers::HeaderRecord`] for each block that the node
/// keeps in memory.
pub const HEADERS: TableDefinition<Id, &[u8]> = TableDefinition::new("headers");
/// The agreed order of all older blocks, from genesis up to the oldest one in
/// memory. Those that were never merged are left out.
pub const HISTORY: TableDefinition<u64, Id> = TableDefinition::new("history");
/// Where the blocks of the selected chain are in [`HISTORY`], by position.
pub const CHAIN: TableDefinition<u64, u64> = TableDefinition::new("chain");
/// The positions of the blocks in [`CHAIN`], by id.
pub const POSITIONS: TableDefinition<Id, u64> = TableDefinition::new("positions");
/// Whole blocks by id.
pub const BLOCKS: TableDefinition<Id, &[u8]> = TableDefinition::new("blocks");
/// Unspent outputs, each with its [`OutPoint`], by
/// [`zero1_core::state_root::state_key`]. So each branch of the state tree is one
/// range of keys.
pub const UTXOS: TableDefinition<Id, &[u8]> = TableDefinition::new("utxos");
/// Which unspent outputs belong to which address, by the same keys as [`UTXOS`].
/// Only wallets need this.
pub const OWNERS: TableDefinition<(Owner, Id), ()> = TableDefinition::new("owners");
/// The hashes of the state tree, see [`crate::tree`].
pub const TREE: TableDefinition<(u8, Id), &[u8]> = TableDefinition::new("tree");
/// How to undo each block that is not final.
pub const APPLIED: TableDefinition<Id, &[u8]> = TableDefinition::new("applied");
/// Hashes of all unspent outputs, by block.
pub const ROOTS: TableDefinition<Id, Id> = TableDefinition::new("roots");

pub fn get_meta<T: Decode>(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    name: &str,
) -> Result<T, StorageError> {
    let value = table.get(name)?.ok_or(StorageError::Damaged("an entry is missing"))?;
    Ok(T::from_bytes(value.value())?)
}

pub fn set_meta(
    table: &mut Table<&'static str, &'static [u8]>,
    name: &str,
    value: &impl Encode,
) -> Result<(), StorageError> {
    table.insert(name, value.to_bytes().as_slice())?;
    Ok(())
}

pub fn owner(address: &Address) -> Owner {
    address.to_bytes().try_into().expect("a version and a hash")
}

pub fn decode_utxo(bytes: &[u8]) -> Result<(OutPoint, UtxoEntry), DecodeError> {
    Decode::from_bytes(bytes)
}
