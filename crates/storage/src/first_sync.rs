//! Starts a new node without replaying all payments since genesis.
//!
//! 1. It takes the headers of a whole chain from another node and checks
//!    everything about them except the slow mining hash, which it checks only for
//!    a random sample. See [`zero1_consensus::sample`]. The caller compares the
//!    work of chains from several nodes and goes on with the heaviest.
//! 2. It picks a block that is final, about 12 hours old. Tens of thousands of
//!    later blocks state a hash of the unspent outputs as they were there.
//! 3. It downloads these unspent outputs, checking them part by part.
//! 4. The result is an ordinary file for [`Chain::open`], in which that block is
//!    the tip. Every block since then is fetched and checked in full as usual.
//!
//! So whoever wants to deceive a new node has to mine for real as much as
//! everyone else did, from the point where the false history starts.
//!
//! Until the last step the file is of no use. If the program stops, it has to
//! start again.
//!
//! [`Chain::open`]: crate::Chain::open

use std::{collections::HashMap, fs, io, path::Path};

use primitive_types::U256;
use redb::{Builder, Database, ReadableDatabase, ReadableTable, StorageBackend, WriteTransaction};
use thiserror::Error;
use zero1_consensus::{
    dag::{K, OldBlock},
    genesis::Genesis,
    headers::{HeaderDag, HeaderError, KeyedPow, states_true_hash},
    sample::Sample,
};
use zero1_core::{
    block::{Block, BlockError, BlockHeader, MAX_BLOCK_COINS},
    encoding::Encode,
    hash::Hash256,
    state_root::{
        PARTS, STATE_DELAY, STATE_INTERVAL, StateBranch, StateParts, part_of, part_start, state_key,
    },
    transaction::OutPoint,
    utxo::UtxoEntry,
};

use crate::{
    StorageError, begin, extend_history, put_contents,
    snapshot::CoinPage,
    tables::{
        BLOCK_HEADERS, FORMAT, HEADERS, META, OWNERS, POSITIONS, ROOTS, TREE, UTXOS, decode_utxo,
        owner, set_meta,
    },
    tree::{build_part, join_parts},
};

/// How many positions must state the unspent outputs of a block before they are
/// trusted. On the real networks there are always far more, because the block
/// must be final too.
const MIN_STATING: u64 = 600;

/// Besides payments, a block can create its reward and the fees of red blocks.
const MAX_NEW_COINS: u64 = MAX_BLOCK_COINS as u64 + 2;

#[derive(Debug, Error)]
pub enum FirstSyncError {
    /// Whoever sent these headers follows other rules or lies.
    #[error(transparent)]
    Header(#[from] HeaderError),
    #[error("a header states a false mining hash")]
    FalseMiningHash,
    #[error("these are not the unspent outputs that the blocks state")]
    WrongCoins,
    #[error("this is not the block that was asked for")]
    WrongBlock,
    #[error("the contents of the block are wrong: {0}")]
    Contents(BlockError),
    /// The file is of no use any more.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

/// The block that a new node starts with.
struct Start {
    block: Hash256,
    position: u64,
    root: Hash256,
    /// Hashes that blocks shortly after the start still state.
    old_roots: Vec<(Hash256, Hash256)>,
    /// What each part should be, once that is known.
    expected: Option<StateParts>,
    /// The parts that are complete.
    built: Vec<StateBranch>,
    /// Where to go on, unless all parts are complete.
    next: Hash256,
    coins: u64,
}

/// See the start of this file.
pub struct FirstSync {
    db: Database,
    genesis: Genesis,
    headers: HeaderDag,
    /// The headers that are in memory in full. They are written once it is clear
    /// that they are needed.
    pub(crate) recent: HashMap<Hash256, BlockHeader>,
    count: u64,
    /// Each with the key for its mining hash.
    sample: Sample<(Hash256, BlockHeader)>,
    start: Option<Start>,
}

impl FirstSync {
    /// Starts anew in a file, which is deleted first if it exists.
    pub fn create(path: impl AsRef<Path>, genesis: Genesis) -> Result<Self, StorageError> {
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(error.into());
            }
            _ => {}
        }
        let headers = genesis.header_dag();
        Self::begin(Builder::new().create(path)?, genesis, headers)
    }

