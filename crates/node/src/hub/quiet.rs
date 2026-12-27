//! Hides where a payment comes from.
//!
//! If a node offered its owner's payments to everyone at once, someone connected
//! to many nodes could see which one had it first, and so the internet address of
//! whoever paid. So a new payment first goes to only one other node, which passes
//! it on to only one more, and so on. Each of them may be the last, which offers
//! it to everyone. A node that gets such a payment cannot know whether the one
//! before it made it or only passed it on. This follows [Dandelion++].
//!
//! If some node on the way keeps the payment for itself, one of those before it
//! offers it to everyone after a while.
//!
//! Someone who gets a payment on its way could ask around who has it already, and
//! find those before them. So a node that hides a payment does the same with it as
//! one that has never heard of it.
//!
//! [Dandelion++]: https://arxiv.org/abs/1805.11060

use std::hash::{BuildHasher, RandomState};

use super::*;

/// How many nodes to pass payments on to. Whatever comes from one node always
/// goes to the same one of these.
const RELAYS: usize = 2;
/// How long to use the same ones. Those who see more of the ways learn more.
const RELAYS_MS: u64 = 10 * 60 * 1_000;
/// One in so many nodes is the last one on the way.
const ONE_IN: u64 = 4;
/// How long a payment stays hidden on average, if nobody offers it. With about
/// four nodes on the way and a quarter of a second for each, one in ten payments
/// is offered too early.
const HIDDEN_MS: f64 = 15_000.0;
const LONGEST_HIDDEN_MS: f64 = 60_000.0;

struct Hidden {
    until: u64,
    /// Who has passed it on to this node, or `None` for the owner.
    from: Vec<Option<PeerId>>,
}

#[derive(Default)]
pub(super) struct Quiet {
    /// Payments that only the nodes on the way know of.
    hidden: HashMap<Hash256, Hidden>,
    relays: Vec<PeerId>,
    /// Where to pass on what comes from each node, or from the owner.
    ways: HashMap<Option<PeerId>, PeerId>,
    /// Whether this node is the last one on the way for others.
    is_last: bool,
    renew_ms: u64,
    random: RandomState,
    draws: u64,
}

impl Quiet {
    pub fn is_hidden(&self, txid: &Hash256) -> bool {
        self.hidden.contains_key(txid)
    }

    pub fn show(&mut self, txid: &Hash256) {
        self.hidden.remove(txid);
    }

    /// A number that nobody else can predict.
    fn draw(&mut self) -> u64 {
        self.draws += 1;
        self.random.hash_one(self.draws)
    }

    pub fn forget_peer(&mut self, id: PeerId) {
        self.relays.retain(|relay| *relay != id);
        self.ways.retain(|from, to| *from != Some(id) && *to != id);
    }
}

impl<P: KeyedPow> Hub<P> {
    /// Adds a payment that was made here and hides that it was.
    pub fn submit_own_payment(
        &mut self,
        payment: Transaction,
        now_ms: u64,
    ) -> Result<Result<Hash256, PoolError>, StorageError> {
        let result = self.add_payment(payment)?;
        if let Ok(txid) = result {
            self.pass_on(txid, None, now_ms);
        }
        Ok(result)
    }

    /// Handles a payment that another node wants to be passed on quietly.
    pub(super) fn take_quiet(
        &mut self,
        id: PeerId,
        payment: Transaction,
        now_ms: u64,
    ) -> Result<(), StorageError> {
        let txid = payment.txid();
        if let Some(known) = self.pool.get(&txid) {
            let Some(hidden) = self.quiet.hidden.get(&txid) else { return Ok(()) };
            if *known != payment {
                self.expel(id, Reason::BadPayment);
            } else if !hidden.from.contains(&Some(id)) {
                // It went in a circle, or someone wants to know if it is here. From
                // each node it goes on only once, so it cannot go around forever.
                self.pass_on(txid, Some(id), now_ms);
            }
            return Ok(());
        }
        match self.add_payment(payment)? {
            Ok(txid) => self.pass_on(txid, Some(id), now_ms),
            Err(error) if is_fault(&error) => self.expel(id, Reason::BadPayment),
            Err(_) => {}
        }
        Ok(())
    }

    fn pass_on(&mut self, txid: Hash256, from: Option<PeerId>, now_ms: u64) {
        self.renew_relays(now_ms);
        // One's own always goes at least one step.
        let is_last = from.is_some() && self.quiet.is_last;
        let next = if is_last { None } else { self.way_of(from) };
        let payment = self.pool.get(&txid).cloned();
        let (Some(next), Some(payment)) = (next, payment) else { return self.offer(txid) };
        // Each node waits for its own time, so that the first to give up can be any.
        let part = (self.quiet.draw() as f64 + 1.0) / 2f64.powi(64);
        let time = (-part.ln() * HIDDEN_MS).min(LONGEST_HIDDEN_MS);
        let until = now_ms + time as u64;
        let hidden = self.quiet.hidden.entry(txid);
        hidden.or_insert(Hidden { until, from: Vec::new() }).from.push(from);
        self.send(next, Message::QuietPayment(payment), now_ms);
    }

    /// Only nodes that we called are asked to pass on payments. Someone who wants
    /// to watch us could be any of those that called us.
    fn renew_relays(&mut self, now_ms: u64) {
        if now_ms >= self.quiet.renew_ms {
            self.quiet.relays.clear();
            self.quiet.ways.clear();
            self.quiet.is_last = self.quiet.draw().is_multiple_of(ONE_IN);
            self.quiet.renew_ms = now_ms + RELAYS_MS;
        }
        while self.quiet.relays.len() < RELAYS {
            let relays = &self.quiet.relays;
            let fits = |(id, peer): &(&PeerId, &Peer)| {
                peer.we_called && peer.compared && !relays.contains(id)
            };
            let others: Vec<_> = self.peers.iter().filter(fits).map(|(id, _)| *id).collect();
            if others.is_empty() {
                break;
            }
            let place = self.quiet.draw() as usize % others.len();
            self.quiet.relays.push(others[place]);
        }
    }

    fn way_of(&mut self, from: Option<PeerId>) -> Option<PeerId> {
        if let Some(to) = self.quiet.ways.get(&from) {
            return Some(*to);
        }
        let relays = self.quiet.relays.iter().filter(|relay| Some(**relay) != from);
        let relays: Vec<_> = relays.copied().collect();
        if relays.is_empty() {
            return None;
        }
        let to = relays[self.quiet.draw() as usize % relays.len()];
        self.quiet.ways.insert(from, to);
        Some(to)
    }

    /// Offers payments to everyone that were hidden for long enough.
    pub(super) fn offer_hidden(&mut self, now_ms: u64) {
        let due = self.quiet.hidden.iter().filter(|(_, hidden)| hidden.until <= now_ms);
        for txid in due.map(|(txid, _)| *txid).collect::<Vec<_>>() {
            if self.pool.get(&txid).is_some() {
                self.offer(txid);
            } else {
                // It is in a block by now. Nobody else offers it any more.
                self.quiet.show(&txid);
            }
        }
    }
}
