//! What is in the file. Keys that are ids or hashes are 32 bytes, and values
//! use the canonical binary format of the chain.

use redb::{
    ReadOnlyTable, ReadTransaction, ReadableTable, Table, TableDefinition, WriteTransaction,
};
use zero1_core::{
    address::Address,
    block::{Block, BlockHeader, Coinbase, MAX_BLOCK_COINS},
    encoding::{Decode, DecodeError, Encode, Reader, encode_list},
    transaction::{MAX_WITNESSES, OutPoint, Transaction, Witness},
    utxo::UtxoEntry,
};

use crate::StorageError;

/// Goes up whenever the tables change.
pub const FORMAT: u32 = 6;

type Id = [u8; 32];
/// An encoded address.
pub type Owner = [u8; 33];

/// `format`, `genesis`, `tip`, `base`, `final` and `root`, which is the hash of
/// the unspent outputs. Also `start` if a [`crate::FirstSync`] made the file: the
/// block that the node started with.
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
/// The headers of all blocks that were added, by id. Genesis is not one of them.
pub const BLOCK_HEADERS: TableDefinition<Id, &[u8]> = TableDefinition::new("block headers");
/// The rest of each block without signatures, by its id. If the node started
/// with the unspent outputs of a later block, it never had this for older ones.
pub const BLOCKS: TableDefinition<Id, &[u8]> = TableDefinition::new("blocks");
/// The signatures of all payments in a block, by its id. Blocks without payments
/// have no entry, and neither have those whose signatures were discarded.
pub const SIGNATURES: TableDefinition<Id, &[u8]> = TableDefinition::new("signatures");
/// The blocks in [`SIGNATURES`], numbered in the order in which they arrived,
/// and their positions. Unlike [`HISTORY`], this has those that were never merged.
pub const SIGNED: TableDefinition<u64, (Id, u64)> = TableDefinition::new("signed");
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

/// The blocks whose view of the unspent outputs can still be downloaded, numbered
/// in order.
pub const SNAPSHOTS: TableDefinition<u64, Id> = TableDefinition::new("snapshots");
/// The [`zero1_core::state_root::StateParts`] of each snapshot.
pub const PARTS: TableDefinition<u64, &[u8]> = TableDefinition::new("parts");
/// Entries of [`UTXOS`] as they were at a snapshot, if they changed before the
/// next one. Empty if there was none.
pub const CHANGED: TableDefinition<(u64, Id), &[u8]> = TableDefinition::new("changed");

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

/// Those of one payment.
struct Signatures(Vec<Witness>);

/// Those of all payments in a block.
struct BlockSignatures(Vec<Signatures>);

impl Encode for Signatures {
    fn encode(&self, out: &mut Vec<u8>) {
        encode_list(&self.0, out);
    }
}

impl Decode for Signatures {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self(input.list(MAX_WITNESSES)?))
    }
}

impl Encode for BlockSignatures {
    fn encode(&self, out: &mut Vec<u8>) {
        encode_list(&self.0, out);
    }
}

impl Decode for BlockSignatures {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self(input.list(MAX_BLOCK_COINS)?))
    }
}

/// The tables that together hold whole blocks.
pub struct BlockTables<H, B, S> {
    pub headers: H,
    pub blocks: B,
    pub signatures: S,
}

type Bytes<'t> = Table<'t, Id, &'static [u8]>;

impl<'t> BlockTables<Bytes<'t>, Bytes<'t>, Bytes<'t>> {
    pub fn open(transaction: &'t WriteTransaction) -> Result<Self, StorageError> {
        Ok(Self {
            headers: transaction.open_table(BLOCK_HEADERS)?,
            blocks: transaction.open_table(BLOCKS)?,
            signatures: transaction.open_table(SIGNATURES)?,
        })
    }

    /// Stores a block. Returns whether it has any signatures.
    pub fn put(&mut self, id: &Id, block: &Block) -> Result<bool, StorageError> {
        self.headers.insert(id, block.header.to_bytes().as_slice())?;
        let mut payments = block.payments.clone();
        let take = |payment: &mut Transaction| Signatures(std::mem::take(&mut payment.witnesses));
        let taken = BlockSignatures(payments.iter_mut().map(take).collect());
        let mut bytes = block.coinbase.to_bytes();
        encode_list(&payments, &mut bytes);
        self.blocks.insert(id, bytes.as_slice())?;
        if taken.0.is_empty() {
            return Ok(false);
        }
        self.signatures.insert(id, taken.to_bytes().as_slice())?;
        Ok(true)
    }
}

type ReadBytes = ReadOnlyTable<Id, &'static [u8]>;

impl BlockTables<ReadBytes, ReadBytes, ReadBytes> {
    pub fn read(transaction: &ReadTransaction) -> Result<Self, StorageError> {
        Ok(Self {
            headers: transaction.open_table(BLOCK_HEADERS)?,
            blocks: transaction.open_table(BLOCKS)?,
            signatures: transaction.open_table(SIGNATURES)?,
        })
    }
}

impl<H, B, S> BlockTables<H, B, S>
where
    H: ReadableTable<Id, &'static [u8]>,
    B: ReadableTable<Id, &'static [u8]>,
    S: ReadableTable<Id, &'static [u8]>,
{
    /// A block without its signatures. `None` if it is not there.
    pub fn get_stripped(&self, id: &Id) -> Result<Option<Block>, StorageError> {
        let Some(bytes) = self.blocks.get(id)? else { return Ok(None) };
        let missing = StorageError::Damaged("the header of a block is missing");
        let header = BlockHeader::from_bytes(self.headers.get(id)?.ok_or(missing)?.value())?;
        let mut rest = Reader::new(bytes.value());
        let coinbase = Coinbase::decode(&mut rest)?;
        Ok(Some(Block { header, coinbase, payments: rest.list(MAX_BLOCK_COINS)? }))
    }

    /// A block with its signatures. `None` if it or they are not there.
    pub fn get(&self, id: &Id) -> Result<Option<Block>, StorageError> {
        let Some(mut block) = self.get_stripped(id)? else { return Ok(None) };
        if block.payments.is_empty() {
            return Ok(Some(block));
        }
        let Some(bytes) = self.signatures.get(id)? else { return Ok(None) };
        let found = BlockSignatures::from_bytes(bytes.value())?.0;
        if found.len() != block.payments.len() {
            return Err(StorageError::Damaged("signatures do not fit their block"));
        }
        for (payment, Signatures(witnesses)) in block.payments.iter_mut().zip(found) {
            payment.witnesses = witnesses;
        }
        Ok(Some(block))
    }
}
