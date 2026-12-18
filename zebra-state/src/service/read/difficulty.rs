//! Get context and calculate difficulty for the next block.

use std::sync::Arc;

use chrono::{DateTime, Utc};

use zebra_chain::{
    block::{self, merkle::AuthDataRoot, Hash, Height},
    history_tree::HistoryTree,
    parameters::{Network, NetworkUpgrade},
    primitives::zcash_history::BlockCommitmentTreeRoots,
    serialization::{DateTime32, Duration32},
    work::difficulty::{CompactDifficulty, PartialCumulativeWork, Work},
};

use crate::{
    service::{
        block_iter::{any_chain_ancestor_iter, known_chain_ancestor_iter},
        check::{
            block_commitment_is_valid_for_chain_history,
            difficulty::{
                pow_adjustment_block_span, BLOCK_MAX_TIME_SINCE_MEDIAN, POW_MEDIAN_BLOCK_SPAN,
            },
            difficulty_threshold_and_time_are_valid, header_commitment_is_valid_for_chain_history,
            AdjustedDifficulty,
        },
        finalized_state::ZebraDb,
        non_finalized_state::Chain,
        precomputed_trees::PrecomputedTrees,
        read::{
            self, find::calculate_median_time_past, tree::history_tree,
            FINALIZED_STATE_QUERY_RETRIES,
        },
        NonFinalizedState,
    },
    BlockCommitments, BoxError, GetBlockTemplateChainInfo, ValidateContextError,
};

/// Computes the next block's standard difficulty threshold directly from an in-memory
/// non-finalized [`Chain`], returning `None` if the chain doesn't hold enough blocks
/// for the difficulty averaging window (or if the tip is at `Height::MAX`).
pub(crate) fn next_difficulty_from_chain(
    chain: &Chain,
    network: &Network,
) -> Option<CompactDifficulty> {
    let tip_block = chain.tip_block()?;
    let tip_height = tip_block.height;
    let candidate_height = tip_height.next().ok()?;
    let block_span = pow_adjustment_block_span(network, candidate_height);
    if chain.len() < block_span {
        return None;
    }

    let relevant_data = chain.blocks.values().rev().take(block_span).map(|block| {
        (
            block.block.header.difficulty_threshold,
            block.block.header.time,
        )
    });

    Some(
        AdjustedDifficulty::new_from_header_time(
            tip_block.block.header.time,
            tip_height,
            network,
            relevant_data,
        )
        .standard_difficulty_threshold(),
    )
}

/// Returns the standard proof-of-work difficulty threshold for the next block on the best
/// chain, or `None` if the state is empty or the tip is at `Height::MAX`.
///
/// Matches `zcashd`'s `GetNetworkDifficulty()` (`GetNextWorkRequired(tip, nullptr)`),
/// skipping the wall-clock Testnet minimum-difficulty override, history tree lookup, and
/// value pool lookup used by `getblocktemplate`.
///
/// Returns an error if the tip's ancestor headers are still incomplete after retrying.
pub fn next_difficulty(
    best_chain: Option<Arc<Chain>>,
    db: &ZebraDb,
    network: &Network,
) -> Result<Option<CompactDifficulty>, BoxError> {
    for _ in 0..=FINALIZED_STATE_QUERY_RETRIES {
        let Some((tip_height, _tip_hash)) = read::tip(best_chain.as_ref(), db) else {
            return Ok(None);
        };
        let Ok(candidate_height) = tip_height.next() else {
            return Ok(None);
        };
        let block_span = pow_adjustment_block_span(network, candidate_height);

        let relevant_data: Vec<(CompactDifficulty, DateTime<Utc>)> =
            known_chain_ancestor_iter::<block::Header>(best_chain.clone(), db, tip_height.into())
                .take(block_span)
                .map(|header| (header.difficulty_threshold, header.time))
                .collect();

        // Secondary catch-up is not atomic across column families, so a known tip can briefly
        // lack its own or its ancestors' headers. Retargeting a partial window would be wrong.
        if relevant_data.len() < block_span.min(tip_height.as_usize() + 1) {
            continue;
        }

        let (_, tip_time) = relevant_data[0];

        return Ok(Some(
            AdjustedDifficulty::new_from_header_time(tip_time, tip_height, network, relevant_data)
                .standard_difficulty_threshold(),
        ));
    }

    Err("the difficulty adjustment headers are incomplete, \
         wait until the state finishes catching up"
        .into())
}

