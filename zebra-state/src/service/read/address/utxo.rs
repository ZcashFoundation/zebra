//! Transparent address index UTXO queries.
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
    collections::{BTreeMap, BTreeSet, HashSet},
    ops::RangeInclusive,
};

use derive_getters::Getters;
use zebra_chain::{
    block::{self, Height},
    parameters::Network,
    transaction, transparent,
};

use crate::{
    service::{
        finalized_state::ZebraDb,
        non_finalized_state::Chain,
        read::{chain_extending_finalized_tip, FINALIZED_STATE_QUERY_RETRIES},
    },
    BoxError, OutputLocation, TransactionLocation,
};

use super::IndexKeys;

/// The full range of address heights.
///
/// The genesis coinbase transactions are ignored by a consensus rule,
/// so they are not included in any address indexes.
#[cfg(test)]
pub const ADDRESS_HEIGHTS_FULL_RANGE: RangeInclusive<Height> = Height(1)..=Height::MAX;

/// A convenience wrapper that efficiently stores unspent transparent outputs,
/// and the corresponding transaction IDs.
#[derive(Clone, Debug, Default, Eq, PartialEq, Getters)]
pub struct AddressUtxos {
    /// A set of unspent transparent outputs.
    #[getter(skip)]
    utxos: BTreeMap<OutputLocation, transparent::Output>,

    /// The transaction IDs for each [`OutputLocation`] in `utxos`.
    #[getter(skip)]
    tx_ids: BTreeMap<TransactionLocation, transaction::Hash>,

    /// The configured network for this state.
    #[getter(skip)]
    network: Network,

    /// The last height and hash that was queried to produce these UTXOs, if any.
    /// It will be None if the state is empty.
    last_height_and_hash: Option<(block::Height, block::Hash)>,
}

impl AddressUtxos {
    /// Creates a new set of address UTXOs.
    pub fn new(
        network: &Network,
        utxos: BTreeMap<OutputLocation, transparent::Output>,
        tx_ids: BTreeMap<TransactionLocation, transaction::Hash>,
        last_height_and_hash: Option<(block::Height, block::Hash)>,
    ) -> Self {
        Self {
            utxos,
            tx_ids,
            network: network.clone(),
            last_height_and_hash,
        }
    }

    /// Returns an iterator that provides the unspent output, its transaction hash,
    /// its location in the chain, and the address it was sent to.
    ///
    /// The UTXOs are returned in chain order, across all addresses.
    #[allow(dead_code)]
    pub fn utxos(
        &self,
    ) -> impl Iterator<
        Item = (
            transparent::Address,
            &transaction::Hash,
            &OutputLocation,
            &transparent::Output,
        ),
    > {
        self.utxos.iter().map(|(out_loc, output)| {
            (
                output
                    .address(&self.network)
                    .expect("address indexes only contain outputs with addresses"),
                self.tx_ids
                    .get(&out_loc.transaction_location())
                    .expect("address indexes are consistent"),
                out_loc,
                output,
            )
        })
    }
}

