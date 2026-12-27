//! Finds other nodes, and lists this one, in the public address book that
//! BitTorrent programs keep together ([BEP 5], also called the Mainline DHT).
//!
//! A new node has to hear of others somewhere. A list inside the program needs
//! servers that never move, but homes get new addresses all the time. So every
//! node that others can call lists itself, again and again, under an entry that
//! follows from the genesis block.
//!
//! The book is spread over millions of computers, each of which stores the
//! entries whose numbers are closest to its own. To find those, one asks a few
//! computers for closer ones, then these, and so on.
//!
//! Anyone can write anything there. What comes back is only a hint where nodes
//! could be, and is never believed about anything else. This program asks and
//! lists, but answers no questions itself, and says so ([BEP 43]).
//!
//! [BEP 5]: https://www.bittorrent.org/beps/bep_0005.html
//! [BEP 43]: https://www.bittorrent.org/beps/bep_0043.html

use std::{
    collections::{HashMap, HashSet},
    io::{self, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket},
    time::{Duration, Instant},
};

use zero1_core::hash::{Domain, Hash256, hash256};

use crate::book::group;

/// Computers that tell newcomers about others in the book. Common BitTorrent
/// programs start at the same ones.
const ENTRANCES: [&str; 4] = [
    "router.bittorrent.com:6881",
    "dht.transmissionbt.com:6881",
    "router.utorrent.com:6881",
    "dht.libtorrent.org:25401",
];

/// How many computers store an entry.
const COPIES: usize = 8;
/// How many questions are open at a time.
const MAX_OPEN: usize = 8;
const MAX_QUESTIONS: usize = 200;
/// How many computers that were not asked yet to remember, the closest ones.
const MAX_CANDIDATES: usize = 100;
const ANSWER_TIME: Duration = Duration::from_millis(1_500);
const SEARCH_TIME: Duration = Duration::from_secs(30);
/// How many nodes to take from one search, and from one answer.
const MAX_FOUND: usize = 200;
const MAX_FOUND_IN_ANSWER: usize = 50;
/// What a computer wants to hear again when something is listed there.
const MAX_TOKEN: usize = 128;
const MAX_PACKET: usize = 4_096;
/// How deep the parts of an answer can be inside each other.
const MAX_DEPTH: usize = 6;

type Number = [u8; 20];

/// Where to enter the book, as names with ports.
pub fn entrances() -> Vec<String> {
    ENTRANCES.map(String::from).to_vec()
}

/// The entry for the nodes of one network.
fn entry(genesis: &Hash256) -> Number {
    let hash = hash256(Domain::Directory, &[&genesis.0]);
    hash.0[..20].try_into().expect("a hash is longer")
}

/// Asks the public address book.
pub struct Directory {
    entrances: Vec<String>,
    entry: Number,
    /// Computers that answered the last time someone did, in case the entrances
    /// are gone.
    known: Vec<Computer>,
    /// Whether computers at home can take part, which is of use only in tests.
    private: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Findings {
    /// Whether anyone answered.
    pub answered: bool,
    /// Where nodes could be.
    pub nodes: Vec<SocketAddr>,
    /// How many computers have listed this node.
    pub listed: usize,
}

/// A computer that takes part in the book.
#[derive(Clone, Debug)]
struct Computer {
    at: SocketAddrV4,
    /// How far its number is from the entry. Not known of an entrance.
    distance: Option<Number>,
    token: Vec<u8>,
}

impl Directory {
    pub fn new(entrances: Vec<String>, genesis: &Hash256, private: bool) -> Self {
        Self { entrances, entry: entry(genesis), known: Vec::new(), private }
    }

