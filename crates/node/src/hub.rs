//! Shares blocks and payments with other nodes and catches up with them.
//!
//! [`Hub`] does no input or output of its own. It is told what arrives and what
//! time it is, and returns what to send. So tests can run a whole network of
//! them in one thread, always in the same way.
//!
//! - **New blocks** go to everyone at once, with ids in place of payments. A node
//!   asks for the few that it does not have yet.
//! - **Catching up.** A node names some blocks on its selected chain, close
//!   together near the tip and further apart behind it. The other one answers
//!   with the ids of what comes after the newest that they share. Every node
//!   does this with each new connection, and when a new block builds on one that
//!   it does not know. Blocks are then fetched from all that have them.
//!   A node that has discarded old signatures says so when it is asked for such
//!   a block. It is of no use then, so the connection ends and others are tried.
//! - **Payments** are offered by id and fetched from one node, then from another
//!   if the first does not deliver.
//!
//! - **A first sync.** A node that is far behind does not fetch old blocks. It
//!   starts from the unspent outputs of a recent one, see [`join`].
//!
//! Nodes pass on only what they have checked. So whoever sends something that
//! can never be valid is disconnected, and so is whoever does not answer.

mod join;
mod quiet;

pub use join::{ChainFiles, Joining};

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::Arc,
};

use zero1_consensus::{
    dag::DagError,
    headers::{HeaderError, KeyedPow},
    state::Change,
};
use zero1_core::{
    block::{BLOCK_VERSION, Block, BlockHeader, Coinbase, MAX_BLOCK_BYTES, tx_root, witness_root},
    encoding::{Decode, Encode},
    hash::Hash256,
    transaction::Transaction,
    validation::TxError,
};
use zero1_pool::{Pool, PoolError};
use zero1_storage::{AddError, Chain, StorageError};

use crate::{
    hub::{
        join::{FAR_BEHIND_MS, Join, MISSES_BLOCKS_MS},
        quiet::Quiet,
    },
    message::{COINS_BYTES, MAX_IDS, Message},
};

/// How many blocks one answer lists, or somewhat more: it never stops within
/// what a chain block merges.
const PAGE: usize = 2_000;
/// How many blocks one node is asked for at a time. If this were lower, a slow
/// answer over a long distance would hold up a new node, which has millions of
/// small blocks to fetch.
const MAX_ASKED: usize = 128;
/// How many blocks fit in one request. This bounds what the answer takes up in
/// memory.
const MAX_REQUEST: usize = 16;
/// How many blocks can be on their way or wait for earlier ones. They stay in
/// memory, up to 1 MB each.
const MAX_AHEAD: usize = 256;
/// How many of those every node may have, even when others have used up the
/// limit. Otherwise a few nodes that list made up blocks could hold up the rest.
const MIN_AHEAD: usize = 32;
/// How many new blocks of one node can wait for payments. Each may hold up to
/// 1 MB, and headers are cheap to make up. Any others are fetched whole.
const MAX_PARTIAL: usize = 8;
/// How many payments one node is asked for at a time.
const MAX_ASKED_PAYMENTS: usize = 2_000;
/// After this time without an answer, another node is asked.
const RETRY_MS: u64 = 3_000;
/// It becomes longer, up to this, while blocks keep arriving twice. Otherwise a
/// slow connection would get even more to do, and stay slow.
const MAX_RETRY_MS: u64 = 15_000;
/// After this time without any answer, a node is disconnected.
const STALL_MS: u64 = 20_000;
const PING_MS: u64 = 30_000;
const SILENCE_MS: u64 = 90_000;
/// If this node hears of the time less often than this, it was busy, for example
/// with a slow disk. Then answers may be here that it has not read yet.
const BUSY_MS: u64 = 1_000;
/// Blocks that were refused get another chance after this time, because the
/// reason may have been this computer's clock, and before twice this time.
const FORGET_MS: u64 = 30_000;
/// How many ids to remember of what a node has. Forgetting them only means that
/// it may be told again.
const MAX_KNOWN: usize = 50_000;

/// Names a connection. Each needs a new one.
pub type PeerId = u64;

