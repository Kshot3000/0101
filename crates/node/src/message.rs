//! What nodes say to each other.

use std::{net::SocketAddr, sync::Arc};

use zero1_core::{
    address::Address as CoinAddress,
    block::{Block, BlockHeader, Coinbase, MAX_BLOCK_BYTES, MAX_BLOCK_COINS},
    encoding::{Decode, DecodeError, Encode, Reader, encode_list},
    hash::Hash256,
    state_root::StateParts,
    transaction::Transaction,
    validation::MAX_TX_BYTES,
};
use zero1_storage::CoinPage;

use crate::peer::Address;

/// How many ids fit in a message.
pub const MAX_IDS: usize = 2_500;
/// How many blocks a node names to find out what it is missing. Honest nodes need
/// fewer than 70. Many such questions can wait in memory at once.
const MAX_LANDMARKS: usize = 100;
/// Each payment has at least one input and one output.
const MAX_PAYMENTS: usize = MAX_BLOCK_COINS / 2;
/// About how large a page of unspent outputs is.
pub const COINS_BYTES: usize = 500_000;
/// Each takes at least 86 bytes.
const MAX_COINS: usize = COINS_BYTES / 80;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    /// Shows that the connection still works.
    Ping,
    /// Asks which blocks come after the first of these that the other node has
    /// on its selected chain.
    GetIds {
        known: Vec<Hash256>,
    },
    /// Answers `GetIds`. Every block comes after those it builds on. If there
    /// are `more`, the last one is where to continue.
    Ids {
        ids: Vec<Hash256>,
        more: bool,
    },
    GetBlocks(Vec<Hash256>),
    Block(Arc<Block>),
    /// A new block without its payments, since most nodes have those already.
    NewBlock {
        header: BlockHeader,
        coinbase: Coinbase,
        payments: Vec<Hash256>,
    },
    /// Asks for some payments of a block by their number in it.
    GetBlockPayments {
        block: Hash256,
        numbers: Vec<u32>,
    },
    BlockPayments {
        block: Hash256,
        payments: Vec<Transaction>,
    },
    /// Asks for the ids of all waiting payments.
    GetPool,
    /// Offers waiting payments.
    HavePayments(Vec<Hash256>),
    GetPayments(Vec<Hash256>),
    Payment(Transaction),
    /// A new payment that only the receiver should hear of for now.
    QuietPayment(Transaction),
    /// Answers `GetBlocks` for a block that the node does not have, usually
    /// because it has discarded the signatures.
    NoBlock(Hash256),
    /// Like `GetIds`, but asks for the headers.
    GetHeaders {
        known: Vec<Hash256>,
    },
    /// Answers `GetHeaders` with what comes after the block `after`, in the same
    /// order as `Ids`.
    Headers {
        after: Hash256,
        headers: Vec<BlockHeader>,
        more: bool,
    },
    /// Asks for the hashes of all parts of the unspent outputs as seen from a
    /// block.
    GetParts(Hash256),
    Parts {
        block: Hash256,
        parts: StateParts,
    },
    /// Asks for some of these outputs, starting with a key.
    GetCoins {
        block: Hash256,
        from: Hash256,
    },
    Coins {
        block: Hash256,
        page: CoinPage,
    },
    /// Answers `GetParts` and `GetCoins` if the node does not know the unspent
    /// outputs as seen from this block.
    NoCoins(Hash256),
    /// Asks the other node to name one that takes no calls either, and to tell that
    /// one about us, so that both can call each other.
    GetPartner,
    /// Answers `GetPartner`, maybe later: where the other one calls from, and the name
    /// from its greeting. It gets the same about us at the same moment.
    Partner {
        node: SocketAddr,
        name: u64,
    },
    /// Tells a caller where whoever runs this node would like to be paid. Those who mine
    /// can share a little of what they earn.
    RewardAt(CoinAddress),
}

impl Message {
    /// If this is an encoded question with a possibly large answer, splits it
    /// into questions whose answers are at most about 1 MB each. A node can
    /// then answer them one by one, as fast as the other side takes them.
    pub fn split_question(data: &[u8]) -> Option<Vec<Self>> {
        if !matches!(data.first(), Some(1 | 3 | 6 | 10 | 13 | 15 | 17)) {
            return None;
        }
        let split = |ids: Vec<Hash256>, size, kind: fn(Vec<Hash256>) -> Self| {
            ids.chunks(size).map(|part| kind(part.to_vec())).collect()
        };
        Some(match Self::from_bytes(data).ok()? {
            Self::GetBlocks(ids) => split(ids, 1, Self::GetBlocks),
            Self::GetPayments(ids) => split(ids, MAX_BLOCK_BYTES / MAX_TX_BYTES, Self::GetPayments),
            other => vec![other],
        })
    }
}

impl Message {
    /// Reads a message that the program around the hub deals with.
    pub fn for_program(data: &[u8]) -> Option<Self> {
        if !matches!(data.first(), Some(21..=23)) {
            return None;
        }
        Self::from_bytes(data).ok()
    }
}

