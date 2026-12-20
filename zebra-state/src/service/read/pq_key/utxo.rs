//! Reading the unspent post-quantum (PQ) coins of PQ keys.

use std::{
    collections::{BTreeMap, HashSet},
    ops::RangeInclusive,
};

use derive_getters::Getters;
use zebra_chain::{
    block::{self, Height},
    transaction, transparent,
};

use crate::{
    service::{
        finalized_state::ZebraDb, non_finalized_state::Chain, read::address::utxo::best_chain_utxos,
    },
    BoxError, OutputLocation, TransactionLocation,
};

/// The unspent PQ coins of a PQ key read, the IDs of the transactions that create them, and
/// the tip of the chain snapshot that the read queried.
#[derive(Clone, Debug, Default, Eq, PartialEq, Getters)]
pub struct PqKeyUtxos {
    /// The unspent PQ outputs. Each output holds the lock that its key comes from.
    #[getter(skip)]
    utxos: BTreeMap<OutputLocation, transparent::PqOutput>,

    /// The transaction IDs for each [`OutputLocation`] in `utxos`.
    #[getter(skip)]
    tx_ids: BTreeMap<TransactionLocation, transaction::Hash>,

    /// The last height and hash that was queried to produce these UTXOs, if any.
    /// It will be None if the state is empty.
    last_height_and_hash: Option<(block::Height, block::Hash)>,
}

impl PqKeyUtxos {
    /// Creates a new set of PQ key UTXOs.
    pub fn new(
        utxos: BTreeMap<OutputLocation, transparent::PqOutput>,
        tx_ids: BTreeMap<TransactionLocation, transaction::Hash>,
        last_height_and_hash: Option<(block::Height, block::Hash)>,
    ) -> Self {
        Self {
            utxos,
            tx_ids,
            last_height_and_hash,
        }
    }

    /// Returns each unspent PQ output, the ID of its transaction, and its location, in chain
    /// order across all keys.
    ///
    /// The output index of a location counts the transaction's legacy outputs first, so PQ
    /// output `j` of a transaction with `n` legacy outputs has index `n + j`.
    pub fn utxos(
        &self,
    ) -> impl Iterator<Item = (&transparent::PqOutput, &transaction::Hash, &OutputLocation)> {
        self.utxos.iter().map(|(out_loc, output)| {
            (
                output,
                self.tx_ids
                    .get(&out_loc.transaction_location())
                    .expect("PQ key indexes are consistent"),
                out_loc,
            )
        })
    }
}

/// Returns the unspent PQ coins locked to the supplied keys in `query_height_range`, in chain
/// order, at most `max_entries` of them, the IDs of the transactions that create them, and the
/// tip of the chain snapshot that the read queried.
///
/// Each attempt takes a new snapshot of the best non-finalized chain from `latest_chain`, so a
/// retry sees the chain that replaced a fork finalization dropped.
///
/// If the keys do not exist in the non-finalized chain or finalized `db`, returns an empty
/// list.
pub fn pq_key_utxos<C>(
    latest_chain: impl FnMut() -> Option<C>,
    db: &ZebraDb,
    keys: HashSet<transparent::PqLock>,
    query_height_range: RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<PqKeyUtxos, BoxError>
where
    C: AsRef<Chain>,
{
    let (utxos, tx_ids, last_height_and_hash) =
        best_chain_utxos(latest_chain, db, &keys, query_height_range, max_entries)?;

    Ok(PqKeyUtxos::new(utxos, tx_ids, last_height_and_hash))
}
