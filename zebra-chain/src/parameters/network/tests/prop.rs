use proptest::prelude::*;

use super::super::Network;
use crate::{
    block::Height,
    parameters::{
        subsidy::FundingStreamReceiver::{FutureDevAndLegalDefenseFund, MajorGrants},
        NetworkUpgrade, TESTNET_MAX_TIME_START_HEIGHT,
    },
};

proptest! {
    /// A public network can pay ZCG or FDLDF at a given height, or neither.
    #[test]
    fn public_schedules_keep_zcg_and_fdldf_exclusive(height in public_query_height()) {
        let _guard = zebra_test::init();

        for network in [Network::Mainnet, Network::new_default_testnet()] {
            if let Some(group) = network.funding_streams(height) {
                prop_assert!(
                    group.recipient(MajorGrants).is_none()
                        || group.recipient(FutureDevAndLegalDefenseFund).is_none(),
                    "{} schedules both ZCG and FDLDF at height {}", network, height.0,
                );
            }
        }
    }

    /// Check that the mandatory checkpoint is immediately before Canopy activation.
    #[test]
    fn mandatory_checkpoint_is_immediately_before_canopy(network in any::<Network>()) {
        let _init_guard = zebra_test::init();

        let pre_canopy_activation = NetworkUpgrade::Canopy
            .activation_height(&network)
            .expect("Canopy activation height is set")
            .previous()
            .expect("Canopy activation should be above min height");

        assert!(network.mandatory_checkpoint_height() >= pre_canopy_activation);
    }
    #[test]
    /// Asserts that the activation height is correct for the block
    /// maximum time rule on Testnet is correct.
    fn max_block_times_correct_enforcement(height in any::<Height>()) {
        let _init_guard = zebra_test::init();

        assert!(Network::Mainnet.is_max_block_time_enforced(height));
        assert_eq!(Network::new_default_testnet().is_max_block_time_enforced(height), TESTNET_MAX_TIME_START_HEIGHT <= height);
    }
}

/// Samples either the full height range or a height inside a public funding period.
fn public_query_height() -> impl Strategy<Value = Height> {
    let networks = [Network::Mainnet, Network::new_default_testnet()];
    let periods: Vec<_> = networks
        .iter()
        .flat_map(Network::all_funding_streams)
        .map(|group| group.height_range().start.0..group.height_range().end.0)
        .collect();

    prop_oneof![
        0..=Height::MAX_AS_U32,
        prop::sample::select(periods).prop_flat_map(|period| period),
    ]
    .prop_map(Height)
}