    /// Like [`FirstSync::create`] for something other than a file. It must be
    /// empty.
    pub fn create_on(backend: impl StorageBackend, genesis: Genesis) -> Result<Self, StorageError> {
        let headers = genesis.header_dag();
        Self::begin(Builder::new().create_with_backend(backend)?, genesis, headers)
    }

    /// `headers` has only genesis in it.
    pub(crate) fn begin(
        db: Database,
        genesis: Genesis,
        mut headers: HeaderDag,
    ) -> Result<Self, StorageError> {
        // The start can be this much further back than the final block.
        headers.remember_more(STATE_DELAY + MIN_STATING + STATE_INTERVAL + 2 * K as u64);
        let transaction = begin(&db)?;
        let first = OldBlock { id: genesis.id(), position: 0, merged: vec![] };
        // From now on, the file cannot be mistaken for an empty one.
        extend_history(&transaction, &[first])?;
        for table in [BLOCK_HEADERS, UTXOS] {
            transaction.open_table(table)?;
        }
        transaction.commit()?;
        Ok(Self {
            db,
            genesis,
            headers,
            recent: HashMap::new(),
            count: 0,
            sample: Sample::default(),
            start: None,
        })
    }

    pub fn genesis(&self) -> Hash256 {
        self.genesis.id()
    }

    /// The headers so far. Only the most recent ones are in memory.
    pub fn headers(&self) -> &HeaderDag {
        &self.headers
    }

    /// The work of the chain so far. Of several chains, the one with the most is
    /// the real one.
    pub fn work(&self) -> U256 {
        let dag = self.headers.dag();
        dag.placement(&dag.selected_tip()).map_or(U256::zero(), |place| place.blue_work)
    }

    /// How many headers there are, on the selected chain or next to it.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Whether a block is on the selected chain.
    pub fn has_on_chain(&self, id: &Hash256) -> Result<bool, StorageError> {
        let dag = self.headers.dag();
        if let Some(position) = dag.position(id) {
            return Ok(dag.chain_block_at(&dag.selected_tip(), position) == Some(*id));
        }
        Ok(self.db.begin_read()?.open_table(POSITIONS)?.get(id.0)?.is_some())
    }

    /// Adds the next headers in the agreed order of another node, as from
    /// [`Chain::history_after`]. `now_ms` is this computer's clock.
    ///
    /// After an error the other node cannot be trusted, and neither can what it
    /// sent before.
    ///
    /// [`Chain::history_after`]: crate::Chain::history_after
    pub fn add_headers(
        &mut self,
        headers: Vec<BlockHeader>,
        now_ms: u64,
    ) -> Result<(), FirstSyncError> {
        assert!(self.start.is_none(), "the start was already chosen");
        for header in headers {
            let required = self.headers.check_all_but_hash(&header, now_ms)?;
            let placement = self.headers.insert_checked(&header)?;
            self.count += 1;

            let work = header.target.work().expect("it was checked");
            let total = placement.blue_work.saturating_add(work);
            let random = getrandom::u64().expect("the system has random numbers");
            self.sample.offer(|| (required.pow_key, header.clone()), work, total, random);
            self.recent.insert(header.id(), header);
        }
        self.forget_old()?;
        Ok(())
    }

    /// Moves old headers from memory to the disk.
    fn forget_old(&mut self) -> Result<(), StorageError> {
        self.headers.finalize();
        let Some(pruned) = self.headers.prune() else { return Ok(()) };
        let transaction = begin(&self.db)?;
        {
            let mut table = transaction.open_table(BLOCK_HEADERS)?;
            for id in &pruned.removed {
                if let Some(header) = self.recent.remove(id) {
                    table.insert(id.0, header.to_bytes().as_slice())?;
                }
            }
        }
        extend_history(&transaction, &pruned.chain)?;
        transaction.commit()?;
        Ok(())
    }

