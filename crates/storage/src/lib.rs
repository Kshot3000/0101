//! A node's copy of the chain, on disk.
//!
//! Everything a block changes is written in one transaction: the block itself,
//! who owns what afterwards, and how to undo it. After a crash or a power
//! failure, the file is as it was after some earlier block, never in between.
//!
//! Signatures take up most of the space, but nobody needs them once a block is
//! old. They are stored apart from the rest, so that a node can discard them.
//!
//! A new node can start with the unspent outputs of a recent block instead of
//! replaying all payments, see [`FirstSync`]. Every node keeps what others need
//! for that.
//!
//! Only recent headers are also kept in memory, because the block order is
//! worked out from them. They are read again when a node starts.

mod first_sync;
mod snapshot;
mod state;
mod tables;
#[cfg(test)]
mod tests;
mod tree;

pub use first_sync::{FirstSync, FirstSyncError};
pub use snapshot::CoinPage;
pub use state::DiskView;

use std::{collections::HashSet, io, ops::Bound, path::Path, sync::Arc};

use redb::{
    Builder, Database, Durability, ReadableDatabase, ReadableTable, ReadableTableMetadata,
    StorageBackend, WriteTransaction, backends::InMemoryBackend,
};
use thiserror::Error;
use zero1_consensus::{
    dag::{BlockDag, OldBlock},
    genesis::Genesis,
    headers::{HeaderDag, HeaderError, HeaderRecord, KeyedPow},
    state::{ChainState, Change, StateError},
};
use zero1_core::{
    address::Address,
    block::{Block, BlockError, BlockHeader},
    encoding::{Decode, DecodeError, Encode},
    hash::Hash256,
    state_root::state_key,
    transaction::{OutPoint, Transaction},
    utxo::{UtxoEntry, UtxoView},
    validation::SpendContext,
};

use crate::{
    state::{DiskBlocks, DiskState, Failure},
    tables::{
        BLOCK_HEADERS, BlockTables, CHAIN, FORMAT, HEADERS, HISTORY, META, OWNERS, POSITIONS,
        ROOTS, SIGNATURES, SIGNED, UTXOS, decode_utxo, get_meta, owner, set_meta,
    },
};

/// How many blocks can lose their signatures at a time. When a node
/// starts to discard them, it may have a lot to catch up on.
const DISCARD_AT_ONCE: u64 = 100;
/// It stops earlier after this many bytes. The database reads what it removes,
/// so 100 full blocks would keep a hard disk busy for about a second.
const DISCARD_BYTES_AT_ONCE: usize = 10_000_000;
/// How much of the file to keep in memory. The library would take up to four times
/// as much, and a home computer has to have room for other programs.
const CACHE_BYTES: usize = 256 * 1024 * 1024;

fn builder() -> Builder {
    let mut builder = Builder::new();
    builder.set_cache_size(CACHE_BYTES);
    builder
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("the database failed: {0}")]
    Database(Box<redb::Error>),
    #[error("the stored data is damaged: {0}")]
    Damaged(&'static str),
    #[error("the file belongs to another network")]
    OtherNetwork,
    #[error("the file was written by another version of the program")]
    OtherFormat,
    /// See [`FirstSync`].
    #[error("the file comes from a first sync that did not finish")]
    Unfinished,
    /// Writing failed earlier. What is on disk is still good.
    #[error("the chain must be opened again after an error")]
    Stopped,
}

macro_rules! from_database_errors {
    ($($error:ident),*) => {$(
        impl From<redb::$error> for StorageError {
            fn from(error: redb::$error) -> Self {
                Self::Database(Box::new(error.into()))
            }
        }
    )*};
}
from_database_errors!(CommitError, DatabaseError, StorageError, TableError, TransactionError);

impl From<io::Error> for StorageError {
    fn from(error: io::Error) -> Self {
        redb::StorageError::from(error).into()
    }
}

impl From<DecodeError> for StorageError {
    fn from(_: DecodeError) -> Self {
        Self::Damaged("an entry cannot be read")
    }
}

