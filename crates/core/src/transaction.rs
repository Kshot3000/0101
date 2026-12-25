//! Payments and the signatures that authorize them.

use std::collections::HashMap;

use thiserror::Error;

use crate::{
    address::Address,
    amount::Amount,
    encoding::{Decode, DecodeError, Encode, Reader, encode_byte_list, encode_list},
    hash::{Domain, Hash256, hash256, hash512},
    keys::{
        self, BACKUP_KEY_LEN, BACKUP_SIGNATURE_LEN, KeySet, PRIMARY_KEY_LEN, PRIMARY_SIGNATURE_LEN,
        RandomnessError,
    },
    network::Network,
    one_time::{ONE_TIME_ID_LEN, ONE_TIME_SIGNATURE_LEN, recover_public_key},
};

pub const TX_VERSION: u16 = 1;
pub const MAX_INPUTS: usize = 2_000;
pub const MAX_OUTPUTS: usize = 2_000;
pub const MAX_WITNESSES: usize = 16;
pub const MAX_PAYLOAD_BYTES: usize = 128;

/// Points at one output of an earlier transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OutPoint {
    pub txid: Hash256,
    pub index: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxOutput {
    pub amount: Amount,
    pub address: Address,
}

/// Proof that the owner of one address approved the transaction. It carries
/// what is needed for one key and the hashes of the other two, which together
/// give the address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Witness {
    /// The key itself is left out, because it follows from the signature.
    OneTime {
        id: [u8; ONE_TIME_ID_LEN],
        primary_hash: Hash256,
        backup_hash: Hash256,
        signature: Box<[u8; ONE_TIME_SIGNATURE_LEN]>,
    },
    Primary {
        one_time_hash: Hash256,
        key: Box<[u8; PRIMARY_KEY_LEN]>,
        backup_hash: Hash256,
        signature: Box<[u8; PRIMARY_SIGNATURE_LEN]>,
    },
    Backup {
        one_time_hash: Hash256,
        primary_hash: Hash256,
        key: Box<[u8; BACKUP_KEY_LEN]>,
        signature: Box<[u8; BACKUP_SIGNATURE_LEN]>,
    },
}

impl Witness {
    /// The address this witness speaks for. A one-time signature that is not
    /// valid for the message gives some other, meaningless address.
    pub fn address(&self, message: &[u8]) -> Address {
        match self {
            Self::OneTime { id, primary_hash, backup_hash, signature } => {
                let key = recover_public_key(id, message, signature);
                Address::from_key_hashes(&keys::one_time_key_hash(&key), primary_hash, backup_hash)
            }
            Self::Primary { one_time_hash, key, backup_hash, .. } => {
                Address::from_key_hashes(one_time_hash, &keys::primary_key_hash(key), backup_hash)
            }
            Self::Backup { one_time_hash, primary_hash, key, .. } => {
                Address::from_key_hashes(one_time_hash, primary_hash, &keys::backup_key_hash(key))
            }
        }
    }

    /// Checks the signature. The caller must also compare [`Witness::address`]
    /// with the owner's, which is the whole check for a one-time signature.
    pub fn verify(&self, message: &[u8]) -> bool {
        match self {
            Self::OneTime { .. } => true,
            Self::Primary { key, signature, .. } => keys::verify_primary(key, message, signature),
            Self::Backup { key, signature, .. } => keys::verify_backup(key, message, signature),
        }
    }
}

/// Remembers which one-time keys have been used. This is what keeps coins safe
/// from forged one-time signatures, so a wallet must store it with care.
pub trait OneTimeLog {
    /// Asks to sign `message` with the one-time key of `address`.
    ///
    /// Return true only if that key has never signed another message, on this
    /// device or any other, and only after saving the message to disk. When in
    /// doubt, such as after restoring a backup, return false. The payment is
    /// then signed with the primary key, which is larger but always safe.
    fn claim(&mut self, address: &Address, message: &[u8; 64]) -> bool;
}

/// Which of an address's reusable keys to sign with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyChoice {
    Primary,
    Backup,
}

