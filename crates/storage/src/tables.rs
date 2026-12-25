//! What is in the file. Keys that are ids or hashes are 32 bytes, and values
//! use the canonical binary format of the chain.

use redb::{ReadableTable, Table, TableDefinition};
use zero1_core::{
    encoding::{Decode, DecodeError, Encode},
    transaction::OutPoint,
    utxo::UtxoEntry,
};

use crate::StorageError;

/// Goes up whenever the tables change.
pub const FORMAT: u32 = 1;

type Id = [u8; 32];

/// `format`, `genesis`, `tip`, `base`, `final` and `root`, which is the hash of
/// the unspent outputs.
pub const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
/// Numbered in the order in which they arrived, so parents come first.
pub const HEADERS: TableDefinition<u64, &[u8]> = TableDefinition::new("headers");
/// Whole blocks by id.
pub const BLOCKS: TableDefinition<Id, &[u8]> = TableDefinition::new("blocks");
/// Unspent outputs, each with its [`OutPoint`], by
/// [`zero1_core::state_root::state_key`]. So each branch of the state tree is one
/// range of keys.
pub const UTXOS: TableDefinition<Id, &[u8]> = TableDefinition::new("utxos");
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

pub fn decode_utxo(bytes: &[u8]) -> Result<(OutPoint, UtxoEntry), DecodeError> {
    Decode::from_bytes(bytes)
}
