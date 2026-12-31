//! How a node that is far behind joins the network, see
//! [`zero1_storage::FirstSync`].
//!
//! It takes the headers of the whole chain from one node. Then it asks the
//! others whether they are on the same chain. If one is not, it takes the
//! headers from that one too, and goes on with the chain that took more work.
//! Next come the unspent outputs of a block that is about 12 hours old. If the
//! node that sends them fails, another one goes on. In the end it asks nodes that
//! it has met since then about their chains too. Then the new chain replaces the
//! old one, and the node catches up from there as usual.
//!
//! The headers of a year can take hours, and a busy node may end the connection
//! before that to make room for someone else. So another node goes on with what
//! is here. If the result is bad, nobody knows whose fault it is, and everything
//! comes from one node again.
//!
//! If the chain is too short for this, or no other node can help, the node
//! fetches all blocks instead.

use std::{collections::HashSet, mem};

use serde::{Deserialize, Serialize};
use zero1_consensus::headers::{HeaderError, KeyedPow, states_true_hash};
use zero1_core::{block::BlockHeader, encoding::Encode, hash::Hash256, state_root::PARTS};
use zero1_pool::Pool;
use zero1_storage::{Chain, FirstSync, FirstSyncError, StorageError};

use super::{CatchUp, Hub, PeerId, Reason, STALL_MS, is_innocent};
use crate::message::Message;

/// A node whose tip is older than this joins anew. The unspent outputs it can
/// get are 12 to 13 hours old, so for much less it would gain little. Other
/// nodes keep signatures for at least a day, so until then it can catch up.
const FAR_BEHIND_MS: u64 = 20 * 60 * 60 * 1_000;
/// Nodes that have joined themselves have no blocks from before their start. If
/// another node misses one, this much is enough to join anew. The start is then
/// still ahead of it.
const MISSES_BLOCKS_MS: u64 = 14 * 60 * 60 * 1_000;
/// Without any new block for this long, a node was off or had no connections. What comes
/// right after that may be only its own.
const SLEEP_MS: u64 = 60 * 60 * 1_000;
/// How long to wait for more nodes to compare with.
const WAIT_MS: u64 = 10_000;
/// If the tip of a chain is older than this and another node has much more, the
/// chain ends too early to start from. Whoever sent it is behind, or left out the
/// rest.
const STALE_MS: u64 = 2 * 60 * 60 * 1_000;
/// How many mining hashes to check at a time. Each takes about 20 milliseconds,
/// and the node cannot do anything else meanwhile.
const CHECK_AT_ONCE: usize = 4;
/// Headers next to the chain are cheap to make up, because the sample may miss
/// them. So there may be only this many for each position, and
/// [`SPARE_HEADERS`] more. Among honest miners, nearly every block counts as a
/// position.
const HEADERS_PER_POSITION: u64 = 4;
const SPARE_HEADERS: u64 = 10_000;
/// A node may send this much of one part of the unspent outputs before the part
/// is complete and can be checked. There are 4,096 parts, so an honest one would
/// be that large only if all of them took up terabytes.
const MAX_UNCHECKED_BYTES: usize = 1_000_000_000;

/// Where new chains are built.
pub trait ChainFiles: Send {
    /// Starts a new chain in one of two places, 0 or 1. What was there is
    /// deleted.
    fn create(&mut self, place: usize) -> Result<FirstSync, StorageError>;
    /// Opens a finished chain, which takes the place of the node's own. Both are
    /// closed already.
    fn replace(&mut self, place: usize) -> Result<Chain, StorageError>;
}

/// How far a first sync is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Joining {
    /// Fetches and checks headers. So many are here.
    Headers(u64),
    /// Fetches the unspent outputs. This many percent are here.
    Coins(u8),
}

struct Candidate {
    sync: FirstSync,
    place: usize,
    /// Whether it is long enough to start from its unspent outputs.
    can_start: bool,
    is_finished: bool,
    /// Whether some of the headers came from a node that is gone.
    is_mixed: bool,
}

pub(super) struct Join {
    since: u64,
    /// Nodes whose chain is known, or that failed to send it.
    consulted: HashSet<PeerId>,
    /// The chain with the most work so far.
    best: Option<Candidate>,
    /// Headers from a node that was gone before it had sent all.
    partial: Option<Candidate>,
    step: Step,
}

enum Step {
    /// Finds out what to do next.
    Choose,
    /// Asked a node whether it is on the best chain.
    Compare { peer: PeerId, since: u64 },
    /// Fetches the headers of a new chain.
    Headers { peer: PeerId, since: u64, new: Candidate },
    /// Checks the mining hashes of a sample of them.
    Sample { peer: PeerId, new: Candidate, left: Vec<(Hash256, BlockHeader)> },
    /// Fetches everything else for the best chain.
    Fetch(Fetch),
}

