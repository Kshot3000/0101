use std::io::{self, ErrorKind, Read, Write};

use chacha20poly1305::{ChaCha20Poly1305, KeyInit as _, Nonce, Tag, aead::AeadInOut};
use ml_kem::{
    Decapsulate, Encapsulate, Kem, KeyExport, TryKeyInit,
    ml_kem_1024::{self, MlKem1024},
};
use thiserror::Error;
use zero1_core::{
    encoding::Encode,
    hash::{Domain, Hash256, hash512},
};
use zeroize::Zeroizing;

/// The version of everything in this file.
const VERSION: u16 = 1;

/// Blocks have up to 1,000,000 bytes, and some room is left for what goes with
/// them.
pub const MAX_MESSAGE_BYTES: usize = 1_100_000;

const PUBLIC_KEY_LEN: usize = 1_568;
const CIPHERTEXT_LEN: usize = 1_568;
const TAG_LEN: usize = 16;
const LENGTH_LEN: usize = 4;

#[derive(Debug, Error)]
pub enum LinkError {
    #[error("the connection failed: {0}")]
    Io(#[from] io::Error),
    #[error("the other side closed the connection")]
    Closed,
    #[error("the other side does not speak this version of the protocol")]
    OtherVersion,
    #[error("the other side belongs to another network")]
    OtherNetwork,
    /// Someone changed the data, or the other side does not follow the protocol.
    #[error("the data on the connection is not genuine")]
    Forged,
    #[error("a message is too long")]
    TooLong,
    /// After an error, both sides no longer agree on what comes next.
    #[error("the connection cannot be used after an error")]
    Stopped,
}

/// Starts a connection. `genesis` tells the networks apart.
///
/// Reading waits for the other side, so the stream needs a time limit.
pub fn connect<R: Read, W: Write>(
    mut reader: R,
    mut writer: W,
    genesis: &Hash256,
) -> Result<(Sender<W>, Receiver<R>), LinkError> {
    let (secret_key, public_key) = MlKem1024::generate_keypair();
    let mut sent = introduction(genesis);
    sent.extend_from_slice(&public_key.to_bytes());
    writer.write_all(&sent)?;
    writer.flush()?;

    let mut received = read_introduction(&mut reader, genesis)?;
    let ciphertext = read_array::<CIPHERTEXT_LEN>(&mut reader)?;
    let secret = Zeroizing::new(<[u8; 32]>::from(secret_key.decapsulate(&ciphertext.into())));
    received.extend_from_slice(&ciphertext);

    let [to_responder, to_initiator] = derive_keys(&secret, &sent, &received);
    let mut sender = Sender(Half::new(writer, to_responder));
    let mut receiver = Receiver(Half::new(reader, to_initiator));
    receiver.expect_proof()?;
    sender.send(&[])?;
    Ok((sender, receiver))
}

/// Answers someone who used [`connect`].
pub fn accept<R: Read, W: Write>(
    mut reader: R,
    mut writer: W,
    genesis: &Hash256,
) -> Result<(Sender<W>, Receiver<R>), LinkError> {
    // This comes first, so that the other side learns of a mismatch too.
    let mut sent = introduction(genesis);
    writer.write_all(&sent)?;
    writer.flush()?;

    let mut received = read_introduction(&mut reader, genesis)?;
    let public_key = read_array::<PUBLIC_KEY_LEN>(&mut reader)?;
    received.extend_from_slice(&public_key);
    let public_key = ml_kem_1024::EncapsulationKey::new_from_slice(&public_key)
        .map_err(|_| LinkError::Forged)?;
    let (ciphertext, secret) = public_key.encapsulate();
    let secret = Zeroizing::new(<[u8; 32]>::from(secret));
    sent.extend_from_slice(&ciphertext);
    writer.write_all(&ciphertext)?;

    let [to_responder, to_initiator] = derive_keys(&secret, &received, &sent);
    let mut sender = Sender(Half::new(writer, to_initiator));
    let mut receiver = Receiver(Half::new(reader, to_responder));
    sender.send(&[])?;
    receiver.expect_proof()?;
    Ok((sender, receiver))
}

fn introduction(genesis: &Hash256) -> Vec<u8> {
    (VERSION, *genesis).to_bytes()
}

fn read_introduction(reader: &mut impl Read, genesis: &Hash256) -> Result<Vec<u8>, LinkError> {
    let version = read_array::<2>(reader)?;
    if version != VERSION.to_le_bytes() {
        return Err(LinkError::OtherVersion);
    }
    if read_array::<32>(reader)? != genesis.0 {
        return Err(LinkError::OtherNetwork);
    }
    Ok(introduction(genesis))
}

/// The key for each direction, starting with the one to the responder.
fn derive_keys(secret: &[u8; 32], initiator: &[u8], responder: &[u8]) -> [ChaCha20Poly1305; 2] {
    // All parts have a fixed length.
    let keys = Zeroizing::new(hash512(Domain::LinkKeys, &[secret, initiator, responder]));
    let key = |bytes| ChaCha20Poly1305::new_from_slice(bytes).expect("the key has 32 bytes");
    [key(&keys[..32]), key(&keys[32..])]
}

/// One direction of a connection.
///
/// A message is sent as its length and its contents, both encrypted and
/// protected on their own. So nobody else can make the receiver wait for a
/// length that was never sent. Each gets the next number, which makes it
/// impossible to repeat, reorder or leave out anything.
struct Half<S> {
    stream: S,
    cipher: ChaCha20Poly1305,
    next: u64,
    stopped: bool,
}

impl<S> Half<S> {
    fn new(stream: S, cipher: ChaCha20Poly1305) -> Self {
        Self { stream, cipher, next: 0, stopped: false }
    }

