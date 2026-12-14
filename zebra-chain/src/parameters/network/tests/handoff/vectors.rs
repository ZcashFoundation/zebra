//! Fixed vectors for the NU8 funding stream handoff.

use super::{check_handoff, HandoffCase};
use crate::{
    block::Height,
    parameters::{
        subsidy::{
            FundingStreamReceiver::{Deferred, FutureDevAndLegalDefenseFund, MajorGrants},
            FundingStreamRecipient, FundingStreams,
        },
        testnet::Parameters,
    },
};

/// Canonical 8/12 shares round independently at the configured Testnet activation.
#[test]
fn nu8_handoff_rounding_vector() {
    let _guard = zebra_test::init();

    let height = Height(4_293_000);
    let deferred = FundingStreamRecipient::new::<[&str; 0], _>(12, []);
    let zcg = crate::parameters::testnet::ConfiguredFundingStreamRecipient::new_for(MajorGrants);
    let before = FundingStreams::new(
        Height(height.0 - 1)..height,
        [zcg.into_recipient(), (Deferred, deferred.clone())].into(),
    );
    let after = FundingStreams::new(
        height..Height(height.0 + 1),
        [
            (
                FutureDevAndLegalDefenseFund,
                FundingStreamRecipient::new::<[&str; 0], _>(8, []),
            ),
            (Deferred, deferred),
        ]
        .into(),
    );

    let network = Parameters::build()
        .with_activation_heights(HandoffCase::activation_heights(4_200_000, Some(height.0)))
        .unwrap()
        .with_funding_streams(vec![(&before).into(), (&after).into()])
        .to_network()
        .unwrap();
    let expected = [(FutureDevAndLegalDefenseFund, 801), (Deferred, 1_202)].into();

    check_handoff(&network, height, 10_019_i64.try_into().unwrap(), &expected);
}

