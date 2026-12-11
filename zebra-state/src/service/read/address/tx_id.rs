//! Reading address transaction IDs.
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
        finalized_state::ZebraDb,
        non_finalized_state::Chain,
        read::{chain_extending_finalized_tip, FINALIZED_STATE_QUERY_RETRIES},
    },
    BoxError, TransactionLocation,
};

use super::IndexKeys;

/// Returns the transaction IDs that sent or received funds from the supplied [`transparent::Address`]es,
/// within `query_height_range`, in chain order, at most `max_entries` of them.
///
/// Each attempt takes a new snapshot of the best non-finalized chain from `latest_chain`, so a
/// retry sees the chain that replaced a fork finalization dropped.
///
/// If the addresses do not exist in the non-finalized chain or finalized `db`,
/// or the `query_height_range` is totally outside both the chain and `db` range,
/// returns an empty list.
pub fn transparent_tx_ids<C>(
    latest_chain: impl FnMut() -> Option<C>,
    db: &ZebraDb,
    addresses: HashSet<transparent::Address>,
    query_height_range: RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<BTreeMap<TransactionLocation, transaction::Hash>, BoxError>
where
    C: AsRef<Chain>,
{
    best_chain_tx_ids(
        latest_chain,
        db,
        &addresses,
        query_height_range,
        max_entries,
    )
}

/// Returns the IDs of the transactions that send to or spend from `keys` in the finalized `db`
/// and the best non-finalized chain, within `query_height_range`, in chain order, at most
/// `max_entries` of them.
///
/// Each attempt takes a new snapshot of the best non-finalized chain from `latest_chain`, so a
/// retry sees the chain that replaced a fork finalization dropped.
///
/// If the keys do not exist in the non-finalized chain or finalized `db`,
/// or the `query_height_range` is totally outside both the chain and `db` range,
/// returns an empty list.
pub(crate) fn best_chain_tx_ids<C, K>(
    mut latest_chain: impl FnMut() -> Option<C>,
    db: &ZebraDb,
    keys: &K,
    query_height_range: RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<BTreeMap<TransactionLocation, transaction::Hash>, BoxError>
where
    C: AsRef<Chain>,
    K: IndexKeys,
{
    let mut tx_id_error = None;

    // Retry the finalized tx ID query if it was interrupted by a finalizing block,
    // and the non-finalized chain doesn't overlap the changed heights, or if finalization
    // dropped the fork of the attempt's chain snapshot.
    //
    // TODO: refactor this into a generic retry(finalized_closure, process_and_check_closure) fn
    for _ in 0..=FINALIZED_STATE_QUERY_RETRIES {
        // Take the snapshot before reading the finalized state, so the finalized tip the read
        // sees is at or above the snapshot's.
        let chain = latest_chain();

        let (finalized_tx_ids, finalized_tip_range, finalized_tip) =
            match finalized_transparent_tx_ids(db, keys, query_height_range.clone(), max_entries) {
                Ok(finalized) => finalized,
                Err(error) => {
                    tx_id_error = Some(Err(error));
                    continue;
                }
            };

        let chain = match chain_extending_finalized_tip(chain, finalized_tip) {
            Ok(chain) => chain,
            Err(error) => {
                tx_id_error = Some(Err(error));
                continue;
            }
        };

        // Apply the non-finalized tx ID changes.
        let chain_tx_id_changes = chain_transparent_tx_id_changes(
            chain.as_ref(),
            keys,
            finalized_tip_range,
            query_height_range.clone(),
            max_entries,
        );

        // If the tx IDs are valid, return them, otherwise, retry or return an error.
        match chain_tx_id_changes {
            Ok(chain_tx_id_changes) => {
                let tx_ids =
                    apply_tx_id_changes(finalized_tx_ids, chain_tx_id_changes, max_entries);

                return Ok(tx_ids);
            }

            Err(error) => tx_id_error = Some(Err(error)),
        }
    }

    tx_id_error.expect("unexpected missing error: attempts should set error or return")
}

/// Returns the [`transaction::Hash`]es for `keys` in the finalized chain `query_height_range`,
/// the finalized tip heights the transaction IDs were queried at, and the last finalized tip.
///
/// If the keys do not exist in the finalized `db`, returns an empty list.
//
// TODO: turn the return type into a struct?
#[allow(clippy::type_complexity)]
fn finalized_transparent_tx_ids<K: IndexKeys>(
    db: &ZebraDb,
    keys: &K,
    query_height_range: RangeInclusive<Height>,
    limit: Option<usize>,
) -> Result<
    (
        BTreeMap<TransactionLocation, transaction::Hash>,
        Option<RangeInclusive<Height>>,
        Option<(Height, block::Hash)>,
    ),
    BoxError,
> {
    // # Correctness
    //
    // The StateService can commit additional blocks while we are querying transaction IDs.

    // Check if the finalized state changed while we were querying it
    let start_finalized_tip = db.finalized_tip_height();

    let finalized_tx_ids = keys.finalized_tx_ids(db, query_height_range, limit)?;

    let end_finalized_tip = db.tip();

    let finalized_tip_range = match (start_finalized_tip, end_finalized_tip) {
        (Some(start_finalized_tip), Some((end_finalized_tip, _)))
            if start_finalized_tip <= end_finalized_tip =>
        {
            Some(start_finalized_tip..=end_finalized_tip)
        }
        (None, None) if finalized_tx_ids.is_empty() => {
            // State is empty
            None
        }
        _ => {
            return Err(
                "unable to get tx IDs: state was committing a block to an empty finalized state"
                    .into(),
            );
        }
    };

    Ok((finalized_tx_ids, finalized_tip_range, end_finalized_tip))
}

/// Returns the extra transaction IDs for `keys` in the non-finalized chain `query_height_range`,
/// matching or overlapping the transaction IDs for the `finalized_tip_range`,
/// at most `max_entries` of them, the first in chain order.
///
/// If the keys do not exist in the non-finalized `chain`, returns an empty list.
//
// TODO: turn the return type into a struct?
fn chain_transparent_tx_id_changes<C, K>(
    chain: Option<C>,
    keys: &K,
    finalized_tip_range: Option<RangeInclusive<Height>>,
    query_height_range: RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<BTreeMap<TransactionLocation, transaction::Hash>, BoxError>
where
    C: AsRef<Chain>,
    K: IndexKeys,
{
    let key_count = keys.key_count();

    let finalized_tip_range = match finalized_tip_range {
        Some(finalized_tip_range) => finalized_tip_range,
        None => {
            assert!(
                chain.is_none(),
                "unexpected non-finalized chain when finalized state is empty"
            );

            debug!(
                ?finalized_tip_range,
                ?key_count,
                "chain tx ID query: state is empty, no tx IDs available",
            );

            return Ok(Default::default());
        }
    };

    // # Correctness
    //
    // We can compensate for keys with mismatching blocks,
    // by adding the overlapping non-finalized transaction IDs.
    //
    // If there is only one key, mismatches aren't possible,
    // because tx IDs are added to the finalized state in chain order (and never removed),
    // and they are queried in chain order.

    // Check if the finalized and non-finalized states match or overlap
    let required_min_non_finalized_root = finalized_tip_range.start().0 + 1;

    // Work out if we need to compensate for finalized query results from multiple heights:
    // - Ok contains the finalized tip height (no need to compensate)
    // - Err contains the required non-finalized chain overlap
    let finalized_tip_status = required_min_non_finalized_root..=finalized_tip_range.end().0;
    let finalized_tip_status = if finalized_tip_status.is_empty() {
        let finalized_tip_height = *finalized_tip_range.end();
        Ok(finalized_tip_height)
    } else {
        let required_non_finalized_overlap = finalized_tip_status;
        Err(required_non_finalized_overlap)
    };

    if chain.is_none() {
        if key_count <= 1 || finalized_tip_status.is_ok() {
            debug!(
                ?finalized_tip_status,
                ?required_min_non_finalized_root,
                ?finalized_tip_range,
                ?key_count,
                "chain tx ID query: \
                 finalized chain is consistent, and non-finalized chain is empty",
            );

            return Ok(Default::default());
        } else {
            // We can't compensate for inconsistent database queries,
            // because the non-finalized chain is empty.
            debug!(
                ?finalized_tip_status,
                ?required_min_non_finalized_root,
                ?finalized_tip_range,
                ?key_count,
                "chain tx ID query: \
                 finalized tip query was inconsistent, but non-finalized chain is empty",
            );

            return Err("unable to get tx IDs: \
                        state was committing a block, and non-finalized chain is empty"
                .into());
        }
    }

    let chain = chain.unwrap();
    let chain = chain.as_ref();

    let non_finalized_root = chain.non_finalized_root_height();
    let non_finalized_tip = chain.non_finalized_tip_height();

    assert!(
        non_finalized_root.0 <= required_min_non_finalized_root,
        "unexpected chain gap: the best chain is updated after its previous root is finalized",
    );

    match finalized_tip_status {
        Ok(finalized_tip_height) => {
            // If we've already committed this entire chain, ignore its UTXO changes.
            // This is more likely if the non-finalized state is just getting started.
            if finalized_tip_height >= non_finalized_tip {
                debug!(
                    ?non_finalized_root,
                    ?non_finalized_tip,
                    ?finalized_tip_status,
                    ?finalized_tip_range,
                    ?key_count,
                    "chain tx ID query: \
                     non-finalized blocks have all been finalized, no new UTXO changes",
                );

                return Ok(Default::default());
            }
        }

        Err(ref required_non_finalized_overlap) => {
            // We can't compensate for inconsistent database queries,
            // because the non-finalized chain is below the inconsistent query range.
            if key_count > 1 && *required_non_finalized_overlap.end() > non_finalized_tip.0 {
                debug!(
                    ?non_finalized_root,
                    ?non_finalized_tip,
                    ?finalized_tip_status,
                    ?finalized_tip_range,
                    ?key_count,
                    "chain tx ID query: \
                     finalized tip query was inconsistent, \
                     some inconsistent blocks are missing from the non-finalized chain, \
                     and the query has multiple keys",
                );

                return Err("unable to get tx IDs: \
                            state was committing a block, \
                            that is missing from the non-finalized chain, \
                            and the query has multiple keys"
                    .into());
            }

            // Correctness: some finalized UTXOs might have duplicate creates or spends,
            // but we've just checked they can be corrected by applying the non-finalized UTXO changes.
            assert!(
                key_count <= 1
                    || required_non_finalized_overlap
                        .clone()
                        .all(|height| chain.blocks.contains_key(&Height(height))),
                "tx ID query inconsistency: \
                 chain must contain required overlap blocks \
                 or query must only have one key",
            );
        }
    }

    Ok(keys.chain_tx_ids(chain, query_height_range, max_entries))
}

/// Returns the combined finalized and non-finalized transaction IDs, truncated to `max_entries`.
fn apply_tx_id_changes(
    finalized_tx_ids: BTreeMap<TransactionLocation, transaction::Hash>,
    chain_tx_ids: BTreeMap<TransactionLocation, transaction::Hash>,
    max_entries: Option<usize>,
) -> BTreeMap<TransactionLocation, transaction::Hash> {
    // Correctness: compensate for inconsistent tx IDs finalized blocks across multiple keys,
    // by combining them with overlapping non-finalized block tx IDs.
    let tx_ids: BTreeMap<_, _> = finalized_tx_ids.into_iter().chain(chain_tx_ids).collect();

    // Truncate after merging, so the survivors are the first in chain order.
    match max_entries {
        Some(max_entries) => tx_ids.into_iter().take(max_entries).collect(),
        None => tx_ids,
    }
}
