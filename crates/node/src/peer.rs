//! One connection to another node, with a thread for each direction.

use std::{
    collections::VecDeque,
    io::{self, ErrorKind, Read, Write},
    net::{IpAddr, Ipv6Addr, Shutdown, SocketAddr, TcpStream},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use zero1_core::{
    encoding::{Decode, DecodeError, Encode, Reader, encode_list},
    hash::Hash256,
};
use zero1_net::{LinkError, Receiver, Sender, accept, connect};

/// How long two nodes may take until both know who they are talking to.
const GREETING_TIME: Duration = Duration::from_secs(10);
/// How long the largest message may take. Even a slow home connection needs
/// only a fraction of this.
const MESSAGE_TIME: Duration = Duration::from_secs(60);
/// How long to wait for the next message. Nodes say something every 30 seconds.
const QUIET_TIME: Duration = Duration::from_secs(120);

/// How many other nodes one greeting names.
pub const MAX_NODES: usize = 100;

/// The first message in each direction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Greeting {
    /// Chosen at random when the program starts. Shows when a node has reached
    /// itself, or the same node twice.
    pub name: u64,
    /// Where it takes connections, or 0 if it does not.
    pub port: u16,
    /// Whether it has no place left. It then ends the connection, but the nodes
    /// that it names can help.
    pub is_full: bool,
    /// Other nodes that it has reached itself.
    pub nodes: Vec<SocketAddr>,
}

pub struct Address(pub SocketAddr);

impl Encode for Address {
    fn encode(&self, out: &mut Vec<u8>) {
        let ip = match self.0.ip() {
            IpAddr::V4(ip) => ip.to_ipv6_mapped(),
            IpAddr::V6(ip) => ip,
        };
        out.extend_from_slice(&ip.octets());
        self.0.port().encode(out);
    }
}

impl Decode for Address {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let ip = Ipv6Addr::from(input.array::<16>()?).to_canonical();
        Ok(Self(SocketAddr::new(ip, u16::decode(input)?)))
    }
}

impl Encode for Greeting {
    fn encode(&self, out: &mut Vec<u8>) {
        self.name.encode(out);
        self.port.encode(out);
        u8::from(self.is_full).encode(out);
        let nodes: Vec<_> = self.nodes.iter().copied().map(Address).collect();
        encode_list(&nodes, out);
    }
}

impl Decode for Greeting {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let (name, port) = <(u64, u16)>::decode(input)?;
        let is_full = match u8::decode(input)? {
            0 => false,
            1 => true,
            _ => return Err(DecodeError::Invalid("a yes or no is neither")),
        };
        let nodes = input.list::<Address>(MAX_NODES)?;
        let nodes = nodes.into_iter().map(|node| node.0).collect();
        Ok(Self { name, port, is_full, nodes })
    }
}

/// A stream on which everything must be done by a certain time. A limit on each
/// single read would let someone stretch a message forever, byte by byte.
#[derive(Clone)]
pub struct Timed {
    stream: Arc<TcpStream>,
    deadline: Arc<Mutex<Instant>>,
}

impl Timed {
    pub fn new(stream: Arc<TcpStream>, time: Duration) -> Self {
        Self { stream, deadline: Arc::new(Mutex::new(Instant::now() + time)) }
    }

    fn allow(&self, time: Duration) {
        *lock(&self.deadline) = Instant::now() + time;
    }

    fn left(&self) -> io::Result<Option<Duration>> {
        let left = lock(&self.deadline).saturating_duration_since(Instant::now());
        if left.is_zero() { Err(ErrorKind::TimedOut.into()) } else { Ok(Some(left)) }
    }
}

impl Read for Timed {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(self.left()?)?;
        (&*self.stream).read(buffer)
    }
}

impl Write for Timed {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(self.left()?)?;
        (&*self.stream).write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.stream).flush()
    }
}

/// A connection on which both sides have greeted each other.
pub struct Connection {
    pub greeting: Greeting,
    pub flow: Arc<Flow>,
    pub incoming: Incoming,
    pub outgoing: Outgoing,
}

/// Encrypts the connection and exchanges greetings.
pub fn greet(
    stream: TcpStream,
    we_called: bool,
    genesis: &Hash256,
    greeting: &Greeting,
) -> Result<Connection, LinkError> {
    stream.set_nodelay(true)?;
    let stream = Arc::new(stream);
    let reader = Timed::new(stream.clone(), GREETING_TIME);
    let writer = Timed::new(stream.clone(), GREETING_TIME);
    let start = if we_called { connect } else { accept };
    let (mut sender, mut receiver) = start(reader.clone(), writer.clone(), genesis)?;
    sender.send(&greeting.to_bytes())?;
    let theirs = Greeting::from_bytes(&receiver.receive()?).map_err(|_| LinkError::Forged)?;

    let flow = Arc::new(Flow { stream, state: Mutex::default(), changed: Condvar::new() });
    Ok(Connection {
        greeting: theirs,
        flow: flow.clone(),
        incoming: Incoming { receiver, time: reader },
        outgoing: Outgoing { sender, time: writer, flow },
    })
}