    /// The headers whose mining hash has to be checked, each with its key. Those
    /// with the same key come together, because it takes a while to get a key
    /// ready. Call this after the last header.
    pub fn sample(&self) -> Vec<(Hash256, BlockHeader)> {
        let mut sample: Vec<_> = self.sample.iter().cloned().collect();
        sample.sort_by_key(|(key, header)| (*key, header.timestamp_ms));
        sample
    }

    /// Checks the whole sample. This takes a while for a long chain, so a node
    /// may prefer to do it in several threads.
    pub fn check_sample(&self, pow: &impl KeyedPow) -> Result<(), FirstSyncError> {
        let sample = self.sample();
        let is_good = |(key, header): &(_, _)| states_true_hash(header, key, pow);
        if sample.iter().all(is_good) { Ok(()) } else { Err(FirstSyncError::FalseMiningHash) }
    }

    /// Picks the block to start with, once all headers are here and the sample
    /// is checked. `None` if the chain is too short or if most blocks don't agree
    /// on the unspent outputs. Then a node has to replay all payments.
    pub fn choose_start(&mut self) -> Option<Hash256> {
        self.start = self.find_start();
        self.start.as_ref().map(|start| start.block)
    }

    /// The block that was chosen, if any.
    pub fn start(&self) -> Option<Hash256> {
        self.start.as_ref().map(|start| start.block)
    }

    /// Whether [`FirstSync::choose_start`] would find a block.
    pub fn can_start(&self) -> bool {
        self.find_start().is_some()
    }

    fn find_start(&self) -> Option<Start> {
        let dag = self.headers.dag();
        let tip = dag.selected_tip();
        let last_final = dag.position(&dag.final_block())?;
        let last_stated = dag.position(&tip)?.checked_sub(STATE_DELAY + MIN_STATING)?;
        let position = last_final.min(last_stated) / STATE_INTERVAL * STATE_INTERVAL;
        if position == 0 {
            return None;
        }
        let block = dag.chain_block_at(&tip, position)?;
        let stated = self.stated();
        // Blocks just before the start and just after it state these.
        let parent = dag.placement(&block)?.selected_parent;
        let mut old_roots = Vec::new();
        for position in [position, position - 1] {
            let block = dag.state_block(&parent, position)?;
            let is_genesis = block == self.genesis.id();
            let root = if is_genesis { Hash256::default() } else { by_most(stated.get(&block)?)? };
            old_roots.push((block, root));
        }
        Some(Start {
            block,
            position: dag.position(&block)?,
            root: by_most(stated.get(&block)?)?,
            old_roots,
            expected: None,
            built: Vec::new(),
            next: Hash256::default(),
            coins: 0,
        })
    }

    /// How often each hash of the unspent outputs of a block is stated.
    ///
    /// Only the selected chain counts. Someone could add thousands of headers
    /// next to it with made up mining hashes. These add nothing to the work of
    /// the chain, and the sample could miss all of them.
    fn stated(&self) -> HashMap<Hash256, HashMap<Hash256, u64>> {
        let dag = self.headers.dag();
        let mut stated: HashMap<_, HashMap<_, _>> = HashMap::new();
        for id in dag.selected_chain(&dag.selected_tip()) {
            // Genesis has no header here, and states nothing.
            if let Some(header) = self.recent.get(&id)
                && let Some(position) = dag.position(&id)
                && let Some(block) = dag.state_block(&id, position)
            {
                *stated.entry(block).or_default().entry(header.state_root).or_insert(0) += 1;
            }
        }
        stated
    }

