//! Properties for NU8 funding stream schedules.

use proptest::prelude::*;

use super::{check_handoff, HandoffCase};
use crate::{
    block::Height,
    parameters::{
        constants::activation_heights,
        subsidy::{
            funding_stream_address, funding_stream_values,
            FundingStreamReceiver::{
                Deferred, Ecc, FutureDevAndLegalDefenseFund, MajorGrants, ZcashFoundation,
            },
            FundingStreams,
        },
        testnet::{
            ConfiguredActivationHeights, ConfiguredFundingStreamRecipient, RegtestParameters,
        },
        Network,
    },
};

proptest! {
    /// NU8 leaves the expired public Testnet funding streams empty.
    #[test]
    fn public_testnet_funding_stays_expired_across_nu8(height in expired_testnet_height()) {
        let _test_guard = zebra_test::init();
        let network = Network::new_default_testnet();
        let subsidy = 10_000_i64.try_into().unwrap();

        let values = funding_stream_values(height, &network, subsidy)?;

        prop_assert!(values.is_empty(), "funding streams at {height:?}: {values:?}");
    }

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

    /// A replacement stream inherits its source stream's exclusive expiry.
    #[test]
    fn nu8_stream_expires(
        (height, case) in any::<HandoffCase>().prop_flat_map(|case| {
            let heights = prop_oneof![
                Just(case.funding_stream_end),
                case.funding_stream_end..=Height::MAX_AS_U32,
            ];

            (heights.prop_map(Height), Just(case))
        })
    ) {
        let _guard = zebra_test::init();

        let network = case.handoff_network();

        prop_assert!(network.funding_streams(height).is_none());
        prop_assert!(funding_stream_values(height, &network, case.subsidy)?.is_empty());
    }

    /// A configured Regtest ZCG stream continues through NU8 until its declared expiry.
    #[test]
    fn regtest_preserves_configured_zcg_stream(
        nu7 in 2_u32..=1_000,
        funding_stream_start_offset in 1_u32..=32,
        nu8_activation_offset in 1_u32..=8,
        (funding_stream_end_offset, query_offset) in (1_u32..=8)
            .prop_flat_map(|funding_stream_end_offset| {
                (Just(funding_stream_end_offset), 0..funding_stream_end_offset)
            }),
    ) {
        let _guard = zebra_test::init();

        let (network, original, nu8_activation) = regtest_zcg_schedule(
            nu7, funding_stream_start_offset, nu8_activation_offset, funding_stream_end_offset,
        );
        let query_height = Height(nu8_activation.0 + query_offset);

        prop_assert_eq!(network.funding_streams(query_height), Some(&original));
        let parameters = network.parameters().unwrap();
        prop_assert_eq!(parameters.funding_streams().as_slice(), &[original]);
    }

    /// A configured Regtest ZCG stream is absent at its exclusive end height.
    #[test]
    fn regtest_configured_zcg_stream_expires(
        nu7 in 2_u32..=1_000,
        funding_stream_start_offset in 1_u32..=32,
        nu8_activation_offset in 1_u32..=8,
        funding_stream_end_offset in 1_u32..=8,
    ) {
        let _guard = zebra_test::init();

        let (network, original, _) = regtest_zcg_schedule(
            nu7, funding_stream_start_offset, nu8_activation_offset, funding_stream_end_offset,
        );
        let end = original.height_range().end;

        prop_assert!(network.funding_streams(end).is_none());
        let parameters = network.parameters().unwrap();
        prop_assert_eq!(parameters.funding_streams().as_slice(), &[original]);
    }
}

/// Generates expired public Testnet heights on either side of NU8.
fn expired_testnet_height() -> impl Strategy<Value = Height> {
    const POST_ACTIVATION_BLOCKS: u32 = 10_000;

    let first_expired = Network::new_default_testnet()
        .all_funding_streams()
        .last()
        .expect("public Testnet has funding streams")
        .height_range()
        .end
        .0;
    let nu8 = activation_heights::testnet::NU8.0;

    // The boundary heights are listed so that every run covers them.
    prop_oneof![
        Just(first_expired),
        Just(nu8 - 1),
        Just(nu8),
        first_expired..=(nu8 + POST_ACTIVATION_BLOCKS),
    ]
    .prop_map(Height)
}

/// Builds a Regtest network with a single ZCG stream that spans NU8.
fn regtest_zcg_schedule(
    nu7: u32,
    funding_stream_start_offset: u32,
    nu8_activation_offset: u32,
    funding_stream_end_offset: u32,
) -> (Network, FundingStreams, Height) {
    let start = Height(nu7 + funding_stream_start_offset);
    let nu8_activation = Height(start.0 + nu8_activation_offset);
    let end = Height(nu8_activation.0 + funding_stream_end_offset);
    let zcg = ConfiguredFundingStreamRecipient::new_for(MajorGrants);
    let original = FundingStreams::new(start..end, [zcg.into_recipient()].into());

    let network = Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu7: Some(nu7),
            nu8: Some(nu8_activation.0),
            ..Default::default()
        },
        funding_streams: Some(vec![(&original).into()]),
        ..Default::default()
    });

    (network, original, nu8_activation)
}
