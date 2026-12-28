//! Remembers where other nodes are.
//!
//! Addresses come from other nodes, who may lie. Someone who wants to surround
//! a node with their own could offer thousands. So addresses near each other,
//! which are cheap to get, count as one group with little room, and a node is
//! passed on only by those who have reached it themselves.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    hash::{BuildHasher, RandomState},
    net::{IpAddr, SocketAddr},
};

const MAX_ENTRIES: usize = 2_000;
/// Nodes that call us can only add others up to this many. Anyone can call as
/// often as they like, and made-up addresses would leave no room for real ones.
const MAX_FROM_CALLERS: usize = 500;
/// Nodes near each other can only add this many others. Otherwise one that we
/// call could name made-up nodes, hang up, and do the same at our next call.
const MAX_FROM_GROUP: usize = 200;
const MAX_IN_GROUP: usize = 32;
/// After a failure, a node is tried again after this time, then after twice as
/// long, and so on.
const FIRST_PAUSE_MS: u64 = 5_000;
const LONGEST_PAUSE_MS: u64 = 60 * 60 * 1_000;
/// For nodes that the owner asked for.
const LONGEST_KEPT_PAUSE_MS: u64 = 30_000;
/// How long to leave alone a node that no longer has the old blocks we need.
const USELESS_PAUSE_MS: u64 = 10 * 60 * 1_000;
/// A node that never worked is forgotten after this many failures.
const MAX_FAILURES: u32 = 5;
/// One that worked before gets about a day.
const MAX_FAILURES_AFTER_SUCCESS: u32 = 30;

/// Stands for the public address book as the one who named a node. No group of
/// addresses is written like this.
const DIRECTORY: Group = [0; 5];

/// Addresses that probably belong to the same owner.
pub type Group = [u8; 5];

/// `None` for addresses on this computer or a home network, which nobody can
/// get in bulk to attack others.
pub fn group(ip: IpAddr) -> Option<Group> {
    match ip.to_canonical() {
        IpAddr::V4(ip) if ip.is_loopback() || ip.is_private() || ip.is_link_local() => None,
        // Providers and private networks such as Tailscale share 100.64.0.0/10.
        IpAddr::V4(ip) if ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64 => None,
        IpAddr::V6(ip)
            if ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local() =>
        {
            None
        }
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            Some([4, a, b, 0, 0])
        }
        IpAddr::V6(ip) => {
            let [a, b, c, d, ..] = ip.octets();
            Some([6, a, b, c, d])
        }
    }
}

