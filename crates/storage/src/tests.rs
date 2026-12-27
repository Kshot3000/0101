mod first_sync;

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::{LazyLock, Mutex},
};

use redb::BackendError;
use zero1_consensus::{
    dag::Depths,
    state::{BlockSource, REWARD_INDEX},
};
use zero1_core::{
    amount::{Amount, COIN},
    block::{BLOCK_VERSION, BlockHeader, Coinbase, tx_root, witness_root},
    keys::{KeySet, Seed},
    network::Network,
    pow::CompactTarget,
    state_root::{STATE_INTERVAL, StateBranch, state_key, state_root},
    transaction::{KeyChoice, Transaction, TxOutput},
    utxo::UtxoView,
    validation::COINBASE_MATURITY,
};

use super::*;
use crate::{
    tables::{APPLIED, BLOCKS, TREE, decode_utxo},
    tree::update_tree,
};

const START: u64 = 1_800_000_000_000;
/// Slower than the network aims for, so that mining gets easy at once.
const STEP: u64 = 100_000;

static KEYS: LazyLock<KeySet> = LazyLock::new(|| Seed::from_bytes([1; 32]).derive(0));

/// A mining hash that costs nothing.
struct FreePow;

impl KeyedPow for FreePow {
    fn pow_hash(&self, _key: &Hash256, _header: &[u8]) -> Hash256 {
        Hash256::default()
    }
}

/// A small, repeatable random number generator (SplitMix64).
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % limit as u64) as usize
    }
}

enum Step {
    Write(usize, Vec<u8>),
    Resize(usize),
}

impl Step {
    fn apply(&self, bytes: &mut Vec<u8>) {
        match self {
            Self::Write(at, data) => {
                bytes.resize(bytes.len().max(at + data.len()), 0);
                bytes[*at..at + data.len()].copy_from_slice(data);
            }
            Self::Resize(len) => bytes.resize(*len, 0),
        }
    }
}

#[derive(Default)]
struct DiskContents {
    /// As the program sees it.
    now: Vec<u8>,
    /// What survives a power failure for certain.
    safe: Vec<u8>,
    /// What was written since. Any part of it may or may not survive.
    unsafe_steps: Vec<Step>,
    /// How many more writes work before the power fails.
    writes_left: Option<usize>,
}

/// A disk whose power can fail.
#[derive(Clone, Default)]
struct Disk(Arc<Mutex<DiskContents>>);

impl std::fmt::Debug for Disk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Disk")
    }
}

impl Disk {
    fn from_bytes(bytes: Vec<u8>, writes_left: Option<usize>) -> Self {
        let safe = bytes.clone();
        let contents = DiskContents { now: bytes, safe, writes_left, ..Default::default() };
        Self(Arc::new(Mutex::new(contents)))
    }

    /// What is left after a power failure. Of the recent writes, some are
    /// there, some are missing and some are cut short.
    fn after_power_failure(&self, random: &mut Random) -> Vec<u8> {
        let contents = self.0.lock().unwrap();
        let mut bytes = contents.safe.clone();
        for step in &contents.unsafe_steps {
            match (random.below(3), step) {
                (0, _) => {}
                (1, Step::Write(at, data)) => {
                    let len = random.below(data.len() + 1);
                    Step::Write(*at, data[..len].to_vec()).apply(&mut bytes);
                }
                _ => step.apply(&mut bytes),
            }
        }
        bytes
    }

    fn step(&self, step: Option<Step>) -> Result<(), BackendError> {
        let mut contents = self.0.lock().unwrap();
        if let Some(left) = &mut contents.writes_left {
            *left = left.checked_sub(1).ok_or(io::Error::other("the power failed"))?;
        }
        // Keeping track of what is safe takes long, so only if it matters.
        let can_fail = contents.writes_left.is_some();
        match step {
            Some(step) => {
                step.apply(&mut contents.now);
                if can_fail {
                    contents.unsafe_steps.push(step);
                }
            }
            None if !can_fail => {}
            None => {
                contents.safe = contents.now.clone();
                contents.unsafe_steps.clear();
            }
        }
        Ok(())
    }
}

