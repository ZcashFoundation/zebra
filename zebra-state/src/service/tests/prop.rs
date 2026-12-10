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
    service::finalized_state::FinalizedState, tests::FakeChainHelper as _, CheckpointVerifiedBlock,
    Config,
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
