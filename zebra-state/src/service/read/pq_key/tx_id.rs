//! Reading post-quantum (PQ) key transaction IDs.

use std::{
    collections::{BTreeMap, HashSet},
    ops::RangeInclusive,
};

use zebra_chain::{
    block::{self, Height},
    transaction, transparent,
};

use crate::{
    service::{
        finalized_state::ZebraDb, non_finalized_state::Chain,
        read::address::tx_id::best_chain_tx_ids,
    },
    BoxError, TransactionLocation,
};

/// Returns the IDs of the transactions that send to or spend from the PQ coins locked to the
/// supplied keys, within `query_height_range`, in chain order, at most `max_entries` of them,
/// along with the tip `(height, hash)` of the chain snapshot that produced them (or `None` if
/// the state is empty).
///
/// Each attempt takes a new snapshot of the best non-finalized chain from `latest_chain`, so a
/// retry sees the chain that replaced a fork finalization dropped.
///
/// If the keys do not exist in the non-finalized chain or finalized `db`,
/// or the `query_height_range` is totally outside both the chain and `db` range,
/// returns an empty list with the snapshot tip.
pub fn pq_key_tx_ids<C>(
    latest_chain: impl FnMut() -> Option<C>,
    db: &ZebraDb,
    keys: HashSet<transparent::PqLock>,
    query_height_range: RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<
    (
        BTreeMap<TransactionLocation, transaction::Hash>,
        Option<(Height, block::Hash)>,
    ),
    BoxError,
>
where
    C: AsRef<Chain>,
{
    best_chain_tx_ids(latest_chain, db, &keys, query_height_range, max_entries)
}