impl Encode for Message {
    fn encode(&self, out: &mut Vec<u8>) {
        let tag: u8 = match self {
            Self::Ping => 0,
            Self::GetIds { .. } => 1,
            Self::Ids { .. } => 2,
            Self::GetBlocks(_) => 3,
            Self::Block(_) => 4,
            Self::NewBlock { .. } => 5,
            Self::GetBlockPayments { .. } => 6,
            Self::BlockPayments { .. } => 7,
            Self::GetPool => 8,
            Self::HavePayments(_) => 9,
            Self::GetPayments(_) => 10,
            Self::Payment(_) => 11,
            Self::NoBlock(_) => 12,
            Self::GetHeaders { .. } => 13,
            Self::Headers { .. } => 14,
            Self::GetParts(_) => 15,
            Self::Parts { .. } => 16,
            Self::GetCoins { .. } => 17,
            Self::Coins { .. } => 18,
            Self::NoCoins(_) => 19,
            Self::QuietPayment(_) => 20,
            Self::GetPartner => 21,
            Self::Partner { .. } => 22,
            Self::RewardAt(_) => 23,
        };
        tag.encode(out);
        match self {
            Self::Ping | Self::GetPool | Self::GetPartner => {}
            Self::GetIds { known: ids }
            | Self::GetHeaders { known: ids }
            | Self::GetBlocks(ids)
            | Self::HavePayments(ids)
            | Self::GetPayments(ids) => encode_list(ids, out),
            Self::Ids { ids, more } => {
                encode_list(ids, out);
                u8::from(*more).encode(out);
            }
            Self::Block(block) => block.encode(out),
            Self::NewBlock { header, coinbase, payments } => {
                header.encode(out);
                coinbase.encode(out);
                encode_list(payments, out);
            }
            Self::GetBlockPayments { block, numbers } => {
                block.encode(out);
                encode_list(numbers, out);
            }
            Self::BlockPayments { block, payments } => {
                block.encode(out);
                encode_list(payments, out);
            }
            Self::Payment(payment) | Self::QuietPayment(payment) => payment.encode(out),
            Self::NoBlock(id) | Self::GetParts(id) | Self::NoCoins(id) => id.encode(out),
            Self::Headers { after, headers, more } => {
                after.encode(out);
                encode_list(headers, out);
                u8::from(*more).encode(out);
            }
            Self::Parts { block, parts } => {
                block.encode(out);
                parts.encode(out);
            }
            Self::GetCoins { block, from } => {
                block.encode(out);
                from.encode(out);
            }
            Self::Coins { block, page } => {
                block.encode(out);
                encode_list(&page.coins, out);
                u8::from(page.more).encode(out);
            }
            Self::Partner { node, name } => {
                Address(*node).encode(out);
                name.encode(out);
            }
            Self::RewardAt(address) => address.encode(out),
        }
    }
}

impl Decode for Message {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(match u8::decode(input)? {
            0 => Self::Ping,
            1 => Self::GetIds { known: input.list(MAX_LANDMARKS)? },
            2 => Self::Ids { ids: input.list(MAX_IDS)?, more: decode_more(input)? },
            3 => Self::GetBlocks(input.list(MAX_IDS)?),
            4 => Self::Block(Arc::new(Block::decode(input)?)),
            5 => Self::NewBlock {
                header: BlockHeader::decode(input)?,
                coinbase: Coinbase::decode(input)?,
                payments: input.list(MAX_PAYMENTS)?,
            },
            6 => Self::GetBlockPayments {
                block: Hash256::decode(input)?,
                numbers: input.list(MAX_PAYMENTS)?,
            },
            7 => Self::BlockPayments {
                block: Hash256::decode(input)?,
                payments: input.list(MAX_PAYMENTS)?,
            },
            8 => Self::GetPool,
            9 => Self::HavePayments(input.list(MAX_IDS)?),
            10 => Self::GetPayments(input.list(MAX_IDS)?),
            11 => Self::Payment(Transaction::decode(input)?),
            12 => Self::NoBlock(Hash256::decode(input)?),
            13 => Self::GetHeaders { known: input.list(MAX_LANDMARKS)? },
            14 => Self::Headers {
                after: Hash256::decode(input)?,
                headers: input.list(MAX_IDS)?,
                more: decode_more(input)?,
            },
            15 => Self::GetParts(Hash256::decode(input)?),
            16 => Self::Parts { block: Hash256::decode(input)?, parts: StateParts::decode(input)? },
            17 => Self::GetCoins { block: Hash256::decode(input)?, from: Hash256::decode(input)? },
            18 => Self::Coins {
                block: Hash256::decode(input)?,
                page: CoinPage { coins: input.list(MAX_COINS)?, more: decode_more(input)? },
            },
            19 => Self::NoCoins(Hash256::decode(input)?),
            20 => Self::QuietPayment(Transaction::decode(input)?),
            21 => Self::GetPartner,
            22 => Self::Partner { node: Address::decode(input)?.0, name: u64::decode(input)? },
            23 => Self::RewardAt(CoinAddress::decode(input)?),
            _ => return Err(DecodeError::Invalid("message kind")),
        })
    }
}

fn decode_more(input: &mut Reader<'_>) -> Result<bool, DecodeError> {
    match u8::decode(input)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(DecodeError::Invalid("mark for more")),
    }
}
