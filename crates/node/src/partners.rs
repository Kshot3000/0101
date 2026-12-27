//! Connections between two homes that take no calls.
//!
//! A router at home lets in only answers. If both homes call each other at the same
//! moment, each call looks to the other router like the answer to its own. For that,
//! both have to know where the other one calls from. A node that both have called
//! sees this and tells them, if both have asked for it.
//!
//! Each side learns the internet address of the other. So a node asks only for a few
//! partners, and less and less often if they do not stay. Otherwise a stranger could
//! come again and again to collect the addresses of others.

use std::{
    collections::{BTreeMap, HashMap},
    io::{self, ErrorKind},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream},
    thread,
    time::{Duration, Instant},
};

use socket2::{Domain, Protocol, Socket, Type};

use crate::{
    book::{Group, can_be_called, group},
    hub::PeerId,
};

/// How many partners a node wants. Each home then passes on blocks and payments to
/// some others, which spares the few that take calls.
pub const MAX_PARTNERS: usize = 4;
/// How long a node remembers that another one wants a partner. This is longer than
/// [`ASK`], so that a wish can wait at several nodes at once.
const WISH: Duration = Duration::from_secs(90);
/// How often to ask, each time another node.
const ASK: Duration = Duration::from_secs(30);
/// How long a node waits at most until it asks again.
const LONGEST_PAUSE: Duration = Duration::from_secs(60 * 60);
/// A partner that stays this long was worth it.
pub const LONG: Duration = Duration::from_secs(10 * 60);
/// The same two are not brought together again for this long.
const AGAIN: Duration = Duration::from_secs(60 * 60);
/// How often nodes from one part of the internet are brought together with others in
/// that time. Otherwise someone could come back under new names and collect the
/// addresses of everyone here.
const MAX_MEETINGS: usize = 8;

/// How long both sides try to reach each other.
const MEET: Duration = Duration::from_secs(12);
/// How long one call may take. In this time, the first packet is sent twice.
const CALL: Duration = Duration::from_secs(3);
/// How long to wait after a call was refused.
const PAUSE: Duration = Duration::from_millis(100);

/// What a node knows about those that it could bring together.
#[derive(Default)]
pub struct Introductions {
    wishes: BTreeMap<PeerId, Wish>,
    /// When a node was last brought together with another one.
    last: HashMap<PeerId, Instant>,
    /// When nodes from these two places were brought together.
    done: HashMap<(Place, Place), Instant>,
}

/// Where a node is, in a way that it cannot change easily: a part of the internet, or
/// the address itself on a home network.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Place {
    Internet(Group),
    Home(SocketAddr),
}

impl Place {
    fn of(node: SocketAddr) -> Self {
        group(node.ip()).map_or(Self::Home(node), Self::Internet)
    }
}

struct Wish {
    node: SocketAddr,
    name: u64,
    since: Instant,
}

impl Introductions {
    /// The node `id` calls from `node` and wants a partner. Returns the one to bring
    /// it together with, or remembers the wish.
    pub fn ask(
        &mut self,
        id: PeerId,
        node: SocketAddr,
        name: u64,
        is_local: bool,
        now: Instant,
    ) -> Option<PeerId> {
        self.wishes.retain(|_, wish| now - wish.since < WISH);
        self.last.retain(|_, last| now - *last < ASK);
        self.done.retain(|_, done| now - *done < AGAIN);
        if self.last.contains_key(&id) {
            return None;
        }
        let mut meetings: HashMap<Place, usize> = HashMap::new();
        for place in self.done.keys().flat_map(|(a, b)| [*a, *b]) {
            *meetings.entry(place).or_default() += 1;
        }
        let had_enough = |place| meetings.get(&place).is_some_and(|count| *count >= MAX_MEETINGS);
        let place = Place::of(node);
        if had_enough(place) {
            return None;
        }
        let pair = |other: SocketAddr| {
            let other = Place::of(other);
            (place.min(other), place.max(other))
        };
        let fits = |wish: &Wish| {
            fit(node, wish.node, is_local)
                && name != wish.name
                && !self.done.contains_key(&pair(wish.node))
                && !had_enough(Place::of(wish.node))
        };
        let others = self.wishes.iter().filter(|(other, wish)| **other != id && fits(wish));
        // Whoever has waited the longest.
        let other = others.min_by_key(|(_, wish)| wish.since).map(|(other, _)| *other);
        let Some(other) = other else {
            self.wishes.insert(id, Wish { node, name, since: now });
            return None;
        };
        self.wishes.remove(&id);
        let wish = self.wishes.remove(&other)?;
        self.done.insert(pair(wish.node), now);
        self.last.extend([(id, now), (other, now)]);
        Some(other)
    }