    /// Looks up nodes. With a `port`, this one is listed too, as reachable there
    /// at the address that others see. This takes a few seconds.
    pub fn visit(&mut self, port: Option<u16>) -> io::Result<Findings> {
        let mut search = Search::new(self.private);
        self.known.iter().cloned().for_each(|computer| search.suggest(computer));
        for name in &self.entrances {
            // Some may no longer exist.
            for at in name.to_socket_addrs().into_iter().flatten() {
                if let SocketAddr::V4(at) = at {
                    search.suggest(Computer { at, distance: None, token: Vec::new() });
                }
            }
        }

        let mut talk = Talk::new()?;
        let end = Instant::now() + SEARCH_TIME;
        let mut named = Vec::new();
        loop {
            while talk.open.len() < MAX_OPEN
                && let Some(computer) = search.next()
            {
                talk.ask(computer, ("get_peers", self.entry, None))?;
            }
            if talk.open.is_empty() || Instant::now() > end {
                break;
            }
            let Some((mut computer, answer)) = talk.listen()? else { continue };
            let Some(answer) = read_answer(&answer) else { continue };
            for (number, at) in answer.closer {
                let distance = Some(distance(&number, &self.entry));
                search.suggest(Computer { at, distance, token: Vec::new() });
            }
            named.push(answer.nodes);
            computer.distance = Some(distance(&answer.number, &self.entry));
            computer.token = answer.token;
            search.answered(computer);
        }

        let answered = !search.answered.is_empty();
        let mut findings = Findings { answered, nodes: take_turns(&named), listed: 0 };
        // While this computer is offline, nobody answers.
        if answered {
            self.known = search.answered.clone();
        }
        if let Some(port) = port {
            // Whatever still arrives for the first one came too late.
            let mut talk = Talk::new()?;
            for computer in search.closest() {
                let token = computer.token.clone();
                talk.ask(computer, ("announce_peer", self.entry, Some((port, &token))))?;
            }
            while !talk.open.is_empty() {
                if let Some((_, answer)) = talk.listen()? {
                    findings.listed += usize::from(read_answer(&answer).is_some());
                }
            }
        }
        Ok(findings)
    }
}

/// Takes one node from each answer, then another, and so on. This way, a liar who
/// names many leaves room for the others.
fn take_turns(named: &[Vec<SocketAddrV4>]) -> Vec<SocketAddr> {
    let mut seen = HashSet::new();
    let turns =
        (0..MAX_FOUND_IN_ANSWER).flat_map(|turn| named.iter().map(move |one| one.get(turn)));
    let nodes = turns.flatten().filter(|node| seen.insert(**node));
    nodes.take(MAX_FOUND).map(|node| SocketAddr::V4(*node)).collect()
}

/// Whom to ask next.
struct Search {
    private: bool,
    /// Those that were not asked yet, closest first.
    candidates: Vec<Computer>,
    /// Those that answered, closest first.
    answered: Vec<Computer>,
    seen: HashSet<SocketAddrV4>,
    questions: usize,
}

impl Search {
    fn new(private: bool) -> Self {
        let (candidates, answered, seen) = (Vec::new(), Vec::new(), HashSet::new());
        Self { private, candidates, answered, seen, questions: 0 }
    }

    fn suggest(&mut self, computer: Computer) {
        let (ip, port) = (*computer.at.ip(), computer.at.port());
        let is_odd = ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() || port == 0;
        let is_private = group(ip.into()).is_none();
        if is_odd || is_private && !self.private || !self.seen.insert(computer.at) {
            return;
        }
        self.candidates.push(computer);
        self.candidates.sort_by_key(|computer| computer.distance);
        self.candidates.truncate(MAX_CANDIDATES);
    }

    /// The closest one that was not asked, unless enough that are closer have
    /// answered.
    fn next(&mut self) -> Option<Computer> {
        while self.questions < MAX_QUESTIONS && !self.candidates.is_empty() {
            let computer = self.candidates.remove(0);
            let closest = self.closest();
            if closest.len() == COPIES && computer.distance > closest[COPIES - 1].distance {
                return None;
            }
            // Numbers are free to choose. Without this, one computer could take
            // all places next to the entry.
            if self.is_crowded(&computer) {
                continue;
            }
            self.questions += 1;
            return Some(computer);
        }
        None
    }

    fn is_crowded(&self, computer: &Computer) -> bool {
        let of = |computer: &Computer| group((*computer.at.ip()).into());
        of(computer).is_some() && self.answered.iter().any(|other| of(other) == of(computer))
    }