impl Join {
    /// Since when it waits for others.
    pub(super) fn times(&mut self) -> Vec<&mut u64> {
        let mut times = vec![&mut self.since];
        match &mut self.step {
            Step::Compare { since, .. } | Step::Headers { since, .. } => times.push(since),
            Step::Fetch(fetch) => times.extend(&mut fetch.waits_since),
            Step::Choose | Step::Sample { .. } => {}
        }
        times
    }
}

#[derive(Default)]
struct Fetch {
    source: Option<PeerId>,
    /// Since when it has owed an answer.
    waits_since: Option<u64>,
    /// Nodes that cannot help.
    failed: HashSet<PeerId>,
    unchecked_bytes: usize,
}

impl<P: KeyedPow> Hub<P> {
    /// How far the first sync is, if there is one going on.
    pub fn joining(&self) -> Option<Joining> {
        let join = self.join.as_ref()?;
        let count = |candidate: &Candidate| Joining::Headers(candidate.sync.count());
        Some(match (&join.step, &join.best) {
            (Step::Fetch(_), Some(best)) => {
                Joining::Coins((best.sync.parts_done() * 100 / PARTS) as u8)
            }
            (Step::Headers { new, .. } | Step::Sample { new, .. }, _) => count(new),
            (_, best) => {
                let known = join.partial.as_ref().or(best.as_ref());
                known.map_or(Joining::Headers(0), count)
            }
        })
    }

    /// Starts a first sync if the node connects to another one and is far behind. Returns
    /// whether it did.
    pub(super) fn join_if_far_behind(&mut self, now_ms: u64) -> bool {
        let headers = self.chain.headers();
        let time = headers.timestamp(&headers.dag().selected_tip()).unwrap_or(0);
        self.join_if_older(time, FAR_BEHIND_MS, now_ms)
    }

    /// The same if another node lacks a block that this one needs. That says more than
    /// the age of the newest block here: after a long sleep, or if this is the first node
    /// of its network, it may have mined a few before it found the others.
    pub(super) fn join_if_blocks_are_missing(&mut self, now_ms: u64) -> bool {
        self.join_if_older(self.time_before_sleep(), MISSES_BLOCKS_MS, now_ms)
    }

    /// When the last block came before this node was off for a while, or the newest one if
    /// it was not. The age of a block that others name proves nothing, but these are ours.
    fn time_before_sleep(&self) -> u64 {
        let headers = self.chain.headers();
        let tip = headers.dag().selected_tip();
        let chain = headers.dag().selected_chain(&tip);
        let times: Vec<_> = chain.filter_map(|id| headers.timestamp(&id)).collect();
        let before = times.windows(2).find(|pair| pair[0].saturating_sub(pair[1]) >= SLEEP_MS);
        before.map(|pair| pair[1]).or(times.first().copied()).unwrap_or(0)
    }

    fn join_if_older(&mut self, time: u64, behind_ms: u64, now_ms: u64) -> bool {
        if self.files.is_none() || self.replaying || now_ms.saturating_sub(time) < behind_ms {
            return false;
        }
        self.reset_peers();
        let (consulted, step) = (HashSet::new(), Step::Choose);
        self.join = Some(Join { since: now_ms, consulted, best: None, partial: None, step });
        true
    }

    /// Forgets what was asked for while catching up.
    fn reset_peers(&mut self) {
        self.asked.clear();
        self.early.clear();
        self.wanted.clear();
        for peer in self.peers.values_mut() {
            peer.catch_up = CatchUp::Done;
            (peer.compared, peer.again, peer.gained) = (false, false, false);
            peer.listed.clear();
            peer.owes.clear();
            peer.partial.clear();
            peer.owes_payments.clear();
        }
    }

    /// After a first sync, or if there cannot be one: catches up as usual.
    fn catch_up_as_usual(&mut self, now_ms: u64) -> Result<(), StorageError> {
        self.replaying = true;
        self.reset_peers();
        for id in self.peer_ids() {
            self.start_catching_up(id, None, now_ms)?;
        }
        Ok(())
    }