/// A payment, or the coinbase that pays miners in each block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transaction {
    pub version: u16,
    pub inputs: Vec<OutPoint>,
    pub outputs: Vec<TxOutput>,
    /// Extra data, allowed only in a coinbase.
    pub payload: Vec<u8>,
    /// One per distinct spending address, in order of first use. Kept apart
    /// from the rest so that old signatures can be discarded.
    pub witnesses: Vec<Witness>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum SignError {
    #[error("the number of spent outputs does not match the inputs")]
    SpentOutputs,
    #[error("no key was given for one of the spending addresses")]
    MissingKey,
    #[error(transparent)]
    Randomness(#[from] RandomnessError),
}

impl Transaction {
    /// An unsigned payment.
    pub fn payment(inputs: Vec<OutPoint>, outputs: Vec<TxOutput>) -> Self {
        Self { version: TX_VERSION, inputs, outputs, payload: Vec::new(), witnesses: Vec::new() }
    }

    pub fn coinbase(outputs: Vec<TxOutput>, payload: Vec<u8>) -> Self {
        Self { version: TX_VERSION, inputs: Vec::new(), outputs, payload, witnesses: Vec::new() }
    }

    pub fn is_coinbase(&self) -> bool {
        self.inputs.is_empty()
    }

    fn encode_body(&self, out: &mut Vec<u8>) {
        self.version.encode(out);
        encode_list(&self.inputs, out);
        encode_list(&self.outputs, out);
        encode_byte_list(&self.payload, out);
    }

    fn body(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_body(&mut out);
        out
    }

    /// Identifies the payment. Signatures are left out, so nobody can change
    /// the id of someone else's payment.
    pub fn txid(&self) -> Hash256 {
        hash256(Domain::TxId, &[&self.body()])
    }

    /// Commits to the signatures.
    pub fn witness_hash(&self) -> Hash256 {
        let mut out = Vec::new();
        encode_list(&self.witnesses, &mut out);
        hash256(Domain::Witness, &[&out])
    }

    /// The message that every owner signs. It covers the network, the whole
    /// payment, and the amount and address of each output being spent, so a
    /// wallet cannot be tricked about the fee.
    pub fn signing_message(&self, network: Network, spent: &[TxOutput]) -> [u8; 64] {
        let mut spent_bytes = Vec::new();
        encode_list(spent, &mut spent_bytes);
        hash512(Domain::SigHash, &[&[network.id()], &self.body(), &spent_bytes])
    }

    /// Signs for every spending address, replacing any existing witnesses.
    /// `spent` lists the output behind each input, in the same order.
    pub fn sign(
        &mut self,
        network: Network,
        spent: &[TxOutput],
        keys: &[&KeySet],
        choice: KeyChoice,
    ) -> Result<(), SignError> {
        if spent.len() != self.inputs.len() {
            return Err(SignError::SpentOutputs);
        }
        let message = self.signing_message(network, spent);
        self.witnesses = witnesses(spent, keys, |_, keys| {
            Ok(match choice {
                KeyChoice::Primary => primary_witness(keys, &message)?,
                KeyChoice::Backup => Witness::Backup {
                    one_time_hash: keys.one_time_hash(),
                    primary_hash: keys.primary_hash(),
                    key: Box::new(*keys.backup_public()),
                    signature: Box::new(keys.sign_backup(&message)?),
                },
            })
        })?;
        Ok(())
    }

    /// Signs as [`Transaction::sign`] does, with the small one-time signature
    /// wherever that is safe and the primary key everywhere else.
    pub fn sign_everyday(
        &mut self,
        network: Network,
        spent: &[TxOutput],
        keys: &[&KeySet],
        log: &mut impl OneTimeLog,
    ) -> Result<(), SignError> {
        if spent.len() != self.inputs.len() {
            return Err(SignError::SpentOutputs);
        }
        let message = self.signing_message(network, spent);
        self.witnesses = witnesses(spent, keys, |address, keys| {
            if self.pays(address) || !log.claim(address, &message) {
                return Ok(primary_witness(keys, &message)?);
            }
            Ok(Witness::OneTime {
                id: *keys.one_time_id(),
                primary_hash: keys.primary_hash(),
                backup_hash: keys.backup_hash(),
                signature: Box::new(keys.sign_one_time(&message)),
            })
        })?;
        Ok(())
    }

    /// Whether any output goes to this address.
    pub fn pays(&self, address: &Address) -> bool {
        self.outputs.iter().any(|output| output.address == *address)
    }
}

/// Makes a witness for every spending address, in the required order.
fn witnesses(
    spent: &[TxOutput],
    keys: &[&KeySet],
    mut witness: impl FnMut(&Address, &KeySet) -> Result<Witness, SignError>,
) -> Result<Vec<Witness>, SignError> {
    let mut by_address: HashMap<Address, &KeySet> =
        keys.iter().map(|keys| (keys.address(), *keys)).collect();
    distinct_addresses(spent)
        .iter()
        .map(|address| {
            let keys = by_address.remove(address).ok_or(SignError::MissingKey)?;
            witness(address, keys)
        })
        .collect()
}

fn primary_witness(keys: &KeySet, message: &[u8]) -> Result<Witness, RandomnessError> {
    Ok(Witness::Primary {
        one_time_hash: keys.one_time_hash(),
        key: Box::new(*keys.primary_public()),
        backup_hash: keys.backup_hash(),
        signature: Box::new(keys.sign_primary(message)?),
    })
}

/// The addresses being spent from, each once, in order of first use.
pub fn distinct_addresses(spent: &[TxOutput]) -> Vec<Address> {
    let mut seen = std::collections::HashSet::new();
    spent.iter().map(|output| output.address).filter(|address| seen.insert(*address)).collect()
}

impl Encode for OutPoint {
    fn encode(&self, out: &mut Vec<u8>) {
        self.txid.encode(out);
        self.index.encode(out);
    }
}

impl Decode for OutPoint {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self { txid: Hash256::decode(input)?, index: u32::decode(input)? })
    }
}