    fn answered(&mut self, computer: Computer) {
        if !self.is_crowded(&computer) {
            self.answered.push(computer);
            self.answered.sort_by_key(|computer| computer.distance);
        }
    }

    /// Those that should store the entry.
    fn closest(&self) -> Vec<Computer> {
        let can_store = self.answered.iter().filter(|computer| !computer.token.is_empty());
        can_store.take(COPIES).cloned().collect()
    }
}

/// Questions that wait for an answer.
struct Talk {
    socket: UdpSocket,
    /// A number of our own, which every question must have.
    number: Number,
    open: HashMap<[u8; 4], (Computer, Instant)>,
}

/// What to do, for which entry, and for listing also the port and the token.
type Question<'a> = (&'a str, Number, Option<(u16, &'a [u8])>);

impl Talk {
    fn new() -> io::Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        Ok(Self { socket, number: random()?, open: HashMap::new() })
    }

    fn ask(&mut self, computer: Computer, question: Question) -> io::Result<()> {
        // Others cannot guess it, so they cannot answer in someone else's name.
        let id = random()?;
        // An error is like a lost packet.
        let _ = self.socket.send_to(&write_question(&self.number, &id, question), computer.at);
        self.open.insert(id, (computer, Instant::now() + ANSWER_TIME));
        Ok(())
    }

    /// Waits for the next answer. `None` if something else happened.
    fn listen(&mut self) -> io::Result<Option<(Computer, Vec<u8>)>> {
        let now = Instant::now();
        self.open.retain(|_, (_, end)| *end > now);
        let Some(end) = self.open.values().map(|(_, end)| *end).min() else { return Ok(None) };
        self.socket.set_read_timeout(Some(end - now))?;
        let mut buffer = [0; MAX_PACKET];
        // Windows reports here if an earlier packet did not arrive.
        let Ok((len, from)) = self.socket.recv_from(&mut buffer) else { return Ok(None) };
        let answer = &buffer[..len];
        let id = Value::read(answer).and_then(|answer| answer.get(b"t")?.bytes());
        let Some(id) = id.and_then(|id| <[u8; 4]>::try_from(id).ok()) else { return Ok(None) };
        if self.open.get(&id).is_none_or(|(asked, _)| SocketAddr::V4(asked.at) != from) {
            return Ok(None);
        }
        let (computer, _) = self.open.remove(&id).expect("it was just there");
        Ok(Some((computer, answer.to_vec())))
    }
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(bytes)
}

fn distance(a: &Number, b: &Number) -> Number {
    std::array::from_fn(|place| a[place] ^ b[place])
}

/// The keys have to be in alphabetical order.
fn write_question(number: &Number, id: &[u8; 4], (name, entry, list): Question) -> Vec<u8> {
    let mut text = b"d1:ad2:id".to_vec();
    write_bytes(&mut text, number);
    if list.is_some() {
        // Our port is not the one that this packet comes from.
        text.extend(b"12:implied_porti0e");
    }
    text.extend(b"9:info_hash");
    write_bytes(&mut text, &entry);
    if let Some((port, token)) = list {
        write!(text, "4:porti{port}e5:token").expect("writing to memory cannot fail");
        write_bytes(&mut text, token);
    }
    text.extend(b"e1:q");
    write_bytes(&mut text, name.as_bytes());
    text.extend(b"2:roi1e1:t");
    write_bytes(&mut text, id);
    text.extend(b"1:y1:qe");
    text
}

fn write_bytes(text: &mut Vec<u8>, bytes: &[u8]) {
    write!(text, "{}:", bytes.len()).expect("writing to memory cannot fail");
    text.extend(bytes);
}

#[derive(Debug, PartialEq, Eq)]
struct Answer {
    number: Number,
    token: Vec<u8>,
    nodes: Vec<SocketAddrV4>,
    closer: Vec<(Number, SocketAddrV4)>,
}

/// `None` if it makes no sense, or reports an error.
fn read_answer(data: &[u8]) -> Option<Answer> {
    let value = Value::read(data)?;
    if value.get(b"y")?.bytes()? != b"r" {
        return None;
    }
    let answer = value.get(b"r")?;
    let bytes = |key| answer.get(key).and_then(Value::bytes).unwrap_or_default();
    let address = |bytes: &[u8]| {
        let [a, b, c, d, high, low] = bytes.try_into().ok()?;
        Some(SocketAddrV4::new([a, b, c, d].into(), u16::from_be_bytes([high, low])))
    };
    let nodes = match answer.get(b"values") {
        Some(Value::List(nodes)) => &nodes[..],
        _ => &[],
    };
    let nodes = nodes.iter().filter_map(|node| address(node.bytes()?));
    let (closer, _) = bytes(b"nodes").as_chunks::<26>();
    let closer = closer.iter();
    let closer = closer.filter_map(|one| Some((one[..20].try_into().ok()?, address(&one[20..])?)));
    Some(Answer {
        number: bytes(b"id").try_into().ok()?,
        token: Some(bytes(b"token")).filter(|token| token.len() <= MAX_TOKEN)?.to_vec(),
        nodes: nodes.take(MAX_FOUND_IN_ANSWER).collect(),
        closer: closer.collect(),
    })
}

/// The parts of a packet. BitTorrent calls this format bencoding.
#[derive(Debug, PartialEq, Eq)]
enum Value<'a> {
    /// No number in an answer is of use here.
    Number,
    Bytes(&'a [u8]),
    List(Vec<Value<'a>>),
    Map(Vec<(&'a [u8], Value<'a>)>),
}

impl<'a> Value<'a> {
    fn read(data: &'a [u8]) -> Option<Self> {
        let mut rest = data;
        Self::read_next(&mut rest, MAX_DEPTH)
    }

    fn read_next(rest: &mut &'a [u8], depth: usize) -> Option<Self> {
        let depth = depth.checked_sub(1)?;
        match rest.first()? {
            b'i' => {
                *rest = &rest[1..];
                until(rest, b'e')?;
                Some(Self::Number)
            }
            b'l' => {
                *rest = &rest[1..];
                let mut list = Vec::new();
                while !take_end(rest)? {
                    list.push(Self::read_next(rest, depth)?);
                }
                Some(Self::List(list))
            }
            b'd' => {
                *rest = &rest[1..];
                let mut map = Vec::new();
                while !take_end(rest)? {
                    map.push((read_bytes(rest)?, Self::read_next(rest, depth)?));
                }
                Some(Self::Map(map))
            }
            _ => read_bytes(rest).map(Self::Bytes),
        }
    }

    fn get(&self, key: &[u8]) -> Option<&Self> {
        let Self::Map(map) = self else { return None };
        map.iter().find(|(name, _)| *name == key).map(|(_, value)| value)
    }

    fn bytes(&self) -> Option<&'a [u8]> {
        if let Self::Bytes(bytes) = self { Some(bytes) } else { None }
    }
}

/// What comes before `end`, which is taken away too.
fn until<'a>(rest: &mut &'a [u8], end: u8) -> Option<&'a [u8]> {
    let len = rest.iter().position(|byte| *byte == end)?;
    let found = &rest[..len];
    *rest = &rest[len + 1..];
    Some(found)
}