/// What the threads of a connection share with the rest of the program.
pub struct Flow {
    stream: Arc<TcpStream>,
    state: Mutex<FlowState>,
    changed: Condvar,
}

#[derive(Default)]
struct FlowState {
    queue: VecDeque<Vec<u8>>,
    /// In the queue or being sent.
    bytes: usize,
    /// Whether the last message that arrived is dealt with.
    handled: bool,
    closed: bool,
    /// When a block last came from there that we did not have.
    gave_block: Option<Instant>,
}

impl Flow {
    /// Adds a message to those to be sent.
    pub fn push(&self, message: Vec<u8>) {
        let mut state = lock(&self.state);
        if !state.closed {
            state.bytes += message.len();
            state.queue.push_back(message);
            self.changed.notify_all();
        }
    }

    /// Where the connection starts on this computer.
    pub fn local_address(&self) -> io::Result<SocketAddr> {
        self.stream.local_addr()
    }

    /// How many bytes wait to be sent.
    pub fn waiting(&self) -> usize {
        lock(&self.state).bytes
    }

    /// Lets the next message be read.
    pub fn set_handled(&self) {
        lock(&self.state).handled = true;
        self.changed.notify_all();
    }

    pub fn set_gave_block(&self) {
        lock(&self.state).gave_block = Some(Instant::now());
    }

    pub fn gave_block(&self) -> Option<Instant> {
        lock(&self.state).gave_block
    }

    /// Waits until the last message is dealt with. So each node has at most one
    /// waiting here, whatever it sends. Returns whether to go on.
    pub fn wait_handled(&self) -> bool {
        let state = lock(&self.state);
        let mut state = self
            .changed
            .wait_while(state, |state| !state.handled && !state.closed)
            .unwrap_or_else(PoisonError::into_inner);
        state.handled = false;
        !state.closed
    }

    /// Ends the connection, and with it both threads.
    pub fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        state.queue.clear();
        self.changed.notify_all();
        // It may have ended already.
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

pub struct Incoming {
    receiver: Receiver<Timed>,
    time: Timed,
}

impl Incoming {
    pub fn next(&mut self) -> Result<Vec<u8>, LinkError> {
        self.time.allow(QUIET_TIME);
        self.receiver.receive()
    }
}

pub struct Outgoing {
    sender: Sender<Timed>,
    time: Timed,
    flow: Arc<Flow>,
}

impl Outgoing {
    /// Sends what is in the queue until the connection ends.
    pub fn run(mut self) {
        loop {
            let state = lock(&self.flow.state);
            let mut state = self
                .flow
                .changed
                .wait_while(state, |state| state.queue.is_empty() && !state.closed)
                .unwrap_or_else(PoisonError::into_inner);
            let Some(message) = state.queue.pop_front().filter(|_| !state.closed) else { return };
            drop(state);
            self.time.allow(MESSAGE_TIME);
            if self.sender.send(&message).is_err() {
                return self.flow.close();
            }
            lock(&self.flow.state).bytes -= message.len();
        }
    }
}

/// Nothing that holds these locks can leave things half done.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::{net::TcpListener, thread};

    use super::*;

    fn greeting(name: u64) -> Greeting {
        let nodes = vec!["1.2.3.4:5".parse().unwrap(), "[2001:db8::1]:65535".parse().unwrap()];
        Greeting { name, port: 7, is_full: name == 2, nodes }
    }

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (ours, listener.accept().unwrap().0)
    }

    #[test]
    fn greetings_survive_the_trip() {
        let (a, b) = pair();
        let genesis = Hash256([1; 32]);
        let other = thread::spawn(move || greet(b, false, &genesis, &greeting(2)).unwrap());
        let a = greet(a, true, &genesis, &greeting(1)).unwrap();
        let mut b = other.join().unwrap();
        assert_eq!((a.greeting, b.greeting), (greeting(2), greeting(1)));

        a.flow.push(b"hello".to_vec());
        thread::spawn(move || a.outgoing.run());
        assert_eq!(b.incoming.next().unwrap(), b"hello");
        while a.flow.waiting() > 0 {
            thread::yield_now();
        }
        a.flow.close();
        assert!(b.incoming.next().is_err());
        assert!(!a.flow.wait_handled());
    }

    #[test]
    fn a_trickle_does_not_buy_time() {
        let (a, b) = pair();
        let mut slow = Timed::new(Arc::new(a), Duration::from_millis(300));
        let sender = thread::spawn(move || {
            while (&b).write_all(&[0]).is_ok() {
                thread::sleep(Duration::from_millis(20));
            }
        });
        let start = Instant::now();
        let mut buffer = [0; 1_000];
        assert!(slow.read_exact(&mut buffer).is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
        drop(slow);
        sender.join().unwrap();
    }
}