    /// Does what has become possible in a first sync.
    pub(super) fn go_on_joining(&mut self, now_ms: u64) -> Result<(), StorageError> {
        let Some(mut join) = self.join.take() else { return Ok(()) };
        let late = |since: u64, limit: u64| now_ms.saturating_sub(since) > limit;
        loop {
            match &mut join.step {
                Step::Choose => {
                    if let Some(peer) = self.next_to_consult(&join.consulted) {
                        join.consulted.insert(peer);
                        match &join.best {
                            None => self.fetch_headers(&mut join, peer, now_ms)?,
                            Some(best) => {
                                let known = landmarks(&best.sync);
                                self.send(peer, Message::GetHeaders { known }, now_ms);
                                join.step = Step::Compare { peer, since: now_ms };
                            }
                        }
                        break;
                    }
                    // Soon there may be a node that can help more.
                    let is_early = !late(join.since, WAIT_MS) && !self.peers.is_empty();
                    if join.partial.is_some() && (is_early || self.peers.is_empty()) {
                        break;
                    }
                    let Some(best) = &mut join.best else {
                        // The next connection starts all of this again.
                        if self.peers.is_empty() {
                            return Ok(());
                        }
                        return self.catch_up_as_usual(now_ms);
                    };
                    if is_early {
                        break;
                    }
                    if !best.is_finished
                        && (!best.can_start || !self.choose_start(&mut best.sync)?)
                    {
                        return self.catch_up_as_usual(now_ms);
                    }
                    join.step = Step::Fetch(Fetch::default());
                }
                Step::Compare { peer, since } | Step::Headers { peer, since, .. } => {
                    if self.peers.contains_key(peer) {
                        if !late(*since, STALL_MS) {
                            break;
                        }
                        self.expel(*peer, Reason::NoAnswer);
                    }
                    if let Step::Headers { mut new, .. } =
                        mem::replace(&mut join.step, Step::Choose)
                        && new.sync.count() > 0
                    {
                        new.is_mixed = true;
                        join.partial = Some(new);
                        // Someone else may come soon.
                        join.since = now_ms;
                    }
                }
                Step::Sample { .. } => break,
                Step::Fetch(fetch) => {
                    let best = join.best.as_mut().expect("this is about the best chain");
                    if best.is_finished {
                        // From now on, the start is final. So this is the last
                        // moment to hear of a better chain from nodes that came
                        // later.
                        if self.next_to_consult(&join.consulted).is_some() {
                            join.step = Step::Choose;
                            continue;
                        }
                        let place = best.place;
                        drop(join);
                        self.replace_chain(place)?;
                        return self.catch_up_as_usual(now_ms);
                    }
                    let source = fetch
                        .source
                        .filter(|id| self.peers.contains_key(id) && !fetch.failed.contains(id));
                    let Some(source) = source else {
                        let mut others = self.peers.keys().filter(|id| !fetch.failed.contains(id));
                        let Some(next) = others.next().copied() else {
                            if self.peers.is_empty() {
                                break;
                            }
                            return self.catch_up_as_usual(now_ms);
                        };
                        // From now on, all mistakes are those of the next one.
                        best.sync.drop_incomplete()?;
                        (fetch.source, fetch.waits_since) = (Some(next), None);
                        fetch.unchecked_bytes = 0;
                        continue;
                    };
                    if let Some(since) = fetch.waits_since {
                        if !late(since, STALL_MS) {
                            break;
                        }
                        self.expel(source, Reason::NoAnswer);
                        continue;
                    }
                    let block = best.sync.start().expect("it was chosen");
                    let question = if !best.sync.has_parts() {
                        Message::GetParts(block)
                    } else if let Some(from) = best.sync.next_coins() {
                        Message::GetCoins { block, from }
                    } else {
                        Message::GetBlocks(vec![block])
                    };
                    fetch.waits_since = Some(now_ms);
                    self.send(source, question, now_ms);
                    break;
                }
            }
        }
        self.join = Some(join);
        Ok(())
    }

    /// Only the nodes that we called count, if there are any, because nobody
    /// else chose them.
    fn next_to_consult(&self, consulted: &HashSet<PeerId>) -> Option<PeerId> {
        let we_called = self.peers.values().any(|peer| peer.we_called);
        let mut peers = self.peers.iter().filter(|(_, peer)| peer.we_called == we_called);
        peers.find(|(id, _)| !consulted.contains(id)).map(|(id, _)| *id)
    }

    /// Picks the block to start with. Returns false if this chain is of no use:
    /// it contradicts what is final here, or the node has got further already.
    fn choose_start(&self, sync: &mut FirstSync) -> Result<bool, StorageError> {
        let dag = self.chain.headers().dag();
        let is_ours = sync.has_on_chain(&dag.final_block())?;
        let Some(start) = sync.choose_start().filter(|_| is_ours) else { return Ok(false) };
        Ok(sync.headers().dag().position(&start) > dag.position(&dag.selected_tip()))
    }

