//! Reading post-quantum (PQ) key balances.

use std::{collections::HashSet, sync::Arc};

use zebra_chain::{
    amount::{Amount, NonNegative},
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
/// keys, in the best chain.
///
/// Each attempt takes a new snapshot of the best non-finalized chain from `latest_chain`, so a
/// retry sees the chain that replaced a fork finalization dropped.
///
/// If the keys do not exist in the non-finalized chain or finalized `db`, returns zero.
pub fn pq_key_balance(
    latest_chain: impl FnMut() -> Option<Arc<Chain>>,
    db: &ZebraDb,
    keys: HashSet<transparent::PqLock>,
) -> Result<(Amount<NonNegative>, u64), BoxError> {
    best_chain_balance(latest_chain, db, &keys).map(|(balance, _tip)| balance)
}
