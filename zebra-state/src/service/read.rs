//! Shared state reading code.
//!
//! Used by [`StateService`][1] and [`ReadStateService`][2] to read from the
//! best [`Chain`][5] in the [`NonFinalizedState`][3], and the database in the
//! [`FinalizedState`][4].
//!
//! [1]: service::StateService
//! [2]: service::ReadStateService
//! [3]: service::non_finalized_state::NonFinalizedState
//! [4]: service::finalized_state::FinalizedState
//! [5]: service::non_finalized_state::Chain

// Tidy up some doc links
#[allow(unused_imports)]
use crate::service;

pub mod address;
pub mod block;
pub mod chain_tips;
pub mod difficulty;
pub mod find;
pub mod pq_key;
pub mod tree;

#[cfg(test)]
mod tests;

pub use address::{
    balance::transparent_balance,
    tx_id::transparent_tx_ids,
    utxo::{address_utxos, AddressUtxos},
};
pub use block::{
    any_block, any_raw_transaction, any_transaction, any_utxo, block, block_and_size, block_header,
    block_info, mined_transaction, raw_block, raw_blocks_by_height_range, spent_outputs_for_block,
    transaction_hashes_for_any_block, transaction_hashes_for_block, unspent_utxo,
};
pub use pq_key::{
    balance::pq_key_balance,
    tx_id::pq_key_tx_ids,
    utxo::{pq_key_utxos, PqKeyUtxos},
};

#[cfg(feature = "indexer")]
pub use block::spending_transaction_hash;

pub use chain_tips::{chain_tips, ChainTipInfo, ChainTipStatus};
pub use find::{
    best_tip, block_locator, depth, finalized_state_contains_block_hash, find_chain_hashes,
    find_chain_headers, find_fork_point, hash_by_height, height_by_hash, next_median_time_past,
    non_finalized_state_contains_block_hash, tip, tip_with_value_balance,
};
pub use tree::{
    any_ironwood_tree, any_orchard_tree, any_sapling_tree, ironwood_subtrees, ironwood_tree,
    orchard_subtrees, orchard_tree, sapling_subtrees, sapling_tree,
};

#[cfg(test)]
#[allow(unused_imports)]
pub use address::utxo::ADDRESS_HEIGHTS_FULL_RANGE;

/// If a finalized state query is interrupted by a new finalized block,
/// retry this many times.
///
/// Once we're at the tip, we expect up to 2 blocks to arrive at the same time.
/// If any more arrive, the client should wait until we're synchronised with our peers.
pub const FINALIZED_STATE_QUERY_RETRIES: usize = 3;

/// Returns `chain` if it extends the finalized `tip`, `None` if it has no blocks above `tip`,
/// and an error if it has blocks above `tip` on another fork.
///
/// A read takes a snapshot of the best non-finalized chain, then reads the finalized state.
/// Meanwhile, finalization can commit the root of a different fork and drop the snapshot's
/// fork from the non-finalized state. Applying a dropped fork's changes over the finalized
/// state mixes the two forks, and leaving them out returns a state that can be the whole
/// non-finalized chain behind the best tip, so the readers retry with a new snapshot instead.
/// Finalized blocks never change, so a chain that agrees with the finalized tip agrees with
/// every finalized block below it.
///
/// A chain that ends at or below `tip` is ignored too, because it has no changes above it.
///
/// Returns `chain` unchanged if the finalized state is empty.
pub(crate) fn chain_extending_finalized_tip<C>(
    chain: Option<C>,
    tip: Option<(zebra_chain::block::Height, zebra_chain::block::Hash)>,
) -> Result<Option<C>, crate::BoxError>
where
    C: AsRef<service::non_finalized_state::Chain>,
{
    let (Some((tip_height, tip_hash)), Some(non_finalized)) = (tip, chain.as_ref()) else {
        return Ok(chain);
    };
    let non_finalized = non_finalized.as_ref();
    let root_height = non_finalized.non_finalized_root_height();

    let extends_tip = if root_height <= tip_height {
        // The chain overlaps the finalized state, so it must hold the finalized tip.
        non_finalized.hash_by_height(tip_height) == Some(tip_hash)
    } else {
        // The chain starts above the finalized state, so its root must be a child of the
        // finalized tip.
        non_finalized
            .block(root_height.into())
            .is_some_and(|root| root.block.header.previous_block_hash == tip_hash)
    };

    if extends_tip {
        Ok(chain)
    } else if non_finalized.non_finalized_tip_height() <= tip_height {
        Ok(None)
    } else {
        Err("unable to read the address index: \
             the best chain snapshot is on a fork that finalization dropped"
            .into())
    }
}