impl StorageBackend for Disk {
    fn len(&self) -> Result<u64, BackendError> {
        Ok(self.0.lock().unwrap().now.len() as u64)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        let contents = self.0.lock().unwrap();
        out.copy_from_slice(&contents.now[offset as usize..][..out.len()]);
        Ok(())
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.step(Some(Step::Resize(len as usize)))
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        self.step(None)
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.step(Some(Step::Write(offset as usize, data.to_vec())))
    }
}

fn genesis() -> Genesis {
    Genesis::new(Network::Local, START, "").unwrap()
}

/// Rules by which history is final after 30 blocks.
fn rules() -> HeaderDag {
    let easiest = CompactTarget::from_target(primitive_types::U256::MAX);
    // Short enough for old headers to leave the memory in these tests.
    let depths = Depths { history: 150, ..Depths::new(25, 30) };
    HeaderDag::new(&genesis().block().header, easiest, depths).unwrap()
}

/// Opens a chain with these [`rules`].
fn open(disk: &Disk) -> Result<Chain, StorageError> {
    Chain::load(Builder::new().create_with_backend(disk.clone())?, genesis(), rules())
}

/// Mines a block for [`KEYS`] on the given parents.
fn mine(headers: &HeaderDag, parents: Vec<Hash256>, payments: Vec<Transaction>) -> Block {
    mine_stating(headers, parents, payments, |_| Hash256::default())
}

/// `root` gives the hash of the unspent outputs as seen from a block.
fn mine_stating(
    headers: &HeaderDag,
    mut parents: Vec<Hash256>,
    payments: Vec<Transaction>,
    root: impl FnOnce(&Hash256) -> Hash256,
) -> Block {
    parents.sort_unstable();
    let required = headers.requirements(&parents).unwrap();
    // Every block is different, even with the same parents.
    let extra = (headers.dag().len() as u64).to_bytes();
    let coinbase = Coinbase { address: KEYS.address(), extra };
    let mut header = BlockHeader {
        version: BLOCK_VERSION,
        tx_root: tx_root(&coinbase, &payments),
        witness_root: witness_root(&payments),
        state_root: root(&required.state_block),
        timestamp_ms: START + required.placement.blue_score * STEP,
        target: required.target,
        parents,
        nonce: 0,
        mining_hash: Hash256::default(),
    };
    while header.check_quickly(header.target).is_err() {
        header.nonce += 1;
    }
    Block { header, coinbase, payments }
}

fn add(chain: &mut Chain, block: &Block) -> Result<Change, AddError> {
    chain.add(block, block.header.timestamp_ms, &FreePow)
}

fn pay(source: &Block) -> Transaction {
    let amount = Amount::from_units(84 * COIN).unwrap();
    let spent = TxOutput { amount, address: source.coinbase.address };
    let output = TxOutput { amount: Amount::from_units(5 * COIN).unwrap(), ..spent };
    let input = OutPoint { source: source.header.id(), index: REWARD_INDEX };
    let mut payment = Transaction::payment(vec![input], vec![output; 2]);
    payment.sign(Network::Local, &[spent], &[&KEYS], KeyChoice::Primary).unwrap();
    payment
}

/// A disk with a chain on which 30 rewards can be spent, and blocks to add to
/// it: payments, forks, parallel blocks, and rivals that take over.
struct Story {
    disk: Vec<u8>,
    blocks: Vec<Block>,
}

static STORY: LazyLock<Story> = LazyLock::new(|| {
    let disk = Disk::default();
    let mut chain = open(&disk).unwrap();
    let mut rewards = Vec::new();
    for n in 0..COINBASE_MATURITY + 32 {
        let block = mine(chain.headers(), vec![chain.headers().dag().selected_tip()], vec![]);
        add(&mut chain, &block).unwrap();
        if n < 30 {
            rewards.push(block);
        }
    }
    chain.finalize().unwrap();
    drop(chain);
    let bytes = disk.0.lock().unwrap().now.clone();

    let mut chain = open(&Disk::from_bytes(bytes.clone(), None)).unwrap();
    let mut random = Random(1);
    let mut blocks: Vec<Block> = Vec::new();
    for reward in &rewards {
        // Extend the tip, a recent block or everything.
        let tip = chain.headers().dag().selected_tip();
        let parents = match random.below(4) {
            0 => chain.headers().dag().parents_for_new_block(),
            1 if blocks.len() > 5 => vec![blocks[blocks.len() - 1 - random.below(5)].header.id()],
            _ => vec![tip],
        };
        let block = mine(chain.headers(), parents, vec![pay(reward)]);
        add(&mut chain, &block).unwrap();
        blocks.push(block);
    }
    // A longer rival undoes some of it.
    let mut parent = blocks[blocks.len() - 8].header.id();
    for _ in 0..12 {
        let block = mine(chain.headers(), vec![parent], vec![]);
        parent = block.header.id();
        add(&mut chain, &block).unwrap();
        blocks.push(block);
    }
    assert_eq!(chain.headers().dag().selected_tip(), parent);
    Story { disk: bytes, blocks }
});