/// Whether this can be the address of one node. A call to 0.0.0.0, for example, would
/// reach this computer itself.
pub fn can_be_called(node: SocketAddr) -> bool {
    let ip = node.ip().to_canonical();
    let is_broadcast = matches!(ip, IpAddr::V4(ip) if ip.is_broadcast());
    node.port() != 0 && !ip.is_unspecified() && !ip.is_multicast() && !is_broadcast
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Entry {
    /// The owner asked for this one.
    kept: bool,
    worked: bool,
    failures: u32,
    next_try_ms: u64,
    /// Who named it, unless it was itself or the owner.
    source: Option<Group>,
}

pub struct Book {
    entries: HashMap<SocketAddr, Entry>,
    /// Whether to accept addresses on home networks from others.
    private: bool,
    /// Puts nodes in an order that nobody else can predict.
    random: RandomState,
    draws: u64,
}

impl Book {
    pub fn new(private: bool) -> Self {
        Self { entries: HashMap::new(), private, random: RandomState::new(), draws: 0 }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Adds a node that the owner asked for. It is never given up.
    pub fn keep(&mut self, node: SocketAddr) {
        let entry = self.entries.entry(canonical(node)).or_default();
        (entry.kept, entry.next_try_ms) = (true, 0);
    }

    /// Adds one of the first nodes of a network, even if there is no room. Like
    /// any other, it is given up if it never works.
    pub fn suggest_first(&mut self, node: SocketAddr) {
        self.entries.entry(canonical(node)).or_default();
    }

    /// Adds a node that someone else named, if there is room.
    pub fn suggest(&mut self, node: SocketAddr) {
        let node = canonical(node);
        if !can_be_called(node) {
            return;
        }
        let group = group(node.ip());
        let in_group = || self.entries.keys().filter(|node| self::group(node.ip()) == group);
        if self.entries.contains_key(&node)
            || self.entries.len() >= MAX_ENTRIES
            || group.is_none() && !self.private
            || group.is_some() && in_group().count() >= MAX_IN_GROUP
        {
            return;
        }
        self.entries.insert(node, Entry::default());
    }

    /// Adds the nodes that another one named. `we_called` says whether we chose
    /// to talk to that one.
    pub fn suggest_all(&mut self, nodes: &[SocketAddr], from: IpAddr, we_called: bool) {
        let limit = if we_called { MAX_ENTRIES } else { MAX_FROM_CALLERS };
        self.suggest_from(nodes, group(from), limit);
    }

    /// Adds nodes that the public address book named, where anyone can write.
    pub fn suggest_listed(&mut self, nodes: &[SocketAddr]) {
        self.suggest_from(nodes, Some(DIRECTORY), MAX_ENTRIES);
    }

    /// Adds nothing once the book has `limit` entries.
    fn suggest_from(&mut self, nodes: &[SocketAddr], source: Option<Group>, limit: usize) {
        let named = |entry: &&Entry| source.is_some() && entry.source == source;
        let mut count = self.entries.values().filter(named).count();
        for node in nodes {
            let len = self.entries.len();
            if count >= MAX_FROM_GROUP || len >= limit {
                return;
            }
            self.suggest(*node);
            if self.entries.len() > len
                && source.is_some()
                && let Some(entry) = self.entries.get_mut(&canonical(*node))
            {
                entry.source = source;
                count += 1;
            }
        }
    }

    /// Notes that a node was reached.
    pub fn worked(&mut self, node: SocketAddr, now_ms: u64) {
        if let Some(entry) = self.entries.get_mut(&canonical(node)) {
            entry.worked = true;
            entry.failures = 0;
            // If the connection ends soon, this keeps it from starting again
            // and again.
            entry.next_try_ms = now_ms + FIRST_PAUSE_MS;
        }
    }

    pub fn failed(&mut self, node: SocketAddr, now_ms: u64) {
        let node = canonical(node);
        let Some(entry) = self.entries.get_mut(&node) else { return };
        let limit = if entry.kept { LONGEST_KEPT_PAUSE_MS } else { LONGEST_PAUSE_MS };
        let pause = FIRST_PAUSE_MS << entry.failures.min(20);
        entry.failures += 1;
        entry.next_try_ms = now_ms + pause.min(limit);
        let limit = if entry.worked { MAX_FAILURES_AFTER_SUCCESS } else { MAX_FAILURES };
        if !entry.kept && entry.failures >= limit {
            self.entries.remove(&node);
        }
    }

    /// Notes that a node works but cannot help for now. Without a long pause,
    /// many of these would always come before nodes that were never tried.
    pub fn useless(&mut self, node: SocketAddr, now_ms: u64) {
        if let Some(entry) = self.entries.get_mut(&canonical(node)) {
            let pause = if entry.kept { LONGEST_KEPT_PAUSE_MS } else { USELESS_PAUSE_MS };
            entry.next_try_ms = now_ms + pause;
        }
    }

    pub fn forget(&mut self, node: SocketAddr) {
        self.entries.remove(&canonical(node));
    }

    /// Picks a node to connect to, at random. Those asked for by the owner come
    /// first, then those that worked before. `groups` are already connected.
    pub fn choose(
        &mut self,
        connected: &HashSet<SocketAddr>,
        groups: &HashSet<Group>,
        now_ms: u64,
    ) -> Option<SocketAddr> {
        self.draw(|node, entry| {
            let is_new = group(node.ip()).is_none_or(|group| !groups.contains(&group));
            let fits = !connected.contains(node) && entry.next_try_ms <= now_ms;
            (fits && (entry.kept || is_new)).then_some((!entry.kept, !entry.worked))
        })
    }

    /// Whether the owner asked for this node.
    pub fn is_kept(&self, node: SocketAddr) -> bool {
        self.entries.get(&canonical(node)).is_some_and(|entry| entry.kept)
    }

    /// Picks a node that was never reached, to find out if it exists.
    pub fn choose_untested(
        &mut self,
        connected: &HashSet<SocketAddr>,
        now_ms: u64,
    ) -> Option<SocketAddr> {
        self.draw(|node, entry| {
            let fits = !connected.contains(node) && entry.next_try_ms <= now_ms;
            (fits && !entry.worked).then_some(())
        })
    }

    /// Picks from those with the lowest rank: first a group at random, then one of its
    /// nodes. Whoever has many addresses near each other gets no more than others.
    fn draw<R: Ord>(
        &mut self,
        rank: impl Fn(&SocketAddr, &Entry) -> Option<R>,
    ) -> Option<SocketAddr> {
        self.draws += 1;
        self.entries
            .iter()
            .filter_map(|(node, entry)| {
                let by_node = self.random.hash_one((self.draws, node));
                let by_group = group(node.ip())
                    .map_or(by_node, |group| self.random.hash_one((self.draws, group)));
                Some((rank(node, entry)?, by_group, by_node, *node))
            })
            .min()
            .map(|(.., node)| node)
    }

    /// Up to `count` nodes that have been reached, to tell others about.
    pub fn sample(&mut self, count: usize) -> Vec<SocketAddr> {
        self.draws += 1;
        let is_public = |node: &SocketAddr| self.private || group(node.ip()).is_some();
        let mut nodes: Vec<_> = self
            .entries
            .iter()
            .filter(|(node, entry)| entry.worked && is_public(node))
            .map(|(node, _)| (self.random.hash_one((self.draws, node)), *node))
            .collect();
        nodes.sort_unstable();
        nodes.into_iter().take(count).map(|(_, node)| node).collect()
    }

    /// One node per line, to be kept in a file.
    pub fn to_text(&self) -> String {
        let mut nodes: Vec<_> = self.entries.iter().collect();
        nodes.sort_unstable_by_key(|(node, _)| **node);
        nodes.into_iter().fold(String::new(), |mut text, (node, entry)| {
            let worked = if entry.worked { " worked" } else { "" };
            writeln!(text, "{node}{worked}").expect("writing to a string cannot fail");
            text
        })
    }

    /// Reads what [`Book::to_text`] wrote. Lines that make no sense are skipped.
    pub fn read_text(&mut self, text: &str) {
        for line in text.lines() {
            let mut words = line.split_whitespace();
            let Some(Ok(node)) = words.next().map(str::parse) else { continue };
            self.suggest(node);
            if let Some(entry) = self.entries.get_mut(&canonical(node)) {
                entry.worked |= words.next() == Some("worked");
            }
        }
    }
}

/// The same address can be written in two ways.
pub fn canonical(node: SocketAddr) -> SocketAddr {
    SocketAddr::new(node.ip().to_canonical(), node.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    fn choose(book: &mut Book, now_ms: u64) -> Option<SocketAddr> {
        book.choose(&HashSet::new(), &HashSet::new(), now_ms)
    }

    #[test]
    fn one_group_gets_little_room() {
        let mut book = Book::new(false);
        for number in 0..5_000u32 {
            let [.., a, b] = number.to_be_bytes();
            book.suggest(SocketAddr::from(([9, 9, a, b], 1)));
        }
        assert_eq!(book.len(), MAX_IN_GROUP);
        for number in 0..5_000u32 {
            let [.., a, b] = number.to_be_bytes();
            book.suggest(SocketAddr::from(([20 + a, b, 1, 1], 1)));
        }
        assert_eq!(book.len(), MAX_ENTRIES);
        // The owner's choice always fits, and so do the first nodes.
        book.suggest_first(node("9.9.1.1:3"));
        assert_eq!(book.len(), MAX_ENTRIES + 1);
        book.keep(node("9.9.1.1:2"));
        assert_eq!(choose(&mut book, 0), Some(node("9.9.1.1:2")));
    }

    #[test]
    fn others_cannot_fill_the_book() {
        let ip = |number: usize| IpAddr::from([50, number as u8, 1, 1]);
        let made_up = (0..5_000u32).map(|number| {
            let [.., a, b] = number.to_be_bytes();
            SocketAddr::from(([20 + a, b, 1, 1], 1))
        });
        let made_up: Vec<_> = made_up.collect();
        // However often one is called, and from whichever address nearby.
        let mut book = Book::new(false);
        for part in made_up.chunks(100) {
            book.suggest_all(part, ip(1), true);
        }
        assert_eq!(book.len(), MAX_FROM_GROUP);
        book.suggest_all(&[node("8.8.8.8:1")], ip(2), true);
        assert_eq!(book.len(), MAX_FROM_GROUP + 1);

        // Many callers together.
        let mut book = Book::new(false);
        for (number, part) in made_up.chunks(100).enumerate() {
            book.suggest_all(part, ip(number), false);
        }
        assert_eq!(book.len(), MAX_FROM_CALLERS);
        // There is still room for the callers themselves, and for the nodes
        // that those we chose tell about.
        book.suggest(node("9.9.9.9:1"));
        book.suggest_all(&[node("8.8.8.8:1")], ip(100), true);
        assert_eq!(book.len(), MAX_FROM_CALLERS + 2);
    }

    #[test]
    fn nodes_that_cannot_help_make_room_for_others() {
        let mut book = Book::new(false);
        let (useless, kept, untested) = (node("1.1.1.1:1"), node("2.2.2.2:2"), node("3.3.3.3:3"));
        book.suggest(useless);
        book.keep(kept);
        book.suggest(untested);
        for node in [useless, kept] {
            book.worked(node, 0);
            book.useless(node, 0);
        }
        assert_eq!(choose(&mut book, FIRST_PAUSE_MS), Some(untested));
        assert_eq!(choose(&mut book, LONGEST_KEPT_PAUSE_MS), Some(kept));
        book.forget(kept);
        assert_eq!(choose(&mut book, USELESS_PAUSE_MS - 1), Some(untested));
        assert_eq!(choose(&mut book, USELESS_PAUSE_MS), Some(useless));
    }

    #[test]
    fn useless_addresses_are_refused() {
        let mut book = Book::new(false);
        for text in ["1.2.3.4:0", "0.0.0.0:1", "224.0.0.1:1", "255.255.255.255:1", "[::]:1"] {
            book.suggest(node(text));
        }
        for text in ["127.0.0.1:1", "10.0.0.1:1", "[::1]:1", "[fd00::1]:1", "[::ffff:10.0.0.1]:1"] {
            book.suggest(node(text));
        }
        for text in ["100.64.0.1:1", "100.127.255.255:1"] {
            book.suggest(node(text));
        }
        assert!(book.is_empty());
        for text in ["100.63.0.1:1", "100.128.0.1:1"] {
            book.suggest(node(text));
        }
        assert_eq!(book.len(), 2);
        let mut home = Book::new(true);
        home.suggest(node("127.0.0.1:1"));
        home.suggest(node("[::ffff:127.0.0.1]:1"));
        assert_eq!(home.len(), 1);
    }

    #[test]
    fn failures_make_it_wait_longer() {
        let mut book = Book::new(false);
        let (named, kept) = (node("1.1.1.1:1"), node("2.2.2.2:1"));
        book.suggest(named);
        assert_eq!(choose(&mut book, 0), Some(named));
        book.failed(named, 0);
        assert_eq!(choose(&mut book, FIRST_PAUSE_MS - 1), None);
        assert_eq!(choose(&mut book, FIRST_PAUSE_MS), Some(named));
        book.failed(named, 0);
        assert_eq!(choose(&mut book, 2 * FIRST_PAUSE_MS - 1), None);
        for _ in 2..MAX_FAILURES {
            book.failed(named, 0);
        }
        assert!(book.is_empty());

        book.keep(kept);
        for _ in 0..100 {
            book.failed(kept, 0);
        }
        assert_eq!(choose(&mut book, LONGEST_KEPT_PAUSE_MS), Some(kept));
    }

    #[test]
    fn choices_spread_over_groups() {
        let mut book = Book::new(false);
        for text in ["1.1.1.1:1", "1.1.2.2:1", "2.2.2.2:1"] {
            book.suggest(node(text));
        }
        let groups = HashSet::from([group(node("1.1.9.9:1").ip()).unwrap()]);
        assert_eq!(book.choose(&HashSet::new(), &groups, 0), Some(node("2.2.2.2:1")));
        let connected = HashSet::from([node("2.2.2.2:1")]);
        assert_eq!(book.choose(&connected, &groups, 0), None);
    }

    /// Volunteers can earn coins, so someone may list a whole data center.
    #[test]
    fn many_addresses_near_each_other_count_little() {
        let mut book = Book::new(false);
        for number in 0..90 {
            book.suggest(SocketAddr::from(([20, number, 1, 1], 1)));
        }
        for number in 0..300u32 {
            let [.., a, b] = number.to_be_bytes();
            // Ten networks with 30 addresses each.
            book.suggest(SocketAddr::from(([30, (number % 10) as u8, a, b], 1)));
        }
        let is_fake =
            |node: &SocketAddr| matches!(node.ip(), IpAddr::V4(ip) if ip.octets()[0] == 30);
        let fakes = (0..2_000).filter_map(|_| choose(&mut book, 0)).filter(is_fake).count();
        // A tenth of the networks, so about 200, not three quarters.
        assert!((100..=320).contains(&fakes), "{fakes}");
    }

    #[test]
    fn only_nodes_that_were_reached_are_passed_on() {
        let mut book = Book::new(false);
        let (good, unknown, home) = (node("1.1.1.1:1"), node("2.2.2.2:1"), node("10.0.0.1:1"));
        book.suggest(good);
        book.suggest(unknown);
        book.keep(home);
        book.worked(good, 0);
        book.worked(home, 0);
        assert_eq!(book.sample(10), [good]);
        assert_eq!(book.choose_untested(&HashSet::new(), 0), Some(unknown));

        let mut copy = Book::new(false);
        copy.read_text(&book.to_text());
        copy.read_text("nonsense\n\n1.1.1.1 worked\n");
        assert_eq!(copy.len(), 2);
        assert_eq!(copy.sample(10), [good]);
    }
}