/// Returns the [`GetBlockTemplateChainInfo`] for the current best chain.
///
/// # Panics
///
/// - If we don't have enough blocks in the state.
pub fn get_block_template_chain_info(
    non_finalized_state: &NonFinalizedState,
    db: &ZebraDb,
    network: &Network,
) -> Result<GetBlockTemplateChainInfo, BoxError> {
    let mut best_relevant_chain_and_history_tree_result =
        best_relevant_chain_and_history_tree(non_finalized_state, db, network);

    // Retry the finalized state query if it was interrupted by a finalizing block.
    //
    // TODO: refactor this into a generic retry(finalized_closure, process_and_check_closure) fn
    for _ in 0..FINALIZED_STATE_QUERY_RETRIES {
        if best_relevant_chain_and_history_tree_result.is_ok() {
            break;
        }

        best_relevant_chain_and_history_tree_result =
            best_relevant_chain_and_history_tree(non_finalized_state, db, network);
    }

    let (best_tip_height, best_tip_hash, best_relevant_chain, best_tip_history_tree) =
        best_relevant_chain_and_history_tree_result?;

    let chain_value_pools = {
        let (_, tip_hash, chain_value_pools) =
            read::find::tip_with_value_balance(non_finalized_state.best_chain(), db)?
                .ok_or("Zebra's state is empty, wait until it syncs to the chain tip")?;

        if tip_hash != best_tip_hash {
            return Err("Zebra is committing too many blocks to the state, \
                        wait until it syncs to the chain tip"
                .into());
        }

        chain_value_pools
    };

    difficulty_time_and_history_tree(
        best_relevant_chain,
        best_tip_height,
        best_tip_hash,
        network,
        best_tip_history_tree,
        chain_value_pools,
        DateTime32::now(),
    )
}

/// Accepts a `non_finalized_state`, [`ZebraDb`], `num_blocks`, and a block hash to start at.
///
/// Iterates over up to the last `num_blocks` blocks, summing up their total work.
/// Divides that total by the number of seconds between the timestamp of the
/// first block in the iteration and 1 block below the last block.
///
/// Returns the solution rate per second for the current best chain, or `None` if
/// the `start_hash` and at least 1 block below it are not found in the chain.
#[allow(unused)]
pub fn solution_rate(
    non_finalized_state: &NonFinalizedState,
    db: &ZebraDb,
    num_blocks: usize,
    start_hash: Hash,
) -> Option<u128> {
    // Take 1 extra header for calculating the number of seconds between when mining on the first
    // block likely started. The work for the extra header is not added to `total_work`.
    //
    // Since we can't take more headers than are actually in the chain, this automatically limits
    // `num_blocks` to the chain length, like `zcashd` does.
    let mut header_iter =
        any_chain_ancestor_iter::<block::Header>(non_finalized_state, db, start_hash)
            .take(num_blocks.checked_add(1).unwrap_or(num_blocks))
            .peekable();

    let get_work = |header: &block::Header| {
        header
            .difficulty_threshold
            .to_work()
            .expect("work has already been validated")
    };

    // If there are no blocks in the range, we can't return a useful result.
    let last_header = header_iter.peek()?;

    // Initialize the cumulative variables.
    let mut min_time = last_header.time;
    let mut max_time = last_header.time;

    let mut last_work = Work::zero();
    let mut total_work = PartialCumulativeWork::zero();

    for header in header_iter {
        min_time = min_time.min(header.time);
        max_time = max_time.max(header.time);

        last_work = get_work(&header);
        total_work += last_work;
    }

    // We added an extra header so we could estimate when mining on the first block
    // in the window of `num_blocks` likely started. But we don't want to add the work
    // for that header.
    total_work -= last_work;

    let work_duration = (max_time - min_time).num_seconds();

    // Avoid division by zero errors and negative average work.
    // This also handles the case where there's only one block in the range.
    if work_duration <= 0 {
        return None;
    }

    Some(total_work.as_u128() / work_duration as u128)
}

