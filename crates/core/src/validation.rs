//! The checks a payment must pass.

use std::collections::HashSet;

use thiserror::Error;

use crate::{
    amount::Amount,
    encoding::Encode,
    network::Network,
    transaction::{
        MAX_TX_COINS, MAX_WITNESSES, TX_VERSION, Transaction, TxOutput, Witness, distinct_addresses,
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
    #[error("an input is missing or already spent")]
    MissingInput,
    #[error("newly mined coins cannot be spent yet")]
    ImmatureCoinbase,
    #[error("the outputs exceed the inputs")]
    Overspend,
    #[error("the signatures do not match the spending addresses")]
    WrongSigners,
    #[error("everyday keys have been switched off, use the backup key")]
    PrimaryKeysDisabled,
    #[error("a signature is invalid")]
    BadSignature,
}

/// What a payment is checked against.
#[derive(Clone, Copy, Debug)]
pub struct SpendContext {
    pub network: Network,
    /// The blue score of the block whose order makes the payment take effect.
    pub position: u64,
    /// The emergency switch: false once the network has agreed that ML-DSA is
    /// broken. From then on only backup keys can spend.
    pub primary_keys_enabled: bool,
}

/// Checks a payment on its own, without knowing what it spends.
pub fn check_payment(tx: &Transaction) -> Result<(), TxError> {
    if tx.version != TX_VERSION {
        return Err(TxError::Version);
    }
    if tx.inputs.len() + tx.outputs.len() > MAX_TX_COINS
        || tx.witnesses.len() > MAX_WITNESSES
        || tx.to_bytes().len() > MAX_TX_BYTES
    {
        return Err(TxError::TooLarge);
    }
    if tx.outputs.iter().any(|output| output.amount == Amount::ZERO) {
        return Err(TxError::ZeroOutput);
    }
    Amount::checked_sum(tx.outputs.iter().map(|output| output.amount))
        .ok_or(TxError::OutputOverflow)?;
    if tx.inputs.is_empty() {
        return Err(TxError::NoInputs);
    }
    if tx.outputs.is_empty() {
        return Err(TxError::NoOutputs);
    }
    let mut seen = HashSet::new();
    if !tx.inputs.iter().all(|input| seen.insert(input)) {
        return Err(TxError::DuplicateInput);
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
    let (fee, spent) = check_without_signatures(tx, utxos, context)?;
    check_signatures(tx, context.network, &spent)?;
    Ok(fee)
}

/// Does all of [`check_spend`] except for the signatures, which take most of the
/// time. Returns the fee and the outputs that the payment spends.
pub fn check_without_signatures(
    tx: &Transaction,
    utxos: &impl UtxoView,
    context: &SpendContext,
) -> Result<(Amount, Vec<TxOutput>), TxError> {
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
    if !tx.witnesses.iter().map(Witness::address).eq(distinct_addresses(&spent)) {
        return Err(TxError::WrongSigners);
    }
    Ok((fee, spent))
}

/// `spent` has the outputs that the payment spends, in the order of its inputs.
pub fn check_signatures(
    tx: &Transaction,
    network: Network,
    spent: &[TxOutput],
) -> Result<(), TxError> {
    let message = tx.signing_message(network, spent);
    if !tx.witnesses.iter().all(|witness| witness.verify(&message)) {
        return Err(TxError::BadSignature);
    }
    Ok(())
}
