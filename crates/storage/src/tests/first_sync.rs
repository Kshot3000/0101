//! A new node that starts with the unspent outputs of a recent block.

use std::collections::HashMap;

use zero1_core::state_root::{PARTS as PART_COUNT, STATE_DELAY, StateParts};

use super::*;
use crate::{
    snapshot::{KEPT, discard_old},
    tables::{CHANGED, PARTS, SNAPSHOTS},
};

type Coins = BTreeMap<OutPoint, String>;

/// The last block at or before this position is where a new node starts.
const START_AT: u64 = 2 * STATE_INTERVAL;

/// A long chain with everything that a new node may come across.
fn long() -> Chain {
    let disk = Disk::from_bytes(STORY.disk.clone(), None);
    let mut chain = open(&disk).unwrap();
    for block in &STORY.blocks {
        add(&mut chain, block).unwrap();
    }
    let mut random = Random(11);
    let mut rewards: Vec<Block> = Vec::new();
    let mut grow = |chain: &mut Chain, parents: Vec<Hash256>| {
        // Some spend new coins, and others some that are older than snapshots.
        let place = match random.below(8) {
            0 => random.below(rewards.len() + 1),
            1 => rewards.len().saturating_sub(COINBASE_MATURITY as usize + 100),
            _ => usize::MAX,
        };
        let is_ripe =
            rewards.len() > COINBASE_MATURITY as usize + 100 && place < rewards.len() - 1_100;
        let payments = if is_ripe { vec![pay(&rewards.remove(place))] } else { vec![] };
        let root = |at: &Hash256| chain.root_at(at).unwrap().unwrap_or_default();
        let block = mine_stating(chain.headers(), parents, payments, root);
        add(chain, &block).unwrap();
        let dag = chain.headers().dag();
        let position = dag.position(&dag.selected_tip()).unwrap();
        if block.payments.is_empty() && position.is_multiple_of(3) {
            rewards.push(block.clone());
        }
        block.header.id()
    };
    loop {
        let dag = chain.headers().dag();
        let tip = dag.selected_tip();
        let position = dag.position(&tip).unwrap();
        if position > START_AT + STATE_DELAY + 700 {
            break;
        }
        let parents = dag.parents_for_new_block();
        match position {
            // A rival goes back to before a snapshot after it was made.
            4_100 | 8_195 => {
                let mut rival = dag.chain_block_at(&tip, position - 9).unwrap();
                for _ in 0..12 {
                    rival = grow(&mut chain, vec![rival]);
                }
                assert_eq!(chain.headers().dag().selected_tip(), rival);
            }
            _ if position.is_multiple_of(5) => {
                grow(&mut chain, parents.clone());
                grow(&mut chain, parents);
            }
            _ => drop(grow(&mut chain, parents)),
        }
        if position.is_multiple_of(50) {
            chain.finalize().unwrap();
        }
    }
    chain.finalize().unwrap();
    chain
}

/// All blocks after genesis in the agreed order.
fn history(chain: &Chain) -> Vec<Hash256> {
    let mut ids = chain.history_after(&genesis().id(), usize::MAX).unwrap().unwrap();
    let dag = chain.headers().dag();
    let mut recent: Vec<_> = dag.selected_chain(&dag.selected_tip()).collect();
    recent.pop();
    for id in recent.iter().rev() {
        ids.extend(dag.placement(id).unwrap().order.into_iter().skip(1));
        ids.push(*id);
    }
    ids
}

/// All headers in memory at once.
fn headers_in_order(chain: &Chain, ids: &[Hash256]) -> HeaderDag {
    let mut headers = genesis().header_dag();
    for id in ids {
        headers.insert_checked(&chain.header(id).unwrap().unwrap()).unwrap();
    }
    headers
}

/// The unspent outputs as seen from some blocks, worked out in memory.
fn worked_out_at(chain: &Chain, ids: &[Hash256], at: &[Hash256]) -> HashMap<Hash256, Coins> {
    let headers = headers_in_order(chain, ids);
    let mut state = genesis().chain_state();
    at.iter()
        .map(|block| {
            state.move_to(block, headers.dag(), &Loaded(chain)).unwrap();
            let coins = state.utxos().iter();
            (*block, coins.map(|(at, entry)| (*at, format!("{entry:?}"))).collect())
        })
        .collect()
}

