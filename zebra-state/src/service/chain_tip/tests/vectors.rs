use std::iter;

use futures::FutureExt;

use zebra_chain::{
    chain_tip::{ChainTip, NoChainTip},
    parameters::Network::*,
};

use super::super::ChainTipSender;

#[test]
fn current_best_tip_is_initially_empty() {
    let (_chain_tip_sender, latest_chain_tip, _chain_tip_change) =
        ChainTipSender::new(None, &Mainnet);

    assert_eq!(latest_chain_tip.best_tip_height(), None);
    assert_eq!(latest_chain_tip.best_tip_hash(), None);
    assert_eq!(latest_chain_tip.best_tip_block(), None);
    assert_eq!(
        latest_chain_tip.best_tip_mined_transaction_ids(),
        iter::empty().collect()
    );
}

#[test]
fn empty_latest_chain_tip_is_empty() {
    let latest_chain_tip = NoChainTip;

    assert_eq!(latest_chain_tip.best_tip_height(), None);
    assert_eq!(latest_chain_tip.best_tip_hash(), None);
    assert_eq!(
        latest_chain_tip.best_tip_mined_transaction_ids(),
        iter::empty().collect()
    );
}

#[test]
fn chain_tip_change_is_initially_not_ready() {
    let (_chain_tip_sender, _latest_chain_tip, mut chain_tip_change) =
        ChainTipSender::new(None, &Mainnet);

    // TODO: use `tokio::task::unconstrained` to avoid spurious waits from tokio's cooperative multitasking
    //       (needs a recent tokio version)
    // See:
    // https://github.com/ZcashFoundation/zebra/pull/2777#discussion_r712488817
    // https://docs.rs/tokio/1.11.0/tokio/task/index.html#cooperative-scheduling
    // https://tokio.rs/blog/2020-04-preemption

    let first = chain_tip_change
        .wait_for_tip_change()
        .now_or_never()
        .transpose()
        .expect("watch sender is not dropped");

    assert_eq!(first, None);

    assert_eq!(chain_tip_change.last_tip_change(), None);

    // try again, just to be sure
    let first = chain_tip_change
        .wait_for_tip_change()
        .now_or_never()
        .transpose()
        .expect("watch sender is not dropped");

    assert_eq!(first, None);

    assert_eq!(chain_tip_change.last_tip_change(), None);

    // also test our manual `Clone` impl
    #[allow(clippy::redundant_clone)]
    let first_clone = chain_tip_change
        .clone()
        .wait_for_tip_change()
        .now_or_never()
        .transpose()
        .expect("watch sender is not dropped");

    assert_eq!(first_clone, None);

    assert_eq!(chain_tip_change.last_tip_change(), None);
}

/// The tip change resets when the next block is at a shielded pool freeze height, or at the note
/// creation closure height of a pool, so that the mempool drops the transactions that the freeze
/// or the closure makes invalid. Without either, it grows there.
#[test]
fn chain_tip_change_resets_before_a_freeze_height() {
    use std::sync::Arc;

    use zebra_chain::{
        block::{Block, Height},
        parameters::ShieldedPoolFreezes,
        serialization::ZcashDeserializeInto,
        shielded_pool::ShieldedPool,
    };

    use super::super::{ChainTipBlock, TipAction};

    let _init_guard = zebra_test::init();

    let block = |bytes: &[u8]| {
        ChainTipBlock::from(
            bytes
                .zcash_deserialize_into::<Arc<Block>>()
                .expect("the test vector is a valid block"),
        )
    };
    let block_1 = block(&zebra_test::vectors::BLOCK_MAINNET_1_BYTES);
    let block_2 = block(&zebra_test::vectors::BLOCK_MAINNET_2_BYTES);
    let frozen =
        ShieldedPoolFreezes::default().with_configured_height(ShieldedPool::Sapling, Height(3));
    let closed = |pool| {
        ShieldedPoolFreezes::default().with_unchecked_note_creation_closure_height(pool, Height(3))
    };

    for (freezes, expected) in [
        (
            ShieldedPoolFreezes::builtin(&Mainnet),
            TipAction::grow_with(block_2.clone()),
        ),
        (frozen, TipAction::reset_with(block_2.clone())),
        (
            closed(ShieldedPool::Sapling),
            TipAction::reset_with(block_2.clone()),
        ),
        (
            closed(ShieldedPool::Orchard),
            TipAction::reset_with(block_2.clone()),
        ),
    ] {
        let (mut chain_tip_sender, _latest_chain_tip, chain_tip_change) =
            ChainTipSender::new(None, &Mainnet);
        let mut chain_tip_change = chain_tip_change.with_shielded_pool_freezes(freezes);

        chain_tip_sender.set_finalized_tip(block_1.clone());
        assert_eq!(
            chain_tip_change.last_tip_change(),
            Some(TipAction::reset_with(block_1.clone()))
        );

        chain_tip_sender.set_finalized_tip(block_2.clone());
        assert_eq!(chain_tip_change.last_tip_change(), Some(expected));
    }
}