    /// Call this when a connection has ended.
    pub fn forget(&mut self, id: PeerId) {
        self.wishes.remove(&id);
        self.last.remove(&id);
    }
}

/// Whether two nodes could reach each other, and are not from the same part of the
/// internet, where they may belong to the same person.
fn fit(a: SocketAddr, b: SocketAddr, is_local: bool) -> bool {
    let can_reach = match (group(a.ip()), group(b.ip())) {
        (Some(a), Some(b)) => a != b,
        (None, None) => is_local,
        _ => false,
    };
    can_reach && a.is_ipv4() == b.is_ipv4()
}

/// Whether to call the partner that a node has named. That one could be lying, to make
/// us call something else, such as a program on this computer. `from` is where we would
/// call from, and `partners` are those that we have or are trying to meet.
pub fn is_credible(
    partner: SocketAddr,
    from: SocketAddr,
    mut partners: impl Iterator<Item = IpAddr>,
    is_local: bool,
) -> bool {
    let near = group(partner.ip());
    let is_far =
        near.is_some() && near != group(from.ip()) && partners.all(|other| group(other) != near);
    can_be_called(partner) && partner.is_ipv4() == from.is_ipv4() && (is_far || is_local)
}

/// When to ask whom for a partner.
pub struct Search {
    asked: BTreeMap<PeerId, Instant>,
    next: Instant,
    /// How many partners were named lately, without those that stayed.
    in_vain: u32,
}

impl Search {
    pub fn new(now: Instant) -> Self {
        Self { asked: BTreeMap::new(), next: now, in_vain: 0 }
    }

    /// Picks one of these nodes to ask, if it is time.
    pub fn whom_to_ask(&mut self, nodes: &[PeerId], now: Instant) -> Option<PeerId> {
        if now < self.next {
            return None;
        }
        // The one that was asked the longest ago, or never.
        let id = *nodes.iter().min_by_key(|id| self.asked.get(id))?;
        self.asked.retain(|id, _| nodes.contains(id));
        self.asked.insert(id, now);
        self.next = now + ASK;
        Some(id)
    }

    /// The node `id` has named a partner. Returns whether we asked for that. Each
    /// question gets one answer.
    pub fn was_asked(&mut self, id: PeerId, now: Instant) -> bool {
        if self.asked.get(&id).is_none_or(|asked| now - *asked >= WISH + ASK) {
            return false;
        }
        self.asked.remove(&id);
        let pause = ASK.saturating_mul(1 << self.in_vain.min(16)).min(LONGEST_PAUSE);
        self.next = self.next.max(now + pause);
        self.in_vain += 1;
        true
    }

    /// A partner has stayed for [`LONG`].
    pub fn stayed(&mut self) {
        self.in_vain = self.in_vain.saturating_sub(1);
    }
}

/// Calls a node in a way that lets [`meet`] use the same way through the router.
pub fn call(node: SocketAddr, time: Duration) -> io::Result<TcpStream> {
    let from = if node.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    call_from(from, node, time)
}

fn call_from(from: SocketAddr, node: SocketAddr, time: Duration) -> io::Result<TcpStream> {
    let socket = socket_at(from)?;
    socket.connect_timeout(&node.into(), time)?;
    Ok(socket.into())
}

/// A socket at a place that others may use at the same time, if they are ours.
fn socket_at(place: SocketAddr) -> io::Result<Socket> {
    let socket = Socket::new(Domain::for_address(place), Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&place.into())?;
    Ok(socket)
}

