//! Starting a network from its first block.

use std::{collections::HashMap, sync::Arc};

use primitive_types::U256;
use zero1_consensus::{
    difficulty::Schedule,
    genesis::{Genesis, GenesisError},
    headers::{HeaderDag, HeaderError, KeyedPow, MAX_FUTURE_MS},
    state::{BlockSource, REWARD_INDEX},
};
use zero1_core::{
    address::Address,
    block::{BLOCK_VERSION, Block, BlockHeader, Coinbase, tx_root, witness_root},
    emission::block_reward,
    encoding::{Decode, Encode},
    hash::Hash256,
    network::Network,
    pow::PowHasher,
    transaction::OutPoint,
    utxo::UtxoView,
};

const START: u64 = 1_800_000_000_000;
/// What a four-core computer manages.
const HASHES_PER_SECOND: f64 = 1_800.0;

/// A mining hash that costs nothing.
struct FreePow;

impl KeyedPow for FreePow {
    fn pow_hash(&self, _key: &Hash256, _header: &[u8]) -> Hash256 {
        Hash256::default()
    }
}

impl PowHasher for FreePow {
    fn pow_hash(&self, _header: &[u8]) -> Hash256 {
        Hash256::default()
    }
}

struct Blocks(HashMap<Hash256, Arc<Block>>);

impl BlockSource for Blocks {
    fn block(&self, id: &Hash256) -> Option<Arc<Block>> {
        self.0.get(id).cloned()
    }
}

fn local() -> Genesis {
    Genesis::new(Network::Local, START, "").unwrap()
}

fn mine(dag: &HeaderDag, time: u64) -> Block {
    let parents = dag.dag().parents_for_new_block();
    let coinbase = Coinbase {
        address: Address::from_key_hashes(&Hash256([1; 32]), &Hash256([2; 32])),
        extra: vec![],
    };
    let mut header = BlockHeader {
        version: BLOCK_VERSION,
        target: dag.requirements(&parents).unwrap().target,
        parents,
        tx_root: tx_root(&coinbase, &[]),
        witness_root: witness_root(&[]),
        state_root: Hash256::default(),
        timestamp_ms: time,
        nonce: 0,
        mining_hash: Hash256::default(),
    };
    while header.check_quickly(header.target).is_err() {
        header.nonce += 1;
    }
    Block { header, coinbase, payments: vec![] }
}

/// If this fails, a network that is already running can no longer be joined.
#[test]
fn the_first_block_never_changes() {
    let test = Genesis::new(Network::Test, START, "an example").unwrap();
    assert_eq!(
        test.id().to_string(),
        "fe071b1d2005e265f546ec5b3128aafa927b594760fcb3e36691eb96f9179c21"
    );
    assert_eq!(
        local().id().to_string(),
        "9492562fe75f7779ca3e6e1c5c37365b1dd244c11397095ebf56fbdec39444e5"
    );
    assert_eq!(test.block().coinbase.extra, b"0101 test: an example");
    assert_eq!(Block::from_bytes(&test.block().to_bytes()).as_ref(), Ok(test.block()));
}

/// Its start has to be announced first, so that nobody has a head start.
#[test]
fn the_test_network_has_not_started() {
    assert_eq!(Genesis::test_network(), None);
}

#[test]
fn every_start_is_its_own_network() {
    let new = |network, time, note: &str| Genesis::new(network, time, note);
    let ids = [
        local().id(),
        new(Network::Test, START, "").unwrap().id(),
        new(Network::Local, START + 1, "").unwrap().id(),
        new(Network::Local, START, "x").unwrap().id(),
    ];
    for (i, id) in ids.iter().enumerate() {
        assert!(!ids[..i].contains(id));
    }
    assert_eq!(new(Network::Main, START, ""), Err(GenesisError::NotReady));
    assert_eq!(new(Network::Local, u64::MAX - 1, ""), Err(GenesisError::TooLate));
    assert!(new(Network::Test, START, &"x".repeat(117)).is_ok());
    assert_eq!(new(Network::Test, START, &"x".repeat(118)), Err(GenesisError::NoteTooLong));
}

#[test]
fn a_network_grows_from_it() {
    let genesis = local();
    let (mut dag, mut state) = (genesis.header_dag(), genesis.chain_state());
    let mut blocks = Blocks(HashMap::from([(genesis.id(), Arc::new(genesis.block().clone()))]));
    let mut first = None;
    for n in 1..=20 {
        let block = mine(&dag, START + n * 1_000);
        assert_eq!(block.check(block.header.target, &FreePow), Ok(()));
        dag.add(&block.header, START + n * 1_000, &FreePow).unwrap();
        first.get_or_insert(block.header.id());
        blocks.0.insert(block.header.id(), Arc::new(block));
        state.move_to(&dag.dag().selected_tip(), dag.dag(), &blocks).unwrap();
    }
    // Every block but the last is paid. Genesis is not.
    assert_eq!(state.utxos().len(), 19);
    let reward = OutPoint { source: first.unwrap(), index: REWARD_INDEX };
    assert_eq!(state.utxos().get(&reward).unwrap().output.amount, block_reward(0));
    let nothing = OutPoint { source: genesis.id(), index: REWARD_INDEX };
    assert!(state.utxos().get(&nothing).is_none());
}

#[test]
fn nobody_can_mine_before_the_start() {
    let mut dag = local().header_dag();
    let early = START - MAX_FUTURE_MS - 1;
    let add = |dag: &mut HeaderDag, time, now| {
        let block = mine(dag, time);
        dag.add(&block.header, now, &FreePow).map(|_| ())
    };
    assert_eq!(add(&mut dag, early, early), Err(HeaderError::TooOld));
    assert_eq!(add(&mut dag, START, early), Err(HeaderError::TooOld));
    assert_eq!(add(&mut dag, START + 1, early), Err(HeaderError::TooNew));
    assert_eq!(add(&mut dag, START + 1, START), Ok(()));
}

/// Even if only one person turns up, the test network gets going.
#[test]
fn one_computer_can_start_the_test_network() {
    let genesis = Genesis::new(Network::Test, START, "").unwrap();
    let schedule = Schedule {
        genesis_time_ms: START,
        genesis_target: genesis.block().header.target.expand().unwrap(),
        easiest_target: U256::MAX / 1_024,
    };
    // Every block takes exactly as long as it does on average.
    let mut mined = 0;
    let mut run = |now: &mut f64, seconds: f64| {
        let (end, before) = (*now + seconds, mined);
        while *now < end {
            let target = schedule.target(START + (*now * 1e3) as u64, mined);
            *now += target.work().unwrap().as_u64() as f64 / HASHES_PER_SECOND;
            mined += 1;
        }
        (mined - before) as f64 / seconds
    };
    let mut now = 0.0;
    let start = run(&mut now, 1_200.0);
    assert!(start > 0.01 && start < 0.05, "{start}");
    run(&mut now, 9_600.0);
    let later = run(&mut now, 1_200.0);
    assert!(later > 0.9 && later < 1.1, "{later}");
}
