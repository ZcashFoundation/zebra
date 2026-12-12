//! Warns when the best chain looks like the network adopted a shielded pool freeze that this
//! node doesn't apply.
//!
//! A node that doesn't apply a freeze still follows the chain of the nodes that do, because the
//! freeze is a soft fork. But its mempool keeps transactions in the frozen pool, and its block
//! templates can include them, so the blocks that it mines can be rejected by the rest of the
//! network. Nothing in the chain says that a freeze happened, apart from the frozen pool no
//! longer being used.

use zebra_chain::{block::Height, parameters::ShieldedPoolFreezes, shielded_pool::ShieldedPool};
use zebra_state::{ChainTipChange, TipAction};

#[cfg(test)]
mod tests;

/// The number of consecutive best chain blocks without a component in any shielded pool that
/// this node hasn't frozen, at each multiple of which Zebra logs a warning.
///
/// Mainnet blocks are 75 seconds apart, so this is about 42 hours of blocks.
pub const UNUSED_SHIELDED_POOLS_WARNING_BLOCKS: u32 = 2_000;

/// Logs a warning each time the best chain has another [`UNUSED_SHIELDED_POOLS_WARNING_BLOCKS`]
/// consecutive blocks above `min_height` without a component in any shielded pool that
/// `shielded_pool_freezes` doesn't freeze.
///
/// `min_height` is the height of the last checkpoint: the blocks up to it are in the past, and
/// older parts of the chain have long runs of blocks that don't use the shielded pools.
pub async fn warn_about_unused_shielded_pools(
    shielded_pool_freezes: ShieldedPoolFreezes,
    min_height: Height,
    mut chain_tip_change: ChainTipChange,
) {
    let mut unused = UnusedShieldedPools::new(shielded_pool_freezes, min_height);

    while let Ok(tip_action) = chain_tip_change.wait_for_tip_change().await {
        let Some((blocks, pools)) = unused.observe(&tip_action) else {
            continue;
        };
        let pools = pools
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");

        warn!(
            blocks,
            tip_height = ?unused.tip_height,
            "the last {blocks} blocks of the best chain have no transaction in the shielded pools \
             that this node hasn't frozen ({pools}). If a shielded pool freeze was announced, set \
             its height in consensus.shielded_pool_freeze_heights and restart Zebra. Until then, \
             this node's mempool and block templates can include transactions that the rest of \
             the network rejects"
        );
    }
}

/// Counts the consecutive best chain blocks that don't use the shielded pools that this node
/// hasn't frozen, from the tip changes this node observes.
struct UnusedShieldedPools {
    /// The shielded pool freezes that this node applies.
    shielded_pool_freezes: ShieldedPoolFreezes,

    /// The height above which blocks are counted.
    min_height: Height,

    /// The height of the latest tip.
    tip_height: Option<Height>,

    /// The number of consecutive blocks up to the tip that don't use the pools.
    blocks: u32,
}

impl UnusedShieldedPools {
    /// Starts counting with no blocks.
    fn new(shielded_pool_freezes: ShieldedPoolFreezes, min_height: Height) -> Self {
        Self {
            shielded_pool_freezes,
            min_height,
            tip_height: None,
            blocks: 0,
        }
    }

    /// Returns the number of consecutive blocks without a component in the returned pools, which
    /// this node hasn't frozen at the tip, if `tip_action` makes it a multiple of
    /// [`UNUSED_SHIELDED_POOLS_WARNING_BLOCKS`].
    fn observe(&mut self, tip_action: &TipAction) -> Option<(u32, Vec<ShieldedPool>)> {
        let block = match tip_action {
            TipAction::Grow { block } => block,
            TipAction::Reset { height, .. } => {
                // The block before a network upgrade activation or a freeze height is a reset
                // without its transactions, so it is neither counted nor ends the count. Any
                // other reset skips blocks or changes the chain.
                let is_next_block = self
                    .tip_height
                    .and_then(|tip_height| tip_height.next().ok())
                    == Some(*height);
                if !is_next_block {
                    self.blocks = 0;
                }
                self.tip_height = Some(*height);

                return None;
            }
        };

        self.tip_height = Some(block.height);

        let unfrozen_pools: Vec<ShieldedPool> = ShieldedPool::ALL
            .into_iter()
            .filter(|pool| !self.shielded_pool_freezes.is_frozen(*pool, block.height))
            .collect();
        let uses_unfrozen_pool = block.transactions.iter().any(|transaction| {
            unfrozen_pools
                .iter()
                .any(|pool| transaction.uses_shielded_pool(*pool))
        });

        // When this node has frozen every pool, there is no other freeze for it to miss.
        if block.height <= self.min_height || unfrozen_pools.is_empty() || uses_unfrozen_pool {
            self.blocks = 0;
            return None;
        }

        self.blocks = self.blocks.saturating_add(1);

        self.blocks
            .is_multiple_of(UNUSED_SHIELDED_POOLS_WARNING_BLOCKS)
            .then_some((self.blocks, unfrozen_pools))
    }
}