fn new_node(disk: &Disk) -> FirstSync {
    let db = Builder::new().create_with_backend(disk.clone()).unwrap();
    FirstSync::begin(db, genesis(), rules()).unwrap()
}

fn all_coins(chain: &Chain, block: &Hash256) -> Vec<(OutPoint, UtxoEntry)> {
    let page = chain.snapshot_coins(block, &Hash256::default(), usize::MAX).unwrap().unwrap();
    assert!(!page.more);
    page.coins
}

#[test]
fn a_new_node_needs_only_the_recent_blocks() {
    let source = long();
    let ids = history(&source);
    let headers: Vec<_> = ids.iter().map(|id| source.header(id).unwrap().unwrap()).collect();
    let now = headers.last().unwrap().timestamp_ms;

    // What the source offers is what it had at the time.
    let read = source.db.begin_read().unwrap();
    let snapshots: Vec<_> = read
        .open_table(SNAPSHOTS)
        .unwrap()
        .iter()
        .unwrap()
        .map(|entry| Hash256(entry.unwrap().1.value()))
        .collect();
    assert_eq!(snapshots.len(), 4);
    assert!(all_coins(&source, &snapshots[0]).is_empty());
    let seen = worked_out_at(&source, &ids, &snapshots);
    for block in &snapshots[1..] {
        let coins = all_coins(&source, block);
        let found: Coins = coins.iter().map(|(at, entry)| (*at, format!("{entry:?}"))).collect();
        assert!(found == seen[block]);
        let parts = source.snapshot_parts(block).unwrap().unwrap();
        assert_eq!(Some(parts.root()), source.root_at(block).unwrap());
    }
    assert!(source.snapshot_parts(&ids[0]).unwrap().is_none());
    assert!(source.snapshot_coins(&ids[0], &Hash256::default(), 1).unwrap().is_none());

    // The headers.
    let disk = Disk::default();
    let mut sync = new_node(&disk);
    for page in headers.chunks(700) {
        sync.add_headers(page.to_vec(), now).unwrap();
    }
    let dag = source.headers().dag();
    let tip = dag.selected_tip();
    assert_eq!(sync.headers().dag().selected_tip(), tip);
    assert_eq!(sync.work(), dag.placement(&tip).unwrap().blue_work);
    let sample = sync.sample();
    assert!((400..1_000).contains(&sample.len()), "{}", sample.len());
    sync.check_sample(&FreePow).unwrap();
    assert!(!sync.headers().dag().contains(&ids[0]), "old headers must leave the memory");

    // The unspent outputs, with some mistakes on the way.
    let start = sync.choose_start().unwrap();
    assert_eq!(start, snapshots[2]);
    let parts = source.snapshot_parts(&start).unwrap().unwrap();
    let mut wrong = parts.branches().to_vec();
    wrong.swap(1, 2);
    wrong[3] = StateBranch::One(Hash256([1; 32]));
    let result = sync.set_parts(StateParts::new(wrong).unwrap());
    assert!(matches!(result, Err(FirstSyncError::WrongCoins)));
    sync.set_parts(parts).unwrap();

    let mut pages = 0;
    while let Some(from) = sync.next_coins() {
        let page = source.snapshot_coins(&start, &from, 5_000).unwrap().unwrap();
        let mistakes: [fn(&mut CoinPage); 7] = [
            // Only the next page can show this one.
            |page| page.coins.last_mut().unwrap().1.created_at += 1,
            |page| page.coins = page.coins.split_off(1),
            |page| page.coins[0].1.created_at += 1,
            |page| page.coins.swap(0, 1),
            |page| page.coins.push(page.coins[0]),
            |page| page.more = !page.more,
            |page| page.coins.clear(),
        ];
        // The last page may be too short for that.
        if page.coins.len() > 1 {
            let mut bad = page.clone();
            mistakes[pages % mistakes.len()](&mut bad);
            // The mistake can be in a part that the next page completes.
            let result = match sync.add_coins(&bad) {
                Ok(()) => {
                    let from = sync.next_coins().unwrap();
                    sync.add_coins(&source.snapshot_coins(&start, &from, 20_000).unwrap().unwrap())
                }
                error => error,
            };
            assert!(matches!(result, Err(FirstSyncError::WrongCoins)), "{pages}");
            // Good parts before the mistake may stay.
            let last = state_key(&page.coins.last().unwrap().0);
            assert!(sync.next_coins().unwrap() <= last);
        }
        let from = sync.next_coins().unwrap();
        sync.add_coins(&source.snapshot_coins(&start, &from, 5_000).unwrap().unwrap()).unwrap();
        pages += 1;
    }
    assert!(pages > 12, "{pages}");

    // The block itself, and then everything after it as usual.
    let first = source.block(&start).unwrap().unwrap();
    let other = source.block(ids.last().unwrap()).unwrap().unwrap();
    assert!(matches!(sync.finish(&other), Err(FirstSyncError::WrongBlock)));
    let mut changed = (*first).clone();
    changed.coinbase.extra.push(1);
    assert!(matches!(sync.finish(&changed), Err(FirstSyncError::Contents(_))));
    sync.finish(&first).unwrap();
    drop(sync);

    let mut chain = open(&disk).unwrap();
    assert_eq!(chain.headers().dag().selected_tip(), start);
    assert_eq!(chain.headers().dag().final_block(), start);
    let found = contents(&chain);
    assert!(found.utxos == seen[&start]);
    assert_eq!(Some(found.root), source.root_at(&start).unwrap());
    let whole = headers_in_order(&source, &ids);
    let missing: Vec<_> = ids.iter().filter(|id| !chain.contains(id).unwrap()).collect();
    assert!((4_000..6_000).contains(&missing.len()), "{}", missing.len());
    // Later blocks merge some that are parallel to the start. Even if these come
    // first, and there are enough of them to outweigh the start, it stays.
    let (parallel, later): (Vec<&Hash256>, Vec<&Hash256>) =
        missing.into_iter().partition(|id| whole.dag().is_ancestor(&start, id) == Some(false));
    assert!(parallel.len() > 5, "{}", parallel.len());
    for id in &parallel {
        add(&mut chain, &source.block(id).unwrap().unwrap()).unwrap();
        assert_eq!(chain.headers().dag().selected_tip(), start);
        assert_eq!(chain.finalize().unwrap(), start);
        drop(chain);
        chain = open(&disk).unwrap();
    }
    for (n, id) in later.into_iter().enumerate() {
        add(&mut chain, &source.block(id).unwrap().unwrap()).unwrap();
        if n % 100 == 0 {
            chain.finalize().unwrap();
        }
    }
    chain.finalize().unwrap();

    // Now it knows what every other node knows.
    let (found, expected) = (contents(&chain), contents(&source));
    assert_eq!(found.tip, expected.tip);
    assert_eq!(found.root, expected.root);
    assert!(found.utxos == expected.utxos);
    assert!(history(&chain) == ids);
    assert_eq!(chain.block_count().unwrap(), ids.len() as u64);
    for (id, header) in ids.iter().zip(&headers) {
        assert!(chain.contains(id).unwrap());
        assert_eq!(chain.header(id).unwrap().as_ref(), Some(header));
        if let Some(block) = chain.block(id).unwrap() {
            assert_eq!(block, source.block(id).unwrap().unwrap());
        }
    }
    assert!(chain.block(&ids[0]).unwrap().is_none());
    // Others can start from it in turn.
    for block in &snapshots[2..] {
        assert!(all_coins(&chain, block) == all_coins(&source, block));
        assert!(chain.snapshot_parts(block).unwrap() == source.snapshot_parts(block).unwrap());
    }

    a_new_node_is_not_fooled(&source, &headers, now);
}

