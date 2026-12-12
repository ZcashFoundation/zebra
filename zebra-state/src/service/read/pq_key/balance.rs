//! Reading post-quantum (PQ) key balances.

use std::{collections::HashSet, sync::Arc};

use zebra_chain::{
    amount::{Amount, NonNegative},
    block::{self, Height},
    transparent,
};

use crate::{
    service::{
        finalized_state::ZebraDb, non_finalized_state::Chain,
        read::address::balance::best_chain_balance,
    },
    BoxError,
};

/// Returns the total balance and received balance of the PQ coins locked to the supplied
/// keys, in the best chain, along with the tip `(height, hash)` of the chain snapshot that
/// produced them (or `None` if the state is empty).
///
/// Each attempt takes a new snapshot of the best non-finalized chain from `latest_chain`, so a
/// retry sees the chain that replaced a fork finalization dropped.
///
/// If the keys do not exist in the non-finalized chain or finalized `db`, returns zero with the
/// snapshot tip.
pub fn pq_key_balance(
    latest_chain: impl FnMut() -> Option<Arc<Chain>>,
    db: &ZebraDb,
    keys: HashSet<transparent::PqLock>,
) -> Result<((Amount<NonNegative>, u64), Option<(Height, block::Hash)>), BoxError> {
    best_chain_balance(latest_chain, db, &keys)
}