/// Do a consistency check by checking the finalized tip before and after all other database
/// queries.
///
/// Returns the best chain tip, recent header difficulties and times in reverse height order,
/// and the tip history tree.
/// Returns an error if the tip obtained before and after is not the same.
///
/// # Panics
///
/// - If we don't have enough blocks in the state.
fn best_relevant_chain_and_history_tree(
    non_finalized_state: &NonFinalizedState,
    db: &ZebraDb,
    network: &Network,
) -> Result<
    (
        Height,
        block::Hash,
        Vec<(CompactDifficulty, DateTime<Utc>)>,
        Arc<HistoryTree>,
    ),
    BoxError,
> {
    let state_tip_before_queries = read::best_tip(non_finalized_state, db).ok_or_else(|| {
        BoxError::from("Zebra's state is empty, wait until it syncs to the chain tip")
    })?;

    // The candidate block is the one after the tip, and ZIP 218 makes the span depend on its
    // height, so only fetch as many headers as that height actually needs.
    let candidate_height = state_tip_before_queries.0.next()?;
    let block_span = pow_adjustment_block_span(network, candidate_height);

    let best_relevant_chain = any_chain_ancestor_iter::<block::Header>(
        non_finalized_state,
        db,
        state_tip_before_queries.1,
    )
    .take(block_span)
    .map(|header| (header.difficulty_threshold, header.time))
    .collect::<Vec<_>>();

    if best_relevant_chain.is_empty() {
        return Err("missing genesis block, wait until it is committed".into());
    };

    let history_tree = history_tree(
        non_finalized_state.best_chain(),
        db,
        state_tip_before_queries.into(),
    )
    .expect("tip hash should exist in the chain");

    let state_tip_after_queries =
        read::best_tip(non_finalized_state, db).expect("already checked for an empty tip");

    if state_tip_before_queries != state_tip_after_queries {
        return Err("Zebra is committing too many blocks to the state, \
                    wait until it syncs to the chain tip"
            .into());
    }

    Ok((
        state_tip_before_queries.0,
        state_tip_before_queries.1,
        best_relevant_chain,
        history_tree,
    ))
}

/// Checks that `header` at `height` is a direct child of the best tip, and that its difficulty
/// threshold and time are valid in that context.
///
/// Returns the history tree of the best tip, which is the parent of the candidate block.
/// This does not check the header's proof of work.
pub fn check_best_tip_header(
    non_finalized_state: &NonFinalizedState,
    db: &ZebraDb,
    network: &Network,
    header: &block::Header,
    height: Height,
) -> Result<Arc<HistoryTree>, BoxError> {
    let extends_tip = |tip_height: Height, tip_hash: block::Hash| {
        header.previous_block_hash == tip_hash && tip_height.next().ok() == Some(height)
    };

    // Reject a header that doesn't extend the best tip before loading the blocks for the
    // difficulty adjustment and the history tree. Peers send these headers, and most stale ones
    // stop here.
    if read::best_tip(non_finalized_state, db)
        .is_some_and(|(tip_height, tip_hash)| !extends_tip(tip_height, tip_hash))
    {
        return Err("header does not extend the committed best tip".into());
    }

    // The finalized tip can change between the two reads, so check the loaded tip as well.
    let (tip_height, tip_hash, relevant_data, history_tree) =
        best_relevant_chain_and_history_tree(non_finalized_state, db, network)?;

    if !extends_tip(tip_height, tip_hash) {
        return Err("header does not extend the committed best tip".into());
    }

    // The difficulty adjustment needs a representable time, and its work calculation needs a
    // valid threshold. Peers control both fields.
    if header.difficulty_threshold.to_work().is_none() || DateTime32::try_from(header.time).is_err()
    {
        return Err("header has an invalid difficulty threshold or time".into());
    }

    difficulty_threshold_and_time_are_valid(
        header.difficulty_threshold,
        AdjustedDifficulty::new_from_header_time(header.time, tip_height, network, relevant_data),
    )?;

    Ok(history_tree)
}