/// Part of the test above, because the long chain takes a while to make.
fn a_new_node_is_not_fooled(source: &Chain, headers: &[BlockHeader], now: u64) {
    let whole = || {
        let mut sync = new_node(&Disk::default());
        sync.add_headers(headers.to_vec(), now).unwrap();
        sync
    };
    // A header with a made up mining hash passes the quick check, but the sample
    // has all of the latest ones.
    let mut sync = whole();
    let mut fake = mine(sync.headers(), vec![sync.headers().dag().selected_tip()], vec![]).header;
    fake.mining_hash = Hash256([1; 32]);
    while fake.check_quickly(fake.target).is_err() {
        fake.nonce += 1;
    }
    sync.add_headers(vec![fake.clone()], now + STEP).unwrap();
    assert!(matches!(sync.check_sample(&FreePow), Err(FirstSyncError::FalseMiningHash)));

    // Everything else about a header is checked for all of them.
    let mut sync = whole();
    fake.timestamp_ms = headers[headers.len() - 200].timestamp_ms;
    while fake.check_quickly(fake.target).is_err() {
        fake.nonce += 1;
    }
    let result = sync.add_headers(vec![fake], now);
    assert!(matches!(result, Err(FirstSyncError::Header(HeaderError::TooOld))));

    // Headers next to the chain cost whoever makes them up next to nothing, and
    // most are not in the sample. So it must not matter what they state.
    let mut sync = whole();
    let dag = sync.headers().dag();
    let place = dag.placement(&dag.selected_tip()).unwrap();
    for _ in 0..1_500 {
        let parents = vec![place.selected_parent];
        let side = mine_stating(sync.headers(), parents, vec![], |_| Hash256([1; 32]));
        sync.add_headers(vec![side.header], now + STEP).unwrap();
    }
    let start = sync.choose_start().unwrap();
    sync.set_parts(source.snapshot_parts(&start).unwrap().unwrap()).unwrap();

    // If the chain itself does not agree, there is nothing to rely on.
    let mut sync = whole();
    let dag = sync.headers().dag();
    let chain: Vec<_> = dag.selected_chain(&dag.selected_tip()).collect();
    for (n, id) in chain.iter().enumerate() {
        if let Some(header) = sync.recent.get_mut(id)
            && n % 3 > 0
        {
            header.state_root = Hash256([(n % 3) as u8; 32]);
        }
    }
    assert_eq!(sync.choose_start(), None);
}