/// Everything in the file except how to undo blocks and what is final.
#[derive(Debug, PartialEq, Eq)]
struct Contents {
    tip: Hash256,
    blocks: u64,
    signatures: BTreeSet<[u8; 32]>,
    utxos: BTreeMap<OutPoint, String>,
    root: Hash256,
}

fn contents(chain: &Chain) -> Contents {
    let read = chain.db.begin_read().unwrap();
    let (mut utxos, mut owned) = (BTreeMap::new(), BTreeSet::new());
    for entry in read.open_table(UTXOS).unwrap().iter().unwrap() {
        let (key, value) = entry.unwrap();
        let (outpoint, entry) = decode_utxo(value.value()).unwrap();
        assert_eq!(key.value(), state_key(&outpoint).0);
        utxos.insert(outpoint, format!("{entry:?}"));
        owned.insert((owner(&entry.output.address), key.value()));
    }
    // Always checked here, because nothing else would notice a mistake in it.
    let owners = read.open_table(OWNERS).unwrap();
    assert!(owners.iter().unwrap().map(|entry| entry.unwrap().0.value()).eq(owned));
    let signatures = read.open_table(SIGNATURES).unwrap();
    let signatures: BTreeSet<_> =
        signatures.iter().unwrap().map(|entry| entry.unwrap().0.value()).collect();
    let signed = read.open_table(SIGNED).unwrap();
    let signed: Vec<_> = signed.iter().unwrap().map(|entry| entry.unwrap().1.value().0).collect();
    assert_eq!(signed.len(), signatures.len());
    assert_eq!(BTreeSet::from_iter(signed), signatures);
    let meta = read.open_table(META).unwrap();
    Contents {
        signatures,
        tip: get_meta(&meta, "tip").unwrap(),
        root: get_meta(&meta, "root").unwrap(),
        blocks: read.open_table(BLOCK_HEADERS).unwrap().iter().unwrap().count() as u64,
        utxos,
    }
}

struct Loaded<'a>(&'a Chain);

impl BlockSource for Loaded<'_> {
    fn block(&self, id: &Hash256) -> Option<Arc<Block>> {
        self.0.block(id).unwrap()
    }
}

/// The balances worked out again in memory, from all blocks.
fn worked_out(chain: &Chain) -> ChainState {
    let mut state = genesis().chain_state();
    let tip = chain.headers().dag().selected_tip();
    state.move_to(&tip, all_headers(chain).dag(), &Loaded(chain)).unwrap();
    state
}

/// The headers of all blocks on disk, put in order again from genesis.
fn all_headers(chain: &Chain) -> HeaderDag {
    let mut headers = genesis().header_dag();
    let table = chain.db.begin_read().unwrap().open_table(BLOCK_HEADERS).unwrap();
    let mut left: Vec<BlockHeader> = table
        .iter()
        .unwrap()
        .map(|entry| BlockHeader::from_bytes(entry.unwrap().1.value()).unwrap())
        .collect();
    while !left.is_empty() {
        left.retain(|header| {
            let is_ready = header.parents.iter().all(|id| headers.dag().contains(id));
            is_ready.then(|| headers.insert_checked(header).unwrap()).is_none()
        });
    }
    headers
}

fn assert_correct(chain: &Chain) {
    let state = worked_out(chain);
    let found = contents(chain);
    assert_eq!(found.tip, state.tip());
    assert_eq!(found.blocks, chain.block_count().unwrap());
    let expected = state.utxos().iter().map(|(at, entry)| (*at, format!("{entry:?}"))).collect();
    assert_eq!(found.utxos, expected);
    assert_eq!(found.root, state_root(state.utxos().iter()));
}