    /// Takes the hashes of the parts, see [`Chain::snapshot_parts`].
    ///
    /// [`Chain::snapshot_parts`]: crate::Chain::snapshot_parts
    pub fn set_parts(&mut self, parts: StateParts) -> Result<(), FirstSyncError> {
        let start = self.start.as_mut().expect("the start is chosen first");
        if parts.root() != start.root {
            return Err(FirstSyncError::WrongCoins);
        }
        start.expected = Some(parts);
        Ok(())
    }

    /// Whether the hashes of the parts are here.
    pub fn has_parts(&self) -> bool {
        self.start.as_ref().is_some_and(|start| start.expected.is_some())
    }

    /// Throws away the unspent outputs of a part that is not complete. If each
    /// part comes from one node only, it is clear whose fault a wrong one is.
    pub fn drop_incomplete(&mut self) -> Result<(), StorageError> {
        self.start.as_mut().map_or(Ok(()), |start| start.drop_incomplete(&self.db))
    }

    /// The key of the first unspent output that is still missing, see
    /// [`Chain::snapshot_coins`]. `None` once all are here.
    ///
    /// [`Chain::snapshot_coins`]: crate::Chain::snapshot_coins
    pub fn next_coins(&self) -> Option<Hash256> {
        self.start.as_ref().filter(|start| start.built.len() < PARTS).map(|start| start.next)
    }

    /// How many of the [`PARTS`] are complete and checked.
    pub fn parts_done(&self) -> usize {
        self.start.as_ref().map_or(0, |start| start.built.len())
    }

    /// Adds the unspent outputs from [`FirstSync::next_coins`] on.
    ///
    /// If they are wrong, everything since the last complete part is thrown
    /// away, and `next_coins` goes back to there. That may be the fault of
    /// another node, if several have sent some of it.
    pub fn add_coins(&mut self, page: &CoinPage) -> Result<(), FirstSyncError> {
        let start = self.start.as_mut().expect("the start is chosen first");
        let result = start.add_coins(&self.db, page, self.count);
        if matches!(result, Err(FirstSyncError::WrongCoins)) {
            start.drop_incomplete(&self.db)?;
        }
        result
    }

    /// Turns the file into that of an ordinary node, once all unspent outputs are
    /// here. `block` is the one from [`FirstSync::choose_start`], whose own
    /// payments are still to take effect. Afterwards the file can be opened with
    /// [`Chain::open`], once this is dropped.
    ///
    /// [`Chain::open`]: crate::Chain::open
    pub fn finish(&mut self, block: &Block) -> Result<(), FirstSyncError> {
        let start = self.start.as_ref().expect("the start is chosen first");
        let id = start.block;
        if block.header.id() != id {
            return Err(FirstSyncError::WrongBlock);
        }
        block.check_contents().map_err(FirstSyncError::Contents)?;
        let parts = StateParts::new(start.built.clone()).expect("all parts are complete");

        let transaction = begin(&self.db)?;
        if join_parts(&mut transaction.open_table(TREE).map_err(StorageError::from)?, &parts)?
            != start.root
        {
            return Err(StorageError::Damaged("the parts do not fit together").into());
        }
        self.write_end(&transaction, start, block)?;
        transaction.commit().map_err(StorageError::from)?;
        Ok(())
    }

    fn write_end(
        &self,
        transaction: &WriteTransaction,
        start: &Start,
        block: &Block,
    ) -> Result<(), StorageError> {
        let id = start.block;
        put_contents(transaction, &id, start.position, block)?;
        let mut records = transaction.open_table(HEADERS)?;
        let mut headers = transaction.open_table(BLOCK_HEADERS)?;
        for record in self.headers.records_behind(&id).expect("the start is in memory") {
            let behind = record.0.weight().1;
            records.insert(behind.0, record.to_bytes().as_slice())?;
            // Not genesis, which is never stored.
            if behind != id
                && let Some(header) = self.recent.get(&behind)
            {
                headers.insert(behind.0, header.to_bytes().as_slice())?;
            }
        }
        let mut roots = transaction.open_table(ROOTS)?;
        for (block, root) in &start.old_roots {
            roots.insert(block.0, root.0)?;
        }
        let mut meta = transaction.open_table(META)?;
        set_meta(&mut meta, "genesis", &self.genesis.id())?;
        for name in ["tip", "base", "final", "start"] {
            set_meta(&mut meta, name, &id)?;
        }
        set_meta(&mut meta, "root", &start.root)?;
        set_meta(&mut meta, "format", &FORMAT)
    }
}

