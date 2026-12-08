//! Reading post-quantum (PQ) key transaction IDs.

use std::{
    collections::{BTreeMap, HashSet},
    ops::RangeInclusive,
};

use zebra_chain::{block::Height, transaction, transparent};

use crate::{
    service::{
        finalized_state::ZebraDb, non_finalized_state::Chain,
        read::address::tx_id::best_chain_tx_ids,
    },
    BoxError, TransactionLocation,
};

/// Returns the IDs of the transactions that send to or spend from the PQ coins locked to the
/// supplied keys, within `query_height_range`, in chain order, at most `max_entries` of them.
///
/// If the keys do not exist in the non-finalized `chain` or finalized `db`,
/// or the `query_height_range` is totally outside both the `chain` and `db` range,
/// returns an empty list.
pub fn pq_key_tx_ids<C>(
    chain: Option<C>,
    db: &ZebraDb,
    keys: HashSet<transparent::PqLock>,
    query_height_range: RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<BTreeMap<TransactionLocation, transaction::Hash>, BoxError>
where
    C: AsRef<Chain>,
{
    best_chain_tx_ids(chain, db, &keys, query_height_range, max_entries)
}