#[test]
fn the_disk_agrees_with_memory_after_every_block() {
    let disk = Disk::from_bytes(STORY.disk.clone(), None);
    let mut chain = open(&disk).unwrap();
    let (mut paid, mut undone) = (0, 0);
    for (i, block) in STORY.blocks.iter().enumerate() {
        let change = add(&mut chain, block).unwrap();
        paid += change.applied.iter().map(|step| step.payments.len()).sum::<usize>();
        undone += change.undone.iter().map(|step| step.payments.len()).sum::<usize>();
        assert_eq!(chain.block(&block.header.id()).unwrap().as_deref(), Some(block));
        if i % 6 == 0 {
            assert_correct(&chain);
        }
        // Closing it in between makes no difference.
        if i % 7 == 0 {
            let before = contents(&chain);
            let last_final = chain.finalize().unwrap();
            drop(chain);
            chain = open(&disk).unwrap();
            assert_eq!(contents(&chain), before);
            assert_eq!(chain.headers().dag().final_block(), last_final);
        }
    }
    assert_correct(&chain);
    assert!(paid > 20 && undone > 3, "{paid} {undone}");
    assert_ne!(chain.headers().dag().final_block(), genesis().id());
    // Final blocks need no undo records.
    let records = chain.db.begin_read().unwrap().open_table(APPLIED).unwrap();
    assert!(records.iter().unwrap().count() < 45);

    let known = worked_out(&chain);
    let (outpoint, entry) = known.utxos().iter().next().unwrap();
    assert_eq!(chain.utxo(outpoint).unwrap(), Some(*entry));
    let unknown = OutPoint { source: Hash256([9; 32]), index: 0 };
    assert!(known.utxos().get(&unknown).is_none());
    assert_eq!(chain.utxo(&unknown).unwrap(), None);
}

/// Cuts the power after any number of writes, with recent writes half done.
#[test]
fn a_power_failure_never_breaks_the_chain() {
    lose_power(None);
}

/// The same if only every few blocks are saved. Then some may be missing, but
/// what is there fits together.
#[test]
fn a_power_failure_costs_only_what_was_not_saved() {
    lose_power(Some(5));
}

fn lose_power(save_every: Option<usize>) {
    // How many blocks were added, how many of them are safe, and whether all were
    // added.
    let run = |chain: &mut Chain, blocks: &[Block]| {
        if save_every.is_some() {
            chain.save_later();
        }
        let (mut done, mut safe) = (0, 0);
        for (i, block) in blocks.iter().enumerate() {
            match add(chain, block) {
                Ok(_) => done += 1,
                Err(AddError::Storage(_)) => return (done, safe, false),
                Err(error) => panic!("{error}"),
            }
            if i % 7 == 6 && chain.finalize().is_err() {
                return (done, safe, false);
            }
            if save_every.is_none_or(|every| done % every == 0) {
                if chain.save().is_err() {
                    return (done, safe, false);
                }
                safe = done;
            }
        }
        (done, safe, true)
    };
    // What the disk must hold after each number of blocks.
    let mut chain = open(&Disk::from_bytes(STORY.disk.clone(), None)).unwrap();
    let mut expected = vec![contents(&chain)];
    for block in &STORY.blocks {
        add(&mut chain, block).unwrap();
        expected.push(contents(&chain));
    }
    drop(chain);

    let mut random = Random(7);
    let (mut failures, mut lost) = (0, 0);
    let mut writes = 0;
    loop {
        writes += 1 + random.below(12);
        let disk = Disk::from_bytes(STORY.disk.clone(), Some(writes));
        let (done, safe) = match open(&disk) {
            Ok(mut chain) => {
                let (done, safe, finished) = run(&mut chain, &STORY.blocks);
                if finished {
                    break;
                }
                // Nothing more is accepted, since memory may be ahead.
                let result = add(&mut chain, &STORY.blocks[0]);
                assert!(matches!(result, Err(AddError::Storage(StorageError::Stopped))));
                (done, safe)
            }
            Err(_) => (0, 0),
        };
        failures += 1;

        let mut chain =
            open(&Disk::from_bytes(disk.after_power_failure(&mut random), None)).unwrap();
        // Every saved block is there, and perhaps some after it, up to the one that
        // was being added.
        let found = contents(&chain);
        let last = (done + 1).min(STORY.blocks.len());
        let survived = (safe..=last).find(|count| found == expected[*count]);
        let survived = survived.expect("the chain is as it was after some block");
        if save_every.is_none() {
            assert!(survived >= done);
        }
        lost += done.saturating_sub(survived);
        assert!(run(&mut chain, &STORY.blocks[survived..]).2);
        assert_eq!(&contents(&chain), expected.last().unwrap());
    }
    assert!(failures > 50 || save_every.is_some() && failures > 20, "{failures}");
    assert_eq!(lost > 0, save_every.is_some());
}

