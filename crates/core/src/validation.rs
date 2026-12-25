//! The checks a payment must pass.

use std::collections::HashSet;

use thiserror::Error;

use crate::{
    amount::Amount,
    encoding::Encode,
    network::Network,
    transaction::{
        MAX_INPUTS, MAX_OUTPUTS, MAX_PAYLOAD_BYTES, MAX_WITNESSES, TX_VERSION, Transaction,
        TxOutput, Witness, distinct_addresses,
    },
    utxo::UtxoView,
};

pub const MAX_TX_BYTES: usize = 100_000;

/// Newly mined coins can be spent after this many blocks, about 17 minutes.
pub const COINBASE_MATURITY: u64 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum TxError {
    #[error("unknown transaction version")]
    Version,
    #[error("transaction is too large")]
    TooLarge,
    #[error("a payment needs at least one input")]
    NoInputs,
    #[error("a payment needs at least one output")]
    NoOutputs,
    #[error("the same input is spent twice")]
    DuplicateInput,
    #[error("an output has no value")]
    ZeroOutput,
    #[error("the outputs add up to more than the supply cap")]
    OutputOverflow,
    #[error("only a coinbase may carry extra data")]
    UnexpectedPayload,
    #[error("a coinbase cannot have inputs or signatures")]
    MalformedCoinbase,
    #[error("an input is missing or already spent")]
    MissingInput,
    #[error("newly mined coins cannot be spent yet")]
    ImmatureCoinbase,
    #[error("the outputs exceed the inputs")]
    Overspend,
    /// Also the result of an invalid one-time signature.
    #[error("the signatures do not match the spending addresses")]
    WrongSigners,
    #[error("everyday keys have been switched off, use the backup key")]
    PrimaryKeysDisabled,
    #[error("an address cannot be paid by its own one-time signature")]
    OneTimeReuse,
    #[error("a signature is invalid")]
    BadSignature,
}

/// What a payment is checked against.
#[derive(Clone, Copy, Debug)]
pub struct SpendContext {
    pub network: Network,
    /// Position in the block order at which the payment takes effect.
    pub position: u64,
    /// The emergency switch: false once the network has agreed that ML-DSA is
    /// broken. From then on only one-time and backup keys can spend.
    pub primary_keys_enabled: bool,
}

fn check_common(tx: &Transaction) -> Result<(), TxError> {
    if tx.version != TX_VERSION {
        return Err(TxError::Version);
    }
    if tx.inputs.len() > MAX_INPUTS
        || tx.outputs.len() > MAX_OUTPUTS
        || tx.witnesses.len() > MAX_WITNESSES
        || tx.payload.len() > MAX_PAYLOAD_BYTES
        || tx.to_bytes().len() > MAX_TX_BYTES
    {
        return Err(TxError::TooLarge);
    }
    if tx.outputs.iter().any(|output| output.amount == Amount::ZERO) {
        return Err(TxError::ZeroOutput);
    }
    Amount::checked_sum(tx.outputs.iter().map(|output| output.amount))
        .ok_or(TxError::OutputOverflow)?;
    Ok(())
}

/// Checks a payment on its own, without knowing what it spends.
pub fn check_payment(tx: &Transaction) -> Result<(), TxError> {
    check_common(tx)?;
    if tx.inputs.is_empty() {
        return Err(TxError::NoInputs);
    }
    if tx.outputs.is_empty() {
        return Err(TxError::NoOutputs);
    }
    if !tx.payload.is_empty() {
        return Err(TxError::UnexpectedPayload);
    }
    let mut seen = HashSet::new();
    if !tx.inputs.iter().all(|input| seen.insert(input)) {
        return Err(TxError::DuplicateInput);
    }
    Ok(())
}

/// Checks a coinbase on its own. Whether it pays the right amount depends on
/// the block order and is checked there.
pub fn check_coinbase(tx: &Transaction) -> Result<(), TxError> {
    check_common(tx)?;
    if !tx.inputs.is_empty() || !tx.witnesses.is_empty() {
        return Err(TxError::MalformedCoinbase);
    }
    Ok(())
}

/// Fully checks a payment and returns its fee. The costly signature checks run
/// last, so junk is rejected cheaply.
pub fn check_spend(
    tx: &Transaction,
    utxos: &impl UtxoView,
    context: &SpendContext,
) -> Result<Amount, TxError> {
    check_payment(tx)?;

    let mut spent: Vec<TxOutput> = Vec::with_capacity(tx.inputs.len());
    for input in &tx.inputs {
        let entry = utxos.get(input).ok_or(TxError::MissingInput)?;
        let age = context.position.saturating_sub(entry.created_at);
        if entry.is_coinbase && age < COINBASE_MATURITY {
            return Err(TxError::ImmatureCoinbase);
        }
        spent.push(entry.output);
    }

    let total_in =
        Amount::checked_sum(spent.iter().map(|output| output.amount)).ok_or(TxError::Overspend)?;
    let total_out = Amount::checked_sum(tx.outputs.iter().map(|output| output.amount))
        .ok_or(TxError::OutputOverflow)?;
    let fee = total_in.checked_sub(total_out).ok_or(TxError::Overspend)?;

    if !context.primary_keys_enabled
        && tx.witnesses.iter().any(|witness| matches!(witness, Witness::Primary { .. }))
    {
        return Err(TxError::PrimaryKeysDisabled);
    }
    let owners = distinct_addresses(&spent);
    if tx.witnesses.len() != owners.len() {
        return Err(TxError::WrongSigners);
    }
    // Coins sent back to the same address would invite its owner to use the
    // one-time key again.
    let one_time = |witness: &Witness| matches!(witness, Witness::OneTime { .. });
    if tx.witnesses.iter().zip(&owners).any(|(w, owner)| one_time(w) && tx.pays(owner)) {
        return Err(TxError::OneTimeReuse);
    }
    let message = tx.signing_message(context.network, &spent);
    if !tx.witnesses.iter().zip(&owners).all(|(w, owner)| w.address(&message) == *owner) {
        return Err(TxError::WrongSigners);
    }
    if !tx.witnesses.iter().all(|witness| witness.verify(&message)) {
        return Err(TxError::BadSignature);
    }
    Ok(fee)
}
