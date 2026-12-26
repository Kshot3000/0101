use std::{
    io::{self, PipeReader, PipeWriter, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
};

use zero1_core::hash::Hash256;
use zero1_net::{LinkError, MAX_MESSAGE_BYTES, Receiver, Sender, accept, connect};

const GENESIS: Hash256 = Hash256([1; 32]);
/// How much each side sends before the first message: version, network, key or
/// secret, and an empty message.
const HANDSHAKE_LEN: usize = 2 + 32 + 1_568 + 36;

/// What an attacker on the line sees and does.
#[derive(Default)]
struct Line {
    seen: Vec<u8>,
    /// Which byte to change.
    flip: Option<usize>,
    /// Lets nothing through any more.
    cut: bool,
}

struct Wire {
    out: PipeWriter,
    line: Arc<Mutex<Line>>,
}

impl Write for Wire {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut data = data.to_vec();
        {
            let mut line = self.line.lock().unwrap();
            let start = line.seen.len();
            if let Some(byte) = line.flip.and_then(|at| data.get_mut(at.checked_sub(start)?)) {
                *byte ^= 1;
            }
            line.seen.extend_from_slice(&data);
            if line.cut {
                return Ok(data.len());
            }
        }
        self.out.write_all(&data)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type Side = Result<(Sender<Wire>, Receiver<PipeReader>), LinkError>;

/// Connects two nodes. `lines` are those from the initiator and back.
fn link(lines: [&Arc<Mutex<Line>>; 2], networks: [Hash256; 2]) -> (Side, Side) {
    let (initiator_in, responder_out) = io::pipe().unwrap();
    let (responder_in, initiator_out) = io::pipe().unwrap();
    let to_responder = Wire { out: initiator_out, line: lines[0].clone() };
    let to_initiator = Wire { out: responder_out, line: lines[1].clone() };
    thread::scope(|scope| {
        let responder = scope.spawn(|| accept(responder_in, to_initiator, &networks[1]));
        (connect(initiator_in, to_responder, &networks[0]), responder.join().unwrap())
    })
}

#[test]
fn messages_arrive_in_both_directions() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let messages: Vec<Vec<u8>> =
        [0, 1, 1_000, MAX_MESSAGE_BYTES, 5].iter().map(|len| vec![*len as u8; *len]).collect();
    let messages = &messages;
    let talk = |(mut sender, mut receiver): (Sender<TcpStream>, Receiver<TcpStream>)| {
        thread::scope(|scope| {
            scope.spawn(move || {
                for message in messages {
                    sender.send(message).unwrap();
                }
                // Too long, but the connection stays usable.
                let long = vec![0; MAX_MESSAGE_BYTES + 1];
                assert!(matches!(sender.send(&long), Err(LinkError::TooLong)));
                sender.send(b"end").unwrap();
            });
            for message in messages {
                assert_eq!(receiver.receive().unwrap(), *message);
            }
            assert_eq!(receiver.receive().unwrap(), b"end");
        });
    };
    thread::scope(|scope| {
        scope.spawn(|| {
            let (stream, _) = listener.accept().unwrap();
            talk(accept(stream.try_clone().unwrap(), stream, &GENESIS).unwrap());
        });
        let stream = TcpStream::connect(address).unwrap();
        talk(connect(stream.try_clone().unwrap(), stream, &GENESIS).unwrap());
    });
}

#[test]
fn the_line_shows_nothing() {
    let message = b"a payment that nobody on the way should see";
    let mut recordings = Vec::new();
    for _ in 0..2 {
        let lines: [Arc<Mutex<Line>>; 2] = Default::default();
        let (initiator, responder) = link(lines.each_ref(), [GENESIS; 2]);
        let (mut sender, _in) = initiator.unwrap();
        let (_out, mut receiver) = responder.unwrap();
        for _ in 0..2 {
            sender.send(message).unwrap();
            assert_eq!(receiver.receive().unwrap(), message);
        }
        let seen = lines[0].lock().unwrap().seen.clone();
        assert_eq!(seen.len(), HANDSHAKE_LEN + 2 * (message.len() + 36));
        assert!(!seen.windows(8).any(|part| message.windows(8).any(|other| part == other)));
        recordings.extend(seen[HANDSHAKE_LEN..].chunks(message.len() + 36).map(<[u8]>::to_vec));
    }
    // The same message never looks the same twice.
    recordings.sort();
    recordings.dedup();
    assert_eq!(recordings.len(), 4);
}

#[test]
fn a_changed_handshake_fails() {
    for direction in 0..2 {
        for at in (0..HANDSHAKE_LEN).step_by(53).chain([1, 2, 33, HANDSHAKE_LEN - 1]) {
            let lines: [Arc<Mutex<Line>>; 2] = Default::default();
            lines[direction].lock().unwrap().flip = Some(at);
            let (initiator, responder) = link(lines.each_ref(), [GENESIS; 2]);
            // Whoever receives the change notices it, or the other one does.
            assert!(initiator.is_err() || responder.is_err(), "{direction} {at}");
        }
    }
}

#[test]
fn both_sides_learn_that_the_networks_differ() {
    let lines: [Arc<Mutex<Line>>; 2] = Default::default();
    let (initiator, responder) = link(lines.each_ref(), [GENESIS, Hash256([2; 32])]);
    assert!(matches!(initiator, Err(LinkError::OtherNetwork)));
    assert!(matches!(responder, Err(LinkError::OtherNetwork)));
}

/// Someone on the line drops, repeats, swaps, changes or cuts off messages.
#[test]
fn nobody_can_change_the_conversation() {
    type Frames = Vec<Vec<u8>>;
    let try_with = |change: &dyn Fn(&mut Frames)| {
        let lines: [Arc<Mutex<Line>>; 2] = Default::default();
        let (initiator_in, responder_out) = io::pipe().unwrap();
        let (responder_in, initiator_out) = io::pipe().unwrap();
        let mut attacker = initiator_out.try_clone().unwrap();
        let to_responder = Wire { out: initiator_out, line: lines[0].clone() };
        let to_initiator = Wire { out: responder_out, line: lines[1].clone() };
        let (mut sender, mut receiver) = thread::scope(|scope| {
            let responder = scope.spawn(|| accept(responder_in, to_initiator, &GENESIS));
            let (sender, _) = connect(initiator_in, to_responder, &GENESIS).unwrap();
            (sender, responder.join().unwrap().unwrap().1)
        });
        lines[0].lock().unwrap().cut = true;
        for message in ["first", "other", "third"] {
            sender.send(message.as_bytes()).unwrap();
        }
        drop(sender);
        let seen = lines[0].lock().unwrap().seen[HANDSHAKE_LEN..].to_vec();
        let mut frames: Frames = seen.chunks(5 + 36).map(<[u8]>::to_vec).collect();
        change(&mut frames);
        attacker.write_all(&frames.concat()).unwrap();
        drop(attacker);
        let mut received = Vec::new();
        let error = loop {
            match receiver.receive() {
                Ok(message) => received.push(message),
                Err(error) => break error,
            }
        };
        assert!(matches!(receiver.receive(), Err(LinkError::Stopped)));
        (received, error)
    };

    let (received, error) = try_with(&|_| ());
    assert_eq!(received, [&b"first"[..], b"other", b"third"]);
    assert!(matches!(error, LinkError::Closed));

    let changes: [&dyn Fn(&mut Frames); 5] = [
        &|frames| drop(frames.remove(1)),
        &|frames| frames.insert(1, frames[0].clone()),
        &|frames| frames.swap(1, 2),
        &|frames| frames[1][0] ^= 1,
        &|frames| frames[1][30] ^= 128,
    ];
    for change in changes {
        let (received, error) = try_with(change);
        assert_eq!(received, [b"first"]);
        assert!(matches!(error, LinkError::Forged), "{error}");
    }
    // Cut off in the length or in the contents.
    for left in [10, 30] {
        let (received, error) = try_with(&|frames| {
            frames.truncate(2);
            frames[1].truncate(left);
        });
        assert_eq!(received, [b"first"]);
        assert!(matches!(error, LinkError::Closed));
    }
}

/// The two directions have different keys, so nobody can send a node its own
/// messages.
#[test]
fn an_echo_is_refused() {
    let lines: [Arc<Mutex<Line>>; 2] = Default::default();
    let (initiator_in, responder_out) = io::pipe().unwrap();
    let (responder_in, initiator_out) = io::pipe().unwrap();
    let mut attacker = responder_out.try_clone().unwrap();
    let to_responder = Wire { out: initiator_out, line: lines[0].clone() };
    let to_initiator = Wire { out: responder_out, line: lines[1].clone() };
    thread::scope(|scope| {
        scope.spawn(|| accept(responder_in, to_initiator, &GENESIS).map(|_| ()).unwrap());
        let (mut sender, mut receiver) = connect(initiator_in, to_responder, &GENESIS).unwrap();
        lines[0].lock().unwrap().cut = true;
        sender.send(b"hello").unwrap();
        attacker.write_all(&lines[0].lock().unwrap().seen[HANDSHAKE_LEN..]).unwrap();
        assert!(matches!(receiver.receive(), Err(LinkError::Forged)));
    });
}

/// Junk must not cause a panic or a long wait for data that never comes.
#[test]
fn junk_is_refused() {
    let mut good = vec![1, 0];
    good.extend(GENESIS.0);
    // Every coefficient of this key is out of range.
    let bad_key = [good.clone(), vec![255; 1_568]].concat();
    for (junk, expected) in [
        (vec![], "Closed"),
        (b"GET / HTTP/1.1\r\n\r\n".to_vec(), "OtherVersion"),
        (good, "Closed"),
        (bad_key, "Forged"),
    ] {
        let result = accept(&junk[..], io::sink(), &GENESIS);
        assert_eq!(format!("{:?}", result.err().unwrap()), expected);
    }
}