    /// Puts a finished chain in place of the old one.
    fn replace_chain(&mut self, place: usize) -> Result<(), StorageError> {
        // An empty one takes its place for a moment, so that its file is closed.
        let empty = Chain::in_memory(self.chain.genesis().clone())?;
        drop(mem::replace(&mut self.chain, empty));
        let files = self.files.as_mut().expect("a first sync needs them");
        self.chain = files.replace(place)?;
        // These were checked against the old chain. Wallets send theirs again.
        self.pool = Pool::new(*self.pool.limits());
        self.refused.clear();
        self.refused_before.clear();
        Ok(())
    }

    /// Takes a new chain from a node, starting with genesis or with what another
    /// one has sent before it was gone.
    fn fetch_headers(
        &mut self,
        join: &mut Join,
        peer: PeerId,
        now_ms: u64,
    ) -> Result<(), StorageError> {
        let new = match join.partial.take() {
            Some(partial) => partial,
            None => {
                let place = join.best.as_ref().map_or(0, |best| 1 - best.place);
                let files = self.files.as_mut().expect("a first sync needs them");
                let sync = files.create(place)?;
                Candidate { sync, place, can_start: false, is_finished: false, is_mixed: false }
            }
        };
        self.send(peer, Message::GetHeaders { known: landmarks(&new.sync) }, now_ms);
        join.step = Step::Headers { peer, since: now_ms, new };
        Ok(())
    }

    /// Handles what belongs to the first sync and ignores other news. Returns
    /// messages to handle as usual.
    pub(super) fn handle_joining(
        &mut self,
        id: PeerId,
        message: Message,
        now_ms: u64,
    ) -> Result<Option<Message>, StorageError> {
        let mut join = self.join.take().expect("the caller has checked this");
        let mut other = None;
        match message {
            Message::Headers { after, headers, more } => {
                self.take_headers(&mut join, id, after, headers, more, now_ms)?;
            }
            Message::Parts { .. }
            | Message::Coins { .. }
            | Message::NoCoins(_)
            | Message::Block(_)
            | Message::NoBlock(_) => self.take_fetched(&mut join, id, message)?,
            Message::Ids { .. }
            | Message::NewBlock { .. }
            | Message::BlockPayments { .. }
            | Message::HavePayments(_)
            | Message::Payment(_) => {}
            question => other = Some(question),
        }
        self.join = Some(join);
        Ok(other)
    }

    fn take_headers(
        &mut self,
        join: &mut Join,
        id: PeerId,
        after: Hash256,
        headers: Vec<BlockHeader>,
        more: bool,
        now_ms: u64,
    ) -> Result<(), StorageError> {
        match mem::replace(&mut join.step, Step::Choose) {
            Step::Compare { peer, .. } if peer == id => {
                let best = join.best.as_ref().expect("there is one to compare with");
                let known = best.sync.headers();
                let dag = known.dag();
                let is_ours = best.sync.has_on_chain(&after)?;
                // It has nothing that is not here.
                if is_ours && headers.is_empty() && !more {
                    return Ok(());
                }
                let last_final = dag.position(&dag.final_block());
                let time = known.timestamp(&dag.selected_tip()).unwrap_or(0);
                // A finished chain may be older, because that took a while.
                let is_stale = more && !best.is_finished && now_ms.saturating_sub(time) > STALE_MS;
                // Whatever is not final yet is settled later, as usual.
                if !is_ours || is_stale || dag.position(&after) < last_final {
                    self.fetch_headers(join, id, now_ms)?;
                }
            }
            Step::Headers { peer, mut new, .. } if peer == id => {
                let dag = new.sync.headers().dag();
                let fits = dag.contains(&after);
                let is_new = |header: &BlockHeader| !dag.contains(&header.id());
                let headers: Vec<_> = headers.into_iter().filter(is_new).collect();
                if !fits || more && headers.is_empty() {
                    self.expel(id, Reason::Unreadable);
                    return Ok(());
                }
                // It is on another chain than the one who sent the first part.
                if new.is_mixed && dag.position(&after) < dag.position(&dag.final_block()) {
                    drop(new);
                    return self.fetch_headers(join, id, now_ms);
                }
                let more = match new.sync.add_headers(headers, now_ms) {
                    Ok(()) => more,
                    Err(FirstSyncError::Storage(error)) => return Err(error),
                    // The clocks differ a little. What came before is good.
                    Err(FirstSyncError::Header(HeaderError::TooNew)) => false,
                    Err(_) if new.is_mixed => {
                        drop(new);
                        return self.fetch_headers(join, id, now_ms);
                    }
                    Err(error) => {
                        if !matches!(&error, FirstSyncError::Header(error) if is_innocent(error)) {
                            self.expel(id, Reason::BadBlock);
                        }
                        return Ok(());
                    }
                };
                let dag = new.sync.headers().dag();
                let position = dag.position(&dag.selected_tip()).unwrap_or(0);
                if new.sync.count() > HEADERS_PER_POSITION * position + SPARE_HEADERS {
                    if new.is_mixed {
                        drop(new);
                        return self.fetch_headers(join, id, now_ms);
                    }
                    self.expel(id, Reason::BadBlock);
                } else if more {
                    self.send(id, Message::GetHeaders { known: landmarks(&new.sync) }, now_ms);
                    join.step = Step::Headers { peer, since: now_ms, new };
                } else {
                    let left = new.sync.sample();
                    join.step = Step::Sample { peer, new, left };
                }
            }
            // Not what was asked for last.
            other => join.step = other,
        }
        Ok(())
    }

