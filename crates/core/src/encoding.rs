//! The canonical binary format.
//!
//! Integers are little-endian and fixed width; lists carry a `u32` length.
//! Every value has exactly one valid encoding, and decoding rejects all others.

use thiserror::Error;

use crate::hash::Hash256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum DecodeError {
    #[error("data ended early")]
    UnexpectedEnd,
    #[error("extra bytes after the value")]
    TrailingBytes,
    #[error("list is longer than allowed")]
    TooLong,
    #[error("invalid value for {0}")]
    Invalid(&'static str),
}

pub trait Encode {
    fn encode(&self, out: &mut Vec<u8>);

    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode(&mut out);
        out
    }
}

pub trait Decode: Sized {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError>;

    /// Decodes a value that must fill `bytes` exactly.
    fn from_bytes(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader(bytes);
        let value = Self::decode(&mut reader)?;
        if reader.0.is_empty() { Ok(value) } else { Err(DecodeError::TrailingBytes) }
    }
}

/// Reads values from the front of a byte slice.
pub struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    pub fn take(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
        let (head, tail) = self.0.split_at_checked(len).ok_or(DecodeError::UnexpectedEnd)?;
        self.0 = tail;
        Ok(head)
    }

    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        Ok(self.take(N)?.try_into().expect("take returns N bytes"))
    }

    fn length(&mut self, max: usize) -> Result<usize, DecodeError> {
        let len = u32::decode(self)? as usize;
        if len > max { Err(DecodeError::TooLong) } else { Ok(len) }
    }

    pub fn byte_list(&mut self, max: usize) -> Result<Vec<u8>, DecodeError> {
        let len = self.length(max)?;
        Ok(self.take(len)?.to_vec())
    }

    pub fn list<T: Decode>(&mut self, max: usize) -> Result<Vec<T>, DecodeError> {
        let len = self.length(max)?;
        // Memory grows only as items really arrive, whatever length was claimed.
        let mut items = Vec::new();
        for _ in 0..len {
            items.push(T::decode(self)?);
        }
        Ok(items)
    }
}

fn encode_length(len: usize, out: &mut Vec<u8>) {
    u32::try_from(len).expect("lists stay far below 4 GiB").encode(out);
}

pub fn encode_byte_list(bytes: &[u8], out: &mut Vec<u8>) {
    encode_length(bytes.len(), out);
    out.extend_from_slice(bytes);
}

pub fn encode_list<T: Encode>(items: &[T], out: &mut Vec<u8>) {
    encode_length(items.len(), out);
    for item in items {
        item.encode(out);
    }
}

macro_rules! integers {
    ($($t:ty),*) => {$(
        impl Encode for $t {
            fn encode(&self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }
        }
        impl Decode for $t {
            fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
                Ok(Self::from_le_bytes(input.array()?))
            }
        }
    )*};
}
integers!(u8, u16, u32, u64);

impl<A: Encode, B: Encode> Encode for (A, B) {
    fn encode(&self, out: &mut Vec<u8>) {
        self.0.encode(out);
        self.1.encode(out);
    }
}

impl<A: Decode, B: Decode> Decode for (A, B) {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok((A::decode(input)?, B::decode(input)?))
    }
}

impl Encode for Hash256 {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.0);
    }
}

impl Decode for Hash256 {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self(input.array()?))
    }
}