/// Returns the unspent transparent outputs (UTXOs) for the supplied [`transparent::Address`]es
/// in `query_height_range`, in chain order, at most `max_entries` of them; and the transaction
/// IDs for the transactions containing those UTXOs.
///
/// Each attempt takes a new snapshot of the best non-finalized chain from `latest_chain`, so a
/// retry sees the chain that replaced a fork finalization dropped.
///
/// If the addresses do not exist in the non-finalized chain or finalized `db`,
/// returns an empty list.
///
/// Both limits are applied to the index scan, so the work this query does is bounded by what
/// the caller asks for, rather than by the size of the addresses' UTXO sets.
pub fn address_utxos<C>(
    network: &Network,
    latest_chain: impl FnMut() -> Option<C>,
    db: &ZebraDb,
    addresses: HashSet<transparent::Address>,
    query_height_range: RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<AddressUtxos, BoxError>
where
    C: AsRef<Chain>,
{
    let (utxos, tx_ids, last_height_and_hash) = best_chain_utxos(
        latest_chain,
        db,
        &addresses,
        query_height_range,
        max_entries,
    )?;

    Ok(AddressUtxos::new(
        network,
        utxos,
        tx_ids,
        last_height_and_hash,
    ))
}

/// The unspent outputs of an index read, the IDs of their transactions, and the last height
/// and hash that the read queried.
pub(crate) type IndexUtxos<O> = (
    BTreeMap<OutputLocation, O>,
    BTreeMap<TransactionLocation, transaction::Hash>,
    Option<(block::Height, block::Hash)>,
);

/// Returns the unspent outputs (UTXOs) of `keys` in the finalized `db` and the best
/// non-finalized chain, in `query_height_range`, in chain order, at most `max_entries` of them;
/// the transaction IDs for the transactions containing those UTXOs; and the last height and hash
/// that the read queried.
///
/// Each attempt takes a new snapshot of the best non-finalized chain from `latest_chain`, so a
/// retry sees the chain that replaced a fork finalization dropped.
///
/// If the keys do not exist in the non-finalized chain or finalized `db`, returns an empty
/// list.
///
/// Both limits are applied to the index scan, so the work this query does is bounded by what
/// the caller asks for, rather than by the size of the keys' UTXO sets.
pub(crate) fn best_chain_utxos<C, K>(
    mut latest_chain: impl FnMut() -> Option<C>,
    db: &ZebraDb,
    keys: &K,
    query_height_range: RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<IndexUtxos<K::Output>, BoxError>
where
    C: AsRef<Chain>,
    K: IndexKeys,
{
    let mut utxo_error = None;
    let key_count = keys.key_count();

    // Retry the finalized UTXO query if it was interrupted by a finalizing block,
    // and the non-finalized chain doesn't overlap the changed heights, or if finalization
    // dropped the fork of the attempt's chain snapshot.
    //
    // TODO: refactor this into a generic retry(finalized_closure, process_and_check_closure) fn
    for attempt in 0..=FINALIZED_STATE_QUERY_RETRIES {
        debug!(?attempt, ?key_count, "starting UTXO query");

        // Take the snapshot before reading the finalized state, so the finalized tip the read
        // sees is at or above the snapshot's.
        let chain = latest_chain();

        // The non-finalized chain can spend UTXOs that the finalized query returns, so a limited
        // finalized query has to over-fetch by that many entries, or a full page of results can
        // arrive short and look like the end of the keys' UTXOs.
        let finalized_limit = max_entries.map(|max_entries| {
            let chain_spent_count = chain
                .as_ref()
                .map(|chain| keys.chain_spent_utxo_count(chain.as_ref()))
                .unwrap_or(0);

            finalized_scan_limit(max_entries, chain_spent_count)
        });

        let (finalized_utxos, finalized_tip_range, finalized_tip) =
            match finalized_utxos(db, keys, query_height_range.clone(), finalized_limit) {
                Ok(finalized) => finalized,
                Err(finalized_utxo_error) => {
                    debug!(
                        ?finalized_utxo_error,
                        ?key_count,
                        ?attempt,
                        "finalized UTXO response",
                    );

                    utxo_error = Some(Err(finalized_utxo_error));
                    continue;
                }
            };

        let chain = match chain_extending_finalized_tip(chain, finalized_tip) {
            Ok(chain) => chain,
            Err(chain_error) => {
                debug!(?chain_error, ?key_count, ?attempt, "chain UTXO response");

                utxo_error = Some(Err(chain_error));
                continue;
            }
        };

        debug!(
            finalized_utxo_count = ?finalized_utxos.len(),
            ?finalized_tip_range,
            ?key_count,
            ?attempt,
            "finalized UTXO response",
        );

        // Apply the non-finalized UTXO changes.
        let chain_utxo_changes = chain_transparent_utxo_changes(
            chain.as_ref(),
            keys,
            finalized_tip_range,
            &query_height_range,
            max_entries,
        );

        // If the UTXOs are valid, return them, otherwise, retry or return an error.
        match chain_utxo_changes {
            Ok((created_chain_utxos, spent_chain_utxos, last_height)) => {
                debug!(
                    chain_utxo_count = ?created_chain_utxos.len(),
                    chain_utxo_spent = ?spent_chain_utxos.len(),
                    ?key_count,
                    ?attempt,
                    "chain UTXO response",
                );

                let utxos = apply_utxo_changes(
                    finalized_utxos,
                    created_chain_utxos,
                    spent_chain_utxos,
                    &query_height_range,
                    max_entries,
                );

                let tx_ids = match lookup_tx_ids_for_utxos(chain.as_ref(), db, &utxos) {
                    Ok(tx_ids) => tx_ids,
                    Err(tx_id_error) => {
                        debug!(
                            ?tx_id_error,
                            ?key_count,
                            ?attempt,
                            "UTXO transaction hash lookup response",
                        );

                        utxo_error = Some(Err(tx_id_error));
                        continue;
                    }
                };

                debug!(
                    full_utxo_count = ?utxos.len(),
                    tx_id_count = ?tx_ids.len(),
                    ?key_count,
                    ?attempt,
                    "full UTXO response",
                );

                // Get the matching hash for the given height, if any
                let last_height_and_hash = last_height.and_then(|height| {
                    Some(height).zip(
                        chain
                            .as_ref()
                            .and_then(|c| c.as_ref().hash_by_height(height))
                            .or_else(|| db.hash(height)),
                    )
                });

                return Ok((utxos, tx_ids, last_height_and_hash));
            }

            Err(chain_utxo_error) => {
                debug!(
                    ?chain_utxo_error,
                    ?key_count,
                    ?attempt,
                    "chain UTXO response",
                );

                utxo_error = Some(Err(chain_utxo_error))
            }
        }
    }

    utxo_error.expect("unexpected missing error: attempts should set error or return")
}

/// Returns the unspent transparent outputs (UTXOs) for `keys` in the finalized chain,
/// the finalized tip heights the UTXOs were queried at, and the last finalized tip.
///
/// If the keys do not exist in the finalized `db`, returns an empty list.
//
// TODO: turn the return type into a struct?
#[allow(clippy::type_complexity)]
fn finalized_utxos<K: IndexKeys>(
    db: &ZebraDb,
    keys: &K,
    query_height_range: RangeInclusive<Height>,
    limit: Option<usize>,
) -> Result<
    (
        BTreeMap<OutputLocation, K::Output>,
        Option<RangeInclusive<Height>>,
        Option<(Height, block::Hash)>,
    ),
    BoxError,
> {
    // # Correctness
    //
    // The StateService can commit additional blocks while we are querying UTXOs.

    // Check if the finalized state changed while we were querying it
    let start_finalized_tip = db.finalized_tip_height();

    let finalized_utxos = keys.finalized_utxos(db, query_height_range, limit);

    let end_finalized_tip = db.tip();

    let finalized_tip_range = match (start_finalized_tip, end_finalized_tip) {
        (Some(start_finalized_tip), Some((end_finalized_tip, _)))
            if start_finalized_tip <= end_finalized_tip =>
        {
            Some(start_finalized_tip..=end_finalized_tip)
        }
        (None, None) if finalized_utxos.is_empty() => {
            // State is empty
            None
        }
        _ => {
            return Err(
                "unable to get UTXOs: state was committing a block to an empty finalized state"
                    .into(),
            );
        }
    };

    Ok((finalized_utxos, finalized_tip_range, end_finalized_tip))
}

/// Returns the UTXO changes (created and spent) for `keys` in the
/// non-finalized chain, matching or overlapping the UTXOs for the
/// `finalized_tip_range`. Also returns the height of the last block in which
/// the changes were located, or None if the state is empty.
///
/// Only returns the created UTXOs in `query_height_range` that the chain doesn't spend,
/// at most `max_entries` of them. See [`Chain::partial_transparent_utxo_changes`] for details.
///
/// If the keys do not exist in the non-finalized `chain`, returns an empty
/// list.
//
// TODO: turn the return type into a struct?
#[allow(clippy::type_complexity)]
fn chain_transparent_utxo_changes<C, K>(
    chain: Option<C>,
    keys: &K,
    finalized_tip_range: Option<RangeInclusive<Height>>,
    query_height_range: &RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<
    (
        BTreeMap<OutputLocation, K::Output>,
        BTreeSet<OutputLocation>,
        Option<Height>,
    ),
    BoxError,
>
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
                "chain UTXO query: state is empty, no UTXOs available",
            );

            return Ok(Default::default());
        }
    };

    // # Correctness
    //
    // We can compensate for deleted UTXOs by applying the overlapping non-finalized UTXO changes.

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
        if let Ok(finalized_tip_height) = finalized_tip_status {
            debug!(
                ?finalized_tip_status,
                ?required_min_non_finalized_root,
                ?finalized_tip_range,
                ?key_count,
                "chain UTXO query: \
                 finalized chain is consistent, and non-finalized chain is empty",
            );

            return Ok((
                Default::default(),
                Default::default(),
                Some(finalized_tip_height),
            ));
        } else {
            // We can't compensate for inconsistent database queries,
            // because the non-finalized chain is empty.
            debug!(
                ?finalized_tip_status,
                ?required_min_non_finalized_root,
                ?finalized_tip_range,
                ?key_count,
                "chain UTXO query: \
                 finalized tip query was inconsistent, but non-finalized chain is empty",
            );

            return Err("unable to get UTXOs: \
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
                    "chain UTXO query: \
                     non-finalized blocks have all been finalized, no new UTXO changes",
                );

                return Ok((
                    Default::default(),
                    Default::default(),
                    Some(finalized_tip_height),
                ));
            }
        }

        Err(ref required_non_finalized_overlap) => {
            // We can't compensate for inconsistent database queries,
            // because the non-finalized chain is below the inconsistent query range.
            if *required_non_finalized_overlap.end() > non_finalized_tip.0 {
                debug!(
                    ?non_finalized_root,
                    ?non_finalized_tip,
                    ?finalized_tip_status,
                    ?finalized_tip_range,
                    ?key_count,
                    "chain UTXO query: \
                     finalized tip query was inconsistent, \
                     and some inconsistent blocks are missing from the non-finalized chain",
                );

                return Err("unable to get UTXOs: \
                            state was committing a block, \
                            that is missing from the non-finalized chain"
                    .into());
            }

            // Correctness: some finalized UTXOs might have duplicate creates or spends,
            // but we've just checked they can be corrected by applying the non-finalized UTXO changes.
            assert!(
                required_non_finalized_overlap
                    .clone()
                    .all(|height| chain.blocks.contains_key(&Height(height))),
                "UTXO query inconsistency: chain must contain required overlap blocks",
            );
        }
    }
    let (created, spent) = keys.chain_utxo_changes(chain, query_height_range, max_entries);
    Ok((created, spent, Some(non_finalized_tip)))
}