/// Checks that `block` is an NU5 or later direct child of the best tip, and that its header commits
/// to the best tip's chain history and to the block's own authorizing data.
///
/// This does not check the block's proof of work, Merkle root, or transactions.
pub fn check_best_tip_block_commitments(
    non_finalized_state: &NonFinalizedState,
    db: &ZebraDb,
    network: &Network,
    block: Arc<block::Block>,
) -> Result<(), BoxError> {
    let height = block
        .coinbase_height()
        .ok_or("block has no coinbase height")?;

    // Earlier blocks do not commit to their transactions' authorizing data.
    if NetworkUpgrade::current(network, height) < NetworkUpgrade::Nu5 {
        return Err("block is before the NU5 block commitments".into());
    }

    let history_tree =
        check_best_tip_header(non_finalized_state, db, network, &block.header, height)?;

    block_commitment_is_valid_for_chain_history(block, network, &history_tree)?;

    Ok(())
}

/// Checks that `header` at `height` commits to the chain history up to its parent, which can be on
/// any chain of the state, and to `auth_data_root`.
///
/// This does not check the header's proof of work, difficulty or time.
pub fn check_parent_block_commitments(
    non_finalized_state: &NonFinalizedState,
    db: &ZebraDb,
    network: &Network,
    header: &block::Header,
    height: Height,
    auth_data_root: AuthDataRoot,
) -> Result<BlockCommitments, ValidateContextError> {
    // Earlier headers do not commit to their transactions' authorizing data.
    if NetworkUpgrade::current(network, height) < NetworkUpgrade::Nu5 {
        return Ok(BlockCommitments::BeforeNu5);
    }

    let Some(history_tree) =
        parent_history_tree(non_finalized_state, db, header.previous_block_hash, height)
    else {
        return Ok(BlockCommitments::ParentUnknown);
    };

    match header_commitment_is_valid_for_chain_history(
        header,
        height,
        || auth_data_root,
        network,
        &history_tree,
    ) {
        Ok(()) => Ok(BlockCommitments::Valid),
        Err(error) if error.is_auth_commitment_mismatch() => Ok(BlockCommitments::Mismatch),
        Err(error) => Err(error),
    }
}

/// Returns the history tree of the block with `parent_hash`, if a block can be added above it at
/// `height`.
///
/// Finds the parent before it reads a tree, so this never returns the tree of another block.
fn parent_history_tree(
    non_finalized_state: &NonFinalizedState,
    db: &ZebraDb,
    parent_hash: block::Hash,
    height: Height,
) -> Option<Arc<HistoryTree>> {
    let chain = non_finalized_state.find_chain(|chain| chain.contains_block_hash(parent_hash));
    if let Some(chain) = chain {
        let parent_height = chain.height_by_hash(parent_hash)?;
        return (parent_height.next().ok() == Some(height))
            .then(|| chain.history_tree(parent_hash.into()))
            .flatten();
    }

    // The database only has the tree of its tip, and the tip can change during the read.
    let is_parent_the_tip = || {
        db.tip().is_some_and(|(tip_height, tip_hash)| {
            tip_hash == parent_hash && tip_height.next().ok() == Some(height)
        })
    };
    is_parent_the_tip()
        .then(|| db.history_tree())
        .filter(|_| is_parent_the_tip())
}

