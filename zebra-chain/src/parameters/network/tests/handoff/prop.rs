//! Properties for NU8 funding stream schedules.

use proptest::prelude::*;

use super::{check_handoff, HandoffCase};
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

    /// Only ZCG changes recipient when NU8 activates partway through its schedule.
    #[test]
    fn configured_handoff_pays_fdldf(
        (case, height) in any::<HandoffCase>().prop_flat_map(|case| {
            let heights = prop_oneof![
                Just(case.nu8_activation),
                case.nu8_activation..case.funding_stream_end,
                Just(case.funding_stream_end - 1),
            ];

            (Just(case), heights.prop_map(Height))
        }),
    ) {
        let _guard = zebra_test::init();

        let baseline = case.zcg_network();
        let network = case.handoff_network();

        let expected = [FutureDevAndLegalDefenseFund, Deferred, Ecc, ZcashFoundation]
            .into_iter()
            .zip(case.numerators)
            .map(|(receiver, numerator)| {
                let numerator = i64::try_from(numerator).expect("a numerator is at most 100");

                (receiver, case.subsidy.zatoshis() * numerator / 100)
            })
            .collect();

        check_handoff(&network, height, case.subsidy, &expected);

        let baseline_values = funding_stream_values(height, &baseline, case.subsidy)?;
        let handoff_values = funding_stream_values(height, &network, case.subsidy)?;

        for receiver in [Deferred, Ecc, ZcashFoundation] {
            prop_assert_eq!(
                handoff_values.get(&receiver),
                baseline_values.get(&receiver),
                "funding stream value for {:?} at {:?}", receiver, height,
            );
            prop_assert_eq!(
                funding_stream_address(height, &network, receiver),
                funding_stream_address(height, &baseline, receiver),
                "address for {:?} at {:?}", receiver, height,
            );
        }
    }
}