#[derive(Debug, Error)]
pub enum AddError {
    #[error(transparent)]
    Header(#[from] HeaderError),
    /// The header is good, but the contents are not. This is the fault of
    /// whoever sent the block, and there may be good contents elsewhere.
    #[error("the contents of the block are wrong: {0}")]
    Contents(BlockError),
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// All blocks a node knows, their order, and who owns what as a result.
///
/// A block enters the order only once its contents are checked too. So a block
/// with bad contents can never become the tip.
pub struct Chain {
    db: Database,
    genesis: Genesis,
    headers: HeaderDag,
    /// How many of the newest positions keep their signatures, if not all.
    kept_signatures: Option<u64>,
    /// Set while memory may be ahead of the disk.
    stopped: bool,
    /// Whether changes reach the disk only with [`Chain::save`].
    saves_later: bool,
    /// Whether there are changes for [`Chain::save`].
    is_unsaved: bool,
}

impl Chain {
    /// Opens the file at `path`, or creates it. Only one program can have it
    /// open at a time.
    pub fn open(path: impl AsRef<Path>, genesis: Genesis) -> Result<Self, StorageError> {
        let headers = genesis.header_dag();
        Self::load(builder().create(path)?, genesis, headers)
    }

    /// A chain with only genesis in it that is not saved anywhere.
    pub fn in_memory(genesis: Genesis) -> Result<Self, StorageError> {
        Self::open_on(InMemoryBackend::new(), genesis)
    }

    /// Like [`Chain::open`] for something other than a file.
    pub fn open_on(backend: impl StorageBackend, genesis: Genesis) -> Result<Self, StorageError> {
        let headers = genesis.header_dag();
        Self::load(builder().create_with_backend(backend)?, genesis, headers)
    }

    /// `headers` has only genesis in it.
    fn load(db: Database, genesis: Genesis, mut headers: HeaderDag) -> Result<Self, StorageError> {
        let transaction = begin(&db)?;
        {
            let mut meta = transaction.open_table(META)?;
            if meta.get("format")?.is_none() {
                if !transaction.open_table(HISTORY)?.is_empty()? {
                    return Err(StorageError::Unfinished);
                }
                for name in ["genesis", "tip", "base", "final"] {
                    set_meta(&mut meta, name, &genesis.id())?;
                }
                set_meta(&mut meta, "root", &Hash256::default())?;
                put_header(&transaction, &headers, &genesis.id())?;
                let first = OldBlock { id: genesis.id(), position: 0, merged: vec![] };
                extend_history(&transaction, &[first])?;
                meta.insert("format", FORMAT.to_bytes().as_slice())?;
            }
            if get_meta::<u32>(&meta, "format")? != FORMAT {
                return Err(StorageError::OtherFormat);
            }
            if get_meta::<Hash256>(&meta, "genesis")? != genesis.id() {
                return Err(StorageError::OtherNetwork);
            }
            let records = transaction
                .open_table(HEADERS)?
                .iter()?
                .map(|entry| Ok(HeaderRecord::from_bytes(entry?.1.value())?))
                .collect::<Result<Vec<_>, StorageError>>()?;
            headers = headers
                .restore(records, &get_meta(&meta, "final")?)
                .ok_or(StorageError::Damaged("the headers do not fit together"))?;
            // True until something later is final.
            if meta.get("start")?.is_some()
                && get_meta::<Hash256>(&meta, "start")? == headers.dag().final_block()
            {
                headers.accept_parallel_to_final();
            }
            if get_meta::<Hash256>(&meta, "tip")? != headers.dag().selected_tip() {
                return Err(StorageError::Damaged("the balances are not those of the tip"));
            }
        }
        // Creates the other tables, so that they can be read from now on.
        DiskBlocks::open(&transaction, &Failure::default())?;
        transaction.open_table(SIGNED)?;
        DiskState::open(&transaction, &Failure::default())?;
        transaction.commit()?;
        Ok(Self {
            db,
            genesis,
            headers,
            kept_signatures: None,
            stopped: false,
            saves_later: false,
            is_unsaved: false,
        })
    }

    pub fn genesis(&self) -> &Genesis {
        &self.genesis
    }

    pub fn headers(&self) -> &HeaderDag {
        &self.headers
    }

    /// From now on, [`Chain::finalize`] discards signatures that are more than
    /// `positions` behind the tip. With `None`, it keeps all that are left.
    ///
    /// Blocks that are still in memory always keep theirs, because they may
    /// still be undone. Without its signatures, a block can no longer be passed
    /// on to others.
    pub fn keep_signatures(&mut self, positions: Option<u64>) {
        self.kept_signatures = positions;
    }

    /// From now on, blocks are safe on disk only after [`Chain::save`]. If the
    /// power fails before that, the chain is as it was at the last one.
    ///
    /// Several blocks together need fewer writes than one by one, and nobody has
    /// to wait for the disk before a block can be passed on.
    pub fn save_later(&mut self) {
        self.saves_later = true;
    }

    /// Makes sure that everything is safe on disk. This also happens when the
    /// chain is dropped.
    pub fn save(&mut self) -> Result<(), StorageError> {
        self.check_running()?;
        if self.is_unsaved {
            self.stopped = true;
            begin(&self.db)?.commit()?;
            self.is_unsaved = false;
            self.stopped = false;
        }
        Ok(())
    }

    /// Checks a block, stores it and moves to the new tip, if there is one. Once
    /// this returns, the block is safe on disk, unless [`Chain::save_later`] says
    /// otherwise. `now_ms` is this computer's clock.
    pub fn add(
        &mut self,
        block: &Block,
        now_ms: u64,
        pow: &impl KeyedPow,
    ) -> Result<Change, AddError> {
        self.check_running()?;
        self.headers.check(&block.header, now_ms, pow)?;
        block.check_contents().map_err(AddError::Contents)?;

        self.stopped = true;
        self.headers.insert_checked(&block.header)?;
        let transaction = self.begin()?;
        let id = block.header.id();
        let position = self.headers.dag().position(&id).expect("it was just added");
        put_contents(&transaction, &id, position, block)?;
        put_header(&transaction, &self.headers, &id)?;
        let tip = self.headers.dag().selected_tip();
        let change = self.with_state(&transaction, |state, blocks| {
            state.move_to(&tip, self.headers.dag(), blocks).map_err(|error| error.error)
        })?;
        // Not only once history is final, or they would pile up while a node
        // catches up.
        snapshot::discard_old(&transaction)?;
        transaction.commit().map_err(StorageError::from)?;
        self.is_unsaved = self.saves_later;
        self.stopped = false;
        Ok(change)
    }

    fn begin(&self) -> Result<WriteTransaction, StorageError> {
        let mut transaction = begin(&self.db)?;
        if self.saves_later {
            // This lets the database keep the changes in memory.
            transaction.set_quick_repair(false);
            transaction.set_durability(Durability::None).expect("there are no savepoints");
        }
        Ok(transaction)
    }

    /// Makes old history final, see [`BlockDag::finalize`] for when to do so.
    /// Returns the newest final block.
    ///
    /// Headers that are no longer needed to check new blocks are then left to
    /// the disk, and [`Chain::headers`] no longer has them.
    ///
    /// [`BlockDag::finalize`]: zero1_consensus::dag::BlockDag::finalize
    pub fn finalize(&mut self) -> Result<Hash256, StorageError> {
        self.check_running()?;
        let before = self.headers.dag().final_block();
        self.stopped = true;
        let block = self.headers.finalize();
        if block != before {
            let transaction = self.begin()?;
            self.with_state(&transaction, |state, _| {
                if state.finalize(&block) { Ok(()) } else { Err(StateError::Damaged) }
            })?;
            set_meta(&mut transaction.open_table(META)?, "final", &block)?;
            if let Some(pruned) = self.headers.prune() {
                let mut table = transaction.open_table(HEADERS)?;
                for id in &pruned.removed {
                    table.remove(id.0)?;
                }
                extend_history(&transaction, &pruned.chain)?;
            }
            if let Some(kept) = self.kept_signatures {
                discard_signatures(&transaction, self.headers.dag(), kept)?;
            }
            transaction.commit()?;
            self.is_unsaved = self.saves_later;
        }
        self.stopped = false;
        Ok(block)
    }

    /// How many blocks were added, whether or not they are still in memory. Those
    /// of which only the header was ever here count too.
    pub fn block_count(&self) -> Result<u64, StorageError> {
        Ok(self.db.begin_read()?.open_table(BLOCK_HEADERS)?.len()?)
    }

    /// Whether a block was added before, or is genesis.
    pub fn contains(&self, id: &Hash256) -> Result<bool, StorageError> {
        if self.headers.dag().contains(id) || *id == self.genesis.id() {
            return Ok(true);
        }
        Ok(self.db.begin_read()?.open_table(BLOCK_HEADERS)?.get(id.0)?.is_some())
    }

    /// The header of a block that was added before, even if its contents never
    /// were here. `None` for genesis, which is not stored.
    pub fn header(&self, id: &Hash256) -> Result<Option<BlockHeader>, StorageError> {
        let table = self.db.begin_read()?.open_table(BLOCK_HEADERS)?;
        let Some(bytes) = table.get(id.0)? else { return Ok(None) };
        Ok(Some(BlockHeader::from_bytes(bytes.value())?))
    }

    /// The last block at or before `position` on the part of the selected chain
    /// that is no longer in memory. If `position` is not that old, this is the
    /// oldest block in memory.
    pub fn old_chain_block_at(&self, position: u64) -> Result<Hash256, StorageError> {
        let read = self.db.begin_read()?;
        let chain = read.open_table(CHAIN)?;
        let missing = StorageError::Damaged("the history is not complete");
        let Some(entry) = chain.range(..=position)?.next_back() else { return Err(missing) };
        let place = entry?.1.value();
        let id = read.open_table(HISTORY)?.get(place)?.ok_or(missing)?.value();
        Ok(Hash256(id))
    }

    /// Lists what comes after an old block of the selected chain, in the agreed
    /// order. The list has at least `count` blocks unless it reaches the oldest
    /// block in memory, and always ends with a block of the selected chain.
    /// `None` if `id` is not such a block.
    pub fn history_after(
        &self,
        id: &Hash256,
        count: usize,
    ) -> Result<Option<Vec<Hash256>>, StorageError> {
        let read = self.db.begin_read()?;
        let (positions, chain) = (read.open_table(POSITIONS)?, read.open_table(CHAIN)?);
        let Some(position) = positions.get(id.0)? else { return Ok(None) };
        let mut places = chain.range(position.value()..)?;
        let missing = StorageError::Damaged("the history is not complete");
        let first = places.next().ok_or(missing)??.1.value() + 1;
        let mut end = first;
        while end - first < count as u64
            && let Some(entry) = places.next()
        {
            end = entry?.1.value() + 1;
        }
        let blocks = read.open_table(HISTORY)?;
        let list = blocks.range(first..end)?.map(|entry| Ok(Hash256(entry?.1.value())));
        list.collect::<Result<_, StorageError>>().map(Some)
    }

    /// A block that was added before. `None` for genesis, which is not stored,
    /// if the signatures were discarded, and if only its header was ever here.
    pub fn block(&self, id: &Hash256) -> Result<Option<Arc<Block>>, StorageError> {
        let read = self.db.begin_read()?;
        Ok(BlockTables::read(&read)?.get(&id.0)?.map(Arc::new))
    }

    /// Like [`Chain::block`], but always without signatures, so that it is there
    /// even if they were discarded.
    pub fn block_without_signatures(&self, id: &Hash256) -> Result<Option<Block>, StorageError> {
        BlockTables::read(&self.db.begin_read()?)?.get_stripped(&id.0)
    }

    /// An unspent output, as seen from the tip.
    pub fn utxo(&self, outpoint: &OutPoint) -> Result<Option<UtxoEntry>, StorageError> {
        self.with_utxos(|utxos| utxos.get(outpoint))
    }

    /// Unspent outputs of an address as seen from the tip, at most `limit` of
    /// them. They always come in the same order, and `after` is where an earlier
    /// call ended.
    pub fn coins_of(
        &self,
        address: &Address,
        after: Option<&OutPoint>,
        limit: usize,
    ) -> Result<Vec<(OutPoint, UtxoEntry)>, StorageError> {
        let read = self.db.begin_read()?;
        let (owners, utxos) = (read.open_table(OWNERS)?, read.open_table(UTXOS)?);
        let owner = owner(address);
        let start = match after {
            Some(outpoint) => Bound::Excluded((owner, state_key(outpoint).0)),
            None => Bound::Included((owner, [0; 32])),
        };
        let mut coins = Vec::new();
        for entry in owners.range((start, Bound::Included((owner, [0xff; 32]))))?.take(limit) {
            let key = entry?.0.value().1;
            let missing = StorageError::Damaged("the list of owners is wrong");
            coins.push(decode_utxo(utxos.get(key)?.ok_or(missing)?.value())?);
        }
        Ok(coins)
    }

    /// Runs `action` on the unspent outputs as seen from the tip.
    pub fn with_utxos<T>(&self, action: impl FnOnce(&DiskView) -> T) -> Result<T, StorageError> {
        let view = DiskView::new(self.db.begin_read()?.open_table(UTXOS)?);
        let result = action(&view);
        view.check()?;
        Ok(result)
    }

    /// What the next payments are checked against, apart from the unspent
    /// outputs.
    pub fn next_context(&self) -> SpendContext {
        let dag = self.headers.dag();
        let position = dag.placement(&dag.selected_tip()).map_or(0, |place| place.blue_score);
        SpendContext {
            network: self.genesis.network(),
            position: position + 1,
            primary_keys_enabled: true,
        }
    }

    /// The payments that `change` undid, in the order in which they had taken
    /// effect. Some may have taken effect again since.
    pub fn undone_payments(&self, change: &Change) -> Result<Vec<Transaction>, StorageError> {
        let missing = StorageError::Damaged("a block is missing");
        let mut payments = Vec::new();
        for step in change.undone.iter().rev() {
            let ids: HashSet<_> = step.payments.iter().collect();
            let Some(placement) = self.headers.dag().placement(&step.block) else {
                return Err(missing);
            };
            for id in placement.order.iter().filter(|id| **id != self.genesis.id()) {
                let Some(block) = self.block(id)? else { return Err(missing) };
                payments
                    .extend(block.payments.iter().filter(|tx| ids.contains(&tx.txid())).cloned());
            }
        }
        Ok(payments)
    }

    /// See [`ChainState::root_at`].
    pub fn root_at(&self, block: &Hash256) -> Result<Option<Hash256>, StorageError> {
        let table = self.db.begin_read()?.open_table(ROOTS)?;
        Ok(table.get(block.0)?.map(|root| Hash256(root.value())))
    }

    fn check_running(&self) -> Result<(), StorageError> {
        if self.stopped { Err(StorageError::Stopped) } else { Ok(()) }
    }

    /// Runs `action` on the stored state. If this returns an error, the
    /// transaction must not be committed.
    fn with_state<T>(
        &self,
        transaction: &WriteTransaction,
        action: impl FnOnce(&mut ChainState<DiskState>, &DiskBlocks) -> Result<T, StateError>,
    ) -> Result<T, StorageError> {
        let failure = Failure::default();
        let result = {
            let blocks = DiskBlocks::open(transaction, &failure)?;
            let store = DiskState::open(transaction, &failure)?;
            let mut state =
                ChainState::with_store(self.genesis.network(), self.genesis.id(), store);
            let result = action(&mut state, &blocks);
            state.into_store().close();
            result
        };
        // A read that failed looks like missing data to the rules, so the real
        // reason comes first.
        failure.check()?;
        result.map_err(|_| StorageError::Damaged("the balances do not fit the blocks"))
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        // If this fails, the file is still as it was at the last time.
        let _ = self.save();
    }
}

/// Saves how space in the file is used with every write. Writes take a little
/// longer, but a node can continue at once after a crash. Otherwise it would
/// have to read the whole file first, which can hold terabytes.
fn begin(db: &Database) -> Result<WriteTransaction, StorageError> {
    let mut transaction = db.begin_write()?;
    transaction.set_quick_repair(true);
    Ok(transaction)
}

fn put_contents(
    transaction: &WriteTransaction,
    id: &Hash256,
    position: u64,
    block: &Block,
) -> Result<(), StorageError> {
    if BlockTables::open(transaction)?.put(&id.0, block)? {
        let mut signed = transaction.open_table(SIGNED)?;
        let next = signed.last()?.map_or(0, |(number, _)| number.value() + 1);
        signed.insert(next, (id.0, position))?;
    }
    Ok(())
}

/// Discards the signatures of blocks more than `kept` positions behind the tip,
/// unless they are still in memory. If there are many, some are left for later.
fn discard_signatures(
    transaction: &WriteTransaction,
    dag: &BlockDag,
    kept: u64,
) -> Result<(), StorageError> {
    let tip = dag.position(&dag.selected_tip()).unwrap_or(0);
    let mut signed = transaction.open_table(SIGNED)?;
    let mut signatures = transaction.open_table(SIGNATURES)?;
    let mut bytes = 0;
    for _ in 0..DISCARD_AT_ONCE {
        if bytes >= DISCARD_BYTES_AT_ONCE {
            break;
        }
        let Some((number, id)) = signed.first()?.and_then(|(number, block)| {
            let (id, position) = block.value();
            let is_old = position < tip.saturating_sub(kept) && !dag.contains(&Hash256(id));
            is_old.then(|| (number.value(), id))
        }) else {
            break;
        };
        bytes += signatures.remove(id)?.map_or(0, |removed| removed.value().len());
        signed.remove(number)?;
    }
    Ok(())
}

fn put_header(
    transaction: &WriteTransaction,
    headers: &HeaderDag,
    id: &Hash256,
) -> Result<(), StorageError> {
    let record = headers.record(id).expect("the header was just added");
    transaction.open_table(HEADERS)?.insert(id.0, record.to_bytes().as_slice())?;
    Ok(())
}

fn extend_history(transaction: &WriteTransaction, chain: &[OldBlock]) -> Result<(), StorageError> {
    let mut history = transaction.open_table(HISTORY)?;
    let mut places = transaction.open_table(CHAIN)?;
    let mut positions = transaction.open_table(POSITIONS)?;
    let mut next = history.last()?.map_or(0, |(place, _)| place.value() + 1);
    for block in chain {
        for id in block.merged.iter().chain([&block.id]) {
            history.insert(next, id.0)?;
            next += 1;
        }
        places.insert(block.position, next - 1)?;
        positions.insert(block.id.0, block.position)?;
    }
    Ok(())
}
