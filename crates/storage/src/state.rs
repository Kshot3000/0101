//! The chain state inside a write transaction.

use std::{cell::RefCell, collections::BTreeSet, sync::Arc};

use redb::{ReadOnlyTable, ReadableTable, Table, WriteTransaction};
use zero1_consensus::state::{Applied, BlockSource, StateStore};
use zero1_core::{
    block::Block,
    encoding::{Decode, Encode},
    hash::Hash256,
    state_root::state_key,
    transaction::OutPoint,
    utxo::{UtxoEntry, UtxoStore, UtxoView},
};

use crate::{
    StorageError,
    tables::{
        APPLIED, BLOCKS, CHANGED, META, OWNERS, Owner, PARTS, ROOTS, SIGNATURES, SNAPSHOTS, TREE,
        UTXOS, decode_utxo, get_block, get_meta, owner, set_meta,
    },
    tree::{TreeTable, read_parts, update_tree},
};

type Bytes<'t> = Table<'t, [u8; 32], &'static [u8]>;

/// The first error in a transaction. The rules of the chain cannot deal with a
/// failing disk, so they are told that nothing was found. Their result must be
/// thrown away if there was an error.
#[derive(Default)]
pub struct Failure(RefCell<Option<StorageError>>);

impl Failure {
    pub fn check(self) -> Result<(), StorageError> {
        self.0.into_inner().map_or(Ok(()), Err)
    }

    fn catch<T>(&self, result: Result<T, StorageError>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.0.borrow_mut().get_or_insert(error);
                None
            }
        }
    }
}

pub struct DiskBlocks<'t> {
    blocks: Bytes<'t>,
    signatures: Bytes<'t>,
    failure: &'t Failure,
}

impl<'t> DiskBlocks<'t> {
    pub fn open(
        transaction: &'t WriteTransaction,
        failure: &'t Failure,
    ) -> Result<Self, StorageError> {
        let blocks = transaction.open_table(BLOCKS)?;
        Ok(Self { blocks, signatures: transaction.open_table(SIGNATURES)?, failure })
    }
}

impl BlockSource for DiskBlocks<'_> {
    fn block(&self, id: &Hash256) -> Option<Arc<Block>> {
        self.failure.catch(get_block(&self.blocks, &self.signatures, &id.0))?.map(Arc::new)
    }
}

/// The unspent outputs as they were at one moment, while the chain moves on.
pub struct DiskView {
    utxos: ReadOnlyTable<[u8; 32], &'static [u8]>,
    failure: Failure,
}

impl DiskView {
    pub(crate) fn new(utxos: ReadOnlyTable<[u8; 32], &'static [u8]>) -> Self {
        Self { utxos, failure: Failure::default() }
    }

    pub(crate) fn check(self) -> Result<(), StorageError> {
        self.failure.check()
    }
}

impl UtxoView for DiskView {
    fn get(&self, outpoint: &OutPoint) -> Option<UtxoEntry> {
        self.failure.catch(read_utxo(&self.utxos, outpoint))?
    }
}

fn read_utxo(
    utxos: &impl ReadableTable<[u8; 32], &'static [u8]>,
    outpoint: &OutPoint,
) -> Result<Option<UtxoEntry>, StorageError> {
    match utxos.get(state_key(outpoint).0)? {
        Some(bytes) => Ok(Some(decode_utxo(bytes.value())?.1)),
        None => Ok(None),
    }
}

/// Remembers what was in the set before its first change since a snapshot.
fn keep_for_snapshot(
    table: &mut Table<(u64, [u8; 32]), &'static [u8]>,
    snapshot: Option<u64>,
    key: Hash256,
    before: Option<&[u8]>,
) -> Result<(), StorageError> {
    if let Some(number) = snapshot
        && table.get((number, key.0))?.is_none()
    {
        table.insert((number, key.0), before.unwrap_or_default())?;
    }
    Ok(())
}

pub struct DiskState<'t> {
    meta: Table<'t, &'static str, &'static [u8]>,
    utxos: Bytes<'t>,
    owners: Table<'t, (Owner, [u8; 32]), ()>,
    tree: TreeTable<'t>,
    applied: Bytes<'t>,
    roots: Table<'t, [u8; 32], [u8; 32]>,
    snapshots: Table<'t, u64, [u8; 32]>,
    parts: Table<'t, u64, &'static [u8]>,
    before: Table<'t, (u64, [u8; 32]), &'static [u8]>,
    /// The number of the newest snapshot.
    newest: Option<u64>,
    // Written back at the end.
    tip: Hash256,
    base: Hash256,
    root: Hash256,
    /// Keys of outputs that the tree does not have right yet.
    changed: BTreeSet<Hash256>,
    failure: &'t Failure,
}

impl<'t> DiskState<'t> {
    pub fn open(
        transaction: &'t WriteTransaction,
        failure: &'t Failure,
    ) -> Result<Self, StorageError> {
        let meta = transaction.open_table(META)?;
        let snapshots = transaction.open_table(SNAPSHOTS)?;
        let newest = snapshots.last()?.map(|(number, _)| number.value());
        Ok(Self {
            snapshots,
            parts: transaction.open_table(PARTS)?,
            before: transaction.open_table(CHANGED)?,
            newest,
            tip: get_meta(&meta, "tip")?,
            base: get_meta(&meta, "base")?,
            root: get_meta(&meta, "root")?,
            changed: BTreeSet::new(),
            meta,
            utxos: transaction.open_table(UTXOS)?,
            owners: transaction.open_table(OWNERS)?,
            tree: transaction.open_table(TREE)?,
            applied: transaction.open_table(APPLIED)?,
            roots: transaction.open_table(ROOTS)?,
            failure,
        })
    }