/// Returns the [`GetBlockTemplateChainInfo`] for mining on top of `block`, and the note commitment
/// trees after `block`, without committing it.
///
/// `block` must have a valid proof of work and transaction Merkle root, and its shielded data
/// must be within the block limits. This checks the contextual rules for its header, which don't
/// depend on its transactions being valid: it extends the best tip, its difficulty threshold and
/// time are the expected ones, and its header commits to the chain history and to its
/// authorizing data.
///
/// The returned chain info has empty chain value pools, so this returns an error if the subsidy
/// of the block after `block` depends on them.
pub(crate) fn mining_candidate_chain_info(
    non_finalized_state: &NonFinalizedState,
    db: &ZebraDb,
    block: &Arc<block::Block>,
) -> Result<(GetBlockTemplateChainInfo, PrecomputedTrees), BoxError> {
    let network = &non_finalized_state.network;
    let height = block
        .coinbase_height()
        .ok_or("block has no coinbase height")?;
    let child_height = height.next()?;

    // The value pools after `block` are only known once its transactions are verified.
    if zebra_chain::parameters::subsidy::nsm_reissuance_is_active(child_height, network) {
        return Err("the next block's subsidy depends on unverified chain value pools".into());
    }

    let mut history_tree =
        check_best_tip_header(non_finalized_state, db, network, &block.header, height)?;
    block_commitment_is_valid_for_chain_history(block.clone(), network, &history_tree)?;

    // Start from the same parent trees as the commit of `block`, so the commit can reuse the
    // result. The commit only reuses it if its own parent trees are equal.
    let parent_trees = match non_finalized_state.best_chain() {
        Some(chain) => chain.note_commitment_trees_for_tip(),
        None => db.note_commitment_trees_for_tip(),
    };
    let trees = PrecomputedTrees::compute(block.clone(), parent_trees)?;

    let sapling_root = trees.output().sapling.root();
    // Blocks from Sapling to Heartwood commit to the Sapling root, rather than the chain history.
    if let block::Commitment::FinalSaplingRoot(expected_root) = block.commitment(network)? {
        if expected_root != sapling_root {
            return Err("block commits to another Sapling note commitment tree root".into());
        }
    }

    Arc::make_mut(&mut history_tree).push(
        network,
        block.clone(),
        BlockCommitmentTreeRoots {
            sapling: &sapling_root,
            orchard: &trees.output().orchard.root(),
            ironwood: &trees.output().ironwood.root(),
        },
    )?;

    // The difficulty adjustment for the next block uses `block` and its ancestors.
    let relevant_data = std::iter::once((block.header.difficulty_threshold, block.header.time))
        .chain(
            any_chain_ancestor_iter::<block::Header>(
                non_finalized_state,
                db,
                block.header.previous_block_hash,
            )
            .map(|header| (header.difficulty_threshold, header.time)),
        )
        .take(pow_adjustment_block_span(network, child_height))
        .collect();

    let chain_info = difficulty_time_and_history_tree(
        relevant_data,
        height,
        block.hash(),
        network,
        history_tree,
        Default::default(),
        DateTime32::now(),
    )?;

    Ok((chain_info, trees))
}

/// Returns the [`GetBlockTemplateChainInfo`] for the supplied `relevant_data`, tip, `network`,
/// `history_tree`, and captured local time `now`, or an error if no valid timestamp is available.
///
/// The `relevant_data` has header difficulties and times in reverse height order from the tip.
///
/// See [`get_block_template_chain_info()`] for details.
fn difficulty_time_and_history_tree(
    relevant_data: Vec<(CompactDifficulty, DateTime<Utc>)>,
    tip_height: Height,
    tip_hash: block::Hash,
    network: &Network,
    history_tree: Arc<HistoryTree>,
    chain_value_pools: zebra_chain::value_balance::ValueBalance<zebra_chain::amount::NonNegative>,
    now: DateTime32,
) -> Result<GetBlockTemplateChainInfo, BoxError> {
    // > For each block other than the genesis block , nTime MUST be strictly greater than
    // > the median-time-past of that block.
    // https://zips.z.cash/protocol/protocol.pdf#blockheader
    let median_time_past = calculate_median_time_past(
        relevant_data
            .iter()
            .take(POW_MEDIAN_BLOCK_SPAN)
            .map(|(_, time)| *time)
            .collect(),
    );

    let min_time = median_time_past
        .checked_add(Duration32::from_seconds(1))
        .ok_or("median-time-past leaves no representable block timestamp")?;

    // The context-free local-clock bound applies independently of the network's MTP rule.
    let max_time = now.saturating_add(Duration32::from_hours(2));
    let candidate_height = (tip_height + 1).ok_or("next block height is out of range")?;
    let max_time = if network.is_max_block_time_enforced(candidate_height) {
        max_time.min(
            median_time_past.saturating_add(Duration32::from_seconds(BLOCK_MAX_TIME_SINCE_MEDIAN)),
        )
    } else {
        max_time
    };

    if min_time > max_time {
        return Err("median-time-past is too far ahead of the local clock".into());
    }

    // Match zcashd's Regtest behavior by advancing time minimally rather than jumping
    // from the historical genesis timestamp to the wall clock. This keeps mined
    // timestamps tightly clustered just above the median-time-past.
    let cur_time = if network.is_regtest() {
        min_time
    } else {
        now.clamp(min_time, max_time)
    };

    // Now that we have a valid time, get the difficulty for that time.
    let difficulty_adjustment = AdjustedDifficulty::new_from_header_time(
        cur_time.into(),
        tip_height,
        network,
        relevant_data.iter().cloned(),
    );
    let expected_difficulty = difficulty_adjustment.expected_difficulty_threshold();

    let mut result = GetBlockTemplateChainInfo {
        tip_hash,
        tip_height,
        chain_history_root: history_tree.hash(),
        expected_difficulty,
        cur_time,
        min_time,
        max_time,
        chain_value_pools,
    };

    adjust_difficulty_and_time_for_testnet(&mut result, network, tip_height, relevant_data);

    Ok(result)
}