/// Adds and removes outputs whose keys have a lot in common, and compares with
/// a tree made from nothing and with the definition.
#[test]
fn the_state_tree_follows_every_change() {
    fn definition(entries: &[([u8; 32], StateBranch)], bit: usize) -> StateBranch {
        if entries.len() < 2 {
            return entries.first().map_or(StateBranch::Empty, |(_, leaf)| *leaf);
        }
        let (left, right): (Vec<_>, Vec<_>) =
            entries.iter().partition(|(key, _)| key[bit / 8] & (128 >> (bit % 8)) == 0);
        StateBranch::join(definition(&left, bit + 1), definition(&right, bit + 1))
    }
    type Row = ((u8, [u8; 32]), Vec<u8>);
    fn rows(transaction: &WriteTransaction) -> Vec<Row> {
        let tree = transaction.open_table(TREE).unwrap();
        let rows = tree.iter().unwrap().map(|row| row.unwrap());
        rows.map(|(key, value)| (key.value(), value.value().to_vec())).collect()
    }

    let db = Builder::new().create_with_backend(Disk::default()).unwrap();
    let mut random = Random(3);
    let transaction = db.begin_write().unwrap();
    let mut utxos = transaction.open_table(UTXOS).unwrap();
    let mut known = BTreeMap::new();
    for round in 0..300 {
        // Grows at first and shrinks to nothing at the end.
        let mut changed = Vec::new();
        for _ in 0..random.below(12) {
            if random.below(300) >= round {
                let mut key = [0; 32];
                for _ in 0..random.below(4) {
                    key[[0, 1, 30, 31][random.below(4)]] = [1, 2, 16, 128][random.below(4)];
                }
                let outpoint = OutPoint { source: Hash256(key), index: round as u32 };
                let address = KEYS.address();
                let output = TxOutput { amount: Amount::from_units(1).unwrap(), address };
                let entry = UtxoEntry { output, created_at: 0, is_coinbase: false };
                utxos.insert(key, (outpoint, entry).to_bytes().as_slice()).unwrap();
                known.insert(key, StateBranch::output(&outpoint, &entry));
                changed.push(Hash256(key));
            } else if !known.is_empty() {
                let key = *known.keys().nth(random.below(known.len())).unwrap();
                utxos.remove(key).unwrap();
                known.remove(&key);
                changed.push(Hash256(key));
            }
        }
        if round == 299 {
            changed.extend(known.keys().copied().map(Hash256));
            utxos.retain(|_, _| false).unwrap();
            known.clear();
        }
        changed.sort_unstable();
        changed.dedup();
        let root = {
            let mut tree = transaction.open_table(TREE).unwrap();
            update_tree(&mut tree, &utxos, &changed).unwrap()
        };
        let entries: Vec<_> = known.iter().map(|(key, leaf)| (*key, *leaf)).collect();
        assert_eq!(root, definition(&entries, 0).hash());

        let updated = rows(&transaction);
        let all: Vec<_> = known.keys().copied().map(Hash256).collect();
        {
            let mut tree = transaction.open_table(TREE).unwrap();
            tree.retain(|_, _| false).unwrap();
            assert_eq!(update_tree(&mut tree, &utxos, &all).unwrap(), root);
        }
        assert_eq!(rows(&transaction), updated);
        assert_eq!(updated.is_empty(), known.len() < 2);
    }
}

