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

/// The finalized chain tips observed at the start and end of a finalized address tx ID read.
struct FinalizedTipBounds {
    start: (Height, block::Hash),
    end: (Height, block::Hash),
}

/// The result of a finalized address tx ID read.
type FinalizedTxIdsResult = Result<
    (
        BTreeMap<TransactionLocation, transaction::Hash>,
        Option<FinalizedTipBounds>,
    ),
    BoxError,
>;

/// Returns the transaction IDs that sent or received funds from the supplied [`transparent::Address`]es,
/// within `query_height_range`, in chain order, at most `max_entries` of them, along with the
/// tip `(height, hash)` of the chain snapshot that produced them (or `None` if the state is empty).
///
/// Each attempt takes a new snapshot of the best non-finalized chain from `latest_chain`, so a
/// retry sees the chain that replaced a fork finalization dropped.
///
/// If the addresses do not exist in the non-finalized chain or finalized `db`,
/// or the `query_height_range` is totally outside both the chain and `db` range,
/// returns an empty list with the snapshot tip.
pub fn transparent_tx_ids<C>(
    latest_chain: impl FnMut() -> Option<C>,
    db: &ZebraDb,
    addresses: HashSet<transparent::Address>,
    query_height_range: RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<
    (
        BTreeMap<TransactionLocation, transaction::Hash>,
        Option<(block::Height, block::Hash)>,
    ),
    BoxError,
>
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
/// `max_entries` of them, along with the tip `(height, hash)` of the chain snapshot that
/// produced them (or `None` if the state is empty).
///
/// Each attempt takes a new snapshot of the best non-finalized chain from `latest_chain`, so a
/// retry sees the chain that replaced a fork finalization dropped.
///
/// If the keys do not exist in the non-finalized chain or finalized `db`,
/// or the `query_height_range` is totally outside both the chain and `db` range,
/// returns an empty list with the snapshot tip.
pub(crate) fn best_chain_tx_ids<C, K>(
    latest_chain: impl FnMut() -> Option<C>,
    db: &ZebraDb,
    keys: &K,
    query_height_range: RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<
    (
        BTreeMap<TransactionLocation, transaction::Hash>,
        Option<(block::Height, block::Hash)>,
    ),
    BoxError,
>
where
    C: AsRef<Chain>,
    K: IndexKeys,
{
    best_chain_tx_ids_with_finalized_read(
        latest_chain,
        |keys, query_height_range, max_entries, pin_to_start_tip| {
            finalized_tx_ids(db, keys, query_height_range, max_entries, pin_to_start_tip)
        },
        keys,
        query_height_range,
        max_entries,
    )
}

/// The retry loop behind [`best_chain_tx_ids`], with the finalized read as a parameter
/// so tests can interleave state changes with it.
fn best_chain_tx_ids_with_finalized_read<C, K>(
    mut latest_chain: impl FnMut() -> Option<C>,
    mut finalized_read: impl FnMut(
        &K,
        RangeInclusive<Height>,
        Option<usize>,
        bool,
    ) -> FinalizedTxIdsResult,
    keys: &K,
    query_height_range: RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<
    (
        BTreeMap<TransactionLocation, transaction::Hash>,
        Option<(block::Height, block::Hash)>,
    ),
    BoxError,
>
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

        // Without a non-finalized chain, the finalized tip is the best tip, so the read can be
        // pinned to it and doesn't depend on later finalized commits.
        let pin_to_start_tip = chain.is_none();

        let (finalized_tx_ids, finalized_tip_bounds) = match finalized_read(
            keys,
            query_height_range.clone(),
            max_entries,
            pin_to_start_tip,
        ) {
            Ok(result) => result,
            Err(error) => {
                tx_id_error = Some(Err(error));
                continue;
            }
        };

        let chain = match chain_extending_finalized_tip(
            chain,
            finalized_tip_bounds.as_ref().map(|bounds| bounds.end),
        ) {
            Ok(chain) => chain,
            Err(error) => {
                tx_id_error = Some(Err(error));
                continue;
            }
        };

        // Apply the non-finalized tx ID changes.
        let chain_tx_id_changes = chain_tx_id_changes(
            chain.as_ref(),
            keys,
            finalized_tip_bounds,
            query_height_range.clone(),
            max_entries,
        );

        // If the tx IDs are valid, return them, otherwise, retry or return an error.
        match chain_tx_id_changes {
            Ok((chain_tx_id_changes, tip)) => {
                let tx_ids =
                    apply_tx_id_changes(finalized_tx_ids, chain_tx_id_changes, max_entries);

                return Ok((tx_ids, tip));
            }

            Err(error) => tx_id_error = Some(Err(error)),
        }
    }

    tx_id_error.expect("unexpected missing error: attempts should set error or return")
}

/// Returns the [`transaction::Hash`]es for `keys` in the finalized chain `query_height_range`,
/// and the finalized tip `(height, hash)` bounds observed before and after the query.
///
/// If the keys do not exist in the finalized `db`, returns an empty list.
///
/// If `pin_to_start_tip` is set, the read stops at the finalized tip observed before it started.
/// See [`finalized_tx_ids_with`].
fn finalized_tx_ids<K: IndexKeys>(
    db: &ZebraDb,
    keys: &K,
    query_height_range: RangeInclusive<Height>,
    limit: Option<usize>,
    pin_to_start_tip: bool,
) -> FinalizedTxIdsResult {
    finalized_tx_ids_with(db, query_height_range, pin_to_start_tip, |range| {
        keys.finalized_tx_ids(db, range, limit)
    })
}

/// Runs `read_tx_ids` between two finalized tip reads, and returns its transaction IDs with the
/// observed tip bounds, so tests can commit blocks during the read.
///
/// If `pin_to_start_tip` is set, `read_tx_ids` gets `query_height_range` clamped to the finalized
/// tip observed before the read, and the returned bounds are that tip. Finalized blocks at or
/// below a finalized tip never change, so the result matches that tip even if more blocks are
/// finalized during the read. Callers set it when there is no non-finalized chain, which makes
/// the finalized tip the best tip.
fn finalized_tx_ids_with(
    db: &ZebraDb,
    query_height_range: RangeInclusive<Height>,
    pin_to_start_tip: bool,
    read_tx_ids: impl FnOnce(RangeInclusive<Height>) -> BTreeMap<TransactionLocation, transaction::Hash>,
) -> FinalizedTxIdsResult {
    // # Correctness
    //
    // The StateService can commit additional blocks while we are querying transaction IDs.

    // Check if the finalized state changed while we were querying it.
    let start_finalized_tip = db.tip();

    let read_range = match start_finalized_tip {
        Some((start_height, _)) if pin_to_start_tip => {
            *query_height_range.start()..=(*query_height_range.end()).min(start_height)
        }
        _ => query_height_range,
    };

    let finalized_tx_ids = read_tx_ids(read_range);

    let end_finalized_tip = db.tip();

    let finalized_tip_bounds = match (start_finalized_tip, end_finalized_tip) {
        (Some(start), Some(_)) if pin_to_start_tip => {
            Some(FinalizedTipBounds { start, end: start })
        }
        (Some(start), Some(end)) => Some(FinalizedTipBounds { start, end }),
        (None, None) => None,
        (None, Some(_)) | (Some(_), None) => {
            return Err("unable to get tx IDs: \
                        finalized state transitioned between empty and populated during query"
                .into());
        }
    };

    Ok((finalized_tx_ids, finalized_tip_bounds))
}

/// Returns the extra transaction IDs for `keys` in the non-finalized chain `query_height_range`,
/// matching or overlapping the transaction IDs for the `finalized_tip_bounds`,
/// at most `max_entries` of them, the first in chain order, along with the tip `(height, hash)`
/// of the resulting consistent snapshot (or `None` if the state is empty).
///
/// If the keys do not exist in the non-finalized `chain`, returns an empty list.
fn chain_tx_id_changes<C, K>(
    chain: Option<C>,
    keys: &K,
    finalized_tip_bounds: Option<FinalizedTipBounds>,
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
    K: IndexKeys,
{
    let key_count = keys.key_count();

    let Some(FinalizedTipBounds {
        start: start_tip,
        end: end_tip,
    }) = finalized_tip_bounds
    else {
        assert!(
            chain.is_none(),
            "unexpected non-finalized chain when finalized state is empty"
        );

        debug!(
            ?key_count,
            "chain tx ID query: state is empty, no tx IDs available",
        );

        return Ok((BTreeMap::new(), None));
    };

    // # Correctness
    //
    // We can compensate for inconsistent finalized reads across blocks or keys by
    // merging the overlapping non-finalized transaction IDs from the matching chain.
    //
    // We also require a consistent snapshot tip even for a single key, because the finalized
    // index read performs separate un-snapshotted RocksDB reads;
    // a concurrent finalized block commit between those reads and the start/end tip checks
    // would otherwise make the returned tip ambiguous with respect to that block's tx IDs.

    // Check if the finalized and non-finalized states match or overlap.
    let required_min_non_finalized_root = start_tip.0 .0 + 1;

    // Finalized blocks are only appended above `start_tip`, so they can't change results for
    // a query range that ends at or below it. Those results match the `end_tip` snapshot.
    let query_below_start_tip = *query_height_range.end() <= start_tip.0;

    // Work out if we need to compensate for finalized query results from multiple heights:
    // - Ok contains the consistent finalized tip (no need to compensate)
    // - Err contains the required non-finalized chain overlap
    let finalized_tip_status = required_min_non_finalized_root..=end_tip.0 .0;
    let finalized_tip_status = if finalized_tip_status.is_empty() || query_below_start_tip {
        Ok(end_tip)
    } else {
        Err(finalized_tip_status)
    };

    let Some(chain) = chain else {
        if let Ok(finalized_tip) = finalized_tip_status {
            debug!(
                ?finalized_tip_status,
                ?required_min_non_finalized_root,
                ?key_count,
                "chain tx ID query: \
                 finalized chain is consistent, and non-finalized chain is empty",
            );

            return Ok((BTreeMap::new(), Some(finalized_tip)));
        } else {
            // We can't compensate for inconsistent database queries,
            // because the non-finalized chain is empty.
            debug!(
                ?finalized_tip_status,
                ?required_min_non_finalized_root,
                ?key_count,
                "chain tx ID query: \
                 finalized tip query was inconsistent, but non-finalized chain is empty",
            );

            return Err("unable to get tx IDs: \
                        state was committing a block, and non-finalized chain is empty"
                .into());
        }
    };

    let chain = chain.as_ref();

    let non_finalized_root = chain.non_finalized_root_height();
    let non_finalized_tip = chain.non_finalized_tip();

    assert!(
        non_finalized_root.0 <= required_min_non_finalized_root,
        "unexpected chain gap: the best chain is updated after its previous root is finalized",
    );

    match finalized_tip_status {
        Ok(finalized_tip) => {
            // If we've already committed this entire chain, ignore its tx ID changes and
            // return the finalized tip from `db` (not from the discarded `chain`).
            if finalized_tip.0 >= non_finalized_tip.0 {
                debug!(
                    ?non_finalized_root,
                    ?non_finalized_tip,
                    ?finalized_tip_status,
                    ?key_count,
                    "chain tx ID query: \
                     non-finalized blocks have all been finalized, no new tx ID changes",
                );

                return Ok((BTreeMap::new(), Some(finalized_tip)));
            }
        }

        Err(ref required_non_finalized_overlap) => {
            // We can't compensate for inconsistent database queries,
            // because the non-finalized chain is below the inconsistent query range.
            if *required_non_finalized_overlap.end() > non_finalized_tip.0 .0 {
                debug!(
                    ?non_finalized_root,
                    ?non_finalized_tip,
                    ?finalized_tip_status,
                    ?key_count,
                    "chain tx ID query: \
                     finalized tip query was inconsistent, \
                     and some inconsistent blocks are missing from the non-finalized chain",
                );

                return Err("unable to get tx IDs: \
                            state was committing a block, \
                            that is missing from the non-finalized chain"
                    .into());
            }

            // Correctness: some finalized tx IDs might come from different heights,
            // but we've just checked they can be corrected by merging the non-finalized
            // chain, and the caller checked that the chain is on the finalized fork.
            assert!(
                required_non_finalized_overlap
                    .clone()
                    .all(|height| chain.blocks.contains_key(&Height(height))),
                "tx ID query inconsistency: \
                 chain must contain required overlap blocks",
            );
        }
    }

    Ok((
        keys.chain_tx_ids(chain, query_height_range, max_entries),
        Some(non_finalized_tip),
    ))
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

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use zebra_chain::{
        block::Block,
        parameters::{Network::Mainnet, NetworkKind},
        serialization::ZcashDeserializeInto,
    };

    use super::*;
    use crate::{
        arbitrary::Prepare,
        service::{
            finalized_state::FinalizedState, non_finalized_state::NonFinalizedState,
            read::ADDRESS_HEIGHTS_FULL_RANGE,
        },
        tests::setup::new_state_with_mainnet_genesis,
        CheckpointVerifiedBlock, Config,
    };

    /// Mutates `block` into a distinct rival block with a different block hash and coinbase
    /// output address, optionally overriding `previous_block_hash`.
    fn make_rival_block(
        block: &Block,
        rival_address: transparent::Address,
        previous_block_hash: Option<block::Hash>,
    ) -> Arc<Block> {
        let mut rival = block.clone();
        let header = Arc::make_mut(&mut rival.header);
        header.nonce.0[0] ^= 0xff;
        if let Some(prev_hash) = previous_block_hash {
            header.previous_block_hash = prev_hash;
        }

        let coinbase = Arc::make_mut(&mut rival.transactions[0]);
        let mut outputs = coinbase.outputs().to_vec();
        outputs[1].lock_script = rival_address.script();
        coinbase.set_outputs(outputs);

        Arc::new(rival)
    }

    /// Deserializes the mainnet test vector block at `height`.
    fn mainnet_block(height: u32) -> Arc<Block> {
        zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS[&height]
            .zcash_deserialize_into()
            .expect("mainnet test vector block should deserialize")
    }

    /// Commits mainnet test vector blocks in `heights` directly into `finalized_state`.
    fn commit_finalized_mainnet_blocks(
        finalized_state: &mut FinalizedState,
        heights: RangeInclusive<u32>,
    ) {
        for height in heights {
            finalized_state
                .commit_finalized_direct(
                    CheckpointVerifiedBlock::from(mainnet_block(height)).into(),
                    None,
                    "test",
                )
                .expect("finalized commit should succeed");
        }
    }

    /// The result of an address tx ID read, and the number of finalized reads it took.
    type ReadOutcome = (
        Result<
            (
                BTreeMap<TransactionLocation, transaction::Hash>,
                Option<(Height, block::Hash)>,
            ),
            BoxError,
        >,
        usize,
    );

    /// Reads address tx IDs through the retry loop with no non-finalized chain, running
    /// `during_read` inside every finalized read, between its two tip reads, with the index of
    /// that read.
    fn read_with_commits_during_finalized_reads(
        finalized_state: &mut FinalizedState,
        addr: transparent::Address,
        mut during_read: impl FnMut(&mut FinalizedState, usize),
    ) -> ReadOutcome {
        let db = finalized_state.db.clone();
        let mut reads = 0;

        let result = best_chain_tx_ids_with_finalized_read(
            || None::<Arc<Chain>>,
            |addresses, range, limit, pin_to_start_tip| {
                let read_index = reads;
                reads += 1;
                finalized_tx_ids_with(&db, range, pin_to_start_tip, |range| {
                    during_read(finalized_state, read_index);
                    db.partial_finalized_transparent_tx_ids(addresses, range, limit)
                })
            },
            &HashSet::from([addr]),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        );

        (result, reads)
    }

    fn coinbase_output_1_addr(block: &Block) -> transparent::Address {
        block.transactions[0].outputs()[1]
            .address(&Mainnet)
            .expect("coinbase output 1 should have an address")
    }

    fn commit_block(state: &mut FinalizedState, block: Arc<Block>) {
        state
            .commit_finalized_direct(CheckpointVerifiedBlock::from(block).into(), None, "test")
            .expect("finalized commit should succeed");
    }

    /// Commits blocks 1 to 5 to the finalized state, and 6 and 7 to a non-finalized chain. Then reads
    /// the tx IDs of `addresses`, finalizing `blocks` after the first index read, between its two
    /// tip reads. The retries don't see a non-finalized chain.
    fn read_with_chain_and_blocks_finalized_during_read(
        addresses: HashSet<transparent::Address>,
        blocks: &[Arc<Block>],
    ) -> ReadOutcome {
        let (mut finalized_state, mut non_finalized_state, _genesis) =
            new_state_with_mainnet_genesis();
        commit_finalized_mainnet_blocks(&mut finalized_state, 1..=5);
        non_finalized_state
            .commit_new_chain(mainnet_block(6).prepare(), &finalized_state.db)
            .expect("block 6 extends the finalized tip");
        non_finalized_state
            .commit_block(mainnet_block(7).prepare(), &finalized_state.db)
            .expect("block 7 extends the chain");

        let mut chain = non_finalized_state.best_chain().cloned();
        let db = finalized_state.db.clone();
        let mut reads = 0;
        let result = best_chain_tx_ids_with_finalized_read(
            || chain.take(),
            |addresses, range, limit, pin_to_start_tip| {
                reads += 1;
                finalized_tx_ids_with(&db, range, pin_to_start_tip, |range| {
                    let tx_ids = db.partial_finalized_transparent_tx_ids(addresses, range, limit);
                    if reads == 1 {
                        for block in blocks {
                            commit_block(&mut finalized_state, block.clone());
                        }
                    }
                    tx_ids
                })
            },
            &addresses,
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        );

        (result, reads)
    }

    /// Returns the coinbase tx IDs of `blocks`.
    fn coinbase_tx_ids(blocks: &[Arc<Block>]) -> Vec<transaction::Hash> {
        blocks
            .iter()
            .map(|block| block.transactions[0].hash())
            .collect()
    }

    #[test]
    fn chain_that_ends_below_the_finalized_tip_after_the_read_is_retried() {
        let _init_guard = zebra_test::init();

        let blocks: Vec<_> = (1..=8).map(mainnet_block).collect();
        let addresses = HashSet::from([coinbase_output_1_addr(&blocks[0])]);

        let (result, reads) =
            read_with_chain_and_blocks_finalized_during_read(addresses, &blocks[5..]);
        let (tx_ids, tip) = result.expect("the retry reads a consistent snapshot");

        assert_eq!(reads, 2);
        assert_eq!(tip, Some((Height(8), blocks[7].hash())));
        assert_eq!(
            tx_ids.into_values().collect::<Vec<_>>(),
            coinbase_tx_ids(&blocks)
        );
    }

    #[test]
    fn chain_on_a_fork_that_is_dropped_during_the_read_is_retried() {
        let _init_guard = zebra_test::init();

        let rival_address = transparent::Address::from_pub_key_hash(NetworkKind::Mainnet, [9; 20]);
        let mut blocks: Vec<_> = (1..=5).map(mainnet_block).collect();
        blocks.push(make_rival_block(&mainnet_block(6), rival_address, None));
        let addresses = HashSet::from([coinbase_output_1_addr(&blocks[0]), rival_address]);

        let (result, reads) =
            read_with_chain_and_blocks_finalized_during_read(addresses, &blocks[5..]);
        let (tx_ids, tip) = result.expect("the retry reads a consistent snapshot");

        assert_eq!(reads, 2);
        assert_eq!(tip, Some((Height(6), blocks[5].hash())));
        assert_eq!(
            tx_ids.into_values().collect::<Vec<_>>(),
            coinbase_tx_ids(&blocks)
        );
    }

    #[test]
    fn empty_to_populated_during_finalized_read_is_retried() {
        let _init_guard = zebra_test::init();

        let config = Config::ephemeral();
        let mut finalized_state = FinalizedState::new_with_debug(&config, &Mainnet, true, false)
            .expect("opening ephemeral state should succeed");
        let genesis = mainnet_block(0);
        let genesis_hash = genesis.hash();
        let addr = transparent::Address::from_pub_key_hash(NetworkKind::Mainnet, [1; 20]);

        // The empty read transition is rejected directly, even when pinned.
        let db = finalized_state.db.clone();
        let error = finalized_tx_ids_with(&db, ADDRESS_HEIGHTS_FULL_RANGE, true, |_| {
            commit_block(&mut finalized_state, genesis.clone());
            BTreeMap::new()
        })
        .map(|_| ())
        .expect_err("an empty-to-populated transition during the read should fail");
        assert!(error
            .to_string()
            .contains("transitioned between empty and populated"));

        // Through the retry loop, the same transition succeeds on the second read.
        let mut finalized_state = FinalizedState::new_with_debug(&config, &Mainnet, true, false)
            .expect("opening ephemeral state should succeed");
        let (result, reads) =
            read_with_commits_during_finalized_reads(&mut finalized_state, addr, |state, index| {
                if index == 0 {
                    commit_block(state, genesis.clone());
                }
            });
        let (tx_ids, tip) = result.expect("the retry should observe a consistent snapshot");

        assert_eq!(reads, 2);
        assert!(tx_ids.is_empty());
        assert_eq!(tip, Some((Height(0), genesis_hash)));
    }

    #[test]
    fn tip_advancing_during_finalized_read_returns_tx_ids_matching_the_start_tip() {
        let _init_guard = zebra_test::init();

        let (mut finalized_state, _non_finalized_state, _genesis) =
            new_state_with_mainnet_genesis();
        commit_finalized_mainnet_blocks(&mut finalized_state, 1..=2);

        let block_2_hash = mainnet_block(2).hash();
        let block_3 = mainnet_block(3);
        let block_3_txid = block_3.transactions[0].hash();
        let addr = coinbase_output_1_addr(&block_3);

        let (result, reads) =
            read_with_commits_during_finalized_reads(&mut finalized_state, addr, |state, _| {
                commit_block(state, block_3.clone());
            });
        let (tx_ids, tip) = result.expect("a pinned read should not need a retry");

        // The read is pinned to the tip it started at, so block 3 is neither in the result
        // nor in the returned tip.
        assert_eq!(reads, 1);
        assert_eq!(tip, Some((Height(2), block_2_hash)));
        assert_eq!(tx_ids.len(), 2);
        assert!(!tx_ids.values().any(|tx_id| *tx_id == block_3_txid));
        assert!(tx_ids.keys().all(|location| location.height <= Height(2)));
    }

    /// Without a non-finalized chain, a legacy open-ended query must not fail just because
    /// finalized blocks keep committing during every read, like during checkpoint sync.
    #[test]
    fn tip_advancing_on_every_finalized_read_does_not_exhaust_retries() {
        let _init_guard = zebra_test::init();

        let (mut finalized_state, _non_finalized_state, _genesis) =
            new_state_with_mainnet_genesis();
        commit_finalized_mainnet_blocks(&mut finalized_state, 1..=2);

        let block_2_hash = mainnet_block(2).hash();
        let addr = coinbase_output_1_addr(&mainnet_block(1));

        let (result, reads) =
            read_with_commits_during_finalized_reads(&mut finalized_state, addr, |state, index| {
                commit_block(state, mainnet_block(3 + index as u32))
            });
        let (tx_ids, tip) = result.expect("continuous finalization should not fail the read");

        assert_eq!(reads, 1);
        assert_eq!(tip, Some((Height(2), block_2_hash)));
        assert_eq!(tx_ids.len(), 2);
    }

    #[test]
    fn empty_state_returns_none_tip() {
        let _init_guard = zebra_test::init();

        let config = Config::ephemeral();
        let finalized_state = FinalizedState::new_with_debug(&config, &Mainnet, true, false)
            .expect("opening ephemeral state should succeed");
        let addr = transparent::Address::from_pub_key_hash(NetworkKind::Mainnet, [1; 20]);

        let (tx_ids, tip) = transparent_tx_ids(
            || None::<Arc<Chain>>,
            &finalized_state.db,
            HashSet::from([addr]),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect("empty state query should succeed");

        assert!(tx_ids.is_empty());
        assert_eq!(tip, None);
    }

    #[test]
    fn finalized_only_state_returns_finalized_tip_even_when_empty_or_out_of_range() {
        let _init_guard = zebra_test::init();

        let (mut finalized_state, _non_finalized_state, _genesis) =
            new_state_with_mainnet_genesis();
        let block_1: Arc<Block> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS[&1]
            .zcash_deserialize_into()
            .expect("block 1 should deserialize");
        let block_1_hash = block_1.hash();
        let addr = block_1.transactions[0].outputs()[1]
            .address(&Mainnet)
            .expect("coinbase output 1 should have an address");
        let unused_addr = transparent::Address::from_pub_key_hash(NetworkKind::Mainnet, [2; 20]);

        finalized_state
            .commit_finalized_direct(CheckpointVerifiedBlock::from(block_1).into(), None, "test")
            .expect("block 1 commit should succeed");

        let (tx_ids, tip) = transparent_tx_ids(
            || None::<Arc<Chain>>,
            &finalized_state.db,
            HashSet::from([addr]),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect("finalized query should succeed");
        assert_eq!(tx_ids.len(), 1);
        assert_eq!(tip, Some((Height(1), block_1_hash)));

        let (empty_tx_ids, tip) = transparent_tx_ids(
            || None::<Arc<Chain>>,
            &finalized_state.db,
            HashSet::from([unused_addr]),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect("unused address query should succeed");
        assert!(empty_tx_ids.is_empty());
        assert_eq!(tip, Some((Height(1), block_1_hash)));

        #[allow(clippy::reversed_empty_ranges)]
        let empty_range = Height(5)..=Height(3);
        let (out_of_range_tx_ids, tip) = transparent_tx_ids(
            || None::<Arc<Chain>>,
            &finalized_state.db,
            HashSet::from([addr]),
            empty_range,
            None,
        )
        .expect("empty height range query should succeed");
        assert!(out_of_range_tx_ids.is_empty());
        assert_eq!(tip, Some((Height(1), block_1_hash)));
    }

    #[test]
    fn finalized_and_non_finalized_returns_non_finalized_tip() {
        let _init_guard = zebra_test::init();

        let (mut finalized_state, mut non_finalized_state, _genesis) =
            new_state_with_mainnet_genesis();
        let mut tip_7 = None;
        let mut addr = None;

        for (&height, bytes) in zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS.range(1..=7) {
            let block: Arc<Block> = bytes
                .zcash_deserialize_into()
                .expect("block should deserialize");
            if addr.is_none() {
                addr = block.transactions[0].outputs()[1].address(&Mainnet);
            }
            if height <= 5 {
                finalized_state
                    .commit_finalized_direct(
                        CheckpointVerifiedBlock::from(block).into(),
                        None,
                        "test",
                    )
                    .expect("finalized commit should succeed");
            } else if height == 6 {
                non_finalized_state
                    .commit_new_chain(block.prepare(), &finalized_state.db)
                    .expect("non-finalized root commit should succeed");
            } else {
                tip_7 = Some((Height(height), block.hash()));
                non_finalized_state
                    .commit_block(block.prepare(), &finalized_state.db)
                    .expect("non-finalized block commit should succeed");
            }
        }

        let (tx_ids, tip) = transparent_tx_ids(
            || non_finalized_state.best_chain(),
            &finalized_state.db,
            HashSet::from([addr.expect("address should exist")]),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect("combined query should succeed");

        assert_eq!(tx_ids.len(), 7);
        assert_eq!(tip, tip_7);
    }

    #[test]
    fn superseded_rival_fork_chain_uses_finalized_db_tip_not_chain_hash() {
        let _init_guard = zebra_test::init();

        let (mut finalized_state, mut non_finalized_state, _genesis) =
            new_state_with_mainnet_genesis();
        for (&_height, bytes) in zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS.range(1..=5) {
            let block: Arc<Block> = bytes
                .zcash_deserialize_into()
                .expect("block should deserialize");
            finalized_state
                .commit_finalized_direct(CheckpointVerifiedBlock::from(block).into(), None, "test")
                .expect("finalized commit should succeed");
        }

        let block_6: Arc<Block> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS[&6]
            .zcash_deserialize_into()
            .expect("block 6 should deserialize");
        let original_addr = block_6.transactions[0].outputs()[1]
            .address(&Mainnet)
            .expect("coinbase output 1 should have an address");
        non_finalized_state
            .commit_new_chain(block_6.clone().prepare(), &finalized_state.db)
            .expect("non-finalized commit should succeed");
        let stale_chain = non_finalized_state
            .best_chain()
            .expect("non-finalized chain should exist");

        // Finalize a rival block 6 directly into `db` so `finalized_tip >= stale_chain.tip`.
        let rival_addr = transparent::Address::from_pub_key_hash(NetworkKind::Mainnet, [8; 20]);
        let rival_6 = make_rival_block(&block_6, rival_addr, None);
        let rival_6_hash = rival_6.hash();
        let rival_6_txid = rival_6.transactions[0].hash();
        assert_ne!(rival_6_hash, block_6.hash());
        finalized_state
            .commit_finalized_direct(CheckpointVerifiedBlock::from(rival_6).into(), None, "test")
            .expect("rival block 6 commit should succeed");

        let (tx_ids, tip) = transparent_tx_ids(
            || Some(stale_chain.clone()),
            &finalized_state.db,
            HashSet::from([original_addr, rival_addr]),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect("superseded chain should fall back cleanly to finalized state");

        assert_eq!(tip, Some((Height(6), rival_6_hash)));
        assert!(tx_ids.values().any(|txid| *txid == rival_6_txid));
        assert!(!tx_ids
            .values()
            .any(|txid| *txid == block_6.transactions[0].hash()));
    }

    #[test]
    fn stale_fork_chain_above_finalized_tip_is_rejected_and_retried_via_latest_chain() {
        let _init_guard = zebra_test::init();

        let (mut finalized_state, mut non_finalized_state, _genesis) =
            new_state_with_mainnet_genesis();
        commit_finalized_mainnet_blocks(&mut finalized_state, 1..=5);
        let block_6 = mainnet_block(6);
        let block_7 = mainnet_block(7);
        let original_addr = block_6.transactions[0].outputs()[1]
            .address(&Mainnet)
            .expect("coinbase output 1 should have an address");

        non_finalized_state
            .commit_new_chain(block_6.clone().prepare(), &finalized_state.db)
            .expect("block 6 commit should succeed");
        non_finalized_state
            .commit_block(block_7.clone().prepare(), &finalized_state.db)
            .expect("block 7 commit should succeed");
        let stale_chain = non_finalized_state
            .best_chain()
            .expect("stale chain should exist");

        // Finalize a rival block 6 so `stale_chain` at heights 6..=7 disagrees with `db` at 6.
        let rival_addr = transparent::Address::from_pub_key_hash(NetworkKind::Mainnet, [9; 20]);
        let rival_6 = make_rival_block(&block_6, rival_addr, None);
        let rival_6_hash = rival_6.hash();
        let rival_6_txid = rival_6.transactions[0].hash();
        finalized_state
            .commit_finalized_direct(CheckpointVerifiedBlock::from(rival_6).into(), None, "test")
            .expect("rival block 6 commit should succeed");

        let err = transparent_tx_ids(
            || Some(stale_chain.clone()),
            &finalized_state.db,
            HashSet::from([original_addr, rival_addr]),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect_err("stale fork chain extending past finalized tip must fail");
        assert!(err.to_string().contains("fork that finalization dropped"));

        // Build a matching non-finalized chain on top of rival block 6, and verify
        // `transparent_tx_ids` recovers on retry by re-sampling `latest_chain`.
        let rival_7 = make_rival_block(&block_7, rival_addr, Some(rival_6_hash));
        let rival_7_hash = rival_7.hash();
        let rival_7_txid = rival_7.transactions[0].hash();
        let mut rival_non_finalized = NonFinalizedState::new(&Mainnet);
        rival_non_finalized
            .commit_new_chain(rival_7.prepare(), &finalized_state.db)
            .expect("rival block 7 commit should succeed");
        let valid_chain = rival_non_finalized
            .best_chain()
            .expect("valid chain should exist");

        let attempts = AtomicUsize::new(0);
        let (tx_ids, tip) = transparent_tx_ids(
            || {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    Some(stale_chain.clone())
                } else {
                    Some(valid_chain.clone())
                }
            },
            &finalized_state.db,
            HashSet::from([original_addr, rival_addr]),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect("re-sampling latest_chain should succeed on retry");

        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(tip, Some((Height(7), rival_7_hash)));
        assert!(tx_ids.values().any(|txid| *txid == rival_6_txid));
        assert!(tx_ids.values().any(|txid| *txid == rival_7_txid));
        assert!(!tx_ids
            .values()
            .any(|txid| *txid == block_6.transactions[0].hash()));
        assert!(!tx_ids
            .values()
            .any(|txid| *txid == block_7.transactions[0].hash()));

        // Also cover the `end_tip.0 < non_finalized_root` branch where the finalized tip is the
        // parent height of `non_finalized_root`, with a mismatched block hash.
        let (mut parent_mismatch_db, _nfs, _gen) = new_state_with_mainnet_genesis();
        commit_finalized_mainnet_blocks(&mut parent_mismatch_db, 1..=4);
        let rival_5 = make_rival_block(&mainnet_block(5), rival_addr, None);
        parent_mismatch_db
            .commit_finalized_direct(CheckpointVerifiedBlock::from(rival_5).into(), None, "test")
            .expect("finalized commit should succeed");

        let mut fork_a_finalized = new_state_with_mainnet_genesis().0;
        commit_finalized_mainnet_blocks(&mut fork_a_finalized, 1..=5);
        let mut fork_a_non_finalized = NonFinalizedState::new(&Mainnet);
        fork_a_non_finalized
            .commit_new_chain(mainnet_block(6).prepare(), &fork_a_finalized.db)
            .expect("fork A block 6 commit should succeed");
        let fork_a_chain = fork_a_non_finalized
            .best_chain()
            .expect("fork A chain should exist");
        let parent_err = transparent_tx_ids(
            || Some(fork_a_chain.clone()),
            &parent_mismatch_db.db,
            HashSet::from([original_addr]),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect_err("root block whose previous_block_hash mismatches finalized tip must fail");
        assert!(parent_err
            .to_string()
            .contains("fork that finalization dropped"));
    }

    #[test]
    fn single_address_rejects_inconsistent_finalized_tip_bounds() {
        let _init_guard = zebra_test::init();

        let (mut finalized_state, mut non_finalized_4_state, _genesis) =
            new_state_with_mainnet_genesis();

        for (&_height, bytes) in zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS.range(1..=3) {
            let block: Arc<Block> = bytes
                .zcash_deserialize_into()
                .expect("block should deserialize");
            finalized_state
                .commit_finalized_direct(CheckpointVerifiedBlock::from(block).into(), None, "test")
                .expect("finalized commit should succeed");
        }

        let block_4: Arc<Block> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS[&4]
            .zcash_deserialize_into()
            .expect("block 4 should deserialize");
        let block_4_hash = block_4.hash();
        let single_addr = block_4.transactions[0].outputs()[1]
            .address(&Mainnet)
            .expect("address should exist");
        non_finalized_4_state
            .commit_new_chain(block_4.prepare(), &finalized_state.db)
            .expect("block 4 commit should succeed");
        let chain_4 = non_finalized_4_state
            .best_chain()
            .cloned()
            .expect("chain 4 should exist");

        let mut non_finalized_5_state = non_finalized_4_state;
        let block_5: Arc<Block> = zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS[&5]
            .zcash_deserialize_into()
            .expect("block 5 should deserialize");
        let block_5_hash = block_5.hash();
        non_finalized_5_state
            .commit_block(block_5.prepare(), &finalized_state.db)
            .expect("block 5 commit should succeed");
        let chain_5 = non_finalized_5_state
            .best_chain()
            .cloned()
            .expect("chain 5 should exist");

        let single_addr_set = HashSet::from([single_addr]);
        let tip_4 = (Height(4), block_4_hash);
        let tip_5 = (Height(5), block_5_hash);

        // Even with 1 address, an inconsistent finalized tip bound with no non-finalized chain
        // must fail rather than return an ambiguous tip.
        let err = chain_tx_id_changes(
            None::<Arc<Chain>>,
            &single_addr_set,
            Some(FinalizedTipBounds {
                start: tip_4,
                end: tip_5,
            }),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect_err("single address must not bypass inconsistent finalized tip bounds");
        assert!(err.to_string().contains("non-finalized chain is empty"));

        // Even with 1 address, a chain that doesn't reach `end_tip` must fail.
        let err = chain_tx_id_changes(
            Some(&chain_4),
            &single_addr_set,
            Some(FinalizedTipBounds {
                start: tip_4,
                end: tip_5,
            }),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect_err("single address must not bypass missing overlap block in chain");
        assert!(err
            .to_string()
            .contains("missing from the non-finalized chain"));

        // Once the chain covers `end_tip` with matching hash, it succeeds with `Some(tip_5)`.
        let (_changes, tip) = chain_tx_id_changes(
            Some(&chain_5),
            &single_addr_set,
            Some(FinalizedTipBounds {
                start: tip_4,
                end: tip_5,
            }),
            ADDRESS_HEIGHTS_FULL_RANGE,
            None,
        )
        .expect("single address with covering matching chain should succeed");
        assert_eq!(tip, Some(tip_5));
    }

    #[test]
    fn historical_query_tolerates_finalized_tip_advancing_on_every_retry() {
        let _init_guard = zebra_test::init();

        let (mut finalized_state, mut non_finalized_state, _genesis) =
            new_state_with_mainnet_genesis();
        commit_finalized_mainnet_blocks(&mut finalized_state, 1..=3);

        let block_4 = mainnet_block(4);
        let addresses = HashSet::from([block_4.transactions[0].outputs()[1]
            .address(&Mainnet)
            .expect("coinbase output 1 should have an address")]);
        non_finalized_state
            .commit_new_chain(block_4.prepare(), &finalized_state.db)
            .expect("block 4 commit should succeed");
        let stale_chain_4 = non_finalized_state
            .best_chain()
            .cloned()
            .expect("chain 4 should exist");

        let tip_at = |height: u32| (Height(height), mainnet_block(height).hash());
        let historical_range = Height(1)..=Height(4);

        // Each attempt sees the finalized tip advance by one block during its read,
        // as it does while Zebra is committing checkpointed blocks.
        for attempt in 0..=FINALIZED_STATE_QUERY_RETRIES {
            let start_height = 4 + u32::try_from(attempt).expect("retry count fits in u32");
            let bounds = || {
                Some(FinalizedTipBounds {
                    start: tip_at(start_height),
                    end: tip_at(start_height + 1),
                })
            };
            let end_tip = tip_at(start_height + 1);

            for chain in [None, Some(&stale_chain_4)] {
                let (changes, tip) = chain_tx_id_changes(
                    chain,
                    &addresses,
                    bounds(),
                    historical_range.clone(),
                    None,
                )
                .expect("a range at or below the start tip can't change while the tip advances");
                assert!(changes.is_empty());
                assert_eq!(tip, Some(end_tip));
            }

            // Ranges that reach above the start tip keep requiring a consistent snapshot.
            for open_range in [
                ADDRESS_HEIGHTS_FULL_RANGE,
                Height(1)..=Height(start_height + 1),
            ] {
                let err =
                    chain_tx_id_changes(None::<Arc<Chain>>, &addresses, bounds(), open_range, None)
                        .expect_err(
                            "a range above the start tip must not use an inconsistent read",
                        );
                assert!(err.to_string().contains("non-finalized chain is empty"));
            }
        }
    }
}