/// Why a node was disconnected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// It sent what does not follow the protocol.
    Unreadable,
    BadBlock,
    BadPayment,
    NoAnswer,
    /// It cannot help us to catch up. Another node may.
    NoHistory,
    BadCoins,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unreadable => "it does not follow the protocol",
            Self::BadBlock => "it sent a block that breaks the rules",
            Self::BadPayment => "it sent a payment that breaks the rules",
            Self::NoAnswer => "it does not answer",
            Self::NoHistory => "it no longer has old blocks that are missing here",
            Self::BadCoins => "it sent unspent coins that the blocks contradict",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Sends an encoded [`Message`].
    Send(PeerId, Vec<u8>),
    Disconnect(PeerId, Reason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CatchUp {
    Done,
    /// Waits for ids since this time.
    Asked(u64),
    /// Fetches the listed blocks. If there are more, this is where to go on.
    Fetching(Option<Hash256>),
}

struct Peer {
    /// Whether we started the connection. Nobody else chose these nodes.
    we_called: bool,
    /// Blocks and payments that it has.
    knows: HashSet<Hash256>,
    catch_up: CatchUp,
    /// Whether it has told us everything once.
    compared: bool,
    /// Whether to catch up once more after this time.
    again: bool,
    /// Whether blocks were added while catching up.
    gained: bool,
    /// Blocks that it has and we may not, each after those it builds on.
    listed: VecDeque<Hash256>,
    /// Blocks that it was asked for, and since when it has delivered none.
    owes: HashSet<Hash256>,
    owes_since: u64,
    /// New blocks that wait for payments from it.
    partial: HashMap<Hash256, Partial>,
    /// Payments that it was asked for.
    owes_payments: HashSet<Hash256>,
    /// Payments to offer to it.
    offers: Vec<Hash256>,
    got_pool: bool,
    /// Whether it was asked for its payments. That is allowed once.
    asked_pool: bool,
    last_sent: u64,
    last_heard: u64,
}

/// A new block of which some payments are still missing.
struct Partial {
    header: BlockHeader,
    coinbase: Coinbase,
    payments: Vec<Option<Transaction>>,
}

/// A payment that was offered.
struct Wanted {
    asked: PeerId,
    since: u64,
    others: Vec<PeerId>,
}

pub struct Hub<P> {
    chain: Chain,
    pool: Pool,
    pow: P,
    peers: BTreeMap<PeerId, Peer>,
    actions: Vec<Action>,
    /// Nodes that gave us a valid block that we did not have.
    givers: HashSet<PeerId>,
    /// Who was last asked for a block, and when.
    asked: HashMap<Hash256, (PeerId, u64)>,
    /// After which time without an answer to ask another node.
    patience_ms: u64,
    /// Blocks that arrived before those they build on.
    early: HashMap<Hash256, (PeerId, Arc<Block>)>,
    /// Blocks not to ask for again.
    refused: HashSet<Hash256>,
    /// Those refused before `refused_since`. If all were forgotten at once, the
    /// next block of a refused branch would seem to come out of nowhere, and an
    /// honest node would be blamed for it.
    refused_before: HashSet<Hash256>,
    refused_since: u64,
    wanted: HashMap<Hash256, Wanted>,
    /// When something was last done here.
    last_active: Option<u64>,
    quiet: Quiet,
    /// Where to build a new chain, if that is possible.
    files: Option<Box<dyn ChainFiles>>,
    /// Set during a first sync.
    join: Option<Join>,
    /// Whether to fetch all blocks even if they are old, because a first sync
    /// has ended or was of no use.
    replaying: bool,
}

/// Whether a block may be refused here and still be fine elsewhere.
fn is_innocent(error: &HeaderError) -> bool {
    matches!(
        error,
        HeaderError::TooNew | HeaderError::TooEasy | HeaderError::Dag(DagError::AgainstFinality)
    )
}

/// Whether an honest node would never send such a payment. It may know a newer
/// block, or have other fee rules.
fn is_fault(error: &PoolError) -> bool {
    match error {
        PoolError::Known | PoolError::FeeTooLow { .. } => false,
        PoolError::Invalid(TxError::MissingInput | TxError::ImmatureCoinbase) => false,
        PoolError::Invalid(_) => true,
    }
}

impl<P: KeyedPow> Hub<P> {
    pub fn new(chain: Chain, pool: Pool, pow: P) -> Self {
        Self {
            chain,
            pool,
            pow,
            peers: BTreeMap::new(),
            actions: Vec::new(),
            givers: HashSet::new(),
            asked: HashMap::new(),
            patience_ms: RETRY_MS,
            early: HashMap::new(),
            refused: HashSet::new(),
            refused_before: HashSet::new(),
            refused_since: 0,
            wanted: HashMap::new(),
            last_active: None,
            quiet: Quiet::default(),
            files: None,
            join: None,
            replaying: false,
        }
    }

    /// Allows the node to start from the unspent outputs of a recent block when
    /// it is far behind, instead of fetching all blocks.
    pub fn allow_first_sync(&mut self, files: Box<dyn ChainFiles>) {
        self.files = Some(files);
    }

    pub fn chain(&self) -> &Chain {
        &self.chain
    }

    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Whether most connected nodes have nothing more to offer. Before that,
    /// mining would be a waste.
    ///
    /// Only the nodes that we called count, if there are any. Otherwise someone
    /// could call us many times and never finish.
    pub fn is_caught_up(&self) -> bool {
        let we_called = self.peers.values().any(|peer| peer.we_called);
        let peers = || self.peers.values().filter(|peer| peer.we_called == we_called);
        peers().filter(|peer| peer.compared).count() * 2 > peers().count()
    }

    /// What to do now, in this order. Call this after every other call.
    ///
    /// While a lot waits to be sent to a node, nothing more should be read from
    /// it. Otherwise it could ask for blocks without end and fill the memory.
    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    /// The nodes that have given us a new block since the last call.
    pub fn take_givers(&mut self) -> HashSet<PeerId> {
        std::mem::take(&mut self.givers)
    }

    pub fn connect(
        &mut self,
        id: PeerId,
        we_called: bool,
        now_ms: u64,
    ) -> Result<(), StorageError> {
        self.excuse_others(now_ms);
        let peer = Peer {
            we_called,
            knows: HashSet::new(),
            catch_up: CatchUp::Done,
            compared: false,
            again: false,
            gained: false,
            listed: VecDeque::new(),
            owes: HashSet::new(),
            owes_since: now_ms,
            partial: HashMap::new(),
            owes_payments: HashSet::new(),
            offers: Vec::new(),
            got_pool: false,
            asked_pool: false,
            last_sent: now_ms,
            last_heard: now_ms,
        };
        self.peers.insert(id, peer);
        if self.join.is_some() || self.start_joining(FAR_BEHIND_MS, now_ms) {
            return self.go_on(now_ms);
        }
        self.start_catching_up(id, None, now_ms)
    }

    /// Call this when a connection has ended, unless the hub ended it.
    pub fn disconnect(&mut self, id: PeerId, now_ms: u64) -> Result<(), StorageError> {
        self.excuse_others(now_ms);
        self.forget(id);
        self.go_on(now_ms)
    }

    /// Handles a message. After an error the hub cannot be used any more.
    pub fn receive(&mut self, id: PeerId, data: &[u8], now_ms: u64) -> Result<(), StorageError> {
        self.excuse_others(now_ms);
        let Some(peer) = self.peers.get_mut(&id) else { return Ok(()) };
        peer.last_heard = now_ms;
        match Message::from_bytes(data) {
            Ok(message) => self.handle(id, message, now_ms)?,
            Err(_) => self.expel(id, Reason::Unreadable),
        }
        self.go_on(now_ms)
    }

    /// Call this about ten times a second.
    pub fn tick(&mut self, now_ms: u64) -> Result<(), StorageError> {
        self.excuse_others(now_ms);
        let late = |since: u64, limit: u64| now_ms.saturating_sub(since) > limit;
        let silent: Vec<PeerId> = self
            .peers
            .iter()
            .filter(|(_, peer)| {
                late(peer.last_heard, SILENCE_MS)
                    || !peer.owes.is_empty() && late(peer.owes_since, STALL_MS)
                    // The answer has to wait for the blocks before it.
                    || matches!(peer.catch_up, CatchUp::Asked(since)
                        if late(since.max(peer.owes_since), STALL_MS))
            })
            .map(|(id, _)| *id)
            .collect();
        for id in silent {
            self.expel(id, Reason::NoAnswer);
        }
        if late(self.refused_since, FORGET_MS) {
            self.refused_before = std::mem::take(&mut self.refused);
            self.refused_since = now_ms;
        }
        self.retry_payments(now_ms);
        self.offer_hidden(now_ms);
        self.check_sample();
        for id in self.peer_ids() {
            let peer = self.peers.get_mut(&id).expect("the id was just listed");
            let offers = std::mem::take(&mut peer.offers);
            let new: Vec<_> = offers.into_iter().filter(|txid| peer.learn(*txid)).collect();
            let quiet = late(peer.last_sent, PING_MS);
            for part in new.chunks(MAX_IDS) {
                self.send(id, Message::HavePayments(part.to_vec()), now_ms);
            }
            if new.is_empty() && quiet {
                self.send(id, Message::Ping, now_ms);
            }
        }
        self.go_on(now_ms)
    }

    /// Time in which this node was busy does not count against others.
    fn excuse_others(&mut self, now_ms: u64) {
        let last = self.last_active.replace(now_ms).unwrap_or(now_ms);
        let busy = now_ms.saturating_sub(last);
        if busy <= BUSY_MS {
            return;
        }
        let excuse = |since: &mut u64| *since = (*since + busy).min(now_ms);
        for peer in self.peers.values_mut() {
            excuse(&mut peer.last_heard);
            excuse(&mut peer.owes_since);
            if let CatchUp::Asked(since) = &mut peer.catch_up {
                excuse(since);
            }
        }
        self.asked.values_mut().for_each(|(_, since)| excuse(since));
        self.wanted.values_mut().for_each(|wanted| excuse(&mut wanted.since));
        if let Some(join) = &mut self.join {
            join.times().into_iter().for_each(excuse);
        }
    }

    /// Saves the blocks that came since the last time.
    pub fn save(&mut self) -> Result<(), StorageError> {
        self.chain.save()
    }

    /// Prepares a block to mine. Only the nonce and the mining hash are missing.
    pub fn next_block(&self, coinbase: Coinbase, now_ms: u64) -> Result<Block, StorageError> {
        let headers = self.chain.headers();
        let parents = headers.dag().parents_for_new_block();
        let required = headers.requirements(&parents).expect("these parents fit together");
        let ahead: Vec<Arc<Block>> = required
            .placement
            .order
            .iter()
            .filter_map(|id| self.chain.block(id).transpose())
            .collect::<Result<_, _>>()?;
        let mut payments = self.pool.choose(ahead.iter().flat_map(|block| &block.payments));
        // Otherwise the block would show that this node knew of them.
        payments.retain(|payment| !self.quiet.is_hidden(&payment.txid()));
        let header = BlockHeader {
            version: BLOCK_VERSION,
            tx_root: tx_root(&coinbase, &payments),
            witness_root: witness_root(&payments),
            // Right after genesis, the hash of nothing is not stored yet.
            state_root: self.chain.root_at(&required.state_block)?.unwrap_or_default(),
            timestamp_ms: required.timestamp(now_ms),
            target: required.target,
            parents,
            nonce: 0,
            mining_hash: Hash256::default(),
        };
        Ok(Block { header, coinbase, payments })
    }

    /// Adds a block that was mined here and tells everyone.
    pub fn submit_block(&mut self, block: Block, now_ms: u64) -> Result<(), AddError> {
        let block = Arc::new(block);
        let change = self.chain.add(&block, now_ms, &self.pow)?;
        self.follow(&change)?;
        self.announce(&block, now_ms);
        Ok(self.go_on(now_ms)?)
    }

    /// Adds a payment and offers it to everyone. Use [`Hub::submit_own_payment`] for
    /// those that were made here.
    pub fn submit_payment(
        &mut self,
        payment: Transaction,
    ) -> Result<Result<Hash256, PoolError>, StorageError> {
        let result = self.add_payment(payment)?;
        if let Ok(txid) = result {
            self.offer(txid);
        }
        Ok(result)
    }

    fn offer(&mut self, txid: Hash256) {
        self.quiet.show(&txid);
        for peer in self.peers.values_mut() {
            peer.offers.push(txid);
        }
    }

    fn add_payment(
        &mut self,
        payment: Transaction,
    ) -> Result<Result<Hash256, PoolError>, StorageError> {
        let context = self.chain.next_context();
        let pool = &mut self.pool;
        let result = self.chain.with_utxos(|utxos| pool.add(payment, utxos, &context))?;
        if let Ok(txid) = result {
            self.wanted.remove(&txid);
        }
        Ok(result)
    }

    fn handle(&mut self, id: PeerId, message: Message, now_ms: u64) -> Result<(), StorageError> {
        let message = if self.join.is_some() {
            match self.handle_joining(id, message, now_ms)? {
                Some(message) => message,
                None => return Ok(()),
            }
        } else {
            message
        };
        let peer = self.peers.get_mut(&id).expect("the caller has checked this");
        match message {
            // The program around the hub deals with the last three.
            Message::Ping
            | Message::GetPartner
            | Message::Partner { .. }
            | Message::RewardAt(_) => {}
            Message::GetHeaders { known } => {
                let (after, ids, more) = self.ids_after(&known)?;
                let headers = ids.iter().filter_map(|id| self.chain.header(id).transpose());
                let headers = headers.collect::<Result<_, _>>()?;
                self.send(id, Message::Headers { after, headers, more }, now_ms);
            }
            Message::GetParts(block) => {
                let parts = self.chain.snapshot_parts(&block)?;
                let answer =
                    parts.map_or(Message::NoCoins(block), |parts| Message::Parts { block, parts });
                self.send(id, answer, now_ms);
            }
            Message::GetCoins { block, from } => {
                let page = self.chain.snapshot_coins(&block, &from, COINS_BYTES)?;
                let answer =
                    page.map_or(Message::NoCoins(block), |page| Message::Coins { block, page });
                self.send(id, answer, now_ms);
            }
            // Late answers to what a first sync has asked.
            Message::Headers { .. }
            | Message::Parts { .. }
            | Message::Coins { .. }
            | Message::NoCoins(_) => {}
            Message::GetIds { known } => {
                let (_, ids, more) = self.ids_after(&known)?;
                self.send(id, Message::Ids { ids, more }, now_ms);
            }
            Message::Ids { ids, more } => {
                if !matches!(peer.catch_up, CatchUp::Asked(_)) || more && ids.is_empty() {
                    self.expel(id, Reason::Unreadable);
                    return Ok(());
                }
                peer.catch_up = CatchUp::Fetching(ids.last().copied().filter(|_| more));
                for block in ids {
                    peer.learn(block);
                    if !self.chain.contains(&block)? {
                        peer.listed.push_back(block);
                    }
                }
            }
            Message::GetBlocks(ids) => {
                if ids.len() > MAX_REQUEST {
                    self.expel(id, Reason::Unreadable);
                    return Ok(());
                }
                for block in ids {
                    let found = self.chain.block(&block)?;
                    let answer = found.map_or(Message::NoBlock(block), Message::Block);
                    self.send(id, answer, now_ms);
                }
            }
            Message::Block(block) => {
                // Anything that was not asked for is ignored.
                if peer.delivered(&block.header.id(), now_ms) {
                    self.learn_patience(&block.header.id());
                    self.take_block(id, block, now_ms)?;
                }
            }
            Message::NoBlock(block) => {
                let we_called = peer.we_called;
                if peer.owes.contains(&block) && !self.start_joining(MISSES_BLOCKS_MS, now_ms) {
                    // Everything after it would be missing too. If this node
                    // stayed, we would seem to have caught up with it.
                    self.expel(id, Reason::NoHistory);
                    // Others may still have it. If each such answer allowed
                    // another first sync, a few nodes could keep us from ever
                    // finishing. Those that called us count only if there are
                    // no others.
                    if !self.peers.values().any(|peer| peer.we_called || !we_called) {
                        self.replaying = false;
                    }
                }
            }
            Message::NewBlock { header, coinbase, payments } => {
                self.take_new_block(id, header, coinbase, payments, now_ms)?;
            }
            Message::GetBlockPayments { block, numbers } => {
                // Naming one twice would make the answer larger than a block.
                if !numbers.is_sorted_by(|a, b| a < b) {
                    self.expel(id, Reason::Unreadable);
                    return Ok(());
                }
                let Some(contents) = self.chain.block(&block)? else { return Ok(()) };
                let pick = |number: &u32| contents.payments.get(*number as usize).cloned();
                match numbers.iter().map(pick).collect() {
                    Some(payments) => {
                        self.send(id, Message::BlockPayments { block, payments }, now_ms);
                    }
                    None => self.expel(id, Reason::Unreadable),
                }
            }
            Message::BlockPayments { block, payments } => {
                if peer.delivered(&block, now_ms) {
                    self.learn_patience(&block);
                    self.complete(id, block, payments, now_ms)?;
                }
            }
            Message::GetPool => {
                if std::mem::replace(&mut peer.got_pool, true) {
                    self.expel(id, Reason::Unreadable);
                    return Ok(());
                }
                let ids = self.pool.iter().map(|(txid, _)| *txid);
                peer.offers.extend(ids.filter(|txid| !self.quiet.is_hidden(txid)));
            }
            Message::HavePayments(ids) => self.take_offer(id, ids, now_ms),
            Message::GetPayments(ids) => {
                for txid in ids {
                    if let Some(payment) = self.pool.get(&txid).cloned()
                        && !self.quiet.is_hidden(&txid)
                    {
                        self.send(id, Message::Payment(payment), now_ms);
                    }
                }
            }
            Message::Payment(payment) => {
                let txid = payment.txid();
                if !peer.owes_payments.remove(&txid) {
                    return Ok(());
                }
                if let Some(known) = self.pool.get(&txid) {
                    let is_hidden = self.quiet.is_hidden(&txid);
                    if is_hidden && *known != payment {
                        self.expel(id, Reason::BadPayment);
                        return Ok(());
                    }
                    self.wanted.remove(&txid);
                    if is_hidden {
                        // There is nothing to hide any more.
                        self.offer(txid);
                    }
                } else {
                    match self.submit_payment(payment)? {
                        // Others may have the real one, so they are asked next.
                        Err(error) if is_fault(&error) => self.expel(id, Reason::BadPayment),
                        _ => {
                            self.wanted.remove(&txid);
                        }
                    }
                }
            }
            Message::QuietPayment(payment) => self.take_quiet(id, payment, now_ms)?,
        }
        Ok(())
    }

    // Blocks.

    /// Whether a block is still in memory. Older ones may be listed again, but
    /// new blocks cannot build on them.
    fn is_known(&self, block: &Hash256) -> bool {
        self.chain.headers().dag().contains(block)
    }

    /// Whether a new block contradicts final history, because it builds on a
    /// block that is no longer in memory.
    fn builds_on_old(&self, parents: &[Hash256]) -> Result<bool, StorageError> {
        for parent in parents {
            if !self.is_known(parent) && self.chain.contains(parent)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn is_refused(&self, block: &Hash256) -> bool {
        self.refused.contains(block) || self.refused_before.contains(block)
    }

    /// Whether there is nothing left to do about a block.
    fn is_settled(&self, block: &Hash256) -> bool {
        self.is_known(block) || self.is_refused(block)
    }

    /// Handles a block that was announced without its payments.
    fn take_new_block(
        &mut self,
        id: PeerId,
        header: BlockHeader,
        coinbase: Coinbase,
        payments: Vec<Hash256>,
        now_ms: u64,
    ) -> Result<(), StorageError> {
        let block = header.id();
        let peer = self.peers.get_mut(&id).expect("the caller has checked this");
        peer.learn(block);
        if self.is_settled(&block)
            || self.early.contains_key(&block)
            || self.chain.contains(&block)?
            || self.builds_on_old(&header.parents)?
        {
            return Ok(());
        }
        if !header.parents.iter().all(|parent| self.is_known(parent)) {
            if self.peers[&id].catch_up == CatchUp::Done {
                self.start_catching_up(id, None, now_ms)?;
            } else if let Some(peer) = self.peers.get_mut(&id) {
                peer.again = true;
            }
            return Ok(());
        }
        // Without this, anyone could make up blocks at no cost.
        if let Err(error) = self.chain.headers().check_quickly(&header) {
            if !is_innocent(&error) {
                self.expel(id, Reason::BadBlock);
            }
            return Ok(());
        }

        // If this one does not deliver, others that have the block are asked.
        let peer = self.peers.get_mut(&id).expect("nothing has removed it");
        peer.listed.push_back(block);
        if self.asked.contains_key(&block) {
            return Ok(());
        }
        let known = || payments.iter().filter_map(|txid| self.pool.get(txid));
        let bytes: usize = known().map(|payment| payment.to_bytes().len()).sum();
        if peer.partial.len() >= MAX_PARTIAL || bytes > MAX_BLOCK_BYTES {
            // Soon it is asked for the whole block.
            return Ok(());
        }
        let payments: Vec<_> = payments.iter().map(|txid| self.pool.get(txid).cloned()).collect();
        let missing: Vec<u32> =
            (0..).zip(&payments).filter(|(_, tx)| tx.is_none()).map(|(number, _)| number).collect();
        peer.partial.insert(block, Partial { header, coinbase, payments });
        if missing.is_empty() {
            return self.complete(id, block, Vec::new(), now_ms);
        }
        self.ask(id, block, now_ms);
        self.send(id, Message::GetBlockPayments { block, numbers: missing }, now_ms);
        Ok(())
    }

    /// Puts together a new block from its parts.
    fn complete(
        &mut self,
        id: PeerId,
        block: Hash256,
        rest: Vec<Transaction>,
        now_ms: u64,
    ) -> Result<(), StorageError> {
        let peer = self.peers.get_mut(&id);
        let Some(partial) = peer.and_then(|peer| peer.partial.remove(&block)) else {
            return Ok(());
        };
        // Another node may have sent the whole block by now.
        if self.is_settled(&block) || self.early.contains_key(&block) {
            return Ok(());
        }
        let mut rest = rest.into_iter();
        let payments: Option<Vec<_>> =
            partial.payments.into_iter().map(|payment| payment.or_else(|| rest.next())).collect();
        let whole = payments
            .map(|payments| Block { header: partial.header, coinbase: partial.coinbase, payments })
            .filter(|whole| whole.check_contents().is_ok());
        if let Some(whole) = whole {
            return self.take_block(id, Arc::new(whole), now_ms);
        }
        // Someone may have signed the same payment twice, so that ours differs
        // from the one in the block. The whole block settles it.
        self.ask(id, block, now_ms);
        self.send(id, Message::GetBlocks(vec![block]), now_ms);
        Ok(())
    }

    fn take_block(
        &mut self,
        from: PeerId,
        block: Arc<Block>,
        now_ms: u64,
    ) -> Result<(), StorageError> {
        let id = block.header.id();
        self.asked.remove(&id);
        if self.is_settled(&id) {
            return Ok(());
        }
        let parents = &block.header.parents;
        if parents.iter().any(|parent| self.is_refused(parent)) {
            self.refused.insert(id);
            return Ok(());
        }
        if self.builds_on_old(parents)? {
            self.refused.insert(id);
            return Ok(());
        }
        if !parents.iter().all(|parent| self.is_known(parent)) {
            self.early.insert(id, (from, block));
            return Ok(());
        }

        match self.chain.add(&block, now_ms, &self.pow) {
            Ok(change) => {
                self.givers.insert(from);
                self.follow(&change)?;
                // While catching up, nobody needs to hear of every old block.
                match self.peers.get_mut(&from) {
                    Some(peer) if peer.catch_up != CatchUp::Done => peer.gained = true,
                    _ => self.announce(&block, now_ms),
                }
            }
            Err(AddError::Storage(error)) => return Err(error),
            // Others may have the right contents.
            Err(AddError::Contents(_)) => self.expel(from, Reason::BadBlock),
            Err(AddError::Header(error)) => {
                self.refused.insert(id);
                if !is_innocent(&error) {
                    self.expel(from, Reason::BadBlock);
                }
            }
        }
        Ok(())
    }

    /// Brings everything in line with a new tip.
    fn follow(&mut self, change: &Change) -> Result<(), StorageError> {
        let undone = self.chain.undone_payments(change)?;
        let context = self.chain.next_context();
        let pool = &mut self.pool;
        self.chain.with_utxos(|utxos| pool.update(change, undone, utxos, &context))?;
        self.finalize()
    }

    fn finalize(&mut self) -> Result<(), StorageError> {
        if self.is_caught_up() {
            self.replaying = false;
            self.chain.finalize()?;
        }
        Ok(())
    }

    fn announce(&mut self, block: &Block, now_ms: u64) {
        let id = block.header.id();
        for peer in self.peer_ids() {
            if self.peers.get_mut(&peer).is_some_and(|peer| peer.learn(id)) {
                let message = Message::NewBlock {
                    header: block.header.clone(),
                    coinbase: block.coinbase.clone(),
                    payments: block.payments.iter().map(Transaction::txid).collect(),
                };
                self.send(peer, message, now_ms);
            }
        }
    }

    fn ask(&mut self, id: PeerId, block: Hash256, now_ms: u64) {
        self.asked.insert(block, (id, now_ms));
        if let Some(peer) = self.peers.get_mut(&id) {
            if peer.owes.is_empty() {
                peer.owes_since = now_ms;
            }
            peer.owes.insert(block);
        }
    }

    /// Does what has become possible: adds blocks that waited for others, asks
    /// for more, and ends catching up where nothing is left.
    fn go_on(&mut self, now_ms: u64) -> Result<(), StorageError> {
        if self.join.is_some() {
            return self.go_on_joining(now_ms);
        }
        loop {
            while let Some(id) = self.next_early() {
                let (from, block) = self.early.remove(&id).expect("it was just found");
                self.take_block(from, block, now_ms)?;
            }
            self.request_blocks(now_ms);
            // If nothing is on its way, what these wait for will never come.
            // Whoever sent them left out the blocks they build on. A node may
            // still owe a block after the one that was asked later has gone.
            if self.early.is_empty() || !self.asked.is_empty() || self.is_owed_something() {
                break;
            }
            for (id, (from, _)) in std::mem::take(&mut self.early) {
                self.refused.insert(id);
                self.expel(from, Reason::BadBlock);
            }
        }
        for id in self.peer_ids() {
            let peer = &self.peers[&id];
            match peer.catch_up {
                CatchUp::Fetching(next) if peer.listed.is_empty() => match next {
                    Some(_) => self.start_catching_up(id, next, now_ms)?,
                    None => self.end_catching_up(id, now_ms)?,
                },
                _ => {}
            }
        }
        Ok(())
    }

    fn is_owed_something(&self) -> bool {
        let is_missing = |block| !self.is_settled(block) && !self.early.contains_key(block);
        self.peers.values().any(|peer| peer.owes.iter().any(is_missing))
    }

    fn next_early(&self) -> Option<Hash256> {
        let is_ready = |block: &Block| {
            let parents = &block.header.parents;
            parents.iter().all(|parent| self.is_known(parent))
                || parents.iter().any(|parent| self.is_refused(parent))
        };
        self.early.iter().find(|(_, (_, block))| is_ready(block)).map(|(id, _)| *id)
    }

    fn request_blocks(&mut self, now_ms: u64) {
        for id in self.peer_ids() {
            let mut listed = std::mem::take(&mut self.peers.get_mut(&id).expect("listed").listed);
            while listed.front().is_some_and(|block| self.is_settled(block)) {
                listed.pop_front();
            }
            let owes = &self.peers[&id].owes;
            let mut room = MAX_ASKED.saturating_sub(owes.len());
            let mut ahead = self.early.len() + self.asked.len();
            let mut own = owes.len() + self.early.values().filter(|(from, _)| *from == id).count();
            let mut chosen = Vec::new();
            for (place, block) in listed.iter().take(2 * MAX_AHEAD).enumerate() {
                // The first one is always allowed, since all others may wait
                // for it.
                if room == 0 || place > 0 && ahead >= MAX_AHEAD && own >= MIN_AHEAD {
                    break;
                }
                if self.is_settled(block) || self.early.contains_key(block) || owes.contains(block)
                {
                    continue;
                }
                match self.asked.get(block) {
                    Some((other, since)) if !self.is_late(*other, *since, now_ms) => continue,
                    Some(_) => {}
                    None => ahead += 1,
                }
                chosen.push(*block);
                own += 1;
                room -= 1;
            }
            self.peers.get_mut(&id).expect("listed").listed = listed;
            for part in chosen.chunks(MAX_REQUEST) {
                for block in part {
                    self.ask(id, *block, now_ms);
                }
                self.send(id, Message::GetBlocks(part.to_vec()), now_ms);
            }
        }
    }

    /// Waits longer from now on if a block arrives that another node has sent, or
    /// was asked for, in the meantime. Asking again was of no use then.
    fn learn_patience(&mut self, block: &Hash256) {
        let is_second = self.is_known(block) || self.early.contains_key(block);
        self.patience_ms = if is_second {
            (self.patience_ms * 5 / 4).min(MAX_RETRY_MS)
        } else {
            (self.patience_ms - self.patience_ms / 32).max(RETRY_MS)
        };
    }

    /// Whether to ask another node for a block. One that still delivers others
    /// gets more time.
    fn is_late(&self, asked: PeerId, since: u64, now_ms: u64) -> bool {
        let late = |since: u64, limit: u64| now_ms.saturating_sub(since) > limit;
        let is_idle =
            self.peers.get(&asked).is_none_or(|peer| late(peer.owes_since, self.patience_ms));
        late(since, self.patience_ms) && is_idle || late(since, STALL_MS)
    }

    // Catching up.

    /// `next` is where an earlier answer ended.
    fn start_catching_up(
        &mut self,
        id: PeerId,
        next: Option<Hash256>,
        now_ms: u64,
    ) -> Result<(), StorageError> {
        let known = next.into_iter().chain(self.landmarks()?).collect();
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.catch_up = CatchUp::Asked(now_ms);
        }
        self.send(id, Message::GetIds { known }, now_ms);
        Ok(())
    }

    fn end_catching_up(&mut self, id: PeerId, now_ms: u64) -> Result<(), StorageError> {
        let Some(peer) = self.peers.get_mut(&id) else { return Ok(()) };
        peer.catch_up = CatchUp::Done;
        let again = std::mem::take(&mut peer.again);
        // Over a slow connection there may always be something new, so the others
        // must not have to wait until this is really the end.
        if std::mem::take(&mut peer.gained) {
            self.announce_tips(now_ms)?;
        }
        if again {
            return self.start_catching_up(id, None, now_ms);
        }
        let Some(peer) = self.peers.get_mut(&id) else { return Ok(()) };
        peer.compared = true;
        if !std::mem::replace(&mut peer.asked_pool, true) {
            self.send(id, Message::GetPool, now_ms);
        }
        self.finalize()
    }

    /// From these, the others can catch up.
    fn announce_tips(&mut self, now_ms: u64) -> Result<(), StorageError> {
        for tip in self.chain.headers().dag().parents_for_new_block() {
            if let Some(block) = self.chain.block(&tip)? {
                self.announce(&block, now_ms);
            }
        }
        Ok(())
    }

    /// Blocks on the selected chain: the tip, those 1, 2, 4, 8 and so on
    /// positions behind it, and genesis.
    fn landmarks(&self) -> Result<Vec<Hash256>, StorageError> {
        let dag = self.chain.headers().dag();
        let tip = dag.selected_tip();
        let position = dag.position(&tip).unwrap_or(0);
        let steps = (0..u64::BITS).map(|bit| 1u64 << bit).take_while(|step| *step < position);
        let mut landmarks = vec![tip];
        for step in steps {
            landmarks.push(match dag.chain_block_at(&tip, position - step) {
                Some(block) => block,
                None => self.chain.old_chain_block_at(position - step)?,
            });
        }
        landmarks.push(self.chain.genesis().id());
        landmarks.dedup();
        Ok(landmarks)
    }

    /// Lists what comes after the first of `known` that is on the selected
    /// chain, in the agreed order. The last page ends with everything that the
    /// next block would merge. Also returns the first of `known` that was found.
    fn ids_after(&self, known: &[Hash256]) -> Result<(Hash256, Vec<Hash256>, bool), StorageError> {
        let dag = self.chain.headers().dag();
        let genesis = self.chain.genesis().id();
        let tip = dag.selected_tip();
        let mut shared = None;
        for id in known.iter().chain([&genesis]) {
            if let Some(at) = dag.position(id) {
                if dag.chain_block_at(&tip, at) == Some(*id) {
                    shared = Some((*id, at));
                    break;
                }
            } else if let Some(ids) = self.chain.history_after(id, PAGE)? {
                return Ok((*id, ids, true));
            }
        }
        let (start, at) = shared.expect("genesis is in memory or in the history");

        // Every chain block is at least one position after the one before it.
        let end = dag.chain_block_at(&tip, at + PAGE as u64).unwrap_or(tip);
        let mut chain: Vec<_> = dag.selected_chain(&end).take_while(|id| *id != start).collect();
        chain.reverse();
        let mut ids = Vec::new();
        for id in &chain {
            let order = dag.placement(id).map_or(Vec::new(), |place| place.order);
            // The first one is the chain block before, which is listed already.
            ids.extend(order.into_iter().skip(1));
            ids.push(*id);
            if ids.len() >= PAGE {
                break;
            }
        }
        let more = ids.last().copied().unwrap_or(start) != tip;
        if !more {
            let next = dag.place(&dag.parents_for_new_block()).expect("these fit together");
            ids.extend(next.order.into_iter().skip(1));
        }
        Ok((start, ids, more))
    }

    // Payments.

    fn take_offer(&mut self, id: PeerId, ids: Vec<Hash256>, now_ms: u64) {
        let Some(peer) = self.peers.get_mut(&id) else { return };
        // They may spend what is created in blocks that are still missing. The
        // other node is asked for all of its payments afterwards.
        if !peer.compared {
            return;
        }
        let mut chosen = Vec::new();
        for txid in ids {
            peer.learn(txid);
            // Not to ask for a hidden one would show that it is here.
            if self.pool.get(&txid).is_some() && !self.quiet.is_hidden(&txid) {
                continue;
            }
            if let Some(wanted) = self.wanted.get_mut(&txid) {
                if !wanted.others.contains(&id) {
                    wanted.others.push(id);
                }
            } else if peer.owes_payments.len() < MAX_ASKED_PAYMENTS {
                peer.owes_payments.insert(txid);
                self.wanted.insert(txid, Wanted { asked: id, since: now_ms, others: vec![] });
                chosen.push(txid);
            }
        }
        if !chosen.is_empty() {
            self.send(id, Message::GetPayments(chosen), now_ms);
        }
    }

    /// Asks someone else for payments that were not delivered.
    fn retry_payments(&mut self, now_ms: u64) {
        let mut requests: BTreeMap<PeerId, Vec<Hash256>> = BTreeMap::new();
        self.wanted.retain(|txid, wanted| {
            if now_ms.saturating_sub(wanted.since) <= RETRY_MS {
                return true;
            }
            if let Some(peer) = self.peers.get_mut(&wanted.asked) {
                peer.owes_payments.remove(txid);
            }
            while let Some(next) = wanted.others.pop() {
                let Some(peer) = self.peers.get_mut(&next) else { continue };
                if peer.owes_payments.len() < MAX_ASKED_PAYMENTS {
                    peer.owes_payments.insert(*txid);
                    (wanted.asked, wanted.since) = (next, now_ms);
                    requests.entry(next).or_default().push(*txid);
                    return true;
                }
            }
            false
        });
        for (id, ids) in requests {
            for part in ids.chunks(MAX_IDS) {
                self.send(id, Message::GetPayments(part.to_vec()), now_ms);
            }
        }
    }

    // Connections.

    fn peer_ids(&self) -> Vec<PeerId> {
        self.peers.keys().copied().collect()
    }

    fn send(&mut self, id: PeerId, message: Message, now_ms: u64) {
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.last_sent = now_ms;
            self.actions.push(Action::Send(id, message.to_bytes()));
        }
    }

    fn expel(&mut self, id: PeerId, reason: Reason) {
        if self.forget(id) {
            self.actions.push(Action::Disconnect(id, reason));
        }
    }

    fn forget(&mut self, id: PeerId) -> bool {
        // Others can now be asked for what this one still owed.
        self.asked.retain(|_, (asked, _)| *asked != id);
        self.early.retain(|_, (from, _)| *from != id);
        for wanted in self.wanted.values_mut().filter(|wanted| wanted.asked == id) {
            wanted.since = 0;
        }
        self.quiet.forget_peer(id);
        self.peers.remove(&id).is_some()
    }
}

impl Peer {
    /// Remembers that it has a block or payment. Returns whether that is news.
    fn learn(&mut self, id: Hash256) -> bool {
        if self.knows.len() >= MAX_KNOWN {
            self.knows.clear();
        }
        self.knows.insert(id)
    }

    /// Notes that a block has arrived. Returns whether it was asked for.
    fn delivered(&mut self, block: &Hash256, now_ms: u64) -> bool {
        let was_asked = self.owes.remove(block);
        if was_asked {
            self.owes_since = now_ms;
        }
        was_asked
    }
}
