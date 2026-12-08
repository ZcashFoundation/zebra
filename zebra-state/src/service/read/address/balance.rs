//! Reading address balances.
//!
//! In the functions in this module:
//!
//! The block write task commits blocks to the finalized state before updating
//! `chain` with a cached copy of the best non-finalized chain from
//! `NonFinalizedState.chain_set`. Then the block commit task can commit additional blocks to
//! the finalized state after we've cloned the `chain`.
//!
//! This means that some blocks can be in both:
//! - the cached [`Chain`], and
//! - the shared finalized [`ZebraDb`] reference.

use std::{collections::HashSet, sync::Arc};

use zebra_chain::{
    amount::{self, Amount, NegativeAllowed, NonNegative},
    block::{self, Height},
    transparent,
};

use crate::{
    service::{
        finalized_state::ZebraDb,
        non_finalized_state::Chain,
        read::{chain_extending_finalized_tip, FINALIZED_STATE_QUERY_RETRIES},
    },
    BoxError,
};

use super::IndexKeys;

/// Returns the total transparent balance and received balance for the supplied [`transparent::Address`]es.
///
/// If the addresses do not exist in the non-finalized `chain` or finalized `db`, returns zero.
pub fn transparent_balance(
    chain: Option<Arc<Chain>>,
    db: &ZebraDb,
    addresses: HashSet<transparent::Address>,
) -> Result<(Amount<NonNegative>, u64), BoxError> {
    best_chain_balance(chain, db, &addresses)
}

/// Returns the total balance and received balance of `keys` in the finalized `db` and the
/// non-finalized `chain`.
///
/// If the keys do not exist in the non-finalized `chain` or finalized `db`, returns zero.
pub(crate) fn best_chain_balance<K: IndexKeys>(
    chain: Option<Arc<Chain>>,
    db: &ZebraDb,
    keys: &K,
) -> Result<(Amount<NonNegative>, u64), BoxError> {
    let mut balance_result = finalized_transparent_balance(db, keys);

    // Retry the finalized balance query if it was interrupted by a finalizing block
    //
    // TODO: refactor this into a generic retry(finalized_closure, process_and_check_closure) fn
    for _ in 0..FINALIZED_STATE_QUERY_RETRIES {
        if balance_result.is_ok() {
            break;
        }

        balance_result = finalized_transparent_balance(db, keys);
    }

    let (mut balance, finalized_tip) = balance_result?;

    // Apply the non-finalized balance changes, ignoring the chain if finalization committed a
    // different fork after the query took it.
    if let Some(chain) = chain_extending_finalized_tip(chain, finalized_tip) {
        let finalized_tip = finalized_tip.map(|(height, _hash)| height);
        let chain_balance_change = chain_transparent_balance_change(chain, keys, finalized_tip);

        balance = apply_balance_change(balance, chain_balance_change)?;
    }

    Ok(balance)
}

/// Returns the total transparent balance for `keys` in the finalized chain,
/// and the finalized tip the balances were queried at.
///
/// If the keys do not exist in the finalized `db`, returns zero.
//
// TODO: turn the return type into a struct?
fn finalized_transparent_balance<K: IndexKeys>(
    db: &ZebraDb,
    keys: &K,
) -> Result<((Amount<NonNegative>, u64), Option<(Height, block::Hash)>), BoxError> {
    // # Correctness
    //
    // The StateService can commit additional blocks while we are querying balances.

    // Check if the finalized state changed while we were querying it
    let original_finalized_tip = db.tip();

    let finalized_balance = keys.finalized_balance(db);

    let finalized_tip = db.tip();

    if original_finalized_tip != finalized_tip {
        // Correctness: Some balances might be from before the block, and some after
        return Err("unable to get balance: state was committing a block".into());
    }

    Ok((finalized_balance, finalized_tip))
}

/// Returns the total transparent balance change for `keys` in the non-finalized chain,
/// matching the balance for the `finalized_tip`.
///
/// If the keys do not exist in the non-finalized `chain`, returns zero.
fn chain_transparent_balance_change<K: IndexKeys>(
    chain: Arc<Chain>,
    keys: &K,
    finalized_tip: Option<Height>,
) -> (Amount<NegativeAllowed>, u64) {
    // # Correctness
    //
    // Find the balance adjustment that corrects for overlapping finalized and non-finalized blocks.

    // Check if the finalized and non-finalized states match
    let required_chain_root = finalized_tip
        .map(|tip| (tip + 1).unwrap())
        .unwrap_or(Height(0));

    assert!(
        chain.non_finalized_root_height() <= required_chain_root,
        "unexpected chain gap: the best chain is updated after its previous root is finalized"
    );

    let chain_tip = chain.non_finalized_tip_height();

    // If we've already committed this entire chain, ignore its balance changes.
    // This is more likely if the non-finalized state is just getting started.
    if chain_tip < required_chain_root {
        return (Amount::zero(), 0);
    }

    // Correctness: the finalized balance already includes the blocks below the required root,
    // so only the blocks from that root are added, and each block is counted once.
    keys.chain_balance_change(&chain, required_chain_root)
}

/// Add the supplied finalized and non-finalized balances together,
/// and return the result.
fn apply_balance_change(
    (finalized_balance, finalized_received): (Amount<NonNegative>, u64),
    (chain_balance_change, chain_received_change): (Amount<NegativeAllowed>, u64),
) -> amount::Result<(Amount<NonNegative>, u64)> {
    let balance = finalized_balance.constrain()? + chain_balance_change;
    // Addresses and keys could receive more than the max money supply by sending to
    // themselves, use u64::MAX if the addition overflows.
    let received = finalized_received.saturating_add(chain_received_change);
    Ok((balance?.constrain()?, received))
}