impl Encode for TxOutput {
    fn encode(&self, out: &mut Vec<u8>) {
        self.amount.units().encode(out);
        self.address.encode(out);
    }
}

impl Decode for TxOutput {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let amount =
            Amount::from_units(u64::decode(input)?).ok_or(DecodeError::Invalid("amount"))?;
        Ok(Self { amount, address: Address::decode(input)? })
    }
}

const PRIMARY_TAG: u8 = 1;
const BACKUP_TAG: u8 = 2;
const ONE_TIME_TAG: u8 = 3;

impl Encode for Witness {
    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::OneTime { id, primary_hash, backup_hash, signature } => {
                ONE_TIME_TAG.encode(out);
                out.extend_from_slice(id);
                primary_hash.encode(out);
                backup_hash.encode(out);
                out.extend_from_slice(&**signature);
            }
            Self::Primary { one_time_hash, key, backup_hash, signature } => {
                PRIMARY_TAG.encode(out);
                one_time_hash.encode(out);
                out.extend_from_slice(&**key);
                backup_hash.encode(out);
                out.extend_from_slice(&**signature);
            }
            Self::Backup { one_time_hash, primary_hash, key, signature } => {
                BACKUP_TAG.encode(out);
                one_time_hash.encode(out);
                primary_hash.encode(out);
                out.extend_from_slice(&**key);
                out.extend_from_slice(&**signature);
            }
        }
    }
}

impl Decode for Witness {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match u8::decode(input)? {
            ONE_TIME_TAG => Ok(Self::OneTime {
                id: input.array()?,
                primary_hash: Hash256::decode(input)?,
                backup_hash: Hash256::decode(input)?,
                signature: Box::new(input.array()?),
            }),
            PRIMARY_TAG => Ok(Self::Primary {
                one_time_hash: Hash256::decode(input)?,
                key: Box::new(input.array()?),
                backup_hash: Hash256::decode(input)?,
                signature: Box::new(input.array()?),
            }),
            BACKUP_TAG => Ok(Self::Backup {
                one_time_hash: Hash256::decode(input)?,
                primary_hash: Hash256::decode(input)?,
                key: Box::new(input.array()?),
                signature: Box::new(input.array()?),
            }),
            _ => Err(DecodeError::Invalid("signature type")),
        }
    }
}

impl Encode for Transaction {
    fn encode(&self, out: &mut Vec<u8>) {
        self.encode_body(out);
        encode_list(&self.witnesses, out);
    }
}

impl Decode for Transaction {
    fn decode(input: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            version: u16::decode(input)?,
            inputs: input.list(MAX_INPUTS)?,
            outputs: input.list(MAX_OUTPUTS)?,
            payload: input.byte_list(MAX_PAYLOAD_BYTES)?,
            witnesses: input.list(MAX_WITNESSES)?,
        })
    }
}