/// The number of UTXOs a limited finalized query has to ask for, when the caller wants
/// `max_entries` of them and the non-finalized chain spends `chain_spent_count` of the
/// keys' UTXOs.
///
/// Any of the UTXOs the finalized query returns can turn out to be spent by the chain, so the
/// query has to over-fetch by as many entries as the chain spends. Otherwise a full page comes
/// back short, and a caller paging by count reads that as the end of the keys' UTXOs.
///
/// The result is an over-approximation: it can make the query read entries that are then
/// discarded, but never too few to fill the page.
fn finalized_scan_limit(max_entries: usize, chain_spent_count: usize) -> usize {
    max_entries.saturating_add(chain_spent_count)
}

/// Combines the supplied finalized and non-finalized UTXOs, removes the spent UTXOs and the
/// UTXOs outside `query_height_range`, truncates the result to `max_entries`, and returns it.
fn apply_utxo_changes<O>(
    finalized_utxos: BTreeMap<OutputLocation, O>,
    created_chain_utxos: BTreeMap<OutputLocation, O>,
    spent_chain_utxos: BTreeSet<OutputLocation>,
    query_height_range: &RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> BTreeMap<OutputLocation, O> {
    // Correctness: combine the created UTXOs, then remove spent UTXOs,
    // to compensate for overlapping finalized and non-finalized blocks.
    //
    // The finalized UTXOs are already limited to the query height range, but the
    // non-finalized ones are not.
    let utxos: BTreeMap<_, _> = finalized_utxos
        .into_iter()
        .chain(
            created_chain_utxos
                .into_iter()
                .filter(|(utxo_location, _)| query_height_range.contains(&utxo_location.height())),
        )
        .filter(|(utxo_location, _output)| !spent_chain_utxos.contains(utxo_location))
        .collect();

    // Truncate after collecting, so the entries that survive are the first in chain order,
    // rather than the first in the order the two sources happened to be chained in.
    match max_entries {
        Some(max_entries) => utxos.into_iter().take(max_entries).collect(),
        None => utxos,
    }
}

/// Returns the [`transaction::Hash`]es containing the supplied UTXOs,
/// from the non-finalized `chain` and finalized `db`, or an error if a read-only
/// secondary database has not yet replayed `hash_by_tx_loc`.
///
/// # Panics
///
/// If `db` is a primary database and any UTXO is not in the supplied state.
fn lookup_tx_ids_for_utxos<C, O>(
    chain: Option<C>,
    db: &ZebraDb,
    utxos: &BTreeMap<OutputLocation, O>,
) -> Result<BTreeMap<TransactionLocation, transaction::Hash>, BoxError>
where
    C: AsRef<Chain>,
{
    // Get the unique set of transaction locations
    let transaction_locations: BTreeSet<TransactionLocation> = utxos
        .keys()
        .map(|output_location| output_location.transaction_location())
        .collect();

    // First try the in-memory chain, then the disk database.
    //
    // Look up each location, rather than all the keys' chain transactions, so the work
    // done here is bounded by the number of UTXOs.
    transaction_locations
        .into_iter()
        .map(|tx_loc| {
            let tx_hash = match chain
                .as_ref()
                .and_then(|chain| chain.as_ref().transaction_hash_by_loc(tx_loc).copied())
            {
                Some(tx_hash) => tx_hash,
                None if db.is_read_only() => {
                    db.transaction_hash(tx_loc).ok_or_else(|| -> BoxError {
                        "unable to get UTXOs: secondary database is missing transaction hash".into()
                    })?
                }
                None => db
                    .transaction_hash(tx_loc)
                    .expect("unexpected inconsistent UTXO indexes"),
            };

            Ok((tx_loc, tx_hash))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use zebra_chain::{amount::Amount, transparent::Script};

    use super::*;

    /// Returns a UTXO at `height`, and its location.
    fn utxo(height: u32) -> (OutputLocation, transparent::Output) {
        (
            OutputLocation::from_usize(Height(height), 0, 0),
            transparent::Output::new(Amount::zero(), Script::new(&[])),
        )
    }

    /// Returns the heights of `utxos`, in chain order.
    fn heights(utxos: &BTreeMap<OutputLocation, transparent::Output>) -> Vec<u32> {
        utxos.keys().map(|location| location.height().0).collect()
    }

    /// The non-finalized chain creates UTXOs across the whole chain, not just the queried
    /// range, so the ones outside it have to be dropped even though the finalized query
    /// never returned them.
    #[test]
    fn created_chain_utxos_are_limited_to_the_query_height_range() {
        let finalized = BTreeMap::from([utxo(30), utxo(40)]);
        let created = BTreeMap::from([utxo(10), utxo(50)]);

        let utxos = apply_utxo_changes(
            finalized,
            created,
            BTreeSet::new(),
            &(Height(20)..=Height(45)),
            None,
        );

        assert_eq!(heights(&utxos), vec![30, 40]);
    }

    /// A truncated result keeps the first UTXOs in chain order, not the first in the order
    /// the finalized and non-finalized sources are combined in.
    #[test]
    fn a_limited_result_keeps_the_lowest_utxos() {
        let finalized = BTreeMap::from([utxo(30), utxo(40)]);
        let created = BTreeMap::from([utxo(10), utxo(20)]);

        let utxos = apply_utxo_changes(
            finalized,
            created,
            BTreeSet::new(),
            &ADDRESS_HEIGHTS_FULL_RANGE,
            Some(3),
        );

        assert_eq!(heights(&utxos), vec![10, 20, 30]);
    }

    /// The over-fetch is what keeps a page full when the non-finalized chain spends some of
    /// the UTXOs the finalized query returned.
    #[test]
    fn over_fetching_keeps_a_limited_page_full() {
        let max_entries = 2;
        let all_finalized = [utxo(10), utxo(20), utxo(30), utxo(40), utxo(50)];

        // The chain spends the first UTXO the finalized query would return.
        let spent = BTreeSet::from([all_finalized[0].0]);

        // The finalized query returns the first `limit` UTXOs, whatever the limit is.
        let query = |limit: usize| {
            apply_utxo_changes(
                all_finalized.iter().take(limit).cloned().collect(),
                BTreeMap::new(),
                spent.clone(),
                &ADDRESS_HEIGHTS_FULL_RANGE,
                Some(max_entries),
            )
        };

        // Asking for exactly `max_entries` returns a short page, because one of them is spent.
        assert_eq!(heights(&query(max_entries)), vec![20]);

        // Over-fetching by the number of spends fills the page instead.
        let limit = finalized_scan_limit(max_entries, spent.len());
        assert_eq!(heights(&query(limit)), vec![20, 30]);
    }
}