    pub fn close(mut self) {
        self.hash_utxos();
        let result = set_meta(&mut self.meta, "tip", &self.tip)
            .and_then(|()| set_meta(&mut self.meta, "base", &self.base))
            .and_then(|()| set_meta(&mut self.meta, "root", &self.root));
        self.failure.catch(result);
    }
}

impl UtxoView for DiskState<'_> {
    fn get(&self, outpoint: &OutPoint) -> Option<UtxoEntry> {
        self.failure.catch(read_utxo(&self.utxos, outpoint))?
    }
}

impl UtxoStore for DiskState<'_> {
    fn insert(&mut self, outpoint: OutPoint, entry: UtxoEntry) {
        let value = (outpoint, entry).to_bytes();
        let key = state_key(&outpoint);
        self.changed.insert(key);
        let mut insert = || {
            let before = self.utxos.insert(key.0, value.as_slice())?;
            let before = before.as_ref().map(|bytes| bytes.value());
            keep_for_snapshot(&mut self.before, self.newest, key, before)?;
            self.owners.insert((owner(&entry.output.address), key.0), ())?;
            Ok(())
        };
        self.failure.catch(insert());
    }

    fn remove(&mut self, outpoint: &OutPoint) -> Option<UtxoEntry> {
        let key = state_key(outpoint);
        self.changed.insert(key);
        let mut remove = || {
            let Some(bytes) = self.utxos.remove(key.0)? else { return Ok(None) };
            let entry = decode_utxo(bytes.value())?.1;
            keep_for_snapshot(&mut self.before, self.newest, key, Some(bytes.value()))?;
            self.owners.remove((owner(&entry.output.address), key.0))?;
            Ok(Some(entry))
        };
        self.failure.catch(remove())?
    }
}

impl StateStore for DiskState<'_> {
    fn tip(&self) -> Hash256 {
        self.tip
    }

    fn set_tip(&mut self, block: Hash256) {
        self.tip = block;
    }

    fn base(&self) -> Hash256 {
        self.base
    }

    fn set_base(&mut self, block: Hash256) {
        self.base = block;
    }

    fn is_applied(&self, block: &Hash256) -> bool {
        let found = self.applied.get(block.0).map(|value| value.is_some());
        self.failure.catch(found.map_err(StorageError::from)).unwrap_or(false)
    }

    fn insert_applied(&mut self, block: Hash256, applied: Applied) {
        let result = self.applied.insert(block.0, applied.to_bytes().as_slice());
        self.failure.catch(result.map(drop).map_err(StorageError::from));
    }

    fn take_applied(&mut self, block: &Hash256) -> Option<Applied> {
        let mut take = || match self.applied.remove(block.0)? {
            Some(bytes) => Ok(Some(Applied::from_bytes(bytes.value())?)),
            None => Ok(None),
        };
        self.failure.catch(take())?
    }

    fn root_at(&self, block: &Hash256) -> Option<Hash256> {
        let root = self.roots.get(block.0).map(|root| root.map(|root| Hash256(root.value())));
        self.failure.catch(root.map_err(StorageError::from))?
    }

    /// The unspent outputs are those of `block` right now, so this is also the
    /// moment to start a snapshot.
    fn insert_root(&mut self, block: Hash256, root: Hash256) {
        self.hash_utxos();
        let mut insert = || {
            self.roots.insert(block.0, root.0)?;
            let number = self.newest.map_or(0, |newest| newest + 1);
            self.snapshots.insert(number, block.0)?;
            let parts = read_parts(&self.tree, &self.utxos)?;
            self.parts.insert(number, parts.to_bytes().as_slice())?;
            self.newest = Some(number);
            Ok(())
        };
        self.failure.catch(insert());
    }

    fn remove_root(&mut self, block: &Hash256) {
        let mut remove = || {
            self.roots.remove(block.0)?;
            let Some(number) = self.newest else { return Ok(()) };
            if self.snapshots.get(number)?.is_none_or(|id| id.value() != block.0) {
                return Ok(());
            }
            // Everything since then was undone, so the snapshot before is right
            // without it.
            self.snapshots.remove(number)?;
            self.parts.remove(number)?;
            self.before.retain_in((number, [0; 32])..=(number, [0xff; 32]), |_, _| false)?;
            self.newest = self.snapshots.last()?.map(|(number, _)| number.value());
            Ok(())
        };
        self.failure.catch(remove());
    }

    fn hash_utxos(&mut self) -> Hash256 {
        let changed: Vec<_> = std::mem::take(&mut self.changed).into_iter().collect();
        if !changed.is_empty() {
            let root = update_tree(&mut self.tree, &self.utxos, &changed);
            self.root = self.failure.catch(root).unwrap_or_default();
        }
        self.root
    }
}