/// Reaches a partner that tries the same at this moment. `from` is where the
/// connection to the node that named it starts, because the router lets both out at
/// the same place. Of the two, only one is `first`.
pub fn meet(from: SocketAddr, partner: SocketAddr, first: bool) -> io::Result<TcpStream> {
    let end = Instant::now() + MEET;
    if partner.ip().is_loopback() && !first {
        // Without a router in between, a call that comes too early is refused at once,
        // so both would never meet.
        return wait_for(from, partner, end);
    }
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        match call_from(from, partner, left.min(CALL)) {
            Ok(stream) => return Ok(stream),
            Err(_) => thread::sleep(PAUSE),
        }
    }
}

fn wait_for(at: SocketAddr, partner: SocketAddr, end: Instant) -> io::Result<TcpStream> {
    let socket = socket_at(at)?;
    socket.listen(1)?;
    socket.set_nonblocking(true)?;
    while Instant::now() < end {
        match socket.accept() {
            Ok((stream, from)) if from.as_socket() == Some(partner) => {
                stream.set_nonblocking(false)?;
                return Ok(stream.into());
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => thread::sleep(PAUSE),
            Err(error) => return Err(error),
        }
    }
    Err(ErrorKind::TimedOut.into())
}

#[cfg(test)]
mod tests {
    use std::{io::Write, net::TcpListener};

    use super::*;

    fn node(number: u8) -> SocketAddr {
        ([20, number, 0, 1], 40_000 + u16::from(number)).into()
    }

    #[test]
    fn two_that_want_it_are_brought_together() {
        let mut introductions = Introductions::default();
        let start = Instant::now();
        let mut ask = |id: u8, seconds| {
            let now = start + Duration::from_secs(seconds);
            introductions.ask(id.into(), node(id), id.into(), false, now)
        };
        assert_eq!(ask(1, 0), None);
        // Asking twice is no reason to meet oneself.
        assert_eq!(ask(1, 1), None);
        assert_eq!(ask(2, 2), Some(1));
        // Nobody gets another one right away, or the same one again.
        assert_eq!(ask(1, 3), None);
        assert_eq!(ask(3, 4), None);
        assert_eq!(ask(2, 5), None);
        assert_eq!(ask(1, 40), Some(3));
        assert_eq!(ask(2, 80), None);
        assert_eq!(ask(1, 81), None);
        // Both wishes are still there. The older one comes first.
        assert_eq!(ask(4, 82), Some(2));
        // Later, nobody knows whether they still want it.
        assert_eq!(ask(5, 81 + WISH.as_secs()), None);
        assert_eq!(ask(1, 81 + AGAIN.as_secs()), None);
        assert_eq!(ask(2, 82 + AGAIN.as_secs()), Some(1));
    }

    #[test]
    fn those_that_are_gone_or_cannot_meet_are_left_out() {
        let mut introductions = Introductions::default();
        let now = Instant::now();
        let near: SocketAddr = "20.1.7.7:5".parse().unwrap();
        let home: SocketAddr = "192.168.1.5:5".parse().unwrap();
        let six: SocketAddr = "[2600:1::1]:5".parse().unwrap();
        for (id, other) in [(1, node(1)), (2, near), (3, home), (4, six)] {
            assert_eq!(introductions.ask(id, other, id, false, now), None, "{other}");
        }
        introductions.forget(1);
        introductions.forget(2);
        assert_eq!(introductions.ask(5, node(5), 5, false, now), None);
        // The same node, connected twice.
        assert_eq!(introductions.ask(6, node(6), 5, false, now), None);
        assert_eq!(introductions.ask(7, home, 7, true, now), Some(3));
    }

    /// Someone comes back with new names, to collect the addresses of others.
    #[test]
    fn nobody_can_collect_everyone() {
        let mut introductions = Introductions::default();
        let now = Instant::now();
        let mut ids = 0;
        let mut ask = |node, now| {
            ids += 1;
            introductions.ask(ids, node, ids, false, now)
        };
        for number in 1..=60 {
            assert_eq!(ask(node(number), now), None);
            let stranger = SocketAddr::from(([99, 9, number, 1], 5));
            let is_early = usize::from(number) <= MAX_MEETINGS;
            assert_eq!(ask(stranger, now).is_some(), is_early, "{number}");
            if !is_early {
                break;
            }
        }
        // The others still find each other. The one who was left over had number 9.
        assert_eq!(ask(node(1), now), Some(17));
        let later = now + AGAIN;
        assert_eq!(ask(node(1), later), None);
        assert!(ask(([99, 9, 1, 1], 5).into(), later).is_some());
    }

    #[test]
    fn a_liar_cannot_choose_whom_we_call() {
        let from = SocketAddr::from(([192, 168, 1, 5], 5));
        let credible = |partner: &str, from, is_local| {
            let partners = [node(1).ip()].into_iter();
            is_credible(partner.parse().unwrap(), from, partners, is_local)
        };
        assert!(credible("20.2.0.1:5", from, false));
        for odd in ["0.0.0.0:5", "255.255.255.255:5", "224.0.0.1:5", "20.2.0.1:0"] {
            assert!(!credible(odd, from, false), "{odd}");
            assert!(!credible(odd, from, true), "{odd}");
        }
        for private in ["127.0.0.1:5", "192.168.1.1:80"] {
            assert!(!credible(private, from, false), "{private}");
            assert!(credible(private, from, true), "{private}");
        }
        // Near a partner that we have, of the other kind, or near ourselves.
        assert!(!credible("20.1.7.7:5", from, false));
        assert!(!credible("[2600:1::1]:5", from, false));
        let from = "[2600:1::1]:5".parse().unwrap();
        assert!(!credible("[2600:1::1]:80", from, false));
        assert!(!credible("[::]:80", from, true));
        assert!(credible("[2600:2::1]:5", from, false));
    }

    #[test]
    fn partners_that_leave_make_a_node_careful() {
        let start = Instant::now();
        let mut search = Search::new(start);
        let nodes = [1, 2, 3];
        let mut now = start;
        let mut asked = Vec::new();
        for _ in 0..4 {
            asked.extend(search.whom_to_ask(&nodes, now));
            assert_eq!(search.whom_to_ask(&nodes, now + ASK / 2), None);
            now += ASK;
        }
        assert_eq!(asked, [1, 2, 3, 1]);
        assert!(!search.was_asked(9, now));
        assert!(search.was_asked(1, now));
        assert!(!search.was_asked(1, now), "only one answer each");

        // Someone who names partners again and again.
        let named = |search: &mut Search, hours: u64| {
            let (mut now, mut count) = (now, 0);
            let end = now + Duration::from_secs(hours * 60 * 60);
            while now < end {
                if let Some(id) = search.whom_to_ask(&nodes, now) {
                    assert!(search.was_asked(id, now));
                    count += 1;
                }
                now += Duration::from_secs(1);
            }
            count
        };
        let mut other = Search::new(start);
        assert!(named(&mut search, 24) <= 30);
        assert!(named(&mut other, 1) <= 8);
        (0..100).for_each(|_| other.stayed());
        assert_eq!(other.in_vain, 0);
        assert_eq!(Search::new(start).whom_to_ask(&[], start), None);
    }

    /// As a router sees it, the second call comes from the same place as the first.
    #[test]
    fn both_calls_start_at_the_same_place() {
        let volunteer = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = volunteer.local_addr().unwrap();
        let call = || call(at, CALL).unwrap();
        let (first, second) = (call(), call());
        let [first_at, second_at] = [&first, &second].map(|call| call.local_addr().unwrap());
        let other = thread::spawn(move || meet(second_at, first_at, false).unwrap());
        let mut ours = meet(first_at, second_at, true).unwrap();
        let theirs = other.join().unwrap();
        assert_eq!((ours.local_addr().unwrap(), ours.peer_addr().unwrap()), (first_at, second_at));
        ours.write_all(b"hello").unwrap();
        drop(ours);
        assert_eq!(io::read_to_string(theirs).unwrap(), "hello");
    }
}
