//! Lets others download the unspent outputs as they were at an earlier block.
//!
//! Blocks state a hash of the unspent outputs about once an hour, see
//! [`zero1_core::state_root`]. A download can take hours, while every new block
//! changes the set. So for each of these moments a node remembers the entries
//! that changed until the next one, as they were before. To look up an entry at
//! some moment, it takes the first change since then, and if there is none, the
//! entry as it is now.

use std::iter::Peekable;

use redb::{ReadableDatabase, ReadableTable, WriteTransaction};
use zero1_core::{
    encoding::Decode, hash::Hash256, state_root::StateParts, transaction::OutPoint, utxo::UtxoEntry,
};

use crate::{
    Chain, StorageError,
    tables::{CHANGED, PARTS, SNAPSHOTS, UTXOS, decode_utxo},
};

/// How many snapshots to keep. New nodes choose one that is 12 to 13 hours old,
/// so that it is final. This leaves them another 13 hours for the download.
pub(crate) const KEPT: usize = 24;

/// How many old entries can be discarded at a time. This is more than one block
/// can add.
const DISCARD_AT_ONCE: usize = 4_000;

/// Some unspent outputs in the order of their keys, see
/// [`zero1_core::state_root::state_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoinPage {
    pub coins: Vec<(OutPoint, UtxoEntry)>,
    /// Whether there are more after the last one.
    pub more: bool,
}

type Entry = Result<([u8; 32], Vec<u8>), StorageError>;

impl Chain {
    /// The hashes that a download of the unspent outputs starts with, as seen
    /// from `block`. `None` unless that is a block whose unspent outputs others
    /// state, and a recent one.
    pub fn snapshot_parts(&self, block: &Hash256) -> Result<Option<StateParts>, StorageError> {
        let read = self.db.begin_read()?;
        let Some(number) = find(&read.open_table(SNAPSHOTS)?, block)? else { return Ok(None) };
        let missing = StorageError::Damaged("the hashes of a snapshot are missing");
        let parts =
            StateParts::from_bytes(read.open_table(PARTS)?.get(number)?.ok_or(missing)?.value())?;
        Ok(Some(parts))
    }

    /// The unspent outputs as seen from `block`, starting with the key `from`.
    /// Stops once they take up `max_bytes` or somewhat more. `None` in the same
    /// cases as [`Chain::snapshot_parts`].
    pub fn snapshot_coins(
        &self,
        block: &Hash256,
        from: &Hash256,
        max_bytes: usize,
    ) -> Result<Option<CoinPage>, StorageError> {
        let read = self.db.begin_read()?;
        let snapshots = read.open_table(SNAPSHOTS)?;
        let Some(first) = find(&snapshots, block)? else { return Ok(None) };
        let newest = snapshots.last()?.map_or(first, |(number, _)| number.value());

        // The earliest change comes first, and the entries as they are now last.
        let (changed, now) = (read.open_table(CHANGED)?, read.open_table(UTXOS)?);
        let mut sources: Vec<Peekable<Box<dyn Iterator<Item = Entry>>>> = Vec::new();
        for number in first..=newest {
            let range = changed.range((number, from.0)..=(number, [0xff; 32]))?;
            let entries = range.map(|entry| -> Entry {
                let (key, value) = entry?;
                Ok((key.value().1, value.value().to_vec()))
            });
            sources.push((Box::new(entries) as Box<dyn Iterator<Item = Entry>>).peekable());
        }
        let entries = now.range(from.0..)?.map(|entry| -> Entry {
            let (key, value) = entry?;
            Ok((key.value(), value.value().to_vec()))
        });
        sources.push((Box::new(entries) as Box<dyn Iterator<Item = Entry>>).peekable());

        let mut page = CoinPage { coins: Vec::new(), more: false };
        let mut bytes = 0;
        loop {
            let mut lowest: Option<[u8; 32]> = None;
            for source in &mut sources {
                match source.peek() {
                    Some(Ok((key, _))) => {
                        lowest = Some(lowest.map_or(*key, |lowest| lowest.min(*key)));
                    }
                    Some(Err(_)) => {
                        return Err(source.next().and_then(Result::err).expect("an error"));
                    }
                    None => {}
                }
            }
            let Some(lowest) = lowest else { break };
            let mut value = None;
            for source in &mut sources {
                if let Some(Ok((_, found))) =
                    source.next_if(|entry| matches!(entry, Ok((key, _)) if *key == lowest))
                {
                    value.get_or_insert(found);
                }
            }
            let value = value.filter(|value| !value.is_empty());
            let Some(value) = value else { continue };
            if bytes >= max_bytes {
                page.more = true;
                break;
            }
            bytes += value.len();
            page.coins.push(decode_utxo(&value)?);
        }
        Ok(Some(page))
    }
}

/// The number of the snapshot at a block.
fn find(
    snapshots: &impl ReadableTable<u64, [u8; 32]>,
    block: &Hash256,
) -> Result<Option<u64>, StorageError> {
    for entry in snapshots.iter()?.rev() {
        let (number, id) = entry?;
        if id.value() == block.0 {
            return Ok(Some(number.value()));
        }
    }
    Ok(None)
}

/// Discards all but the newest snapshots, little by little.
pub(crate) fn discard_old(transaction: &WriteTransaction) -> Result<(), StorageError> {
    let mut snapshots = transaction.open_table(SNAPSHOTS)?;
    let mut numbers = snapshots.iter()?.rev().map(|entry| entry.map(|(number, _)| number.value()));
    let Some(oldest) = numbers.nth(KEPT - 1).transpose()? else { return Ok(()) };
    drop(numbers);
    snapshots.retain_in(..oldest, |_, _| false)?;
    transaction.open_table(PARTS)?.retain_in(..oldest, |_, _| false)?;
    let mut changed = transaction.open_table(CHANGED)?;
    let old: Vec<_> = changed
        .range(..(oldest, [0; 32]))?
        .take(DISCARD_AT_ONCE)
        .map(|entry| entry.map(|(key, _)| key.value()))
        .collect::<Result<_, _>>()?;
    for key in old {
        changed.remove(key)?;
    }
    Ok(())
}