/// A wallet can ask for the coins of an address in parts.
#[test]
fn an_address_has_its_coins() {
    let mut chain = open(&Disk::default()).unwrap();
    let (ours, theirs) = (KEYS.address(), Seed::from_bytes([9; 32]).derive(0).address());
    let mut expected = [0, 0];
    for n in 0..30 {
        let tip = chain.headers().dag().selected_tip();
        let mut block = mine(chain.headers(), vec![tip], vec![]);
        block.coinbase.address = if n % 3 == 0 { theirs } else { ours };
        block.header.tx_root = tx_root(&block.coinbase, &block.payments);
        while block.header.check_quickly(block.header.target).is_err() {
            block.header.nonce += 1;
        }
        // The last block is not merged yet, so it has not earned anything.
        expected[usize::from(n % 3 == 0)] += u64::from(n < 29);
        add(&mut chain, &block).unwrap();
    }
    for (address, count) in [(ours, expected[0]), (theirs, expected[1])] {
        let all = chain.coins_of(&address, None, 100).unwrap();
        assert_eq!(all.len() as u64, count);
        for (outpoint, entry) in &all {
            assert_eq!(entry.output.address, address);
            assert_eq!(chain.utxo(outpoint).unwrap().as_ref(), Some(entry));
        }
        let mut parts = Vec::new();
        while parts.len() < all.len() {
            let after = parts.last().map(|(outpoint, _)| *outpoint);
            let part = chain.coins_of(&address, after.as_ref(), 4).unwrap();
            assert!((1..=4).contains(&part.len()));
            parts.extend(part);
        }
        assert_eq!(parts, all);
        let last = all.last().map(|(outpoint, _)| outpoint);
        assert_eq!(chain.coins_of(&address, last, 4).unwrap(), []);
    }
}

/// The hash that later blocks must state is the one of the right moment.
#[test]
fn the_disk_gives_the_right_state_root() {
    let disk = Disk::default();
    let mut chain = Chain::open_on(disk, genesis()).unwrap();
    let mut memory = genesis().chain_state();
    let mut settled = genesis().id();
    for n in 1..=STATE_INTERVAL + 1 {
        let tip = chain.headers().dag().selected_tip();
        let block = mine(chain.headers(), vec![tip], vec![]);
        add(&mut chain, &block).unwrap();
        if n == STATE_INTERVAL {
            settled = block.header.id();
            memory.move_to(&settled, chain.headers().dag(), &Loaded(&chain)).unwrap();
        }
    }
    assert_eq!(chain.root_at(&settled).unwrap(), Some(state_root(memory.utxos().iter())));
    assert_eq!(chain.root_at(&genesis().id()).unwrap(), Some(Hash256::default()));
    assert_eq!(chain.root_at(&chain.headers().dag().selected_tip()).unwrap(), None);
}

#[test]
fn bad_blocks_leave_no_trace() {
    let mut chain = open(&Disk::from_bytes(STORY.disk.clone(), None)).unwrap();
    let before = contents(&chain);
    let good = &STORY.blocks[0];

    // Someone else's contents under a good header.
    let mut mixed = good.clone();
    mixed.payments.clear();
    let result = add(&mut chain, &mixed);
    assert!(matches!(result, Err(AddError::Contents(BlockError::TxRoot))));
    let early = good.header.timestamp_ms - 100_000;
    let result = chain.add(good, early, &FreePow);
    assert!(matches!(result, Err(AddError::Header(HeaderError::TooNew))));
    assert_eq!(contents(&chain), before);

    // The same header is still welcome with the right contents, once.
    add(&mut chain, good).unwrap();
    assert!(matches!(add(&mut chain, good), Err(AddError::Header(_))));
}

#[test]
fn a_file_belongs_to_one_program_and_one_network() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("chain");
    let mut chain = Chain::open(&path, genesis()).unwrap();
    let block = mine(chain.headers(), vec![genesis().id()], vec![]);
    add(&mut chain, &block).unwrap();
    assert!(matches!(Chain::open(&path, genesis()), Err(StorageError::Database(_))));
    drop(chain);

    let other = Genesis::new(Network::Local, START + 1, "").unwrap();
    assert!(matches!(Chain::open(&path, other), Err(StorageError::OtherNetwork)));
    let chain = Chain::open(&path, genesis()).unwrap();
    assert_eq!(chain.headers().dag().selected_tip(), block.header.id());
    assert_eq!(chain.genesis().id(), genesis().id());
}