/// Adjust the difficulty and time for the testnet minimum difficulty rule.
///
/// The `relevant_data` has recent block difficulties and times in reverse order from the tip.
fn adjust_difficulty_and_time_for_testnet(
    result: &mut GetBlockTemplateChainInfo,
    network: &Network,
    previous_block_height: Height,
    relevant_data: Vec<(CompactDifficulty, DateTime<Utc>)>,
) {
    if network == &Network::Mainnet {
        return;
    }

    // On testnet, changing the block time can also change the difficulty.
    // From height 299188, a block is minimum-difficulty only when its time is strictly more than
    // six target spacings after its parent before NU7, or eighteen target spacings from NU7.
    // The threshold is 900 seconds before Blossom and remains 450 seconds from Blossom onward.
    //
    // In rare cases, this could make some testnet miners produce invalid blocks,
    // if they use the full 90 minute time gap in the consensus rules.
    // (The zcashd getblocktemplate RPC reference doesn't have a max_time field,
    // so there is no standard way of telling miners that the max_time is smaller.)
    //
    // So Zebra adjusts the min or max times to produce a valid time range for the difficulty.
    // There is still a small chance that miners will produce an invalid block, if they are
    // just below the max time, and don't check it.

    // The tip is the first relevant data block, because they are in reverse order.
    let previous_block_time = relevant_data.first().expect("has at least one block").1;
    let previous_block_time: DateTime32 = previous_block_time
        .try_into()
        .expect("valid blocks have in-range times");

    let candidate_height = (previous_block_height + 1).expect("next block height is valid");
    let Some(minimum_difficulty_spacing) =
        NetworkUpgrade::minimum_difficulty_spacing_for_height(network, candidate_height)
    else {
        // Returns early if the testnet minimum difficulty consensus rule is not active
        return;
    };

    let minimum_difficulty_spacing: Duration32 = minimum_difficulty_spacing
        .try_into()
        .expect("small positive values are in-range");

    // The first minimum difficulty time is strictly greater than the spacing.
    // If that threshold is beyond DateTime32, every representable time uses standard difficulty.
    let std_difficulty_max_time = previous_block_time.saturating_add(minimum_difficulty_spacing);
    let min_difficulty_min_time =
        std_difficulty_max_time.saturating_add(Duration32::from_seconds(1));

    // Offer a minimum-difficulty template only once `cur_time` is strictly past
    // `previous_block_time + minimum_difficulty_spacing` (the latest time a standard-difficulty
    // block may use; a minimum-difficulty block's time must be strictly greater).
    //
    // Switching to a minimum-difficulty template before `cur_time` has reached that point would
    // require clamping `cur_time` up to `min_time`, i.e. future-dating the block timestamp ahead
    // of real time purely to obtain minimum difficulty.
    //
    // Zebra used to do this, switching 150 seconds early (`2 * PoWTargetSpacing` after Blossom),
    // via a former `EXTRA_TIME_TO_MINE_A_BLOCK` constant. On a chain with any sustained hashrate,
    // that behaviour produced a stream of future-dated minimum-difficulty blocks, each of which
    // sharply reduced the difficulty (the difficulty average is over targets and includes
    // minimum-difficulty blocks), depressing the difficulty far below equilibrium. See
    // <https://github.com/zcash/zips/issues/1321>.
    //
    // This does not change the underlying difficulty averaging: a genuine gap greater than
    // the threshold still yields a minimum-difficulty block that reduces the difficulty.
    // It only stops Zebra from proactively generating such blocks by future-dating timestamps.
    //
    // `cur_time` was already clamped into `[min_time, max_time]` by the caller
    // (`difficulty_time_and_history_tree`); we don't restore the un-clamped `now` before
    // choosing standard vs. minimum difficulty below, because whichever way that clamp
    // moved `cur_time`, the outcome is benign:
    // - clamped up to `min_time`: more likely a minimum-difficulty block, which makes
    //   mining easier;
    // - clamped down to `max_time`: almost always a minimum-difficulty block.
    if result.cur_time <= std_difficulty_max_time {
        // Standard difficulty: the cur and max time need to exclude min difficulty blocks

        // The maximum time can only be decreased, and only as far as min_time.
        // The old minimum is still required by other consensus rules.
        result.max_time = std_difficulty_max_time.clamp(result.min_time, result.max_time);

        // The current time only needs to be decreased if the max_time decreased past it.
        // Decreasing the current time can't change the difficulty.
        result.cur_time = result.cur_time.clamp(result.min_time, result.max_time);
    } else {
        // Minimum difficulty: the min and cur time need to exclude std difficulty blocks

        // The minimum time can only be increased, and only as far as max_time.
        // The old maximum is still required by other consensus rules.
        result.min_time = min_difficulty_min_time.clamp(result.min_time, result.max_time);

        // The current time only needs to be increased if the min_time increased past it.
        result.cur_time = result.cur_time.clamp(result.min_time, result.max_time);

        // And then the difficulty needs to be updated for cur_time.
        result.expected_difficulty = AdjustedDifficulty::new_from_header_time(
            result.cur_time.into(),
            previous_block_height,
            network,
            relevant_data.iter().cloned(),
        )
        .expected_difficulty_threshold();
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for the Testnet minimum-difficulty template adjustment. They construct the
    //! [`GetBlockTemplateChainInfo`] and block context with fixed times, exercising
    //! `adjust_difficulty_and_time_for_testnet` deterministically without reading the real
    //! clock (the `DateTime32::now()` call lives only in its caller).

    mod vectors;

    use super::*;
    use crate::service::check::difficulty::MAX_POW_ADJUSTMENT_BLOCK_SPAN;
    use zebra_chain::work::difficulty::ParameterDifficulty as _;

    // A Testnet height at which the minimum-difficulty rule is active (>= 299188) and the
    // target spacing is the post-Blossom 75 s, so the minimum-difficulty gap is 6 * 75 = 450 s.
    const ACTIVE_HEIGHT: Height = Height(2_000_000);
    const PREV: u32 = 1_600_000_000;
    const GAP: u32 = 6 * 75;

    /// Recent block difficulties and times in reverse order from the tip, with the most
    /// recent (first) block time equal to `PREV`. The difficulty thresholds are irrelevant
    /// to the minimum-difficulty rule under test.
    fn recent_block_data(network: &Network) -> Vec<(CompactDifficulty, DateTime<Utc>)> {
        let threshold = network.target_difficulty_limit().to_compact();
        // Enough blocks for the largest span any height could need, so the test data is never
        // the limiting factor.
        (0..MAX_POW_ADJUSTMENT_BLOCK_SPAN)
            .map(|i| (threshold, DateTime32::from(PREV - i as u32).into()))
            .collect()
    }

    /// A [`GetBlockTemplateChainInfo`] with candidate time `cur_time` and a wide
    /// `[min_time, max_time]` window around `PREV`, so the only clamping under test comes
    /// from the minimum-difficulty adjustment. `expected_difficulty` starts at a sentinel.
    fn chain_info(cur_time: u32) -> GetBlockTemplateChainInfo {
        GetBlockTemplateChainInfo {
            tip_hash: Hash([0; 32]),
            tip_height: Height(0),
            chain_history_root: None,
            expected_difficulty: CompactDifficulty::default(),
            cur_time: DateTime32::from(cur_time),
            min_time: DateTime32::from(PREV - 100),
            max_time: DateTime32::from(PREV + BLOCK_MAX_TIME_SINCE_MEDIAN),
            chain_value_pools: Default::default(),
        }
    }

    /// A candidate time inside the old "eager" window (`PREV + 300 .. PREV + 450`) must stay
    /// standard-difficulty and must not be future-dated. Zebra used to switch this to a
    /// minimum-difficulty template with `cur_time` clamped up to `PREV + 451`.
    #[test]
    fn eager_window_stays_standard_difficulty_and_is_not_future_dated() {
        let network = Network::new_default_testnet();
        let cur = PREV + 400;
        let mut result = chain_info(cur);

        adjust_difficulty_and_time_for_testnet(
            &mut result,
            &network,
            ACTIVE_HEIGHT,
            recent_block_data(&network),
        );

        // Still standard difficulty: expected_difficulty left untouched (sentinel unchanged).
        assert_eq!(result.expected_difficulty, CompactDifficulty::default());
        // Not future-dated: cur_time unchanged, still before the consensus threshold.
        assert_eq!(result.cur_time, DateTime32::from(cur));
        // max_time clamped down to the standard-difficulty boundary (PREV + 450).
        assert_eq!(result.max_time, DateTime32::from(PREV + GAP));
    }

    /// A candidate time strictly past `PREV + 450` switches to a minimum-difficulty template.
    #[test]
    fn past_the_threshold_switches_to_minimum_difficulty() {
        let network = Network::new_default_testnet();
        let cur = PREV + 500;
        let mut result = chain_info(cur);

        adjust_difficulty_and_time_for_testnet(
            &mut result,
            &network,
            ACTIVE_HEIGHT,
            recent_block_data(&network),
        );

        // Minimum difficulty: expected_difficulty recomputed to the PoWLimit.
        assert_eq!(
            result.expected_difficulty,
            network.target_difficulty_limit().to_compact()
        );
        // min_time raised to PREV + 451; cur_time is already past it, so it is unchanged.
        assert_eq!(result.min_time, DateTime32::from(PREV + GAP + 1));
        assert_eq!(result.cur_time, DateTime32::from(cur));
    }

    /// The gap is a strict `>`: exactly `PREV + 450` is standard, `PREV + 451` is minimum.
    #[test]
    fn threshold_is_inclusive_for_standard_difficulty() {
        let network = Network::new_default_testnet();

        let mut at_threshold = chain_info(PREV + GAP);
        adjust_difficulty_and_time_for_testnet(
            &mut at_threshold,
            &network,
            ACTIVE_HEIGHT,
            recent_block_data(&network),
        );
        assert_eq!(
            at_threshold.expected_difficulty,
            CompactDifficulty::default()
        );

        let mut past_threshold = chain_info(PREV + GAP + 1);
        adjust_difficulty_and_time_for_testnet(
            &mut past_threshold,
            &network,
            ACTIVE_HEIGHT,
            recent_block_data(&network),
        );
        assert_eq!(
            past_threshold.expected_difficulty,
            network.target_difficulty_limit().to_compact()
        );
    }

    /// The adjustment only applies to test networks: on Mainnet it is a no-op.
    #[test]
    fn mainnet_is_a_no_op() {
        let network = Network::Mainnet;
        let cur = PREV + 400;
        let mut result = chain_info(cur);

        adjust_difficulty_and_time_for_testnet(
            &mut result,
            &network,
            ACTIVE_HEIGHT,
            recent_block_data(&network),
        );

        assert_eq!(result.expected_difficulty, CompactDifficulty::default());
        assert_eq!(result.cur_time, DateTime32::from(cur));
        assert_eq!(result.min_time, DateTime32::from(PREV - 100));
        assert_eq!(
            result.max_time,
            DateTime32::from(PREV + BLOCK_MAX_TIME_SINCE_MEDIAN)
        );
    }

    /// Below `TESTNET_MINIMUM_DIFFICULTY_START_HEIGHT` (299188) the rule is inactive, so the
    /// adjustment is a no-op even on Testnet.
    #[test]
    fn below_start_height_is_a_no_op() {
        let network = Network::new_default_testnet();
        let cur = PREV + 400;
        let mut result = chain_info(cur);

        adjust_difficulty_and_time_for_testnet(
            &mut result,
            &network,
            Height(100_000),
            recent_block_data(&network),
        );

        assert_eq!(result.expected_difficulty, CompactDifficulty::default());
        assert_eq!(result.cur_time, DateTime32::from(cur));
        assert_eq!(
            result.max_time,
            DateTime32::from(PREV + BLOCK_MAX_TIME_SINCE_MEDIAN)
        );
    }
}
