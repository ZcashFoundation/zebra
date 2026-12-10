//! Properties for per-block lockbox accounting in state.

use std::{env, sync::Arc};

use zebra_chain::{
    block::{genesis::regtest_genesis_block, Block, Height},
    history_tree::HistoryTree,
    parameters::{
        subsidy::{scheduled_block_subsidy, FundingStreamReceiver},
        testnet::{ConfiguredFundingStreamRecipient, ConfiguredFundingStreams, RegtestParameters},
        Network,
    },
};
use zebra_test::prelude::*;

use crate::{
    service::{finalized_state::FinalizedState, non_finalized_state::NonFinalizedState},
    tests::FakeChainHelper as _,
    CheckpointVerifiedBlock, Config,
};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(env::var("PROPTEST_CASES")
        .ok().and_then(|v| v.parse().ok()).unwrap_or(4)))]

    /// Finalizing a child adds its deposit to its parent's nonzero FDLDF balance.
    #[test]
    fn fdldf_finalized_balance(numerator in 1_u8..=100) {
        let _test_guard = zebra_test::init();

        let network = fdldf_network(1, numerator);
        let mut state = FinalizedState::new(&Config::ephemeral(), &network)?;

        let genesis = regtest_genesis_block();
        checkpoint(&mut state, &genesis);

        let parent = child(&genesis, &state.db.history_tree());
        checkpoint(&mut state, &parent);

        let previous = state.db.finalized_value_pool().fdldf_amount().zatoshis();
        prop_assert!(previous > 0);

        let next = child(&parent, &state.db.history_tree());
        let deposit = scheduled_block_subsidy(Height(2), &network)?.zatoshis()
            * i64::from(numerator) / 100;

        checkpoint(&mut state, &next);

        let actual = state.db.finalized_value_pool().fdldf_amount().zatoshis();
        prop_assert_eq!(actual, previous + deposit);
    }

    /// Switching to a longer fork drops displaced deposits and agrees with checkpoint replay.
    #[test]
    fn fdldf_fork_balances(
        fork_height in 1_u32..=3,
        start_offset in 0_u32..=1,
        losing_length in 1_u32..=2,
        extra_blocks in 1_u32..=2,
        numerator in 1_u8..=100,
    ) {
        let _test_guard = zebra_test::init();

        let start = fork_height + start_offset;
        let network = fdldf_network(start, numerator);
        let mut finalized = FinalizedState::new(&Config::ephemeral(), &network)?;
        let mut replay = FinalizedState::new(&Config::ephemeral(), &network)?;
        let mut forks = NonFinalizedState::new(&network);

        let mut tip = regtest_genesis_block();
        checkpoint(&mut finalized, &tip);
        checkpoint(&mut replay, &tip);

        for height in 1..=fork_height {
            tip = child(&tip, &replay.db.history_tree());
            checkpoint(&mut replay, &tip);

            if height == 1 {
                forks.commit_new_chain(tip.clone().into(), &finalized.db)?;
            } else {
                forks.commit_block(tip.clone().into(), &finalized.db)?;
            }
        }

        let ancestor = tip.clone();
        let ancestor_balance = replay.db.finalized_value_pool().fdldf_amount().zatoshis();
        // All generated suffix heights are active and precede the first halving.
        let per_block = scheduled_block_subsidy(Height(fork_height + 1), &network)?.zatoshis()
            * i64::from(numerator) / 100;

        for _ in 0..losing_length {
            let best = forks.best_chain().unwrap();
            let history = best.history_tree(tip.hash().into()).unwrap();

            tip = child(&tip, &history);
            forks.commit_block(tip.clone().into(), &finalized.db)?;
        }

        let losing_balance = ancestor_balance + per_block * i64::from(losing_length);
        let best = forks.best_chain().unwrap();

        prop_assert_eq!(best.chain_value_pools.fdldf_amount().zatoshis(), losing_balance);

        tip = ancestor;
        let winning_length = losing_length + extra_blocks;

        for _ in 0..winning_length {
            tip = child(&tip, &replay.db.history_tree());

            // Distinguish the competing headers while preserving equal work per block.
            Arc::make_mut(&mut Arc::make_mut(&mut tip).header).nonce = [1; 32].into();

            forks.commit_block(tip.clone().into(), &finalized.db)?;
            checkpoint(&mut replay, &tip);
        }

        let winning_balance = ancestor_balance + per_block * i64::from(winning_length);
        let best = forks.best_chain().unwrap();

        prop_assert_eq!(best.non_finalized_tip_hash(), tip.hash());
        prop_assert_eq!(best.chain_value_pools.fdldf_amount().zatoshis(), winning_balance);

        for _ in 0..fork_height + winning_length {
            finalized.commit_finalized_direct(forks.finalize(), None, "finalize winning fork")?;
        }

        let pools = finalized.db.finalized_value_pool();

        prop_assert_eq!(pools.fdldf_amount().zatoshis(), winning_balance);
        prop_assert_eq!(pools, replay.db.finalized_value_pool());
    }
}

/// Configures one addressless stream on short Regtest chains with scheduled-only issuance.
fn fdldf_network(start: u32, numerator: u8) -> Network {
    Network::new_regtest(RegtestParameters {
        funding_streams: Some(vec![ConfiguredFundingStreams {
            height_range: Some(Height(start)..Height(20)),
            recipients: Some(vec![ConfiguredFundingStreamRecipient {
                receiver: FundingStreamReceiver::FutureDevAndLegalDefenseFund,
                numerator: numerator.into(),
                addresses: None,
            }]),
        }]),
        ..Default::default()
    })
}

/// Extends a Canopy-era chain with a coinbase-only block committing to the parent history.
fn child(parent: &Arc<Block>, history: &HistoryTree) -> Arc<Block> {
    parent
        .make_fake_child()
        .set_block_commitment(history.hash().map(Into::into).unwrap_or_default())
}

/// Writes a block through the checkpoint path, including the block commitment check.
fn checkpoint(state: &mut FinalizedState, block: &Arc<Block>) {
    state
        .commit_finalized_direct(
            CheckpointVerifiedBlock::from(block.clone()).into(),
            None,
            "FDLDF accounting test",
        )
        .expect("the fixture supplies consecutive blocks with their parent history roots");
}