#[test]
fn damage_is_noticed() {
    let open_after = |damage: &dyn Fn(&WriteTransaction)| {
        let disk = Disk::from_bytes(STORY.disk.clone(), None);
        let chain = open(&disk).unwrap();
        let transaction = begin(&chain.db).unwrap();
        damage(&transaction);
        transaction.commit().unwrap();
        drop(chain);
        open(&disk).map(|_| ())
    };
    assert!(open_after(&|_| ()).is_ok());
    let error = open_after(&|t| {
        drop(t.open_table(HEADERS).unwrap().remove(STORY.blocks[0].header.parents[0].0))
    });
    assert!(matches!(error, Err(StorageError::Damaged(_))));
    let error = open_after(&|t| {
        set_meta(&mut t.open_table(META).unwrap(), "tip", &genesis().id()).unwrap();
    });
    assert!(matches!(error, Err(StorageError::Damaged(_))));
    let error = open_after(&|t| {
        set_meta(&mut t.open_table(META).unwrap(), "format", &(FORMAT + 1)).unwrap();
    });
    assert!(matches!(error, Err(StorageError::OtherFormat)));

    // Balances that do not fit are found when they are used.
    let disk = Disk::from_bytes(STORY.disk.clone(), None);
    let mut chain = open(&disk).unwrap();
    let transaction = begin(&chain.db).unwrap();
    transaction.open_table(BLOCKS).unwrap().retain(|_, _| false).unwrap();
    transaction.commit().unwrap();
    let result = add(&mut chain, &STORY.blocks[0]);
    assert!(matches!(result, Err(AddError::Storage(StorageError::Damaged(_)))));

    // An output that cannot be read is not the same as one that is spent, so
    // the payment that spends it must not just be skipped.
    let disk = Disk::from_bytes(STORY.disk.clone(), None);
    let mut chain = open(&disk).unwrap();
    let transaction = begin(&chain.db).unwrap();
    {
        let mut utxos = transaction.open_table(UTXOS).unwrap();
        let keys: Vec<_> = utxos.iter().unwrap().map(|entry| entry.unwrap().0.value()).collect();
        for key in keys {
            utxos.insert(key, [7].as_slice()).unwrap();
        }
    }
    transaction.commit().unwrap();
    let result = STORY.blocks.iter().find_map(|block| add(&mut chain, block).err());
    assert!(matches!(result, Some(AddError::Storage(StorageError::Damaged(_)))));
}

/// What leaves the memory can still be listed.
#[test]
fn old_history_stays_on_disk() {
    let disk = Disk::from_bytes(STORY.disk.clone(), None);
    let mut chain = open(&disk).unwrap();
    // Two blocks at a time, which the next ones merge.
    for _ in 0..200 {
        let parents = chain.headers().dag().parents_for_new_block();
        for _ in 0..2 {
            let block = mine(chain.headers(), parents.clone(), vec![]);
            add(&mut chain, &block).unwrap();
        }
        chain.finalize().unwrap();
    }
    let count = chain.block_count().unwrap();
    assert!(count > 1_000 && chain.headers().dag().len() < 500);

    let all = all_headers(&chain);
    let tip = chain.headers().dag().selected_tip();
    let oldest = chain.headers().dag().selected_chain(&tip).last().unwrap();
    let mut old: Vec<_> = all.dag().selected_chain(&oldest).collect();
    old.reverse();
    let mut order = Vec::new();
    for id in &old[1..] {
        order.extend(all.dag().placement(id).unwrap().order.into_iter().skip(1));
        order.push(*id);
    }
    assert!(order.len() > old.len(), "some blocks must be merged");
    assert_eq!(chain.history_after(&old[0], usize::MAX).unwrap(), Some(order.clone()));
    for start in [0, 1, old.len() / 2, old.len() - 1] {
        let position = all.dag().position(&old[start]).unwrap();
        assert_eq!(chain.old_chain_block_at(position).unwrap(), old[start]);
        assert!(chain.contains(&old[start]).unwrap());
        let list = chain.history_after(&old[start], 10).unwrap().unwrap();
        let first = order.iter().position(|id| *id == old[start]).map_or(0, |at| at + 1);
        assert_eq!(list, order[first..first + list.len()]);
        if start + 1 < old.len() {
            assert!(list.len() >= 10 && old.contains(list.last().unwrap()));
        } else {
            assert!(list.is_empty());
        }
    }
    assert_eq!(chain.old_chain_block_at(u64::MAX).unwrap(), oldest);
    let merged = order.iter().find(|id| !old.contains(id)).unwrap();
    assert_eq!(chain.history_after(merged, 10).unwrap(), None);
    assert!(!chain.contains(&Hash256([9; 32])).unwrap());
    assert_eq!(chain.headers().dag().key_block(&tip, 1_000), Some(genesis().id()));
}