    /// Checks a few more mining hashes of the sample.
    pub(super) fn check_sample(&mut self) {
        let Some(join) = &mut self.join else { return };
        let Step::Sample { peer, new, left } = &mut join.step else { return };
        let (peer, is_mixed) = (*peer, new.is_mixed);
        // Those with the same key come together, so only few keys are needed.
        let part = left.split_off(left.len().saturating_sub(CHECK_AT_ONCE));
        if !part.iter().all(|(key, header)| states_true_hash(header, key, &self.pow)) {
            join.step = Step::Choose;
            if is_mixed {
                // It gets the chance to send all of them itself.
                join.consulted.remove(&peer);
            } else {
                self.expel(peer, Reason::BadBlock);
            }
        } else if left.is_empty()
            && let Step::Sample { mut new, .. } = mem::replace(&mut join.step, Step::Choose)
            && join.best.as_ref().is_none_or(|best| new.sync.work() > best.sync.work())
        {
            new.can_start = new.sync.can_start();
            join.best = Some(new);
        }
    }

    fn take_fetched(
        &mut self,
        join: &mut Join,
        id: PeerId,
        message: Message,
    ) -> Result<(), StorageError> {
        let (Step::Fetch(fetch), Some(best)) = (&mut join.step, &mut join.best) else {
            return Ok(());
        };
        if fetch.source != Some(id) || fetch.waits_since.is_none() {
            return Ok(());
        }
        let sync = &mut best.sync;
        let start = sync.start().expect("it was chosen");
        let (has_parts, has_coins) = (sync.has_parts(), sync.next_coins().is_none());
        let result = match message {
            Message::Parts { block, parts } if block == start && !has_parts => {
                sync.set_parts(parts)
            }
            Message::Coins { block, page } if block == start && has_parts && !has_coins => {
                let done = sync.parts_done();
                let result = sync.add_coins(&page);
                if sync.parts_done() > done {
                    fetch.unchecked_bytes = 0;
                }
                let size = |coin| Encode::to_bytes(coin).len();
                fetch.unchecked_bytes += page.coins.iter().map(size).sum::<usize>();
                let is_too_much = fetch.unchecked_bytes > MAX_UNCHECKED_BYTES;
                if is_too_much { Err(FirstSyncError::WrongCoins) } else { result }
            }
            Message::Block(block) if block.header.id() == start && has_coins => {
                let result = sync.finish(&block);
                best.is_finished = result.is_ok();
                result
            }
            Message::NoCoins(block) | Message::NoBlock(block) if block == start => {
                fetch.failed.insert(id);
                Ok(())
            }
            // Late, or not what was asked for.
            _ => return Ok(()),
        };
        fetch.waits_since = None;
        match result {
            Ok(()) => {}
            Err(FirstSyncError::Storage(error)) => return Err(error),
            Err(_) => self.expel(id, Reason::BadCoins),
        }
        Ok(())
    }
}

/// Blocks by which another node can tell where its chain leaves this one: the
/// tip, those 1, 2, 4, 8 and so on positions behind it as far as they are in
/// memory, and genesis.
fn landmarks(sync: &FirstSync) -> Vec<Hash256> {
    let dag = sync.headers().dag();
    let tip = dag.selected_tip();
    let position = dag.position(&tip).unwrap_or(0);
    let steps = (0..u64::BITS).map(|bit| 1u64 << bit).take_while(|step| *step < position);
    let mut landmarks = vec![tip];
    landmarks.extend(steps.map_while(|step| dag.chain_block_at(&tip, position - step)));
    landmarks.push(sync.genesis());
    landmarks.dedup();
    landmarks
}
