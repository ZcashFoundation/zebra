//! Properties for NU8 funding stream schedules.

use proptest::prelude::*;

use super::HandoffCase;
use crate::{
    block::Height,
    parameters::subsidy::{
        funding_stream_address, funding_stream_values,
        FundingStreamReceiver::{
            Deferred, Ecc, FutureDevAndLegalDefenseFund, MajorGrants, ZcashFoundation,
        },
    },
};

proptest! {
    /// Scheduling NU8 preserves every historical recipient, address and value.
    #[test]
    fn pre_nu8_streams(
        (case, height) in any::<HandoffCase>().prop_flat_map(|case| {
            let heights = prop_oneof![
                0..case.nu8_activation,
                case.funding_stream_start..case.nu8_activation,
                Just(case.nu8_activation - 1),
            ];

            (Just(case), heights.prop_map(Height))
        }),
    ) {
        let _guard = zebra_test::init();

        let baseline = case.zcg_network();
        let upgraded = case.handoff_network();

        let before = baseline.funding_streams(height);
        let after = upgraded.funding_streams(height);

        prop_assert_eq!(
            before.map(|group| group.recipients()),
            after.map(|group| group.recipients()),
        );
        prop_assert_eq!(
            funding_stream_values(height, &baseline, case.subsidy)?,
            funding_stream_values(height, &upgraded, case.subsidy)?,
        );

        let receivers = [
            MajorGrants,
            Deferred,
            Ecc,
            ZcashFoundation,
            FutureDevAndLegalDefenseFund,
        ];

        for receiver in receivers {
            prop_assert_eq!(
                funding_stream_address(height, &baseline, receiver),
                funding_stream_address(height, &upgraded, receiver),
                "address for {:?} at {:?}", receiver, height,
            );
        }
    }
}