fn take_end(rest: &mut &[u8]) -> Option<bool> {
    let is_end = *rest.first()? == b'e';
    if is_end {
        *rest = &rest[1..];
    }
    Some(is_end)
}

fn read_bytes<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = std::str::from_utf8(until(rest, b':')?).ok()?.parse().ok()?;
    let (found, after) = rest.split_at_checked(len)?;
    *rest = after;
    Some(found)
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
    };

    use super::*;

    const GENESIS: Hash256 = Hash256([7; 32]);

    /// Under which entry, and where.
    type Listed = (Number, SocketAddrV4);

    /// Computers that keep an address book together, as BitTorrent programs do.
    struct Pretend {
        computers: Vec<(Number, SocketAddrV4)>,
        /// What each of them has listed.
        stored: Arc<Mutex<Vec<Vec<Listed>>>>,
        questions: Arc<Mutex<usize>>,
        stopped: Arc<AtomicBool>,
        threads: Vec<JoinHandle<()>>,
    }

    impl Pretend {
        /// `change` can falsify what one of them answers.
        fn new(count: u8, change: fn(usize, Vec<u8>) -> Vec<u8>) -> Self {
            let sockets: Vec<_> =
                (0..count).map(|_| UdpSocket::bind("127.0.0.1:0").unwrap()).collect();
            let computers = sockets.iter().zip(0..).map(|(socket, number)| {
                let SocketAddr::V4(at) = socket.local_addr().unwrap() else { unreachable!() };
                let number = hash256(Domain::Address, &[&[number]]).0;
                (number[..20].try_into().unwrap(), at)
            });
            let computers: Vec<_> = computers.collect();
            let stored = Arc::new(Mutex::new(vec![Vec::new(); sockets.len()]));
            let (questions, stopped) = (Arc::new(Mutex::new(0)), Arc::new(AtomicBool::new(false)));
            let threads = sockets.into_iter().enumerate().map(|(place, socket)| {
                let (all, stored) = (computers.clone(), stored.clone());
                let (questions, stopped) = (questions.clone(), stopped.clone());
                thread::spawn(move || {
                    socket.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
                    let mut buffer = [0; MAX_PACKET];
                    while !stopped.load(Ordering::Relaxed) {
                        let Ok((len, from)) = socket.recv_from(&mut buffer) else { continue };
                        *questions.lock().unwrap() += 1;
                        let mut stored = stored.lock().unwrap();
                        let answer = answer(place, &all, &mut stored[place], &buffer[..len], from);
                        let _ = socket.send_to(&change(place, answer), from);
                    }
                })
            });
            let threads = threads.collect();
            Self { computers, stored, questions, stopped, threads }
        }

        fn visitor(&self) -> Directory {
            Directory::new(vec![self.computers[0].1.to_string()], &GENESIS, true)
        }

        /// The places of the computers that should store the entry.
        fn closest(&self) -> Vec<usize> {
            let mut places: Vec<_> = (0..self.computers.len()).collect();
            places.sort_by_key(|place| distance(&self.computers[*place].0, &entry(&GENESIS)));
            places.truncate(COPIES);
            places.sort_unstable();
            places
        }
    }

    impl Drop for Pretend {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::Relaxed);
            self.threads.drain(..).for_each(|thread| thread.join().unwrap());
        }
    }

    fn compact(at: &SocketAddrV4) -> Vec<u8> {
        [&at.ip().octets()[..], &at.port().to_be_bytes()].concat()
    }

    /// Answers a question, and checks that it is as the rules say.
    fn answer(
        place: usize,
        all: &[(Number, SocketAddrV4)],
        stored: &mut Vec<Listed>,
        data: &[u8],
        from: SocketAddr,
    ) -> Vec<u8> {
        let question = Value::read(data).unwrap();
        let details = question.get(b"a").unwrap();
        assert_eq!(details.get(b"id").unwrap().bytes().unwrap().len(), 20);
        let entry: Number = details.get(b"info_hash").unwrap().bytes().unwrap().try_into().unwrap();
        let token = format!("{place} knows {}", from.ip());

        let mut text = b"d1:rd2:id".to_vec();
        write_bytes(&mut text, &all[place].0);
        match question.get(b"q").unwrap().bytes().unwrap() {
            b"get_peers" => {
                // Each knows only some of the others, more of those near itself.
                let mut others = all.to_vec();
                others.sort_by_key(|(number, _)| distance(number, &all[place].0));
                others.truncate(12);
                others.extend(all.iter().skip(place % 5).step_by(5));
                others.sort_by_key(|(number, _)| distance(number, &entry));
                others.truncate(8);
                let nodes: Vec<_> = others
                    .iter()
                    .flat_map(|(number, at)| [&number[..], &compact(at)].concat())
                    .collect();
                text.extend(b"5:nodes");
                write_bytes(&mut text, &nodes);
                text.extend(b"5:token");
                write_bytes(&mut text, token.as_bytes());
                let listed: Vec<_> = stored.iter().filter(|one| one.0 == entry).collect();
                if !listed.is_empty() {
                    text.extend(b"6:valuesl");
                    listed.iter().for_each(|(_, at)| write_bytes(&mut text, &compact(at)));
                    text.push(b'e');
                }
            }
            b"announce_peer" => {
                assert_eq!(details.get(b"token").unwrap().bytes().unwrap(), token.as_bytes());
                let SocketAddr::V4(from) = from else { unreachable!() };
                let start = data.windows(7).position(|part| part == b"4:porti").unwrap() + 7;
                let port = until(&mut &data[start..], b'e').unwrap();
                let port = std::str::from_utf8(port).unwrap().parse().unwrap();
                stored.push((entry, SocketAddrV4::new(*from.ip(), port)));
            }
            other => panic!("unknown question {other:?}"),
        }
        text.extend(b"e1:t");
        write_bytes(&mut text, question.get(b"t").unwrap().bytes().unwrap());
        text.extend(b"1:y1:re");
        text
    }

    fn node(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    #[test]
    fn listed_nodes_are_found() {
        let book = Pretend::new(60, |_, answer| answer);
        let found = book.visitor().visit(None).unwrap();
        assert_eq!(found, Findings { answered: true, nodes: vec![], listed: 0 });

        let mut first = book.visitor();
        assert_eq!(first.visit(Some(1_001)).unwrap().listed, COPIES);
        // It is where everyone looks for it, and nowhere else.
        let stored = book.stored.lock().unwrap().clone();
        let places: Vec<_> = (0..stored.len()).filter(|at| !stored[*at].is_empty()).collect();
        assert_eq!(places, book.closest());

        assert_eq!(book.visitor().visit(Some(1_002)).unwrap().nodes, [node("127.0.0.1:1001")]);
        *book.questions.lock().unwrap() = 0;
        let mut nodes = book.visitor().visit(None).unwrap().nodes;
        nodes.sort_unstable();
        assert_eq!(nodes, [node("127.0.0.1:1001"), node("127.0.0.1:1002")]);
        // It did not ask everyone.
        assert!(*book.questions.lock().unwrap() < 45);

        // Another network has another entry.
        let entrance = vec![book.computers[0].1.to_string()];
        let mut other = Directory::new(entrance, &Hash256([8; 32]), true);
        assert_eq!(other.visit(None).unwrap().nodes, []);

        // The second visit works without the entrances.
        first.entrances.clear();
        assert_eq!(first.visit(None).unwrap().nodes.len(), 2);

        // While nobody answers, it does not forget whom to ask.
        let nobody = UdpSocket::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(at) = nobody.local_addr().unwrap() else { unreachable!() };
        first.known = vec![Computer { at, distance: None, token: Vec::new() }];
        assert!(!first.visit(None).unwrap().answered);
        assert_eq!(first.known.len(), 1);
    }

    #[test]
    fn some_that_lie_or_are_silent_do_no_harm() {
        let book = Pretend::new(60, |place, answer| match place {
            0 => answer,
            place if place % 6 == 1 => Vec::new(),
            place if place % 6 == 2 => answer[..answer.len() / 2].to_vec(),
            place if place % 6 == 3 => b"d1:eli201e5:Errore1:t4:aaaa1:y1:ee".to_vec(),
            _ => answer,
        });
        assert!(book.visitor().visit(Some(1_001)).unwrap().listed >= COPIES / 2);
        assert_eq!(book.visitor().visit(None).unwrap().nodes, [node("127.0.0.1:1001")]);
    }

    /// BitTorrent programs have to agree on who is closest.
    #[test]
    fn distance_is_as_the_rules_say() {
        assert_eq!(distance(&[0b1100; 20], &[0b1010; 20]), [0b0110; 20]);
    }

    #[test]
    fn nobody_there_is_no_error() {
        // Nobody listens on the first, and the second does not exist.
        let closed = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
        let entrances = vec![closed, "nonsense".into()];
        let found = Directory::new(entrances, &GENESIS, true).visit(Some(1)).unwrap();
        assert_eq!(found, Findings::default());
    }

    #[test]
    fn answers_of_others_do_not_count() {
        let mut talk = Talk::new().unwrap();
        let asked = UdpSocket::bind("127.0.0.1:0").unwrap();
        let other = UdpSocket::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(at) = asked.local_addr().unwrap() else { unreachable!() };
        let computer = Computer { at, distance: None, token: Vec::new() };
        talk.ask(computer, ("get_peers", [1; 20], None)).unwrap();
        let mut buffer = [0; MAX_PACKET];
        let (len, _) = asked.recv_from(&mut buffer).unwrap();
        let id = Value::read(&buffer[..len]).unwrap().get(b"t").unwrap().bytes().unwrap();
        let port = talk.socket.local_addr().unwrap().port();
        let answer = |id: &[u8]| [b"d1:t4:", id, b"1:y1:re"].concat();
        let made_up: Vec<u8> = id.iter().map(|byte| !byte).collect();

        other.send_to(&answer(id), ("127.0.0.1", port)).unwrap();
        assert!(talk.listen().unwrap().is_none());
        asked.send_to(&answer(&made_up), ("127.0.0.1", port)).unwrap();
        assert!(talk.listen().unwrap().is_none());
        asked.send_to(&answer(id), ("127.0.0.1", port)).unwrap();
        assert!(talk.listen().unwrap().is_some());
        assert!(talk.open.is_empty());
    }

    #[test]
    fn one_owner_cannot_take_all_places() {
        let computer = |ip: [u8; 4], near: u8| {
            let distance = Some([near; 20]);
            Computer { at: SocketAddrV4::new(ip.into(), 1), distance, token: vec![1] }
        };
        let mut search = Search::new(false);
        for number in 1..=20 {
            search.suggest(computer([9, 9, 1, number], number));
            search.suggest(computer([20 + number, 1, 1, 1], 100 + number));
        }
        // These cannot be on the internet.
        for ip in [[127, 0, 0, 1], [192, 168, 1, 1], [0, 0, 0, 0], [224, 0, 0, 1]] {
            search.suggest(computer(ip, 0));
        }
        let mut count = 0;
        while let Some(next) = search.next() {
            search.answered(next);
            count += 1;
        }
        assert_eq!(count, COPIES);
        let closest = search.closest();
        assert_eq!(closest.len(), COPIES);
        assert_eq!(closest.iter().filter(|one| one.at.ip().octets()[0] == 9).count(), 1);
    }

    #[test]
    fn everyone_gets_a_turn() {
        let at = |ip: u8, number: usize| SocketAddrV4::new([ip, 1, 1, 1].into(), number as u16);
        let liars = (1..=20).map(|ip| (1..=MAX_FOUND_IN_ANSWER).map(|n| at(ip, n)).collect());
        let mut named: Vec<Vec<_>> = liars.collect();
        named.push(vec![at(99, 1), at(1, 1)]);
        let nodes = take_turns(&named);
        assert_eq!(nodes.len(), MAX_FOUND);
        assert!(nodes.contains(&SocketAddr::V4(at(99, 1))));
        assert_eq!(nodes.iter().collect::<HashSet<_>>().len(), MAX_FOUND);
    }

    #[test]
    fn nonsense_is_refused() {
        let good = b"d1:rd2:id20:abcdefghij01234567895:token8:aoeusnth6:valuesl6:axje.u6:idhtnmee\
            1:t2:aa1:y1:re";
        let answer = read_answer(good).unwrap();
        assert_eq!((answer.token, answer.nodes.len()), (b"aoeusnth".to_vec(), 2));
        for len in 0..good.len() {
            assert_eq!(read_answer(&good[..len]), None);
        }
        let deep = [vec![b'l'; 4_000], vec![b'e'; 4_000]].concat();
        assert_eq!(Value::read(&deep), None);
        for bad in [
            &deep[..],
            b"",
            b"99999999999999999999999:a",
            b"-1:a",
            b"d1:y1:re",
            b"d1:rd2:id3:abce1:y1:re",
            b"d1:rle1:y1:re",
        ] {
            assert_eq!(read_answer(bad), None);
        }
    }
}
