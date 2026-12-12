//! Tests for the warning about unused shielded pools.

use std::sync::Arc;

use zebra_chain::{
    block::{Block, Height},
    parameters::{Network, ShieldedPoolFreezes},
    serialization::ZcashDeserializeInto,
    shielded_pool::ShieldedPool::{self, *},
    transaction::Transaction,
};
use zebra_state::{ChainTipBlock, CheckpointVerifiedBlock, TipAction};

use super::*;

/// The height above which the tests count blocks.
const MIN_HEIGHT: Height = Height(100);

/// Returns a tip change that grows the chain with a block at `height`. The block has a Sapling
/// transaction if `sapling` is true, and only a transparent coinbase transaction otherwise.
fn grow(height: u32, sapling: bool) -> TipAction {
    let block: Arc<Block> = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .expect("the test vector is a valid block");
    let mut block = ChainTipBlock::from(CheckpointVerifiedBlock::from(block));
    block.height = Height(height);

    if sapling {
        let transaction: Arc<Transaction> = Network::Mainnet
            .block_iter()
            .flat_map(|(_, bytes)| {
                bytes
                    .zcash_deserialize_into::<Block>()
                    .expect("the test vector is a valid block")
                    .transactions
            })
            .find(|transaction| {
                transaction.uses_shielded_pool(Sapling) && !transaction.uses_shielded_pool(Orchard)
            })
            .expect("the Mainnet test vectors have a Sapling transaction");
        block.transactions.push(transaction);
    }

    TipAction::Grow { block }
}

/// Returns the warnings from growing the chain with blocks at `heights` that don't use a
/// shielded pool, as the height and the block count of each warning.
fn warnings(
    unused: &mut UnusedShieldedPools,
    heights: impl IntoIterator<Item = u32>,
) -> Vec<(u32, u32)> {
    heights
        .into_iter()
        .filter_map(|height| {
            unused
                .observe(&grow(height, false))
                .map(|(blocks, _pools)| (height, blocks))
        })
        .collect()
}

/// Zebra warns at each multiple of the warning block count of consecutive blocks above the
/// minimum height that don't use a shielded pool. A block that uses one, a skipped block, or a
/// chain fork starts the count again, and the block before a network upgrade doesn't.
#[test]
fn warns_after_consecutive_blocks_without_shielded_components() {
    let _init_guard = zebra_test::init();

    let step = UNUSED_SHIELDED_POOLS_WARNING_BLOCKS;
    let first = MIN_HEIGHT.0 + 1;
    let mut unused = UnusedShieldedPools::new(ShieldedPoolFreezes::default(), MIN_HEIGHT);

    // Blocks up to the minimum height aren't counted.
    assert_eq!(warnings(&mut unused, 1..first), []);

    // The count starts above the minimum height, and warns at each multiple.
    assert_eq!(
        warnings(&mut unused, first..first + 2 * step),
        [(first + step - 1, step), (first + 2 * step - 1, 2 * step)]
    );
    assert_eq!(
        unused.observe(&grow(first, false)).map(|(_, pools)| pools),
        None
    );

    // A block that uses a shielded pool starts the count again.
    let next = first + 2 * step + 1;
    assert_eq!(unused.observe(&grow(next, true)), None);
    assert_eq!(
        warnings(&mut unused, next + 1..=next + step),
        [(next + step, step)]
    );

    // The block before a network upgrade is a reset to the next height, which isn't counted
    // and doesn't end the count.
    let mut unused = UnusedShieldedPools::new(ShieldedPoolFreezes::default(), MIN_HEIGHT);
    assert_eq!(warnings(&mut unused, first..first + step - 1), []);
    let reset = |height| TipAction::Reset {
        height: Height(height),
        hash: zebra_chain::block::Hash([0; 32]),
    };
    assert_eq!(unused.observe(&reset(first + step - 1)), None);
    assert_eq!(
        unused.observe(&grow(first + step, false)),
        Some((step, ShieldedPool::ALL.to_vec()))
    );

    // A reset to any other height starts the count again.
    let mut unused = UnusedShieldedPools::new(ShieldedPoolFreezes::default(), MIN_HEIGHT);
    assert_eq!(warnings(&mut unused, first..first + step - 1), []);
    assert_eq!(unused.observe(&reset(first + step + 5)), None);
    assert_eq!(unused.observe(&grow(first + step + 6, false)), None);
}

/// A block only counts as using the shielded pools if it uses one that this node hasn't frozen,
/// and a node that has frozen every pool doesn't warn.
#[test]
fn frozen_pools_are_not_counted_as_used() {
    let _init_guard = zebra_test::init();

    let step = UNUSED_SHIELDED_POOLS_WARNING_BLOCKS;
    let first = MIN_HEIGHT.0 + 1;

    // Blocks with Sapling transactions don't use a pool that this node hasn't frozen.
    let sapling_frozen = ShieldedPoolFreezes::default().with_configured_height(Sapling, Height(1));
    let mut unused = UnusedShieldedPools::new(sapling_frozen, MIN_HEIGHT);
    let warned: Vec<_> = (first..first + step)
        .filter_map(|height| unused.observe(&grow(height, true)))
        .collect();
    assert_eq!(warned, [(step, vec![Orchard, Ironwood])]);

    let all_frozen = ShieldedPool::ALL
        .into_iter()
        .fold(ShieldedPoolFreezes::default(), |freezes, pool| {
            freezes.with_configured_height(pool, Height(1))
        });
    let mut unused = UnusedShieldedPools::new(all_frozen, MIN_HEIGHT);
    assert_eq!(warnings(&mut unused, first..first + 2 * step), []);
}