/// What more than half of all blocks state.
fn by_most(stated: &HashMap<Hash256, u64>) -> Option<Hash256> {
    let (root, count) = stated.iter().max_by_key(|(_, count)| **count)?;
    (count * 2 > stated.values().sum()).then_some(*root)
}

impl Start {
    fn add_coins(
        &mut self,
        db: &Database,
        page: &CoinPage,
        blocks: u64,
    ) -> Result<(), FirstSyncError> {
        let expected = self.expected.as_ref().expect("the hashes of the parts come first");
        let keys: Vec<_> = page.coins.iter().map(|(outpoint, _)| state_key(outpoint)).collect();
        let coins = self.coins + keys.len() as u64;
        let in_order =
            keys.is_sorted_by(|a, b| a < b) && keys.first().is_none_or(|first| *first >= self.next);
        // Without a limit, someone could fill the disk before a part is complete.
        if !in_order || coins > blocks.saturating_mul(MAX_NEW_COINS) {
            return Err(FirstSyncError::WrongCoins);
        }
        let next = if page.more {
            let last = keys.last().ok_or(FirstSyncError::WrongCoins)?;
            U256::from_big_endian(&last.0).checked_add(U256::one())
        } else {
            None
        };
        // Beyond the last key there is nothing.
        let next = next.map(|next| Hash256(next.to_big_endian()));
        let complete = next.map_or(PARTS, |next| part_of(&next));

        let transaction = begin(db)?;
        let mut built = self.built.clone();
        {
            let mut utxos = transaction.open_table(UTXOS).map_err(StorageError::from)?;
            let mut owners = transaction.open_table(OWNERS).map_err(StorageError::from)?;
            for (key, coin) in keys.iter().zip(&page.coins) {
                put_coin(&mut utxos, &mut owners, key, coin)?;
            }
            let mut tree = transaction.open_table(TREE).map_err(StorageError::from)?;
            while built.len() < complete {
                let part = built.len();
                let branch = build_part(&mut tree, &utxos, part)?;
                if branch.hash() != expected.branches()[part].hash() {
                    return Err(FirstSyncError::WrongCoins);
                }
                built.push(branch);
            }
        }
        transaction.commit().map_err(StorageError::from)?;
        self.built = built;
        self.coins = coins;
        self.next = next.unwrap_or_default();
        Ok(())
    }

    fn drop_incomplete(&mut self, db: &Database) -> Result<(), StorageError> {
        self.next = part_start(self.built.len());
        let transaction = begin(db)?;
        {
            let mut utxos = transaction.open_table(UTXOS)?;
            let mut owners = transaction.open_table(OWNERS)?;
            for entry in utxos.extract_if(self.next.0.., |_, _| true)? {
                let (key, value) = entry?;
                let (_, coin) = decode_utxo(value.value())?;
                owners.remove((owner(&coin.output.address), key.value()))?;
                self.coins -= 1;
            }
        }
        transaction.commit()?;
        Ok(())
    }
}

fn put_coin(
    utxos: &mut redb::Table<[u8; 32], &'static [u8]>,
    owners: &mut redb::Table<([u8; 33], [u8; 32]), ()>,
    key: &Hash256,
    coin: &(OutPoint, UtxoEntry),
) -> Result<(), StorageError> {
    utxos.insert(key.0, coin.to_bytes().as_slice())?;
    owners.insert((owner(&coin.1.output.address), key.0), ())?;
    Ok(())
}