#[test]
fn a_short_chain_is_replayed() {
    let source = open(&Disk::from_bytes(STORY.disk.clone(), None)).unwrap();
    let ids = history(&source);
    let headers: Vec<_> = ids.iter().map(|id| source.header(id).unwrap().unwrap()).collect();
    let now = headers.last().unwrap().timestamp_ms;
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("new");
    for _ in 0..2 {
        // An unfinished file is of no use, except to start again.
        let mut sync = FirstSync::create(&path, genesis()).unwrap();
        sync.add_headers(headers.clone(), now).unwrap();
        assert_eq!(sync.choose_start(), None);
        assert_eq!(sync.next_coins(), None);
        drop(sync);
        assert!(matches!(Chain::open(&path, genesis()), Err(StorageError::Unfinished)));
    }
}

#[test]
fn old_snapshots_go_little_by_little() {
    let chain = open(&Disk::default()).unwrap();
    let transaction = begin(&chain.db).unwrap();
    let count = KEPT as u64 + 3;
    for number in 0..count {
        let id = [number as u8; 32];
        transaction.open_table(SNAPSHOTS).unwrap().insert(number, id).unwrap();
        transaction.open_table(PARTS).unwrap().insert(number, [].as_slice()).unwrap();
        let mut changed = transaction.open_table(CHANGED).unwrap();
        for n in 0..3_000_u64 {
            let mut key = [0xff; 32];
            key[..8].copy_from_slice(&n.to_be_bytes());
            changed.insert((number, key), [].as_slice()).unwrap();
        }
    }
    for left in [5_000, 1_000, 0, 0] {
        discard_old(&transaction).unwrap();
        for first in [
            transaction.open_table(SNAPSHOTS).unwrap().first().unwrap().unwrap().0.value(),
            transaction.open_table(PARTS).unwrap().first().unwrap().unwrap().0.value(),
        ] {
            assert_eq!(first, 3);
        }
        let changed = transaction.open_table(CHANGED).unwrap().len().unwrap();
        assert_eq!(changed, KEPT as u64 * 3_000 + left);
    }
    assert_eq!(PART_COUNT, 16 * 16 * 16);
}