/// Signatures go once they are old, wherever the block is in the order, and
/// everything else stays.
#[test]
fn old_signatures_are_discarded() {
    let id = |block: &Block| block.header.id();
    let run = |kept: Option<u64>| {
        let disk = Disk::from_bytes(STORY.disk.clone(), None);
        let mut chain = open(&disk).unwrap();
        chain.keep_signatures(kept);
        for block in &STORY.blocks {
            add(&mut chain, block).unwrap();
        }
        let positions: Vec<_> =
            STORY.blocks.iter().map(|b| chain.headers().dag().position(&id(b)).unwrap()).collect();
        for n in 0..260 {
            let tip = chain.headers().dag().selected_tip();
            let block = mine(chain.headers(), vec![tip], vec![]);
            add(&mut chain, &block).unwrap();
            chain.finalize().unwrap();
            if n == 130 {
                drop(chain);
                chain = open(&disk).unwrap();
                chain.keep_signatures(kept);
            }

            let dag = chain.headers().dag();
            let tip = dag.position(&dag.selected_tip()).unwrap();
            for (block, position) in STORY.blocks.iter().zip(&positions) {
                let may_go = kept.is_some_and(|kept| position + kept < tip)
                    && !dag.contains(&id(block))
                    && !block.payments.is_empty();
                match chain.block(&id(block)).unwrap() {
                    Some(found) => assert!(*found == *block),
                    None => assert!(may_go),
                }
            }
        }
        (chain, positions)
    };

    let everything = contents(&run(None).0);
    assert_eq!(everything.signatures.len(), 30);
    let mut left = Vec::new();
    for kept in [0, 200, 280] {
        let (chain, positions) = run(Some(kept));
        let found = contents(&chain);
        let dag = chain.headers().dag();
        let tip = dag.position(&dag.selected_tip()).unwrap();
        let blocks = STORY.blocks.iter().zip(positions);
        let recent = blocks.filter(|(block, at)| !block.payments.is_empty() && at + kept >= tip);
        // A few more can be left behind a block that arrived before them.
        let extra = found.signatures.len().checked_sub(recent.count());
        assert!(extra.is_some_and(|extra| extra < 3), "{extra:?}");
        left.push(found.signatures.len());
        assert!(Contents { signatures: everything.signatures.clone(), ..found } == everything);
        for block in &STORY.blocks {
            let mut stripped = block.clone();
            stripped.payments.iter_mut().for_each(|payment| payment.witnesses.clear());
            let found = chain.block_without_signatures(&id(block)).unwrap();
            assert!(found == Some(stripped));
        }
    }
    assert!(left[..2] == [0, 0] && (1..30).contains(&left[2]), "{left:?}");
}

/// A node that starts to discard signatures does not do all at once.
#[test]
fn many_old_signatures_go_little_by_little() {
    let disk = Disk::from_bytes(STORY.disk.clone(), None);
    let chain = open(&disk).unwrap();
    let left = |transaction: &WriteTransaction| {
        let numbers = transaction.open_table(SIGNED).unwrap().len().unwrap();
        assert_eq!(numbers, transaction.open_table(SIGNATURES).unwrap().len().unwrap());
        numbers
    };
    let transaction = begin(&chain.db).unwrap();
    for n in 0..250_u64 {
        let id = Hash256([n as u8; 32]);
        put_contents(&transaction, &id, n, &STORY.blocks[0]).unwrap();
    }
    for expected in [150, 50, 0, 0] {
        discard_signatures(&transaction, chain.headers().dag(), 0).unwrap();
        assert_eq!(left(&transaction), expected);
    }

    // Signatures are read when they are removed. Doing that for many large
    // blocks would keep a slow disk busy for longer than a block takes.
    let large = vec![0; DISCARD_BYTES_AT_ONCE / 4];
    for n in 0..10_u64 {
        let id = [n as u8; 32];
        transaction.open_table(SIGNATURES).unwrap().insert(id, large.as_slice()).unwrap();
        transaction.open_table(SIGNED).unwrap().insert(n, (id, 0)).unwrap();
    }
    for expected in [6, 2, 0] {
        discard_signatures(&transaction, chain.headers().dag(), 0).unwrap();
        assert_eq!(left(&transaction), expected);
    }
}