/// Configured Testnets inheriting the post-NU6.1 funding stream split `MajorGrants` into
/// `FutureDevAndLegalDefenseFund` at NU8 per ZIP 1018, while preserving public Testnet and
/// explicit custom ranges.
#[test]
fn configured_testnet_splits_inherited_post_nu6_1_stream_at_nu8() {
    use std::collections::HashMap;

    use crate::parameters::{
        constants::activation_heights::testnet as testnet_heights,
        subsidy::{
            constants::testnet as testnet_subsidy, funding_stream_address, funding_stream_values,
            height_for_halving, v7_lockbox_deposits, FundingStreamReceiver,
        },
        testnet::{ConfiguredFundingStreamRecipient, ConfiguredFundingStreams},
        Network,
    };

    let _guard = zebra_test::init();
    let subsidy = 100_000_000_i64.try_into().expect("valid 1 ZEC subsidy");

    // Test both an accelerated NU7/NU8 schedule and public Testnet's NU7 with NU8 inside the
    // NU7-stretched post-NU6.1 tail (4_465_026..4_497_948).
    for (nu7, nu8) in [(4_200_000, 4_400_001), (testnet_heights::NU7.0, 4_470_000)] {
        let network = Parameters::build()
            .with_activation_heights(HandoffCase::activation_heights(nu7, Some(nu8)))
            .expect("valid activation heights")
            .to_network()
            .expect("valid configured Testnet");

        let end = height_for_halving(3, &network).expect("third halving height exists");

        // Before NU8: pays 8% MajorGrants (transparent address) + 12% Deferred (lockbox 0).
        let pre_nu8 = Height(nu8 - 1);
        let pre_values: HashMap<_, _> = funding_stream_values(pre_nu8, &network, subsidy)
            .expect("valid pre-NU8 values")
            .into_iter()
            .map(|(r, v)| (r, u64::from(v)))
            .collect();
        assert_eq!(
            pre_values,
            HashMap::from([(MajorGrants, 8_000_000), (Deferred, 12_000_000)]),
        );
        assert!(funding_stream_address(pre_nu8, &network, MajorGrants).is_some());
        assert_eq!(
            v7_lockbox_deposits(pre_nu8, &network, subsidy)
                .expect("valid deposits")
                .into_iter()
                .map(|(id, v)| (id, u64::from(v)))
                .collect::<Vec<_>>(),
            vec![(0, 12_000_000)],
        );

        // From NU8 until the third halving: pays 8% FDLDF (lockbox 1) + 12% Deferred (lockbox 0).
        for height in [Height(nu8), Height(end.0 - 1)] {
            assert_eq!(
                v7_lockbox_deposits(height, &network, subsidy)
                    .expect("valid deposits")
                    .into_iter()
                    .map(|(id, v)| (id, u64::from(v)))
                    .collect::<Vec<_>>(),
                vec![(0, 12_000_000), (1, 8_000_000)],
                "at {height:?}",
            );
            let post_values: HashMap<_, _> = funding_stream_values(height, &network, subsidy)
                .expect("valid post-NU8 values")
                .into_iter()
                .map(|(r, v)| (r, u64::from(v)))
                .collect();
            assert_eq!(
                post_values,
                HashMap::from([
                    (FutureDevAndLegalDefenseFund, 8_000_000),
                    (Deferred, 12_000_000),
                ]),
                "at {height:?}",
            );
            assert_eq!(funding_stream_address(height, &network, MajorGrants), None);
            assert_eq!(
                funding_stream_address(height, &network, FutureDevAndLegalDefenseFund),
                None,
            );
        }

        let streams = network.all_funding_streams();
        assert_eq!(streams.len(), 4, "nu8 = {nu8}");
        assert_eq!(
            streams[2].height_range(),
            &(testnet_heights::NU6_1..Height(nu8)),
        );
        assert_eq!(streams[3].height_range(), &(Height(nu8)..end));

        // At the third halving: expired.
        assert!(network.funding_streams(end).is_none());
        assert!(funding_stream_values(end, &network, subsidy)
            .expect("valid expired values")
            .is_empty());
    }

    // When NU8 activates at or before the post-NU6.1 stream start, the entire range pays FDLDF
    // without leaving an empty MajorGrants range.
    let mut at_start_heights =
        HandoffCase::activation_heights(testnet_heights::NU6_1.0, Some(testnet_heights::NU6_1.0));
    at_start_heights.nu6_2 = Some(testnet_heights::NU6_1.0);
    at_start_heights.nu6_3 = Some(testnet_heights::NU6_1.0);
    let nu8_at_start = Parameters::build()
        .with_activation_heights(at_start_heights)
        .expect("valid activation heights")
        .to_network()
        .expect("valid configured Testnet");
    let start_end = height_for_halving(3, &nu8_at_start).expect("third halving height exists");
    assert_eq!(nu8_at_start.all_funding_streams().len(), 3);
    assert_eq!(
        nu8_at_start.all_funding_streams()[2].height_range(),
        &(testnet_heights::NU6_1..start_end),
    );
    assert!(nu8_at_start.all_funding_streams()[2]
        .recipient(MajorGrants)
        .is_none());
    assert_eq!(
        nu8_at_start.all_funding_streams()[2]
            .recipient(FutureDevAndLegalDefenseFund)
            .map(|r| r.numerator()),
        Some(8),
    );

    // Public default Testnet (NU8 = 4_726_000 > 4_497_948) and Mainnet stay unchanged.
    for public_net in [Network::Mainnet, Network::new_default_testnet()] {
        assert_eq!(public_net.all_funding_streams().len(), 3);
        assert!(public_net
            .all_funding_streams()
            .iter()
            .all(|s| s.recipient(FutureDevAndLegalDefenseFund).is_none()));
    }

    // Inherited post-NU6.1 range (`height_range: None`) with custom MajorGrants address +
    // `extend_funding_streams` splits at NU8, while an explicit `height_range: Some(...)` is not
    // clobbered.
    let early_nu8 = 4_470_000;
    let custom_addr = testnet_subsidy::FUNDING_STREAM_ECC_ADDRESSES[4].to_string();
    let split_with_custom_addr = Parameters::build()
        .with_activation_heights(HandoffCase::activation_heights(
            testnet_heights::NU7.0,
            Some(early_nu8),
        ))
        .expect("valid activation heights")
        .with_funding_streams(vec![
            ConfiguredFundingStreams::default(),
            ConfiguredFundingStreams::default(),
            ConfiguredFundingStreams {
                height_range: None,
                recipients: Some(vec![
                    ConfiguredFundingStreamRecipient {
                        receiver: MajorGrants,
                        numerator: 8,
                        addresses: Some(vec![custom_addr.clone()]),
                    },
                    ConfiguredFundingStreamRecipient {
                        receiver: FundingStreamReceiver::Deferred,
                        numerator: 12,
                        addresses: None,
                    },
                ]),
            },
        ])
        .extend_funding_streams()
        .expect("address extension succeeds")
        .to_network()
        .expect("valid configured Testnet");
    assert_eq!(split_with_custom_addr.all_funding_streams().len(), 4);
    assert_eq!(
        funding_stream_address(Height(early_nu8 - 1), &split_with_custom_addr, MajorGrants)
            .map(ToString::to_string),
        Some(custom_addr),
    );
    assert!(split_with_custom_addr
        .funding_streams(Height(early_nu8))
        .expect("post-NU8 stream active")
        .recipient(FutureDevAndLegalDefenseFund)
        .is_some());

    let explicit_range = testnet_heights::NU6_1..Height(4_497_948);
    let explicit_unsplit = Parameters::build()
        .with_activation_heights(HandoffCase::activation_heights(
            testnet_heights::NU7.0,
            Some(early_nu8),
        ))
        .expect("valid activation heights")
        .with_funding_streams(vec![
            ConfiguredFundingStreams::default(),
            ConfiguredFundingStreams::default(),
            ConfiguredFundingStreams {
                height_range: Some(explicit_range.clone()),
                recipients: None,
            },
        ])
        .to_network()
        .expect("valid configured Testnet");
    assert_eq!(explicit_unsplit.all_funding_streams().len(), 3);
    assert_eq!(
        explicit_unsplit.all_funding_streams()[2].height_range(),
        &explicit_range,
    );
    assert!(explicit_unsplit
        .funding_streams(Height(early_nu8))
        .expect("explicit stream active")
        .recipient(MajorGrants)
        .is_some());

    // An extra caller-supplied group after the default three skips auto-splitting.
    let with_extra_group = Parameters::build()
        .with_activation_heights(HandoffCase::activation_heights(
            testnet_heights::NU7.0,
            Some(early_nu8),
        ))
        .expect("valid activation heights")
        .with_funding_streams(vec![
            ConfiguredFundingStreams::default(),
            ConfiguredFundingStreams::default(),
            ConfiguredFundingStreams::default(),
            ConfiguredFundingStreams {
                height_range: Some(Height(4_497_948)..Height(4_497_949)),
                recipients: Some(vec![ConfiguredFundingStreamRecipient {
                    receiver: FundingStreamReceiver::Deferred,
                    numerator: 12,
                    addresses: None,
                }]),
            },
        ])
        .to_network()
        .expect("valid configured Testnet");
    assert_eq!(with_extra_group.all_funding_streams().len(), 4);
    assert_eq!(
        with_extra_group.all_funding_streams()[2].height_range(),
        &explicit_range,
    );
    assert!(with_extra_group
        .funding_streams(Height(early_nu8))
        .expect("unsplit stream active")
        .recipient(MajorGrants)
        .is_some());

    // Reconfiguring activation heights back to public Testnet's NU8 restores the unsplit schedule.
    let restored = Parameters::build()
        .with_activation_heights(HandoffCase::activation_heights(
            testnet_heights::NU7.0,
            Some(early_nu8),
        ))
        .expect("valid early NU8")
        .with_activation_heights(HandoffCase::activation_heights(
            testnet_heights::NU7.0,
            Some(testnet_heights::NU8.0),
        ))
        .expect("valid public Testnet NU8")
        .to_network()
        .expect("valid configured Testnet");
    assert_eq!(
        restored.all_funding_streams(),
        Network::new_default_testnet().all_funding_streams(),
    );
}
