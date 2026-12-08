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
/// If the keys do not exist in the non-finalized `chain` or finalized `db`, returns zero.
pub fn pq_key_balance(
    chain: Option<Arc<Chain>>,
    db: &ZebraDb,
    keys: HashSet<transparent::PqLock>,
) -> Result<(Amount<NonNegative>, u64), BoxError> {
    best_chain_balance(chain, db, &keys)
}