    fn nonce(&mut self) -> Nonce {
        let mut nonce = [0; 12];
        nonce[..8].copy_from_slice(&self.next.to_le_bytes());
        self.next += 1;
        nonce.into()
    }

    fn seal(&mut self, data: &[u8], out: &mut Vec<u8>) {
        let nonce = self.nonce();
        let start = out.len();
        out.extend_from_slice(data);
        let tag = self.cipher.encrypt_inout_detached(&nonce, &[], (&mut out[start..]).into());
        out.extend_from_slice(&tag.expect("messages are far below the limit of the cipher"));
    }

    fn open(&mut self, data: &mut Vec<u8>) -> Result<(), LinkError> {
        let nonce = self.nonce();
        let split = data.len().checked_sub(TAG_LEN).ok_or(LinkError::Forged)?;
        let (contents, tag) = data.split_at_mut(split);
        let tag = Tag::try_from(&*tag).map_err(|_| LinkError::Forged)?;
        self.cipher
            .decrypt_inout_detached(&nonce, &[], contents.into(), &tag)
            .map_err(|_| LinkError::Forged)?;
        data.truncate(split);
        Ok(())
    }

    /// Refuses to go on after an error.
    fn run<T>(
        &mut self,
        action: impl FnOnce(&mut Self) -> Result<T, LinkError>,
    ) -> Result<T, LinkError> {
        if std::mem::replace(&mut self.stopped, true) {
            return Err(LinkError::Stopped);
        }
        let result = action(self)?;
        self.stopped = false;
        Ok(result)
    }
}

/// The sending half of a connection.
pub struct Sender<W>(Half<W>);

impl<W: Write> Sender<W> {
    /// Sends one message of up to [`MAX_MESSAGE_BYTES`].
    pub fn send(&mut self, message: &[u8]) -> Result<(), LinkError> {
        if message.len() > MAX_MESSAGE_BYTES {
            return Err(LinkError::TooLong);
        }
        self.0.run(|half| {
            let mut out = Vec::with_capacity(LENGTH_LEN + message.len() + 2 * TAG_LEN);
            half.seal(&(message.len() as u32).to_bytes(), &mut out);
            half.seal(message, &mut out);
            half.stream.write_all(&out)?;
            half.stream.flush()?;
            Ok(())
        })
    }
}

/// The receiving half of a connection.
pub struct Receiver<R>(Half<R>);

impl<R: Read> Receiver<R> {
    /// Waits for the next message.
    pub fn receive(&mut self) -> Result<Vec<u8>, LinkError> {
        self.0.run(|half| {
            let mut length = read_up_to(&mut half.stream, LENGTH_LEN + TAG_LEN)?;
            half.open(&mut length)?;
            let length: [u8; LENGTH_LEN] = length.try_into().map_err(|_| LinkError::Forged)?;
            let length = u32::from_le_bytes(length) as usize;
            if length > MAX_MESSAGE_BYTES {
                return Err(LinkError::TooLong);
            }
            let mut message = read_up_to(&mut half.stream, length + TAG_LEN)?;
            half.open(&mut message)?;
            Ok(message)
        })
    }

    /// The first message is empty. It only shows that the other side has the
    /// same keys.
    fn expect_proof(&mut self) -> Result<(), LinkError> {
        if self.receive()?.is_empty() { Ok(()) } else { Err(LinkError::Forged) }
    }
}

/// Reads `len` bytes. Memory grows only as they arrive.
fn read_up_to(reader: &mut impl Read, len: usize) -> Result<Vec<u8>, LinkError> {
    let mut data = Vec::new();
    reader.take(len as u64).read_to_end(&mut data)?;
    if data.len() == len { Ok(data) } else { Err(LinkError::Closed) }
}

fn read_array<const N: usize>(reader: &mut impl Read) -> Result<[u8; N], LinkError> {
    let mut data = [0; N];
    reader.read_exact(&mut data).map_err(|error| match error.kind() {
        ErrorKind::UnexpectedEof => LinkError::Closed,
        _ => LinkError::Io(error),
    })?;
    Ok(data)
}
